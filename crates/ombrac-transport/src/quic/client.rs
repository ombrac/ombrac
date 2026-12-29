use std::fmt;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ombrac_macros::{info, warn};
use ombrac_quic::WeakConnection;

use super::Result;
use crate::quic::TransportConfig;

type Lookup = Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;

/// Looks up the addresses of the server.
#[derive(Clone)]
pub struct Resolver(Arc<dyn Fn() -> Lookup + Send + Sync>);

impl Resolver {
    pub fn new<F, Fut>(lookup: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(lookup())))
    }
}

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Resolver")
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub server_name: String,
    /// Where the server is, if that is known without `resolver`.
    pub server_addr: Option<SocketAddr>,
    /// Looks up the server again before it is connected to once more, as its
    /// address may have changed. `server_addr` is only used at first then.
    pub resolver: Option<Resolver>,

    pub enable_zero_rtt: bool,
    pub alpn_protocols: Vec<Vec<u8>>,
    pub skip_server_verification: bool,
    pub root_ca_path: Option<PathBuf>,
    pub client_cert_key_paths: Option<(PathBuf, PathBuf)>,

    transport_config: Arc<ombrac_quic::TransportConfig>,
}

impl Config {
    pub fn new(server_addr: SocketAddr, server_name: String) -> Self {
        Self {
            server_addr: Some(server_addr),
            bind_addr: any_addr_for(server_addr),
            ..Self::empty(server_name)
        }
    }

    /// For a server whose address has to be looked up.
    pub fn with_resolver(resolver: Resolver, server_name: String) -> Self {
        Self {
            resolver: Some(resolver),
            ..Self::empty(server_name)
        }
    }

    fn empty(server_name: String) -> Self {
        Self {
            server_name,
            server_addr: None,
            resolver: None,
            // Changes to IPv6 when the server turns out to need it.
            bind_addr: (Ipv4Addr::UNSPECIFIED, 0).into(),
            root_ca_path: None,
            client_cert_key_paths: None,
            skip_server_verification: false,
            enable_zero_rtt: false,
            alpn_protocols: Vec::new(),
            transport_config: Arc::new(TransportConfig::default().0),
        }
    }

    pub fn transport_config(&mut self, config: TransportConfig) {
        self.transport_config = Arc::new(config.0)
    }

    fn build_endpoint_config(&self) -> Result<ombrac_quic::EndpointConfig> {
        Ok(ombrac_quic::EndpointConfig::default())
    }

    fn build_client_config(&self) -> Result<ombrac_quic::ClientConfig> {
        use ombrac_quic::crypto::rustls::QuicClientConfig;

        let crypto_config = Arc::new(QuicClientConfig::try_from(self.build_tls_config()?)?);

        let mut client_config = ombrac_quic::ClientConfig::new(crypto_config);
        client_config.transport_config(self.transport_config.clone());

        Ok(client_config)
    }

    fn build_tls_config(&self) -> Result<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        if let Some(path) = &self.root_ca_path {
            let certs = super::load_certificates(path)?;
            roots.add_parsable_certificates(certs);
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }

        let config_builder =
            rustls::ClientConfig::builder_with_provider(Arc::new(crypto_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots);

        let mut tls_config = if let Some((cert_path, key_path)) = &self.client_cert_key_paths {
            let client_certs = super::load_certificates(cert_path)?;
            let client_key = super::load_private_key(key_path)?;
            config_builder.with_client_auth_cert(client_certs, client_key)?
        } else {
            config_builder.with_no_client_auth()
        };

        tls_config.alpn_protocols = self.alpn_protocols.clone();

        if self.skip_server_verification {
            warn!("tls certificate verification is DISABLED - this is not secure!");
            tls_config
                .dangerous()
                .set_certificate_verifier(Arc::new(cert_verifier::NullVerifier));
        }

        // Without verification, requests would go to anybody who has answered the
        // last time.
        tls_config.enable_early_data = self.enable_zero_rtt && !self.skip_server_verification;

        Ok(tls_config)
    }
}

/// Offers the cipher first that this device computes fastest. The server follows this order.
///
/// The default order starts with AES-256, whose longer key only costs time here: nobody can search
/// through the keys of AES-128 either. Devices without instructions for AES, such as many routers,
/// are several times faster with ChaCha20.
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    use rustls::CipherSuite;

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let has_aes = std::arch::is_x86_feature_detected!("aes");
    #[cfg(target_arch = "aarch64")]
    let has_aes = std::arch::is_aarch64_feature_detected!("aes");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    let has_aes = false;

    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .sort_by_key(|suite| match suite.suite() {
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => has_aes as u8 * 2,
            CipherSuite::TLS13_AES_128_GCM_SHA256 => 1,
            _ => 2,
        });
    provider
}

const CLOSE_REASON: &[u8] = b"Client shutting down";
const CLOSE_LIMIT: Duration = Duration::from_millis(500);

/// How long to wait for DNS before the last known address is tried again.
const LOOKUP_LIMIT: Duration = Duration::from_secs(3);

pub struct Client {
    config: Config,
    endpoint: ombrac_quic::Endpoint,
    target: Arc<Mutex<Target>>,
    last_connection: Mutex<Option<WeakConnection>>,
}

/// Where the server was seen last.
#[derive(Debug, Clone, Copy)]
struct Target {
    /// Not known until the server was looked up for the first time.
    addr: Option<SocketAddr>,
    /// Whether somebody has tried this address, or may still be trying it.
    tried: bool,
    /// Whether the last attempt has reached the server there.
    reached: bool,
    /// Whether the server may still know the last session, which 0-RTT needs.
    has_session: bool,
}

impl Target {
    /// Picks one of the addresses that the server has now.
    ///
    /// Stays with the one that has worked, even if DNS lists others first, as
    /// there may be routes or firewall rules for it. Goes on to the next one if
    /// it did not work.
    fn choose(&self, addrs: &[SocketAddr]) -> Option<SocketAddr> {
        match addrs.iter().position(|addr| Some(*addr) == self.addr) {
            Some(_) if self.reached => self.addr,
            Some(index) => Some(addrs[(index + 1) % addrs.len()]),
            None => addrs.first().copied().or(self.addr),
        }
    }
}

/// Whether the connection has ended in a way that tells that the server was
/// restarted, and has forgotten all sessions.
fn ended_by_server(connection: &ombrac_quic::Connection) -> bool {
    use ombrac_quic::ConnectionError::*;
    matches!(
        connection.close_reason(),
        Some(Reset | ConnectionClosed(_) | ApplicationClosed(_))
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The address to bind to when any will do.
fn any_addr_for(server_addr: SocketAddr) -> SocketAddr {
    match server_addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    }
}

fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    super::enlarge_receive_buffer(&socket);
    Ok(socket)
}

impl Client {
    pub fn new(config: Config) -> Result<Self> {
        let socket = bind(config.bind_addr)?;
        let client_config = config.build_client_config()?;
        let endpoint_config = config.build_endpoint_config()?;

        let runtime = ombrac_quic::default_runtime()
            .ok_or_else(|| io::Error::other("no async runtime found"))?;
        let mut endpoint = ombrac_quic::Endpoint::new_with_abstract_socket(
            endpoint_config,
            None,
            runtime.wrap_udp_socket(socket)?,
            runtime,
        )?;
        endpoint.set_default_client_config(client_config);

        let target = Target {
            addr: config.server_addr,
            tried: false,
            reached: false,
            has_session: false,
        };
        Ok(Self {
            config,
            endpoint,
            target: Arc::new(Mutex::new(target)),
            last_connection: Mutex::new(None),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn rebind(&self) -> Result<()> {
        self.endpoint.rebind(bind(self.config.bind_addr)?)?;
        Ok(())
    }

    /// The address of the server to try next.
    async fn next_server_addr(&self) -> io::Result<SocketAddr> {
        let target = *lock(&self.target);
        let addr = match &self.config.resolver {
            // There is no other address to go on with, so this has to work.
            Some(resolver) if target.addr.is_none() => target.choose(&resolver.0().await?),
            Some(resolver) if target.tried => {
                let addrs = match tokio::time::timeout(LOOKUP_LIMIT, resolver.0()).await {
                    Ok(Ok(addrs)) => addrs,
                    Ok(Err(err)) => {
                        warn!("failed to look up the server, using its last address: {err}");
                        Vec::new()
                    }
                    Err(_) => {
                        warn!("looking up the server takes too long, using its last address");
                        Vec::new()
                    }
                };
                target.choose(&addrs)
            }
            _ => target.addr,
        };
        let addr = addr.ok_or_else(|| {
            let message = format!("found no address of '{}'", self.config.server_name);
            io::Error::new(io::ErrorKind::NotFound, message)
        })?;
        // Until it has worked. The caller may give up at any time.
        *lock(&self.target) = Target {
            addr: Some(addr),
            tried: true,
            reached: false,
            has_session: target.has_session,
        };
        Ok(addr)
    }

    /// Changes to a socket that can reach the address, unless the user wants a
    /// particular one.
    fn match_address_family(&self, server_addr: SocketAddr) -> Result<()> {
        let is_other = |addr: SocketAddr| addr.is_ipv4() != server_addr.is_ipv4();
        if is_other(self.endpoint.local_addr()?) && self.config.bind_addr.ip().is_unspecified() {
            let mut bind_addr = self.config.bind_addr;
            if is_other(bind_addr) {
                bind_addr.set_ip(any_addr_for(server_addr).ip());
            }
            self.endpoint.rebind(bind(bind_addr)?)?;
        }
        Ok(())
    }

    /// Connects to the server.
    ///
    /// With 0-RTT, this returns before the server has answered if there is a
    /// session with it that can be resumed.
    pub async fn connect(&self) -> Result<ombrac_quic::Connection> {
        let server_addr = self.next_server_addr().await?;
        self.match_address_family(server_addr)?;
        let mut connecting = self
            .endpoint
            .connect(server_addr, &self.config.server_name)?;

        if self.take_session() {
            match connecting.into_0rtt() {
                Ok((connection, accepted)) => {
                    info!(
                        server = %self.config.server_name,
                        addr = %server_addr,
                        "resuming the last session with 0-rtt"
                    );
                    *lock(&self.last_connection) = Some(connection.downgrade());
                    let target = self.target.clone();
                    let connection_ref = connection.downgrade();
                    tokio::spawn(async move {
                        let accepted = accepted.await;
                        let rejected = connection_ref
                            .upgrade()
                            .is_some_and(|connection| connection.zero_rtt_rejected());
                        if rejected {
                            info!("the server does not know the last session any more");
                        }
                        let mut target = lock(&target);
                        target.reached |= accepted || rejected;
                        target.has_session = !rejected;
                    });
                    return Ok(connection);
                }
                Err(not_resumable) => connecting = not_resumable,
            }
        }

        let connection = connecting.await?;
        info!(
            server = %self.config.server_name,
            addr = %server_addr,
            "connection established"
        );
        *lock(&self.last_connection) = Some(connection.downgrade());
        let mut target = lock(&self.target);
        target.reached = true;
        target.has_session = true;
        drop(target);

        Ok(connection)
    }

    /// Whether to send requests along with the handshake.
    ///
    /// If the server does not know the session, they are lost, and it takes
    /// longer than without. So this returns `false` from then on, until it is
    /// clear that the server has accepted them.
    fn take_session(&self) -> bool {
        let last_connection = lock(&self.last_connection).take();
        let has_ended = last_connection
            .and_then(|connection| connection.upgrade())
            .is_some_and(|connection| ended_by_server(&connection));
        let has_session = std::mem::take(&mut lock(&self.target).has_session);
        self.config.enable_zero_rtt && has_session && !has_ended
    }
}

impl crate::Initiator for Client {
    type Connection = ombrac_quic::Connection;

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Client::local_addr(self).map_err(io::Error::other)
    }

    async fn rebind(&self) -> io::Result<()> {
        Client::rebind(self).map_err(io::Error::other)
    }

    async fn connect(&self) -> io::Result<Self::Connection> {
        Client::connect(self).await.map_err(io::Error::from)
    }

    fn verifies_server(&self) -> bool {
        !self.config.skip_server_verification
    }

    async fn close(&self) {
        self.endpoint.close(0u32.into(), CLOSE_REASON);
        // An answer may never come, for example without a network.
        let _ = tokio::time::timeout(CLOSE_LIMIT, self.endpoint.wait_idle()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_with_an_address_that_works() {
        let addr = |host: u8| SocketAddr::from(([192, 0, 2, host], 443));
        let working = Target {
            addr: Some(addr(2)),
            tried: true,
            reached: true,
            has_session: true,
        };
        let choose = |target: Target, hosts: &[u8]| {
            let addrs: Vec<_> = hosts.iter().map(|host| addr(*host)).collect();
            target.choose(&addrs)
        };
        assert_eq!(choose(working, &[1, 2, 3]), Some(addr(2)));
        assert_eq!(choose(working, &[1, 3]), Some(addr(1)), "it moved");
        assert_eq!(choose(working, &[]), Some(addr(2)), "DNS does not work");

        let failing = Target {
            reached: false,
            ..working
        };
        assert_eq!(choose(failing, &[1, 2, 3]), Some(addr(3)));
        assert_eq!(choose(failing, &[1, 2]), Some(addr(1)));
        assert_eq!(choose(failing, &[2]), Some(addr(2)));

        let unknown = Target {
            addr: None,
            ..failing
        };
        assert_eq!(choose(unknown, &[1, 2]), Some(addr(1)));
        assert_eq!(choose(unknown, &[]), None);
    }
}

mod cert_verifier {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    pub struct NullVerifier;

    impl ServerCertVerifier for NullVerifier {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
                .to_vec()
        }
    }
}
