//! Requests that arrive together with the handshake.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use ombrac::protocol::Address;
use ombrac_client::connection::ClientConnection;
use ombrac_transport::quic;

use crate::reconnect::{SECRET, client_config, kill, start_server};
use crate::tls_modes::{PkiPaths, generate_pki};

/// Somebody between the clients and the server.
#[derive(Default)]
struct Network {
    /// Holds back what the server sends.
    mute_server: AtomicBool,
    /// What clients have sent.
    recorded: Mutex<Vec<Vec<u8>>>,
}

impl Network {
    /// Passes packets on to the server. Returns the address for the clients.
    async fn start(self: Arc<Self>, server: SocketAddr) -> SocketAddr {
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = front.local_addr().unwrap();
        tokio::spawn(async move {
            let mut clients = HashMap::new();
            let mut packet = [0; 2048];
            loop {
                let Ok((len, client)) = front.recv_from(&mut packet).await else {
                    continue;
                };
                let packet = &packet[..len];
                self.recorded.lock().unwrap().push(packet.to_vec());
                if !clients.contains_key(&client) {
                    let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
                    let back = Arc::new(back);
                    clients.insert(client, back.clone());
                    tokio::spawn(self.clone().pass_back(back, front.clone(), client));
                }
                let _ = clients[&client].send_to(packet, server).await;
            }
        });
        addr
    }

    async fn pass_back(
        self: Arc<Self>,
        back: Arc<tokio::net::UdpSocket>,
        front: Arc<tokio::net::UdpSocket>,
        client: SocketAddr,
    ) {
        let mut packet = [0; 2048];
        loop {
            if let Ok(len) = back.recv(&mut packet).await
                && !self.mute_server.load(Ordering::Relaxed)
            {
                let _ = front.send_to(&packet[..len], client).await;
            }
        }
    }
}

/// A destination that counts its visitors.
async fn counting_server() -> (Address, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = Address::from(listener.local_addr().unwrap());
    let visitors = Arc::new(AtomicUsize::new(0));
    let counter = visitors.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let _ = stream.write_all(b"welcome").await;
            });
        }
    });
    (addr, visitors)
}

type Client = ClientConnection<quic::client::Client, quic::Connection>;

async fn connect(server: SocketAddr, pki: &PkiPaths) -> Client {
    let mut config = client_config(server, pki);
    config.enable_zero_rtt = true;
    let transport = quic::client::Client::new(config).unwrap();
    Client::new(transport, SECRET, None).await.unwrap()
}

/// Lets the connection end in a way that says nothing about the server.
async fn lose_connection(client: &Client) {
    // The session comes shortly after the handshake.
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.connection().close(0u32.into(), b"");
}

async fn visit(client: &Client, target: &Address) {
    let mut stream = client.open_bidirectional(target.clone()).await.unwrap();
    let mut answer = [0; 7];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"welcome");
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn a_request_arrives_before_the_server_has_answered() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = socket.local_addr().unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let network = Arc::new(Network::default());
    let addr = network.clone().start(server_addr).await;
    let (target, visitors) = counting_server().await;

    let client = Arc::new(connect(addr, &pki).await);
    // Every connection provides for the next one.
    for visitor in 1..=3 {
        lose_connection(&client).await;
        network.recorded.lock().unwrap().clear();
        network.mute_server.store(true, Ordering::Relaxed);
        let request = tokio::spawn({
            let (client, target) = (client.clone(), target.clone());
            async move { visit(&client, &target).await }
        });
        let arrives = async {
            while visitors.load(Ordering::Relaxed) < visitor {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(Duration::from_secs(5), arrives).await.unwrap();
        network.mute_server.store(false, Ordering::Relaxed);
        request.await.unwrap();
    }

    // Who has recorded the last request can't make the server do it again.
    let replay = network.recorded.lock().unwrap().clone();
    client.close().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let attacker = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for packet in replay {
        attacker.send_to(&packet, server_addr).await.unwrap();
    }
    let mut answer = [0; 2048];
    let answer = timeout(Duration::from_secs(5), attacker.recv(&mut answer)).await;
    answer.expect("the server has to answer").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(visitors.load(Ordering::Relaxed), 3);
    kill(server).await;
}

/// The client finds out only when it connects again, as it was offline.
#[tokio::test]
#[ntest::timeout(60000)]
async fn a_server_that_does_not_know_the_session_is_asked_again() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let (target, _) = counting_server().await;
    let client = connect(socket.local_addr().unwrap(), &pki).await;

    lose_connection(&client).await;
    kill(server).await;
    let server = start_server(&socket, &pki, SECRET);
    let start = tokio::time::Instant::now();
    visit(&client, &target).await;
    assert!(start.elapsed() < Duration::from_millis(900), "no backoff");
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 2);

    // This session is known again.
    lose_connection(&client).await;
    visit(&client, &target).await;
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 3);
    kill(server).await;
}
