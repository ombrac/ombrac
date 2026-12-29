//! Checks that settings in a configuration file do what the documentation says.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::net::{TcpListener, UdpSocket};

use ombrac::protocol::Address;
use ombrac_client::OmbracClient;
use ombrac_server::OmbracServer;

async fn free_port() -> u16 {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.local_addr().unwrap().port()
}

async fn start_server(port: u16, connection: &str) -> Result<OmbracServer, String> {
    let config = ombrac_server::config::load_from_json(&format!(
        r#"{{
            "secret": "k",
            "listen": "127.0.0.1:{port}",
            "transport": {{ "tls_mode": "insecure", "workers": 1 }},
            "connection": {connection}
        }}"#
    ))
    .unwrap();
    OmbracServer::build(Arc::new(config))
        .await
        .map_err(|e| e.to_string())
}

async fn start_client(port: u16, bind: SocketAddr) -> OmbracClient {
    let endpoint = r#"{ "socks": "127.0.0.1:0" }"#;
    let transport = format!(r#"{{ "tls_mode": "insecure", "bind": "{bind}" }}"#);
    build_client(port, "k", endpoint, &transport).await.unwrap()
}

async fn build_client(
    port: u16,
    secret: &str,
    endpoint: &str,
    transport: &str,
) -> Result<OmbracClient, String> {
    let config = ombrac_client::config::load_from_json(&format!(
        r#"{{
            "secret": "{secret}",
            "server": "127.0.0.1:{port}",
            "endpoint": {endpoint},
            "transport": {transport}
        }}"#
    ))
    .unwrap();
    OmbracClient::build(Arc::new(config))
        .await
        .map_err(|e| e.to_string())
}

/// Notices after half a second that nobody answers.
const IMPATIENT: &str = r#"{ "tls_mode": "insecure", "idle_timeout": 500 }"#;

#[tokio::test]
#[ntest::timeout(30000)]
async fn client_starts_without_the_server() -> io::Result<()> {
    // Keeps the port from other tests until the server needs it.
    let silent = UdpSocket::bind("127.0.0.1:0").await?;
    let port = silent.local_addr()?.port();
    let endpoint = r#"{ "socks": "127.0.0.1:0" }"#;
    let client = build_client(port, "k", endpoint, IMPATIENT).await.unwrap();

    drop(silent);
    let server = start_server(port, r#"{ "allow_loopback": true }"#)
        .await
        .unwrap();
    // Nobody asks for it, so this happens in the background.
    while client.metrics().snapshot().reconnect_succeeded == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    client.shutdown().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn client_does_not_start_with_a_wrong_secret() -> io::Result<()> {
    let port = free_port().await;
    let server = start_server(port, "{}").await.unwrap();
    let endpoint = r#"{ "socks": "127.0.0.1:0" }"#;
    let client = build_client(port, "other", endpoint, IMPATIENT).await;
    let error = client.map(drop).unwrap_err();
    assert!(error.contains("same secret"), "{error}");
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn client_needs_the_port_of_an_endpoint() -> io::Result<()> {
    let port = free_port().await;
    let other = TcpListener::bind("127.0.0.1:0").await?;
    let taken = other.local_addr()?;

    let endpoint = format!(r#"{{ "socks": "{taken}" }}"#);
    let client = build_client(port, "k", &endpoint, IMPATIENT).await;
    let error = client.map(drop).unwrap_err();
    assert!(error.contains("SOCKS endpoint can't listen"), "{error}");

    // With one that works, the client goes on.
    let endpoint = format!(r#"{{ "socks": "{taken}", "http": "127.0.0.1:0" }}"#);
    let client = build_client(port, "k", &endpoint, IMPATIENT).await.unwrap();
    client.shutdown().await;
    Ok(())
}

#[test]
fn samples_in_the_documentation_are_valid() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/configuration.md");
    let text = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    let samples: Vec<_> = text
        .split("```json\n")
        .skip(1)
        .map(|rest| rest.split("```").next().unwrap())
        .collect();
    let [server, client] = samples[..] else {
        panic!("expected a sample for the server and one for the client");
    };

    ombrac_server::config::load_from_json(server).unwrap();
    ombrac_client::config::load_from_json(client).unwrap();
    let no_fields = Vec::<String>::new();
    assert_eq!(
        ombrac_server::config::json::unknown_fields(server),
        no_fields
    );
    assert_eq!(
        ombrac_client::config::json::unknown_fields(client),
        no_fields
    );
}

#[test]
fn misspelt_fields_are_found() {
    let server = r#"{ "secret": "k", "listn": 1, "transport": { "idle_timout": 5 } }"#;
    assert_eq!(
        ombrac_server::config::json::unknown_fields(server),
        ["listn", "transport.idle_timout"]
    );
    let client = r#"{ "secret": "k", "endpoint": { "scoks": "127.0.0.1:1080" } }"#;
    assert_eq!(
        ombrac_client::config::json::unknown_fields(client),
        ["endpoint.scoks"]
    );
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn client_uses_the_configured_address() -> io::Result<()> {
    let port = free_port().await;
    let server = start_server(port, "{}").await.unwrap();
    let bind = SocketAddr::from(([127, 0, 0, 1], free_port().await));
    let client = start_client(port, bind).await;

    let error = UdpSocket::bind(bind).await.expect_err("nobody listens");
    assert_eq!(error.kind(), io::ErrorKind::AddrInUse);

    client.shutdown().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn server_limits_the_streams_of_a_client() -> io::Result<()> {
    let port = free_port().await;
    let server = start_server(
        port,
        r#"{ "max_concurrent_streams": 1, "allow_loopback": true }"#,
    )
    .await
    .unwrap();
    let client = start_client(port, "127.0.0.1:0".parse().unwrap()).await;
    let target = TcpListener::bind("127.0.0.1:0").await?;
    let address = Address::from(target.local_addr()?);

    let first = client.client().open_bidirectional(address.clone()).await?;
    let mut second = Box::pin(client.client().open_bidirectional(address));
    let waiting = tokio::time::timeout(Duration::from_millis(500), &mut second).await;
    assert!(waiting.is_err(), "the second stream did not wait");

    drop(first);
    drop(target.accept().await?);
    second.as_mut().await?;
    drop(second);

    client.shutdown().await;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn server_refuses_limits_of_zero() {
    for limit in [
        "max_connections",
        "max_concurrent_streams",
        "max_concurrent_datagrams",
    ] {
        let result = start_server(0, &format!(r#"{{ "{limit}": 0 }}"#)).await;
        let error = result.err().expect("started without room for anything");
        assert!(error.contains(limit), "{error}");
    }
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn udp_sessions_end_with_their_client() -> io::Result<()> {
    let port = free_port().await;
    let server = start_server(port, r#"{ "allow_loopback": true }"#)
        .await
        .unwrap();
    let client = start_client(port, "127.0.0.1:0".parse().unwrap()).await;
    let target = UdpSocket::bind("127.0.0.1:0").await?;

    for _ in 0..3 {
        let session = client.client().open_associate();
        session
            .send_to(Bytes::from_static(b"hello"), target.local_addr()?.into())
            .await?;
        target.recv_from(&mut [0; 16]).await?;
    }
    assert_eq!(server.metrics().snapshot().udp_sessions_opened, 3);
    client.shutdown().await;

    while server.metrics().snapshot().udp_sessions_closed != 3 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    server.shutdown().await;
    Ok(())
}
