mod route;
mod strangers;
mod stream;

pub mod client;
pub mod error;
pub mod server;

use std::net::UdpSocket;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use ombrac_macros::info;
use ombrac_quic::{IdleTimeout, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Deserializer, Serialize};

type Result<T> = std::result::Result<T, error::Error>;

pub use ombrac_quic::Connection;

/// Written in lower case. Configuration files are read like the command line,
/// where the case does not matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum Congestion {
    Bbr,
    Cubic,
    NewReno,
}

impl FromStr for Congestion {
    type Err = error::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value.to_lowercase().as_str() {
            "bbr" => Ok(Congestion::Bbr),
            "cubic" => Ok(Congestion::Cubic),
            "newreno" => Ok(Congestion::NewReno),
            _ => Err(Self::Err::InvalidCongestion),
        }
    }
}

impl TryFrom<String> for Congestion {
    type Error = error::Error;
    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}

/// Reads ALPN protocols from a configuration file.
///
/// Takes a name such as `"h3"`, several names separated by commas like the
/// command line, or a list. The items of a list are names or lists of bytes.
pub fn deserialize_alpn_protocols<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<Vec<u8>>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Protocol {
        Name(String),
        Bytes(Vec<u8>),
    }

    #[derive(Deserialize)]
    #[serde(
        untagged,
        expecting = "expected a protocol name such as \"h3\" or a list of names"
    )]
    enum Protocols {
        Names(String),
        List(Vec<Protocol>),
    }

    Ok(
        Option::<Protocols>::deserialize(deserializer)?.map(|protocols| match protocols {
            Protocols::Names(names) => names
                .split(',')
                .map(|name| name.trim().as_bytes().to_vec())
                .collect(),
            Protocols::List(list) => list
                .into_iter()
                .map(|protocol| match protocol {
                    Protocol::Name(name) => name.into_bytes(),
                    Protocol::Bytes(bytes) => bytes,
                })
                .collect(),
        }),
    )
}

#[derive(Debug)]
pub struct TransportConfig(pub(crate) ombrac_quic::TransportConfig);

impl Default for TransportConfig {
    fn default() -> Self {
        let mut config = ombrac_quic::TransportConfig::default();
        // Nobody accepts them, so what a peer sends on them would only take memory.
        config.max_concurrent_uni_streams(0u32.into());
        Self(config)
    }
}

impl TransportConfig {
    pub fn congestion(
        &mut self,
        congestion: Congestion,
        initial_window: Option<u64>,
    ) -> Result<&mut Self> {
        use ombrac_quic::congestion;

        let congestion: Arc<dyn congestion::ControllerFactory + Send + Sync + 'static> =
            match congestion {
                Congestion::Bbr => {
                    let mut config = congestion::BbrConfig::default();
                    if let Some(value) = initial_window {
                        config.initial_window = value;
                    }
                    Arc::new(config)
                }
                Congestion::Cubic => {
                    let mut config = congestion::CubicConfig::default();
                    if let Some(value) = initial_window {
                        config.initial_window(value);
                    }
                    Arc::new(config)
                }
                Congestion::NewReno => {
                    let mut config = congestion::NewRenoConfig::default();
                    if let Some(value) = initial_window {
                        config.initial_window(value);
                    }
                    Arc::new(config)
                }
            };

        self.0.congestion_controller_factory(congestion);
        Ok(self)
    }

    pub fn max_idle_timeout(&mut self, value: Duration) -> Result<&mut Self> {
        self.0.max_idle_timeout(Some(IdleTimeout::try_from(value)?));
        Ok(self)
    }

    pub fn keep_alive_period(&mut self, value: Duration) -> Result<&mut Self> {
        self.0.keep_alive_interval(Some(value));
        Ok(self)
    }

    pub fn max_open_bidirectional_streams(&mut self, value: u64) -> Result<&mut Self> {
        self.0.max_concurrent_bidi_streams(VarInt::try_from(value)?);
        Ok(self)
    }

    /// Maximum bytes the peer may send on one stream before they are read.
    /// Streams start with less, and get more when they are read fast enough to
    /// need it. Caps single-stream throughput at roughly `value / RTT`.
    pub fn stream_receive_window(&mut self, value: u64) -> Result<&mut Self> {
        self.0.stream_receive_window(window(value)?);
        Ok(self)
    }

    /// Maximum bytes the peer may send across all streams of a connection
    /// before they are read.
    pub fn receive_window(&mut self, value: u64) -> Result<&mut Self> {
        self.0.receive_window(window(value)?);
        Ok(self)
    }

    /// Maximum unacknowledged bytes to buffer for sending on a connection.
    /// Data that waits to be sent is limited to much less than that.
    pub fn send_window(&mut self, value: u64) -> Result<&mut Self> {
        self.0.send_window(window(value)?.into_inner());
        Ok(self)
    }
}

/// Default limit of the stream receive window, in bytes. One stream reaches
/// about `window / RTT`, so 64 MiB allows more than 2 Gbps at 200 ms. Streams
/// only get as much as the path needs, so this does not cost memory elsewhere.
#[cfg(not(target_os = "ios"))]
pub const DEFAULT_STREAM_RECEIVE_WINDOW: u64 = 64 * 1024 * 1024;
/// Default send window of a connection, in bytes. Data has to be kept until it
/// is acknowledged, so this limits the speed in the same way.
#[cfg(not(target_os = "ios"))]
pub const DEFAULT_SEND_WINDOW: u64 = 64 * 1024 * 1024;

// iOS ends a network extension that uses more than about 50 MB, which a few
// large windows would exceed.
#[cfg(target_os = "ios")]
pub const DEFAULT_STREAM_RECEIVE_WINDOW: u64 = 1_250_000;
#[cfg(target_os = "ios")]
pub const DEFAULT_SEND_WINDOW: u64 = 10_000_000;

/// Kernel buffer for received UDP packets. The usual system default of about
/// 200 KB overflows within milliseconds at high speed, and QUIC then has to
/// send the lost packets again.
const UDP_RECEIVE_BUFFER: usize = 4 * 1024 * 1024;

/// Best effort: the system may allow less, which only costs throughput.
fn enlarge_receive_buffer(socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    let current = || socket.recv_buffer_size().unwrap_or(0);
    if current() >= UDP_RECEIVE_BUFFER {
        return;
    }
    let _ = socket.set_recv_buffer_size(UDP_RECEIVE_BUFFER);
    let actual = current();
    if actual < UDP_RECEIVE_BUFFER {
        info!(
            wanted = UDP_RECEIVE_BUFFER,
            actual, "the system limits the udp receive buffer, fast transfers may lose packets"
        );
    }
}

/// A zero window would connect fine and then stall every transfer, so refuse it.
fn window(value: u64) -> Result<VarInt> {
    if value == 0 {
        return Err(error::Error::InvalidWindow);
    }
    Ok(VarInt::try_from(value)?)
}

fn load_certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    let content = fs::read(path)?;
    let certs = if path.extension().is_some_and(|ext| ext == "der") {
        vec![CertificateDer::from(content)]
    } else {
        rustls_pemfile::certs(&mut &*content).collect::<io::Result<Vec<_>>>()?
    };
    Ok(certs)
}

fn load_private_key(path: &Path) -> io::Result<PrivateKeyDer<'static>> {
    let content = fs::read(path)?;
    let key = if path.extension().is_some_and(|ext| ext == "der") {
        PrivateKeyDer::Pkcs8(content.into())
    } else {
        rustls_pemfile::private_key(&mut &*content)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no private key found in PEM file")
        })?
    };
    Ok(key)
}

#[derive(Debug)]
pub enum ConnectionError {
    QuinnConnection(ombrac_quic::ConnectionError),
    QuinnSendDatagram(ombrac_quic::SendDatagramError),
}

impl From<ombrac_quic::ConnectionError> for ConnectionError {
    fn from(e: ombrac_quic::ConnectionError) -> Self {
        ConnectionError::QuinnConnection(e)
    }
}

impl From<ombrac_quic::SendDatagramError> for ConnectionError {
    fn from(e: ombrac_quic::SendDatagramError) -> Self {
        ConnectionError::QuinnSendDatagram(e)
    }
}

impl From<ConnectionError> for io::Error {
    fn from(e: ConnectionError) -> Self {
        match e {
            ConnectionError::QuinnConnection(error) => {
                use ombrac_quic::ConnectionError::*;
                let kind = match error {
                    LocallyClosed | ConnectionClosed(_) | ApplicationClosed(_) | Reset => {
                        io::ErrorKind::ConnectionReset
                    }
                    TimedOut => io::ErrorKind::TimedOut,
                    // The connection is gone as well, and a new one may work.
                    VersionMismatch | TransportError(_) | CidsExhausted => {
                        io::ErrorKind::ConnectionAborted
                    }
                };
                io::Error::new(kind, error)
            }
            ConnectionError::QuinnSendDatagram(error) => {
                use ombrac_quic::SendDatagramError::*;
                let kind = match error {
                    ConnectionLost(_) => io::ErrorKind::ConnectionReset,
                    // Only this datagram is at fault; the connection is healthy.
                    TooLarge => io::ErrorKind::InvalidInput,
                    _ => io::ErrorKind::Other,
                };
                io::Error::new(kind, error)
            }
        }
    }
}

impl crate::Connection for ombrac_quic::Connection {
    type Stream = stream::Stream;

    async fn accept_bidirectional(&self) -> io::Result<Self::Stream> {
        let (send, recv) = ombrac_quic::Connection::accept_bi(self)
            .await
            .map_err(ConnectionError::from)?;
        Ok(stream::Stream(send, recv))
    }

    async fn open_bidirectional(&self) -> io::Result<Self::Stream> {
        let (send, recv) = ombrac_quic::Connection::open_bi(self)
            .await
            .map_err(ConnectionError::from)?;
        Ok(stream::Stream(send, recv))
    }

    #[cfg(feature = "datagram")]
    async fn read_datagram(&self) -> io::Result<bytes::Bytes> {
        ombrac_quic::Connection::read_datagram(self)
            .await
            .map_err(|e| ConnectionError::from(e).into())
    }

    #[cfg(feature = "datagram")]
    async fn send_datagram(&self, data: bytes::Bytes) -> io::Result<()> {
        ombrac_quic::Connection::send_datagram_wait(self, data)
            .await
            .map_err(|e| ConnectionError::from(e).into())
    }

    fn remote_address(&self) -> io::Result<std::net::SocketAddr> {
        Ok(ombrac_quic::Connection::remote_address(self))
    }

    #[cfg(feature = "datagram")]
    fn max_datagram_size(&self) -> Option<usize> {
        ombrac_quic::Connection::max_datagram_size(self)
    }

    fn binding(&self) -> io::Result<[u8; 32]> {
        self.channel_binding()
            .map_err(|_| io::Error::other("the handshake is not complete"))
    }

    fn trust_peer(&self) {
        ombrac_quic::Connection::trust_peer(self);
    }

    fn is_early(&self) -> bool {
        self.is_handshaking()
    }

    fn early_data_rejected(&self) -> bool {
        self.zero_rtt_rejected()
    }

    fn id(&self) -> usize {
        ombrac_quic::Connection::stable_id(self)
    }

    fn close(&self, error_code: u32, reason: &[u8]) {
        self.close(error_code.into(), reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_buffer_grows_and_never_shrinks() {
        let size = |socket: &UdpSocket| socket2::SockRef::from(socket).recv_buffer_size().unwrap();

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let before = size(&socket);
        enlarge_receive_buffer(&socket);
        let enlarged = size(&socket);
        assert!(enlarged >= before);

        // Already large enough, or as large as the system allows.
        enlarge_receive_buffer(&socket);
        assert_eq!(size(&socket), enlarged);
    }

    #[test]
    fn flow_control_windows_reject_unusable_values() {
        let too_large = VarInt::MAX.into_inner() + 1;
        for value in [0, too_large] {
            let mut config = TransportConfig::default();
            assert!(config.stream_receive_window(value).is_err());
            assert!(config.receive_window(value).is_err());
            assert!(config.send_window(value).is_err());
        }
    }
}
