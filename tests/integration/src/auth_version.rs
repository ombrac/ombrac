//! What a server answers to a client, and what the client makes of it.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

use ombrac::auth;
use ombrac::codec::{ClientMessage, encode_message};
use ombrac::protocol::{
    self, ClientHello, PROTOCOL_VERSION, Refusal, Secret, ServerAuthResponse, decode,
};
use ombrac_client::client::Client;
use ombrac_server::config::ConnectionConfig;
use ombrac_server::connection::ConnectionAcceptor;
use ombrac_transport::quic::client::{Client as QuicClient, Config as QuicClientCfg};
use ombrac_transport::quic::server::{Config as QuicServerCfg, Server as QuicServer};
use ombrac_transport::{Acceptor, Connection, Initiator};
use tests_support::mock_transport::{MockInitiator, mock_transport_pair};

const SECRET: Secret = [7; 32];

/// Starts a server, which runs as long as the returned sender exists.
fn serve(config: ConnectionConfig) -> (MockInitiator, broadcast::Sender<()>) {
    let (initiator, acceptor) = mock_transport_pair();
    let (shutdown, shutdown_rx) = broadcast::channel(1);
    tokio::spawn(async move {
        let acceptor = ConnectionAcceptor::with_config(acceptor, SECRET, Arc::new(config));
        let _ = acceptor.accept_loop(shutdown_rx).await;
    });
    (initiator, shutdown)
}

/// Sends a hello, and returns the answer. There is none if the server just
/// closes the connection.
async fn answer_to<C: Connection>(
    connection: &C,
    version: u8,
    proof: [u8; 32],
) -> Option<ServerAuthResponse> {
    let hello = ClientMessage::Hello(ClientHello {
        version,
        proof,
        options: Bytes::new(),
    });
    let mut stream = connection.open_bidirectional().await.unwrap();
    let hello = encode_message(&hello).unwrap();
    stream.write_all(&hello).await.unwrap();
    let answer = read_message(&mut stream).await.ok()?;
    Some(decode(&answer).unwrap())
}

async fn read_message(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut message = vec![0; stream.read_u32().await? as usize];
    stream.read_exact(&mut message).await?;
    Ok(message)
}

#[tokio::test(start_paused = true)]
async fn both_sides_prove_that_they_know_the_secret() {
    let (initiator, _shutdown) = serve(Default::default());
    let connection = initiator.connect().await.unwrap();
    let binding = connection.binding().unwrap();
    let proof = auth::client_proof(&SECRET, &binding);
    assert_eq!(
        answer_to(&connection, PROTOCOL_VERSION, proof).await,
        Some(ServerAuthResponse::Ok {
            proof: auth::server_proof(&SECRET, &binding)
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_client_without_the_secret_gets_no_answer() {
    let (initiator, _shutdown) = serve(Default::default());
    let other = initiator.connect().await.unwrap().binding().unwrap();

    type Prove = fn(&auth::Binding) -> auth::Proof;
    let attempts: [Prove; 3] = [
        |binding| auth::client_proof(&[8; 32], binding),
        // Sends back what the server has to answer
        |binding| auth::server_proof(&SECRET, binding),
        // This is what version 1 sent
        |_| SECRET,
    ];
    for prove in attempts {
        for version in [1, PROTOCOL_VERSION, 3] {
            let connection = initiator.connect().await.unwrap();
            let proof = prove(&connection.binding().unwrap());
            assert_eq!(answer_to(&connection, version, proof).await, None);
        }
    }

    // A proof that was made for another connection
    let connection = initiator.connect().await.unwrap();
    let proof = auth::client_proof(&SECRET, &other);
    let answer = answer_to(&connection, PROTOCOL_VERSION, proof).await;
    assert_eq!(answer, None);
}

/// Later versions keep the first message as it is, so this is what they get.
#[tokio::test(start_paused = true)]
async fn a_client_of_another_version_is_told_so() {
    let (initiator, _shutdown) = serve(Default::default());
    let connection = initiator.connect().await.unwrap();
    let proof = auth::client_proof(&SECRET, &connection.binding().unwrap());
    let answer = answer_to(&connection, 3, proof).await;
    let refusal = Refusal::Version(PROTOCOL_VERSION);
    assert_eq!(answer, Some(ServerAuthResponse::Err(refusal)));
}

#[tokio::test(start_paused = true)]
async fn a_client_too_many_is_told_so() {
    let (initiator, _shutdown) = serve(ConnectionConfig {
        max_connections: Some(1),
        ..Default::default()
    });
    let initiator = Arc::new(initiator);
    let _first = Client::new(initiator.clone(), SECRET, None).await.unwrap();

    let error = Client::new(initiator.clone(), SECRET, None).await.map(drop);
    let error = error.unwrap_err();
    assert!(
        error.to_string().contains("limit of connections"),
        "{error}"
    );

    let error = Client::new(initiator, [8; 32], None).await.map(drop);
    let error = error.unwrap_err();
    assert!(error.to_string().contains("same secret"), "{error}");
}

/// Otherwise anybody could keep the clients out.
#[tokio::test(start_paused = true)]
async fn who_has_not_authenticated_takes_no_connection() {
    let (initiator, _shutdown) = serve(ConnectionConfig {
        max_connections: Some(1),
        ..Default::default()
    });
    let initiator = Arc::new(initiator);
    let mut strangers = Vec::new();
    for _ in 0..3 {
        strangers.push(initiator.connect().await.unwrap());
    }
    let wrong = strangers[0].binding().unwrap();
    assert_eq!(
        answer_to(&strangers[0], PROTOCOL_VERSION, wrong).await,
        None
    );

    Client::new(initiator, SECRET, None).await.unwrap();
}

/// A client that connects but never opens the authentication stream must be
/// disconnected once the authentication timeout elapses.
#[tokio::test(start_paused = true)]
async fn a_client_that_says_nothing_is_disconnected() {
    let (initiator, _shutdown) = serve(ConnectionConfig {
        auth_timeout_secs: Some(1),
        ..Default::default()
    });
    let connection = initiator.connect().await.unwrap();

    // Fails only once the server drops its side of the connection.
    let result = tokio::time::timeout(Duration::from_secs(5), connection.accept_bidirectional())
        .await
        .expect("server kept an unauthenticated connection past the auth timeout");
    assert!(result.is_err());
}

// --- With QUIC, and without certificates ---

async fn insecure_server() -> QuicServer {
    let mut config = QuicServerCfg::default();
    config.enable_self_signed = true;
    config.alpn_protocols = vec![b"h3".to_vec()];
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    QuicServer::new(socket, config).await.unwrap()
}

fn insecure_client(server: SocketAddr) -> QuicClient {
    let mut config = QuicClientCfg::new(server, "localhost".to_string());
    config.skip_server_verification = true;
    config.alpn_protocols = vec![b"h3".to_vec()];
    QuicClient::new(config).unwrap()
}

/// Somebody who controls the network can answer in place of the server, and
/// pass on all that the client says. That must not get him anywhere.
#[tokio::test]
#[ntest::timeout(30000)]
async fn nobody_can_get_in_between() {
    let server = insecure_server().await;
    let server_addr = server.local_addr().unwrap();
    let (_shutdown, shutdown_rx) = broadcast::channel(1);
    let acceptor = ConnectionAcceptor::new(server, SECRET);
    let metrics = acceptor.metrics();
    tokio::spawn(async move { acceptor.accept_loop(shutdown_rx).await });

    let direct = Client::new(insecure_client(server_addr), SECRET, None).await;
    direct.expect("nobody is in between");

    let attacker = insecure_server().await;
    let attacker_addr = attacker.local_addr().unwrap();
    let attack = tokio::spawn(async move {
        // What the client says does not convince the server.
        let from_client = attacker.accept().await.unwrap();
        let mut client = from_client.accept_bidirectional().await.unwrap();
        let hello = read_message(&mut client).await.unwrap();
        let to_server = insecure_client(server_addr).connect().await.unwrap();
        let mut server = to_server.open_bidirectional().await.unwrap();
        server.write_u32(hello.len() as u32).await.unwrap();
        server.write_all(&hello).await.unwrap();
        read_message(&mut server).await.unwrap_err();
        from_client.close(0, b"");

        // And what the attacker can answer does not convince the client.
        let from_client = attacker.accept().await.unwrap();
        let mut client = from_client.accept_bidirectional().await.unwrap();
        let hello = read_message(&mut client).await.unwrap();
        let ClientMessage::Hello(ClientHello { proof, .. }) = decode(&hello).unwrap() else {
            panic!("expected a hello");
        };
        let answer = protocol::encode(&ServerAuthResponse::Ok { proof }).unwrap();
        client.write_u32(answer.len() as u32).await.unwrap();
        client.write_all(&answer).await.unwrap();
        let _ = client.read_u8().await;
    });

    let error = Client::new(insecure_client(attacker_addr), SECRET, None).await;
    let error = error.map(drop).unwrap_err();
    assert!(error.to_string().contains("same secret"), "{error}");
    assert_eq!(metrics.snapshot().connections_auth_failed, 1);

    let error = Client::new(insecure_client(attacker_addr), SECRET, None).await;
    let error = error.map(drop).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    attack.await.unwrap();
}
