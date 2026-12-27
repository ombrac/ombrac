use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{fmt, io, iter};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::auth::Proof;

/// Secret key type for authentication (32 bytes, 256 bits).
///
/// See [`derive_secret`](crate::auth::derive_secret).
pub type Secret = [u8; 32];

/// Current protocol version.
///
/// [`ClientHello`], the proof in it and [`Refusal`] have to stay as they are in
/// later versions, so that both sides can tell their users about a mismatch.
pub const PROTOCOL_VERSION: u8 = 0x02;

/// Maximum domain name length in bytes (RFC 1035).
pub const MAX_DOMAIN_LENGTH: usize = 255;

/// The largest UDP packet that is split if it does not fit into a datagram.
///
/// Every link that IPv6 can use lets a packet of this size pass, so applications
/// rely on it. QUIC needs at least 1200 bytes, and gives up with less.
pub const MAX_SPLIT_LENGTH: usize = 1280;

/// Bincode configuration for protocol message serialization.
static BINCODE_CONFIG: LazyLock<bincode::config::Configuration> =
    LazyLock::new(bincode::config::standard);

/// Encodes a protocol message into bytes.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn encode<T: Serialize>(message: &T) -> io::Result<Bytes> {
    bincode::serde::encode_to_vec(message, *BINCODE_CONFIG)
        .map(Bytes::from)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode error: {e}")))
}

/// Decodes a protocol message from bytes.
///
/// # Errors
///
/// Returns an error if deserialization fails or the data is malformed.
pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> io::Result<T> {
    bincode::serde::borrow_decode_from_slice(bytes, *BINCODE_CONFIG)
        .map(|(msg, _)| msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("decode error: {e}")))
}

/// First message of a client, on the first stream of the connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    /// Protocol version the client speaks.
    pub version: u8,
    /// See [`client_proof`](crate::auth::client_proof).
    pub proof: Proof,
    /// Optional protocol extensions and configuration (opaque to the protocol).
    #[serde(with = "serde_bytes")]
    pub options: Bytes,
}

/// Client connection request to establish a tunnel to a destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConnect {
    /// Destination address to connect to (IP or domain name).
    pub address: Address,
}

/// Answer of the server to [`ClientHello`].
///
/// There is none for a client that does not know the secret. The server closes
/// the connection after a while, as it would for anything else that it does not
/// understand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerAuthResponse {
    /// The client is welcome.
    Ok {
        /// See [`server_proof`](crate::auth::server_proof).
        proof: Proof,
    },
    /// The client knows the secret, but the server can't serve it.
    Err(Refusal),
}

/// Why a server does not serve a client that knows the secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// The server speaks this version of the protocol, and not the one of the
    /// client.
    Version(u8),
    /// The server has as many connections as it is allowed to.
    TooManyConnections,
    /// A reason that this version does not know.
    #[serde(other)]
    Other,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(version) => write!(
                f,
                "the server speaks version {version} of the protocol and the client \
                 version {PROTOCOL_VERSION}, update the older one"
            ),
            Self::TooManyConnections => {
                f.write_str("the server has reached its limit of connections")
            }
            Self::Other => f.write_str("the server refused the connection"),
        }
    }
}

/// UDP packet representation with support for fragmentation.
///
/// See [`encode_datagrams`](Self::encode_datagrams) for when a packet is split.
/// Fragments are reassembled on the receiving side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UdpPacket {
    /// Complete unfragmented packet.
    Unfragmented {
        /// Unique session identifier for this UDP session.
        session_id: u64,
        /// Destination address for this packet.
        address: Address,
        /// Packet payload.
        #[serde(with = "serde_bytes")]
        data: Bytes,
    },
    /// Fragment of a larger packet.
    Fragmented {
        /// Unique session identifier for this UDP session.
        session_id: u64,
        /// Unique fragment identifier for this fragmentation operation.
        fragment_id: u32,
        /// Zero-based index of this fragment within the packet.
        fragment_index: u16,
        /// Total number of fragments in this packet.
        fragment_count: u16,
        /// Destination address (only present in the first fragment).
        address: Option<Address>,
        /// Fragment payload.
        #[serde(with = "serde_bytes")]
        data: Bytes,
    },
}

impl UdpPacket {
    /// Encodes a packet for a connection whose datagrams have room for `max_size`
    /// bytes.
    ///
    /// Usually that is a single datagram. A packet that does not fit is split if
    /// it has at most [`MAX_SPLIT_LENGTH`] bytes. A larger one remains too large,
    /// so that sending it fails, and the application notices that it has to send
    /// less at a time.
    ///
    /// # Errors
    ///
    /// Returns an error if serialization fails.
    pub fn encode_datagrams(
        session_id: u64,
        address: Address,
        data: Bytes,
        max_size: Option<usize>,
    ) -> io::Result<impl Iterator<Item = Bytes>> {
        /// Tells the fragments of different packets apart, on any connection.
        static NEXT_FRAGMENT_ID: AtomicU32 = AtomicU32::new(0);
        /// Bytes that a fragment needs in addition to what a whole packet needs.
        const FRAGMENT_FIELDS: usize = 8;

        let whole = UdpPacket::Unfragmented {
            session_id,
            address: address.clone(),
            data: data.clone(),
        }
        .encode()?;

        let overhead = whole.len() - data.len() + FRAGMENT_FIELDS;
        let room = max_size.map_or(0, |max| max.saturating_sub(overhead));
        let fits = max_size.is_none_or(|max| whole.len() <= max);
        if fits || data.len() > MAX_SPLIT_LENGTH || room == 0 {
            return Ok(iter::once(whole).chain(Vec::new()));
        }

        let id = NEXT_FRAGMENT_ID.fetch_add(1, Ordering::Relaxed);
        // Of the same size, as the room for them may still shrink.
        let size = data.len().div_ceil(data.len().div_ceil(room));
        let mut fragments = Self::split_packet(session_id, address, data, size, id)
            .map(|fragment| fragment.encode())
            .collect::<io::Result<Vec<_>>>()?;
        let first = fragments.remove(0);
        Ok(iter::once(first).chain(fragments))
    }

    /// Splits a large packet into fragments.
    ///
    /// # Arguments
    ///
    /// * `session_id` - The session identifier for this packet
    /// * `address` - The destination address (included only in the first fragment)
    /// * `data` - The packet data to fragment
    /// * `max_payload_size` - Maximum payload size per fragment (after overhead)
    /// * `fragment_id` - Unique identifier for this fragmentation operation
    ///
    /// # Returns
    ///
    /// An iterator over `UdpPacket::Fragmented` packets.
    pub fn split_packet(
        session_id: u64,
        address: Address,
        data: Bytes,
        max_payload_size: usize,
        fragment_id: u32,
    ) -> impl Iterator<Item = UdpPacket> {
        let fragment_count = data.len().div_ceil(max_payload_size) as u16;

        // Ensure fragment_count fits in u16
        assert!(fragment_count > 0, "fragment_count must be greater than 0");

        (0..fragment_count).map(move |fragment_index| {
            let start = usize::from(fragment_index) * max_payload_size;
            let chunk = data.slice(start..data.len().min(start + max_payload_size));
            UdpPacket::Fragmented {
                session_id,
                fragment_id,
                fragment_index,
                fragment_count,
                // Only include address in the first fragment to save bandwidth
                address: if fragment_index == 0 {
                    Some(address.clone())
                } else {
                    None
                },
                data: chunk,
            }
        })
    }
}

/// Response to a client's connection request.
///
/// This message is sent by the server after attempting to connect to the
/// destination address. It indicates whether the connection was successful
/// or failed, allowing the client to properly handle TCP state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerConnectResponse {
    /// Connection to the destination was successful.
    Ok,
    /// Connection to the destination failed.
    ///
    /// The error message provides details about why the connection failed,
    /// which helps the client understand the failure context and avoid
    /// retry storms in application-layer protocols.
    Err {
        /// Error kind that categorizes the failure
        kind: ConnectErrorKind,
        /// Human-readable error message
        message: String,
    },
}

/// Categorizes connection errors to help clients handle them appropriately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectErrorKind {
    /// Connection refused by the destination
    ConnectionRefused,
    /// Network unreachable
    NetworkUnreachable,
    /// Host unreachable
    HostUnreachable,
    /// Connection timed out
    TimedOut,
    #[serde(other)]
    Other,
}

impl ConnectErrorKind {
    /// Converts an `io::Error` to a `ConnectErrorKind` based on the error kind.
    ///
    /// This function maps standard IO error kinds to protocol error kinds,
    /// ensuring consistent error handling across the codebase. DNS resolution
    /// failures are categorized as `Other` since they can manifest with
    /// different error kinds depending on the platform.
    pub fn from_io_error(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::ConnectionRefused => ConnectErrorKind::ConnectionRefused,
            io::ErrorKind::NetworkUnreachable => ConnectErrorKind::NetworkUnreachable,
            io::ErrorKind::HostUnreachable => ConnectErrorKind::HostUnreachable,
            io::ErrorKind::TimedOut => ConnectErrorKind::TimedOut,
            // All other errors, including DNS resolution failures (NotFound, etc.),
            // are categorized as Other
            _ => ConnectErrorKind::Other,
        }
    }
}

/// Network address representation supporting IPv4, IPv6, and domain names.
///
/// This type is used throughout the protocol to specify destination addresses
/// for both TCP and UDP connections.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum Address {
    /// IPv4 socket address.
    SocketV4(SocketAddrV4),
    /// IPv6 socket address.
    SocketV6(SocketAddrV6),
    /// Domain name with port (domain name is limited to 255 bytes per RFC 1035).
    Domain(#[serde(with = "serde_bytes")] Bytes, u16),
}

impl Address {
    /// Resolves this address to a `SocketAddr`.
    ///
    /// For IP addresses, this is a no-op. For domain names, this performs
    /// asynchronous DNS resolution.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The domain name contains invalid UTF-8
    /// - DNS resolution fails
    /// - No addresses are found for the domain
    pub async fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::SocketV4(addr) => Ok((*addr).into()),
            Self::SocketV6(addr) => Ok((*addr).into()),
            Self::Domain(domain, port) => {
                let domain_str = std::str::from_utf8(domain).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "domain name contains invalid utf-8 characters",
                    )
                })?;

                tokio::net::lookup_host((domain_str, *port))
                    .await?
                    .next()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("domain name '{}' could not be resolved", domain_str),
                        )
                    })
            }
        }
    }
}

impl From<SocketAddr> for Address {
    fn from(value: SocketAddr) -> Self {
        match value {
            SocketAddr::V4(addr) => Self::SocketV4(addr),
            SocketAddr::V6(addr) => Self::SocketV6(addr),
        }
    }
}

impl TryFrom<&str> for Address {
    type Error = io::Error;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        if let Ok(addr) = value.parse::<SocketAddr>() {
            return Ok(Address::from(addr));
        }

        if let Some((domain, port_str)) = value.rsplit_once(':')
            && let Ok(port) = port_str.parse::<u16>()
        {
            if domain.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "domain name cannot be empty",
                ));
            }

            if domain.len() > MAX_DOMAIN_LENGTH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "domain name is too long: {} bytes (max {})",
                        domain.len(),
                        MAX_DOMAIN_LENGTH
                    ),
                ));
            }

            return Ok(Address::Domain(
                Bytes::copy_from_slice(domain.as_bytes()),
                port,
            ));
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid address format: {}", value),
        ))
    }
}

impl TryFrom<String> for Address {
    type Error = io::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Address::try_from(value.as_str())
    }
}

impl From<(String, u16)> for Address {
    fn from(value: (String, u16)) -> Self {
        Address::Domain(Bytes::from(value.0), value.1)
    }
}

impl From<(&str, u16)> for Address {
    fn from(value: (&str, u16)) -> Self {
        Address::Domain(Bytes::copy_from_slice(value.0.as_bytes()), value.1)
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Domain(domain, port) => {
                write!(f, "{}:{}", String::from_utf8_lossy(domain), port)
            }
            Self::SocketV4(addr) => write!(f, "{}", addr),
            Self::SocketV6(addr) => write!(f, "{}", addr),
        }
    }
}

mod serde_bytes {
    use std::fmt;

    use bytes::Bytes;
    use serde::de::{Error, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(bytes: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_byte_buf(BytesVisitor)
    }

    /// Takes the payload in one copy. Deserializing a `Vec<u8>` would go
    /// through it byte by byte.
    struct BytesVisitor;

    impl<'de> Visitor<'de> for BytesVisitor {
        type Value = Bytes;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a byte array")
        }

        fn visit_bytes<E: Error>(self, value: &[u8]) -> Result<Bytes, E> {
            Ok(Bytes::copy_from_slice(value))
        }

        fn visit_byte_buf<E: Error>(self, value: Vec<u8>) -> Result<Bytes, E> {
            Ok(Bytes::from(value))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Bytes, A::Error> {
            let mut bytes = Vec::new();
            while let Some(byte) = seq.next_element()? {
                bytes.push(byte);
            }
            Ok(Bytes::from(bytes))
        }
    }
}

#[macro_export]
macro_rules! impl_message_serde {
    ($struct_name:ident) => {
        impl $struct_name {
            pub fn encode(&self) -> io::Result<Bytes> {
                encode(self)
            }

            pub fn decode(bytes: &[u8]) -> io::Result<Self> {
                decode(bytes)
            }
        }
    };
}

impl_message_serde!(ClientHello);
impl_message_serde!(UdpPacket);
impl_message_serde!(Address);

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

    use super::*;

    // ── Group A: Address::try_from(&str) ────────────────────────────────────

    #[test]
    fn test_address_try_from_ipv4() {
        let addr = Address::try_from("1.2.3.4:80").unwrap();
        match addr {
            Address::SocketV4(a) => {
                assert_eq!(a.ip(), &Ipv4Addr::new(1, 2, 3, 4));
                assert_eq!(a.port(), 80);
            }
            _ => panic!("expected SocketV4"),
        }
    }

    #[test]
    fn test_address_try_from_ipv6() {
        let addr = Address::try_from("[::1]:443").unwrap();
        match addr {
            Address::SocketV6(a) => {
                assert_eq!(a.ip(), &Ipv6Addr::LOCALHOST);
                assert_eq!(a.port(), 443);
            }
            _ => panic!("expected SocketV6"),
        }
    }

    #[test]
    fn test_address_try_from_domain() {
        let addr = Address::try_from("example.com:8080").unwrap();
        match addr {
            Address::Domain(bytes, port) => {
                assert_eq!(bytes.as_ref(), b"example.com");
                assert_eq!(port, 8080);
            }
            _ => panic!("expected Domain"),
        }
    }

    #[test]
    fn test_address_try_from_empty_string() {
        let err = Address::try_from("").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_address_try_from_empty_domain() {
        let err = Address::try_from(":80").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn test_address_try_from_domain_too_long() {
        let long_domain = format!("{}:80", "a".repeat(MAX_DOMAIN_LENGTH + 1));
        let err = Address::try_from(long_domain.as_str()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("too long"));
    }

    #[test]
    fn test_address_try_from_invalid_port() {
        let err = Address::try_from("example.com:notaport").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_address_try_from_port_overflow() {
        let err = Address::try_from("example.com:65536").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    // ── Group B: Address::to_socket_addr() ──────────────────────────────────

    #[tokio::test]
    async fn test_address_to_socket_addr_ipv4() {
        let addr = Address::SocketV4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9999));
        let result = addr.to_socket_addr().await.unwrap();
        assert_eq!(result.port(), 9999);
        assert_eq!(result.ip().to_string(), "127.0.0.1");
    }

    #[tokio::test]
    async fn test_address_to_socket_addr_ipv6() {
        let addr = Address::SocketV6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 443, 0, 0));
        let result = addr.to_socket_addr().await.unwrap();
        assert_eq!(result.port(), 443);
    }

    #[tokio::test]
    async fn test_address_to_socket_addr_invalid_utf8() {
        let addr = Address::Domain(Bytes::from_static(b"\xff\xfe"), 80);
        let err = addr.to_socket_addr().await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("utf-8"));
    }

    #[tokio::test]
    async fn test_address_to_socket_addr_localhost_domain() {
        let addr = Address::Domain(Bytes::from_static(b"localhost"), 80);
        let result = addr.to_socket_addr().await.unwrap();
        assert_eq!(result.port(), 80);
    }

    // ── Group C: encode() / decode() roundtrips ─────────────────────────────

    #[test]
    fn test_encode_decode_client_hello() {
        let original = ClientHello {
            version: PROTOCOL_VERSION,
            proof: [0xab; 32],
            options: Bytes::from_static(b"opts"),
        };
        let bytes = encode(&original).unwrap();
        let decoded: ClientHello = decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_encode_decode_client_hello_empty_options() {
        let original = ClientHello {
            version: 1,
            proof: [0u8; 32],
            options: Bytes::new(),
        };
        let bytes = encode(&original).unwrap();
        let decoded: ClientHello = decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    /// Other versions have to understand these messages as well.
    #[test]
    fn test_layout_of_authentication_messages() {
        let hello = ClientHello {
            version: 2,
            proof: [0xab; 32],
            options: Bytes::from_static(b"opts"),
        };
        let expected = [&[2][..], &[0xab; 32], &[4], b"opts"].concat();
        assert_eq!(encode(&hello).unwrap(), expected);

        let ok = ServerAuthResponse::Ok { proof: [0xcd; 32] };
        let expected = [&[0][..], &[0xcd; 32]].concat();
        assert_eq!(encode(&ok).unwrap(), expected);

        for (refusal, expected) in [
            (Refusal::Version(3), &[1, 0, 3][..]),
            (Refusal::TooManyConnections, &[1, 1]),
        ] {
            let message = ServerAuthResponse::Err(refusal);
            assert_eq!(encode(&message).unwrap(), expected);
            assert_eq!(decode::<ServerAuthResponse>(expected).unwrap(), message);
        }
        // One that a later version has added, with details
        assert_eq!(
            decode::<ServerAuthResponse>(&[1, 100, 42]).unwrap(),
            ServerAuthResponse::Err(Refusal::Other)
        );
    }

    #[test]
    fn test_encode_decode_client_connect_ipv4() {
        let original = ClientConnect {
            address: Address::SocketV4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 443)),
        };
        let bytes = encode(&original).unwrap();
        let decoded: ClientConnect = decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_encode_decode_client_connect_domain() {
        let original = ClientConnect {
            address: Address::Domain(Bytes::from_static(b"example.com"), 8080),
        };
        let bytes = encode(&original).unwrap();
        let decoded: ClientConnect = decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_encode_decode_udp_packet_unfragmented() {
        let original = UdpPacket::Unfragmented {
            session_id: 42,
            address: Address::SocketV4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 53)),
            data: Bytes::from_static(b"hello"),
        };
        let bytes = original.encode().unwrap();
        let decoded = UdpPacket::decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_encode_decode_udp_packet_fragmented() {
        let original = UdpPacket::Fragmented {
            session_id: 1,
            fragment_id: 7,
            fragment_index: 1,
            fragment_count: 3,
            address: None,
            data: Bytes::from_static(b"chunk"),
        };
        let bytes = original.encode().unwrap();
        let decoded = UdpPacket::decode(&bytes).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_decode_rejects_garbage() {
        let err = decode::<ClientHello>(&[0xde, 0xad, 0xbe, 0xef]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    // ── Group D: ConnectErrorKind::from_io_error() ──────────────────────────

    #[test]
    fn test_connect_error_kind_connection_refused() {
        let e = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "");
        assert_eq!(
            ConnectErrorKind::from_io_error(&e),
            ConnectErrorKind::ConnectionRefused
        );
    }

    #[test]
    fn test_connect_error_kind_network_unreachable() {
        let e = std::io::Error::new(std::io::ErrorKind::NetworkUnreachable, "");
        assert_eq!(
            ConnectErrorKind::from_io_error(&e),
            ConnectErrorKind::NetworkUnreachable
        );
    }

    #[test]
    fn test_connect_error_kind_host_unreachable() {
        let e = std::io::Error::new(std::io::ErrorKind::HostUnreachable, "");
        assert_eq!(
            ConnectErrorKind::from_io_error(&e),
            ConnectErrorKind::HostUnreachable
        );
    }

    #[test]
    fn test_connect_error_kind_timed_out() {
        let e = std::io::Error::new(std::io::ErrorKind::TimedOut, "");
        assert_eq!(
            ConnectErrorKind::from_io_error(&e),
            ConnectErrorKind::TimedOut
        );
    }

    #[test]
    fn test_connect_error_kind_other_not_found() {
        let e = std::io::Error::new(std::io::ErrorKind::NotFound, "dns");
        assert_eq!(ConnectErrorKind::from_io_error(&e), ConnectErrorKind::Other);
    }

    #[test]
    fn test_connect_error_kind_other_permission_denied() {
        let e = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "");
        assert_eq!(ConnectErrorKind::from_io_error(&e), ConnectErrorKind::Other);
    }

    // ── Group E: UdpPacket::split_packet() ──────────────────────────────────

    fn make_ipv4_addr() -> Address {
        Address::SocketV4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 5000))
    }

    #[test]
    fn test_split_packet_basic() {
        let frags: Vec<_> =
            UdpPacket::split_packet(1, make_ipv4_addr(), Bytes::from(vec![0u8; 300]), 100, 42)
                .collect();
        assert_eq!(frags.len(), 3);
        for (i, frag) in frags.iter().enumerate() {
            match frag {
                UdpPacket::Fragmented {
                    session_id,
                    fragment_id,
                    fragment_index,
                    fragment_count,
                    address,
                    ..
                } => {
                    assert_eq!(*session_id, 1);
                    assert_eq!(*fragment_id, 42);
                    assert_eq!(*fragment_index, i as u16);
                    assert_eq!(*fragment_count, 3);
                    if i == 0 {
                        assert!(address.is_some());
                    } else {
                        assert!(address.is_none());
                    }
                }
                _ => panic!("expected Fragmented"),
            }
        }
    }

    #[test]
    fn test_split_packet_single_fragment() {
        let frags: Vec<_> =
            UdpPacket::split_packet(5, make_ipv4_addr(), Bytes::from(vec![1u8; 50]), 100, 1)
                .collect();
        assert_eq!(frags.len(), 1);
        match &frags[0] {
            UdpPacket::Fragmented {
                fragment_index,
                fragment_count,
                address,
                ..
            } => {
                assert_eq!(*fragment_index, 0);
                assert_eq!(*fragment_count, 1);
                assert!(address.is_some());
            }
            _ => panic!("expected Fragmented"),
        }
    }

    #[test]
    fn test_split_packet_exact_boundary() {
        let frags: Vec<_> =
            UdpPacket::split_packet(2, make_ipv4_addr(), Bytes::from(vec![0u8; 100]), 100, 0)
                .collect();
        assert_eq!(frags.len(), 1);
    }

    #[test]
    fn test_split_packet_one_byte_over() {
        let frags: Vec<_> =
            UdpPacket::split_packet(3, make_ipv4_addr(), Bytes::from(vec![7u8; 101]), 100, 0)
                .collect();
        assert_eq!(frags.len(), 2);
        match &frags[1] {
            UdpPacket::Fragmented { data, .. } => assert_eq!(data.len(), 1),
            _ => panic!("expected Fragmented"),
        }
    }

    #[test]
    fn test_split_packet_data_integrity() {
        let original: Vec<u8> = (0u16..500).map(|i| (i % 256) as u8).collect();
        let frags: Vec<_> =
            UdpPacket::split_packet(9, make_ipv4_addr(), Bytes::from(original.clone()), 100, 5)
                .collect();
        let reassembled: Vec<u8> = frags
            .iter()
            .flat_map(|f| match f {
                UdpPacket::Fragmented { data, .. } => data.to_vec(),
                _ => panic!("expected Fragmented"),
            })
            .collect();
        assert_eq!(reassembled, original);
    }

    #[test]
    fn test_encode_datagrams_makes_packets_fit() {
        let addresses = [
            make_ipv4_addr(),
            Address::Domain(Bytes::from(vec![b'a'; MAX_DOMAIN_LENGTH]), u16::MAX),
        ];
        // The smallest room that QUIC guarantees is somewhat above 1150 bytes.
        for (address, max) in addresses.iter().flat_map(|a| [(a, 1150), (a, 1300)]) {
            for len in 0..=MAX_SPLIT_LENGTH {
                let data = Bytes::from(vec![7; len]);
                let datagrams: Vec<_> =
                    UdpPacket::encode_datagrams(u64::MAX, address.clone(), data.clone(), Some(max))
                        .unwrap()
                        .collect();
                assert!(datagrams.len() <= 2);
                let mut received = Vec::new();
                for datagram in &datagrams {
                    assert!(datagram.len() <= max, "{len}: {}", datagram.len());
                    match UdpPacket::decode(datagram).unwrap() {
                        UdpPacket::Unfragmented { data, .. } => {
                            assert_eq!(datagrams.len(), 1);
                            received.extend_from_slice(&data);
                        }
                        UdpPacket::Fragmented { data, .. } => {
                            assert_eq!(datagrams.len(), 2);
                            received.extend_from_slice(&data);
                        }
                    }
                }
                assert_eq!(received, data);
            }
        }
    }

    #[test]
    fn test_encode_datagrams_leaves_large_packets_alone() {
        for max in [Some(1150), None] {
            let data = Bytes::from(vec![7; MAX_SPLIT_LENGTH + 1]);
            let mut datagrams =
                UdpPacket::encode_datagrams(1, make_ipv4_addr(), data.clone(), max).unwrap();
            let datagram = datagrams.next().unwrap();
            assert!(datagram.len() > data.len());
            assert_eq!(datagrams.next(), None);
        }
    }

    // ── Group F: Address Display ─────────────────────────────────────────────

    #[test]
    fn test_address_display_ipv4() {
        let addr = Address::SocketV4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 8080));
        assert_eq!(format!("{addr}"), "127.0.0.1:8080");
    }

    #[test]
    fn test_address_display_domain() {
        let addr = Address::Domain(Bytes::from_static(b"example.com"), 443);
        assert_eq!(format!("{addr}"), "example.com:443");
    }
}
