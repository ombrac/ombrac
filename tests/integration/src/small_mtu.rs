//! UDP through a tunnel over a link that only lets small packets pass.

use std::io;
use std::net::UdpSocket;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::time::timeout;

use ombrac::protocol::Address;
use ombrac_client::client::Client;
use ombrac_transport::quic::client::Client as QuicClient;

use crate::network::Network;
use crate::reconnect::{SECRET, client_config, kill, start_server};
use crate::tls_modes::generate_pki;

/// The least that IPv6 guarantees, which some mobile and nested networks have.
const LIMIT: usize = 1280 - 48;

#[tokio::test]
#[ntest::timeout(30000)]
async fn packets_that_applications_rely_on_get_through() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let network = Arc::new(Network {
        limit: LIMIT,
        ..Default::default()
    });
    let addr = network.start(socket.local_addr().unwrap()).await;
    let transport = QuicClient::new(client_config(addr, &pki)).unwrap();
    let client = Client::new(transport, SECRET, None).await.unwrap();

    let echo = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = Address::from(echo.local_addr().unwrap());
    tokio::spawn(async move {
        let mut packet = [0; 2048];
        loop {
            let (len, from) = echo.recv_from(&mut packet).await.unwrap();
            echo.send_to(&packet[..len], from).await.unwrap();
        }
    });

    // The first of them are sent before the path was probed for its limit.
    let mut session = client.open_associate();
    for round in 0..3 {
        for len in [1, 1100, 1200, 1252, 1280] {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let sent = session.send_to(data.clone().into(), target.clone());
            sent.await.unwrap();
            let received = timeout(Duration::from_secs(5), session.recv_from());
            let (received, _) = received.await.expect("it was lost").unwrap();
            assert_eq!(received, data, "{len} bytes in round {round}");
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    // An application that tries more than that has to notice.
    let sent = session.send_to(Bytes::from(vec![0; 1281]), target).await;
    assert_eq!(sent.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    kill(server).await;
}
