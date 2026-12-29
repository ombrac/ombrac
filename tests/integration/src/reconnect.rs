//! What a client does after it has lost the server.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::local_acceptor;
use ombrac::auth;
use ombrac::protocol::{self, Address, Secret, ServerAuthResponse};
use ombrac_client::client::Client;
use ombrac_client::connection::ClientConnection;
use ombrac_transport::quic::client::{Client as QuicClient, Config as QuicClientCfg, Resolver};
use ombrac_transport::quic::server::{Config as QuicServerCfg, Server as QuicServer};
use ombrac_transport::{Acceptor, Connection, Initiator};
use tests_support::mock_transport::{
    MockAcceptor, MockConnection, MockInitiator, mock_transport_pair,
};

use crate::tls_modes::{PkiPaths, generate_pki};

pub(crate) const SECRET: Secret = [7; 32];

/// How long the server that can be switched off takes to accept a secret.
const ANSWER_DELAY: Duration = Duration::from_millis(300);

fn somewhere() -> Address {
    Address::try_from("192.0.2.1:80").unwrap()
}

// --- With a server that can be switched off ---

struct Switch {
    up: AtomicBool,
    refuses: AtomicBool,
    /// Whether it proves that it knows the secret.
    genuine: AtomicBool,
    connection: Mutex<Option<MockConnection>>,
}

impl Switch {
    fn off(&self) {
        self.up.store(false, Ordering::Relaxed);
        self.connection.lock().unwrap().take();
    }

    fn on(&self) {
        self.up.store(true, Ordering::Relaxed);
    }
}

struct Unreliable {
    inner: MockInitiator,
    verifies_server: bool,
    switch: Arc<Switch>,
}

impl Initiator for Unreliable {
    type Connection = MockConnection;

    async fn connect(&self) -> io::Result<MockConnection> {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !self.switch.up.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "it is off"));
        }
        self.inner.connect().await
    }

    async fn rebind(&self) -> io::Result<()> {
        Ok(())
    }

    fn verifies_server(&self) -> bool {
        self.verifies_server
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// Accepts connections, and after some time any secret. Nothing answers to
/// requests.
async fn serve(acceptor: MockAcceptor, switch: Arc<Switch>) {
    while let Ok(connection) = acceptor.accept().await {
        let mut stream = connection.accept_bidirectional().await.unwrap();
        let len = stream.read_u32().await.unwrap() as usize;
        stream.read_exact(&mut vec![0; len]).await.unwrap();
        tokio::time::sleep(ANSWER_DELAY).await;
        if switch.refuses.load(Ordering::Relaxed) {
            continue;
        }
        let secret = if switch.genuine.load(Ordering::Relaxed) {
            SECRET
        } else {
            [8; 32]
        };
        let proof = auth::server_proof(&secret, &connection.binding().unwrap());
        let answer = protocol::encode(&ServerAuthResponse::Ok { proof }).unwrap();
        stream.write_u32(answer.len() as u32).await.unwrap();
        stream.write_all(&answer).await.unwrap();
        *switch.connection.lock().unwrap() = Some(connection);
    }
}

type UnreliableConnection = ClientConnection<Unreliable, MockConnection>;

async fn connect() -> (Arc<UnreliableConnection>, Arc<Switch>) {
    connect_with(true).await
}

async fn connect_with(verifies_server: bool) -> (Arc<UnreliableConnection>, Arc<Switch>) {
    let (transport, switch) = unreliable(verifies_server);
    let client = ClientConnection::new(transport, SECRET, None).await;
    (Arc::new(client.unwrap()), switch)
}

fn unreliable(verifies_server: bool) -> (Unreliable, Arc<Switch>) {
    let (inner, acceptor) = mock_transport_pair();
    let switch = Arc::new(Switch {
        up: AtomicBool::new(true),
        refuses: AtomicBool::new(false),
        genuine: AtomicBool::new(true),
        connection: Mutex::new(None),
    });
    tokio::spawn(serve(acceptor, switch.clone()));
    let transport = Unreliable {
        inner,
        verifies_server,
        switch: switch.clone(),
    };
    (transport, switch)
}

#[tokio::test(start_paused = true)]
async fn a_client_can_start_before_the_server() {
    let (transport, switch) = unreliable(true);
    switch.off();
    let client = ClientConnection::new_or_retry(transport, SECRET, None).await;
    let client = Arc::new(client.unwrap());
    assert!(client.connection().is_none());

    // As after a lost connection, this is one more attempt.
    let error = client.open_early(somewhere()).await.map(drop).unwrap_err();
    assert_eq!(error.to_string(), "it is off");

    switch.on();
    let start = Instant::now();
    client.open_early(somewhere()).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(client.connection().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_client_does_not_start_if_it_is_refused() {
    let (transport, switch) = unreliable(true);
    switch.refuses.store(true, Ordering::Relaxed);
    let refused = ClientConnection::new_or_retry(transport, SECRET, None).await;
    let error = refused.map(drop).unwrap_err();
    assert!(error.to_string().contains("same secret"), "{error}");

    let (transport, switch) = unreliable(true);
    switch.genuine.store(false, Ordering::Relaxed);
    let not_genuine = ClientConnection::new_or_retry(transport, SECRET, None).await;
    let error = not_genuine.map(drop).unwrap_err();
    assert!(error.to_string().contains("not the server"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn requests_share_an_attempt() {
    let (client, switch) = connect().await;
    switch.off();

    let requests: Vec<_> = (0..10)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.open_early(somewhere()).await.map(drop) })
        })
        .collect();
    for request in requests {
        let error = request.await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "it is off");
    }
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 1);
}

#[tokio::test(start_paused = true)]
async fn a_request_during_the_backoff_gets_through() {
    let (client, switch) = connect().await;
    switch.off();
    client.open_early(somewhere()).await.map(drop).unwrap_err();
    switch.on();

    let start = Instant::now();
    client.open_early(somewhere()).await.unwrap();
    assert!(start.elapsed() > Duration::from_millis(500), "no backoff");
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn the_backoff_is_limited() {
    let (client, switch) = connect().await;
    switch.off();
    let mut longest = Duration::ZERO;
    for _ in 0..12 {
        let start = Instant::now();
        client.open_early(somewhere()).await.map(drop).unwrap_err();
        longest = longest.max(start.elapsed());
    }
    assert!(longest > Duration::from_secs(5), "{longest:?}");
    assert!(longest < Duration::from_secs(11), "{longest:?}");
}

#[tokio::test(start_paused = true)]
async fn a_new_network_ends_the_backoff() {
    let (client, switch) = connect().await;
    switch.off();
    for _ in 0..6 {
        client.open_early(somewhere()).await.map(drop).unwrap_err();
    }
    switch.on();

    let start = Instant::now();
    let request = {
        let client = client.clone();
        tokio::spawn(async move { client.open_early(somewhere()).await.map(drop) })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!request.is_finished());
    client.rebind().await.unwrap();
    request.await.unwrap().unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn requests_do_not_wait_for_the_answer_to_the_secret() {
    let (client, switch) = connect().await;
    switch.off();
    switch.on();

    let start = Instant::now();
    let (first, second) = tokio::join!(
        client.open_early(somewhere()),
        client.open_early(somewhere())
    );
    first.unwrap();
    second.unwrap();
    assert!(start.elapsed() < ANSWER_DELAY);
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 1);
    assert_eq!(client.metrics().snapshot().reconnect_succeeded, 0);
    tokio::time::sleep(2 * ANSWER_DELAY).await;
    assert_eq!(client.metrics().snapshot().reconnect_succeeded, 1);
}

/// Without certificates, somebody else may have answered.
#[tokio::test(start_paused = true)]
async fn requests_wait_until_the_server_is_known() {
    let (client, switch) = connect_with(false).await;
    switch.off();
    switch.on();
    let start = Instant::now();
    client.open_early(somewhere()).await.unwrap();
    assert!(start.elapsed() >= ANSWER_DELAY);

    switch.off();
    switch.on();
    switch.genuine.store(false, Ordering::Relaxed);
    let error = client.open_early(somewhere()).await.map(drop).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_server_that_refuses_is_not_asked_all_the_time() {
    let (client, switch) = connect().await;
    switch.off();
    switch.on();
    switch.refuses.store(true, Ordering::Relaxed);

    let ask = async {
        loop {
            let result = client.open_bidirectional(somewhere()).await;
            result.map(drop).unwrap_err();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let minute = Duration::from_secs(60);
    tokio::time::timeout(minute, ask).await.unwrap_err();
    // 9 to 11, depending on the jitter.
    let attempts = client.metrics().snapshot().reconnect_attempts;
    assert!((5..12).contains(&attempts), "{attempts} attempts");
}

// --- With QUIC ---

/// Runs a server on a runtime of its own.
pub(crate) fn start_server(socket: &UdpSocket, pki: &PkiPaths, secret: Secret) -> Runtime {
    let mut config = QuicServerCfg::default();
    config.tls_cert_key_paths = Some((pki.server_cert.clone(), pki.server_key.clone()));
    config.alpn_protocols = vec![b"h3".to_vec()];
    config.enable_zero_rtt = true;
    let socket = socket.try_clone().unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.spawn(async move {
        let server = QuicServer::new(socket, config).await.unwrap();
        let (_shutdown, shutdown_rx) = broadcast::channel(1);
        let acceptor = local_acceptor(server, secret);
        acceptor.accept_loop(shutdown_rx).await
    });
    runtime
}

/// Ends a server without telling its clients, and waits until it is gone.
pub(crate) async fn kill(server: Runtime) {
    tokio::task::spawn_blocking(move || drop(server))
        .await
        .unwrap();
}

pub(crate) fn client_config(server: SocketAddr, pki: &PkiPaths) -> QuicClientCfg {
    let mut config = QuicClientCfg::new(server, "localhost".to_string());
    config.alpn_protocols = vec![b"h3".to_vec()];
    config.root_ca_path = Some(pki.ca_cert.clone());
    config
}

pub(crate) async fn echo_server() -> Address {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });
    Address::try_from(addr.to_string().as_str()).unwrap()
}

async fn echo<T, C>(client: &Client<T, C>, target: &Address) -> io::Result<()>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    let mut stream = client.open_bidirectional(target.clone()).await?;
    stream.write_all(b"hello").await?;
    let mut answer = [0; 5];
    stream.read_exact(&mut answer).await?;
    assert_eq!(&answer, b"hello");
    Ok(())
}

/// A server that was killed and started again does not know the connection. It
/// can still tell the client so, which would otherwise wait for the idle timeout.
#[tokio::test]
#[ntest::timeout(60000)]
async fn a_restarted_server_is_noticed_at_once() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let target = echo_server().await;

    let server = start_server(&socket, &pki, SECRET);
    let transport = QuicClient::new(client_config(socket.local_addr().unwrap(), &pki)).unwrap();
    let client = Client::new(transport, SECRET, None).await.unwrap();
    echo(&client, &target).await.unwrap();

    kill(server).await;
    let server = start_server(&socket, &pki, SECRET);
    let start = Instant::now();
    echo(&client, &target).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(client.metrics().snapshot().reconnect_attempts, 1);
    kill(server).await;
}

/// The server has moved, and DNS has its new address.
#[tokio::test]
#[ntest::timeout(60000)]
async fn a_server_is_followed_to_its_new_address() {
    let pki = generate_pki();
    let old = UdpSocket::bind("127.0.0.1:0").unwrap();
    let new = UdpSocket::bind("127.0.0.1:0").unwrap();
    let new_addr = new.local_addr().unwrap();
    let target = echo_server().await;

    let server = start_server(&old, &pki, SECRET);
    let mut config = client_config(old.local_addr().unwrap(), &pki);
    config.resolver = Some(Resolver::new(move || async move { Ok(vec![new_addr]) }));
    let client = Client::new(QuicClient::new(config).unwrap(), SECRET, None)
        .await
        .unwrap();
    echo(&client, &target).await.unwrap();

    kill(server).await;
    // Whoever has the old address now does not accept the secret.
    let other = start_server(&old, &pki, [8; 32]);
    let server = start_server(&new, &pki, SECRET);
    echo(&client, &target).await.unwrap();
    kill(other).await;
    kill(server).await;
}

/// A computer that is starting may have no DNS yet.
#[tokio::test]
#[ntest::timeout(60000)]
async fn a_client_can_start_before_the_name_of_the_server_is_known() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let target = echo_server().await;
    let server = start_server(&socket, &pki, SECRET);

    let known = Arc::new(AtomicBool::new(false));
    let dns = known.clone();
    let resolver = Resolver::new(move || {
        let known = dns.load(Ordering::Relaxed);
        async move {
            match known {
                true => Ok(vec![addr]),
                false => Err(io::Error::other("no DNS")),
            }
        }
    });
    let mut config = client_config(addr, &pki);
    config.server_addr = None;
    config.resolver = Some(resolver);
    let client = Client::new_or_retry(QuicClient::new(config).unwrap(), SECRET, None)
        .await
        .unwrap();

    known.store(true, Ordering::Relaxed);
    echo(&client, &target).await.unwrap();
    kill(server).await;
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn a_client_does_not_start_with_a_wrong_certificate() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let other_pki = generate_pki();
    let config = client_config(socket.local_addr().unwrap(), &other_pki);

    let client = Client::new_or_retry(QuicClient::new(config).unwrap(), SECRET, None).await;
    let error = client.map(drop).unwrap_err();
    assert!(error.to_string().contains("certificate"), "{error}");
    kill(server).await;
}

#[tokio::test]
#[ntest::timeout(60000)]
async fn a_wrong_secret_is_explained() {
    let pki = generate_pki();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let server = start_server(&socket, &pki, SECRET);
    let transport = QuicClient::new(client_config(socket.local_addr().unwrap(), &pki)).unwrap();

    let start = Instant::now();
    let error = Client::new(transport, [8; 32], None).await.map(drop);
    let error = error.unwrap_err().to_string();
    assert!(
        error.contains("check that both sides have the same secret"),
        "{error}"
    );
    // As long as for every other mistake
    assert!(start.elapsed() >= Duration::from_millis(100));
    kill(server).await;
}
