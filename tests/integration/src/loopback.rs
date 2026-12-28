//! Checks that clients only reach the loopback addresses of the server if it
//! allows that.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tests_support::mock_transport::{MockConnection, MockInitiator, mock_transport_pair};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::broadcast;

use ombrac::metrics::Metrics;
use ombrac::protocol::Address;
use ombrac_client::client::Client;
use ombrac_server::ConnectionConfig;
use ombrac_server::connection::ConnectionAcceptor;

struct Tunnel {
    client: Client<MockInitiator, MockConnection>,
    server_metrics: Metrics,
    _shutdown: broadcast::Sender<()>,
}

async fn tunnel(config: ConnectionConfig) -> Tunnel {
    let (initiator, acceptor) = mock_transport_pair();
    let secret = [7; 32];
    let acceptor = ConnectionAcceptor::with_config(acceptor, secret, Arc::new(config));
    let server_metrics = acceptor.metrics();
    let (shutdown, shutdown_rx) = broadcast::channel(1);
    tokio::spawn(async move { acceptor.accept_loop(shutdown_rx).await });
    Tunnel {
        client: Client::new(initiator, secret, None).await.unwrap(),
        server_metrics,
        _shutdown: shutdown,
    }
}

/// Everything that a client can ask for to get to `127.0.0.1` or `::1`.
fn ways_to_loopback(port: u16) -> Vec<Address> {
    let ips = [
        "127.0.0.1",
        "127.0.0.2",
        "0.0.0.0",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "::ffff:0.0.0.0",
    ];
    let domain = |name: &str| Address::Domain(Bytes::copy_from_slice(name.as_bytes()), port);
    ips.iter()
        .map(|ip| Address::from(SocketAddr::new(ip.parse().unwrap(), port)))
        .chain(ips.iter().map(|ip| domain(ip)))
        .chain([domain("localhost")])
        .collect()
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn tcp_does_not_reach_loopback_by_default() -> io::Result<()> {
    let tunnel = tunnel(ConnectionConfig::default()).await;
    let target = TcpListener::bind("127.0.0.1:0").await?;

    for address in ways_to_loopback(target.local_addr()?.port()) {
        let result = tunnel.client.open_bidirectional(address.clone()).await;
        let error = result.err().unwrap_or_else(|| panic!("reached {address}"));
        assert!(error.to_string().contains("allow_loopback"), "{error}");
    }

    let connection = tokio::time::timeout(Duration::from_millis(100), target.accept()).await;
    assert!(connection.is_err(), "the target was connected to");
    Ok(())
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn udp_does_not_reach_loopback_by_default() -> io::Result<()> {
    let tunnel = tunnel(ConnectionConfig::default()).await;
    let target = UdpSocket::bind("127.0.0.1:0").await?;
    let session = tunnel.client.open_associate();
    let mut packet = [0; 16];

    // Packets of a session that already has a socket take another path in the
    // server, so go through all addresses once without and once with one. Nobody
    // has the addresses that open the sockets, they are for documentation.
    for sockets in [false, true] {
        if sockets {
            for unused in ["192.0.2.1:9", "[2001:db8::1]:9"] {
                let address = Address::from(unused.parse::<SocketAddr>().unwrap());
                session.send_to(Bytes::from_static(b"x"), address).await?;
            }
            while tunnel.server_metrics.snapshot().udp_sessions_opened == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for address in ways_to_loopback(target.local_addr()?.port()) {
            session.send_to(Bytes::from_static(b"x"), address).await?;
        }
        let received = target.recv_from(&mut packet);
        let received = tokio::time::timeout(Duration::from_millis(300), received).await;
        assert!(received.is_err(), "the target got a packet");
        assert_eq!(
            tunnel.server_metrics.snapshot().udp_sessions_opened,
            u64::from(sockets)
        );
    }
    Ok(())
}

#[tokio::test]
#[ntest::timeout(30000)]
async fn loopback_can_be_allowed() -> io::Result<()> {
    let tunnel = tunnel(ConnectionConfig {
        allow_loopback: Some(true),
        ..Default::default()
    })
    .await;

    let tcp = TcpListener::bind("127.0.0.1:0").await?;
    let address = Address::from(tcp.local_addr()?);
    let _stream = tunnel.client.open_bidirectional(address).await?;
    tcp.accept().await?;

    let udp = UdpSocket::bind("127.0.0.1:0").await?;
    let session = tunnel.client.open_associate();
    let address = Address::from(udp.local_addr()?);
    session.send_to(Bytes::from_static(b"x"), address).await?;
    udp.recv_from(&mut [0; 16]).await?;
    Ok(())
}
