//! The far end of a benchmark. The first byte of a stream picks what it does.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ombrac_transport::quic::server::{Config, Server};
use ombrac_transport::{Acceptor, Connection};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

use crate::{Result, WindowArgs};

/// Send data until the peer goes away.
pub const SOURCE: u8 = b'D';
/// Discard data, and report the bytes received so far as big-endian `u64`s.
pub const SINK: u8 = b'U';
/// Send everything back.
pub const ECHO: u8 = b'E';

pub const CHUNK: usize = 128 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_millis(50);

pub async fn serve(
    listen: SocketAddr,
    quic: Option<(SocketAddr, (PathBuf, PathBuf))>,
    window: &WindowArgs,
) -> Result<()> {
    let tcp = TcpListener::bind(listen).await?;
    tokio::spawn(echo_udp(UdpSocket::bind(listen).await?));

    if let Some((addr, cert_key)) = quic {
        let mut config = Config::new();
        config.tls_cert_key_paths = Some(cert_key);
        config.alpn_protocols = vec![b"h3".to_vec()];
        config.transport_config(window.transport()?);
        let server = Server::new(std::net::UdpSocket::bind(addr)?, config).await?;
        tokio::spawn(async move {
            while let Ok(connection) = server.accept().await {
                tokio::spawn(async move {
                    while let Ok(stream) = connection.accept_bidirectional().await {
                        tokio::spawn(handle(stream));
                    }
                });
            }
        });
    }

    loop {
        let (stream, _) = tcp.accept().await?;
        stream.set_nodelay(true)?;
        tokio::spawn(handle(stream));
    }
}

async fn echo_udp(socket: UdpSocket) {
    let mut buf = vec![0u8; 65535];
    loop {
        if let Ok((n, peer)) = socket.recv_from(&mut buf).await {
            let _ = socket.send_to(&buf[..n], peer).await;
        }
    }
}

/// Errors only mean that the client finished and closed the stream.
async fn handle<S>(mut stream: S) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; CHUNK];
    match stream.read_u8().await? {
        SOURCE => loop {
            stream.write_all(&buf).await?;
        },
        SINK => {
            let mut received = 0u64;
            let mut reported = Instant::now();
            loop {
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                received += n as u64;
                if reported.elapsed() >= REPORT_INTERVAL {
                    reported = Instant::now();
                    stream.write_u64(received).await?;
                    stream.flush().await?;
                }
            }
        }
        _ => loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            stream.write_all(&buf[..n]).await?;
            stream.flush().await?;
        },
    }
}
