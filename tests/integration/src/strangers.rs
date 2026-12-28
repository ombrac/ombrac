//! What clients notice while others connect without ever authenticating.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinSet;

use ombrac::protocol::Address;
use ombrac_client::connection::ClientConnection;
use ombrac_transport::quic;

use crate::network::Network;
use crate::reconnect::{SECRET, client_config, echo_server, kill, start_server};
use crate::tls_modes::{PkiPaths, generate_pki};

type Client = ClientConnection<quic::client::Client, quic::Connection>;

async fn connect(server: SocketAddr, pki: &PkiPaths) -> Arc<Client> {
    let mut config = client_config(server, pki);
    config.enable_zero_rtt = true;
    let transport = quic::client::Client::new(config).unwrap();
    Arc::new(Client::new(transport, SECRET, None).await.unwrap())
}

/// Starts handshakes that never go on, as if the addresses were forged. They
/// last until the returned set is dropped.
async fn flood(server: SocketAddr, pki: &PkiPaths) -> JoinSet<()> {
    let network = Arc::new(Network::default());
    network.mute_server.store(true, Ordering::Relaxed);
    let addr = network.clone().start(server).await;
    let transport = Arc::new(quic::client::Client::new(client_config(addr, pki)).unwrap());
    let mut handshakes = JoinSet::new();
    // Until the server has had enough
    while network.retries.load(Ordering::Relaxed) == 0 {
        let transport = transport.clone();
        handshakes.spawn(async move {
            let _ = transport.connect().await;
        });
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    handshakes
}

async fn echo(client: &Arc<Client>, target: &Address) {
    let mut stream = client.open_early(target.clone()).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut answer = [0; 5];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"hello");
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn a_flood_of_handshakes_does_not_keep_clients_out() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = socket.local_addr().unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let network = Arc::new(Network::default());
    let addr = network.clone().start(server_addr).await;
    let target = echo_server().await;

    echo(&connect(addr, &pki).await, &target).await;
    assert_eq!(network.retries.load(Ordering::Relaxed), 0, "takes longer");

    let _flood = flood(server_addr, &pki).await;
    echo(&connect(addr, &pki).await, &target).await;
    assert_ne!(network.retries.load(Ordering::Relaxed), 0);
    kill(server).await;
}

/// A client with a session sends requests along with the handshake. If it has to
/// prove its new address first, they must not get lost.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ntest::timeout(60000)]
async fn early_requests_survive_the_check_of_the_address() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    let server_addr = SocketAddr::from(([127, 0, 0, 1], port));
    let server = start_server(&socket, &pki, SECRET);
    let network = Arc::new(Network::default());
    let addr = network.clone().start(server_addr).await;
    let target = echo_server().await;

    let client = connect(addr, &pki).await;
    // The session comes shortly after the handshake.
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.connection().unwrap().close(0u32.into(), b"");

    let _flood = flood(server_addr, &pki).await;
    network.moved.store(true, Ordering::Relaxed);
    echo(&client, &target).await;
    assert_ne!(network.retries.load(Ordering::Relaxed), 0);
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 1);
    kill(server).await;
}
