use std::io;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use ombrac_macros::{debug, error, warn};
use ombrac_quic::VarInt;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::ServerSessionMemoryCache;
use tokio::sync::watch;

use super::error::{Error, Result};
use super::route::{CidGenerator, CidKey, Route, RoutedSocket};
use super::strangers::{Admission, Stranger, Strangers};
use super::stream::Stream;

#[derive(Debug, Clone)]
pub struct Config {
    pub enable_zero_rtt: bool,
    pub enable_self_signed: bool,
    pub alpn_protocols: Vec<Vec<u8>>,
    pub root_ca_path: Option<PathBuf>,
    pub tls_cert_key_paths: Option<(PathBuf, PathBuf)>,

    transport_config: Arc<ombrac_quic::TransportConfig>,
}

impl Config {
    pub fn new() -> Self {
        Self {
            tls_cert_key_paths: None,
            root_ca_path: None,
            enable_zero_rtt: false,
            enable_self_signed: false,
            alpn_protocols: Vec::new(),
            transport_config: Self::for_unknown_clients(Default::default()),
        }
    }

    pub fn transport_config(&mut self, config: crate::quic::TransportConfig) {
        self.transport_config = Self::for_unknown_clients(config)
    }

    fn for_unknown_clients(
        mut config: crate::quic::TransportConfig,
    ) -> Arc<ombrac_quic::TransportConfig> {
        config.0.untrusted_receive_window(UNKNOWN_CLIENT_WINDOW);
        Arc::new(config.0)
    }

    /// Builds the configuration of every endpoint, and the key for their
    /// connection IDs.
    ///
    /// The keys come from the private key of the server, so that they stay the
    /// same after a restart. A server that was killed can't say goodbye to its
    /// clients. With the old keys it recognizes their packets, and answers with
    /// a reset that they believe. Otherwise they would wait for the timeout.
    ///
    /// The shared secret is no source for this, as every client knows it and
    /// could end the connections of others.
    fn build_endpoint_config(
        identity: &Identity,
        workers: u8,
    ) -> (ombrac_quic::EndpointConfig, CidKey) {
        use aws_lc_rs::hmac::{HMAC_SHA256, Key, sign};

        let source = Key::new(HMAC_SHA256, identity.key.secret_der());
        let reset_key = sign(&source, b"ombrac stateless reset");
        let cid_key = sign(&source, b"ombrac connection id");
        let (cid_key, _) = cid_key.as_ref().split_first_chunk().expect("32 bytes");

        let reset_key = Key::new(HMAC_SHA256, reset_key.as_ref());
        (
            ombrac_quic::EndpointConfig::new(Arc::new(reset_key)),
            CidKey::new(cid_key, workers),
        )
    }

    fn build_server_config(&self, identity: Identity) -> Result<ombrac_quic::ServerConfig> {
        use ombrac_quic::crypto::rustls::QuicServerConfig;

        let server_crypto = self.build_tls_config(identity)?;
        let mut server_config = ombrac_quic::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_crypto)?,
        ));

        server_config.transport_config(self.transport_config.clone());

        Ok(server_config)
    }

    fn load_identity(&self) -> Result<Identity> {
        if self.enable_self_signed {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
            return Ok(Identity {
                key: PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
                certs: vec![CertificateDer::from(cert.cert)],
            });
        }

        let (cert, key) = self
            .tls_cert_key_paths
            .as_ref()
            .ok_or(Error::ServerMissingCertificate)?;
        Ok(Identity {
            certs: super::load_certificates(cert)?,
            key: super::load_private_key(key)?,
        })
    }

    fn build_tls_config(&self, identity: Identity) -> Result<rustls::ServerConfig> {
        let Identity { certs, key } = identity;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config_builder = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?;

        let mut tls_config = if let Some(ca_path) = &self.root_ca_path {
            // Enable mTLS, Client auth
            let mut ca_store = rustls::RootCertStore::empty();
            let ca_certs = super::load_certificates(ca_path)?;
            ca_store.add_parsable_certificates(ca_certs);

            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                ca_store.into(),
                provider,
            )
            .build()
            .map_err(io::Error::other)?;

            config_builder
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)?
        } else {
            config_builder
                .with_no_client_auth()
                .with_single_cert(certs, key)?
        };

        tls_config.alpn_protocols = self.alpn_protocols.clone();

        if self.enable_zero_rtt {
            tls_config.max_early_data_size = u32::MAX;
            // Every session allows 0-RTT once, which is what makes it safe: whoever
            // sends a recorded request again gets nothing. The server has to remember
            // the sessions for that.
            tls_config.session_storage = ServerSessionMemoryCache::new(ZERO_RTT_SESSIONS);
        }

        Ok(tls_config)
    }
}

/// How much a client can send before it has authenticated. That is enough for
/// requests that do not wait for the answer of the server.
const UNKNOWN_CLIENT_WINDOW: VarInt = VarInt::from_u32(1024 * 1024);

/// How long a handshake may take. Clients give up after the same time.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many sessions a server with 0-RTT remembers. A client gets two of them
/// with every connection, and a session takes about 300 bytes.
const ZERO_RTT_SESSIONS: usize = 8192;

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// What the server proves to its clients that it is.
struct Identity {
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

/// A socket with everything that is needed to accept connections on it.
///
/// Not bound to a runtime yet, so that it can be handed to a [`Worker`].
///
/// [`Worker`]: crate::worker::Worker
pub struct Listener {
    socket: UdpSocket,
    route: Option<Route>,
    server_config: ombrac_quic::ServerConfig,
    endpoint_config: ombrac_quic::EndpointConfig,
    strangers: Arc<Strangers>,
}

impl Listener {
    /// Binds one listener for every worker, all on the same address.
    ///
    /// The kernel spreads clients over them. Only Linux and Android do that, so
    /// there is a single listener on other systems, whatever `workers` says.
    pub fn bind(addr: SocketAddr, config: &Config, workers: usize) -> Result<Vec<Self>> {
        Self::on_sockets(
            bind_sockets(addr, workers.clamp(1, MAX_WORKERS.into()))?,
            config,
        )
    }

    /// One listener for each of these sockets, which share an address.
    fn on_sockets(sockets: Vec<UdpSocket>, config: &Config) -> Result<Vec<Self>> {
        let identity = config.load_identity()?;
        let (endpoint_config, cid_key) =
            Config::build_endpoint_config(&identity, sockets.len() as u8);
        // Sessions and tokens issued by one worker are valid for all.
        let server_config = config.build_server_config(identity)?;
        let strangers = Strangers::new();

        let listener = |socket, route, generator: CidGenerator| {
            let mut endpoint_config = endpoint_config.clone();
            endpoint_config.cid_generator(move || Box::new(generator.clone()));
            Self {
                socket,
                route,
                server_config: server_config.clone(),
                endpoint_config,
                strangers: strangers.clone(),
            }
        };

        if sockets.len() == 1 {
            let generator = CidGenerator::new(cid_key, 0);
            return Ok(sockets
                .into_iter()
                .map(|socket| listener(socket, None, generator.clone()))
                .collect());
        }

        Ok(sockets
            .into_iter()
            .zip(Route::between(&cid_key))
            .map(|(socket, route)| {
                let generator = route.cid_generator();
                listener(socket, Some(route), generator)
            })
            .collect())
    }

    /// Starts to accept connections, on the runtime this is called from.
    pub fn start(self) -> Result<Server> {
        super::enlarge_receive_buffer(&self.socket);

        let runtime = ombrac_quic::default_runtime()
            .ok_or_else(|| io::Error::other("no async runtime found"))?;
        let mut socket = runtime.wrap_udp_socket(self.socket)?;
        if let Some(route) = self.route {
            socket = Arc::new(RoutedSocket::new(socket, route));
        }
        let endpoint = Arc::new(ombrac_quic::Endpoint::new_with_abstract_socket(
            self.endpoint_config,
            Some(self.server_config),
            socket,
            runtime,
        )?);

        let (sender, receiver) = async_channel::bounded(128);
        let (shutdown_sender, shutdown_receiver) = watch::channel(());

        tokio::spawn(accept_loop(
            endpoint.clone(),
            self.strangers,
            sender,
            shutdown_receiver,
        ));

        Ok(Server {
            endpoint,
            receiver,
            shutdown_sender,
        })
    }
}

/// One byte of a connection ID names the worker.
const MAX_WORKERS: u8 = u8::MAX;

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_sockets(addr: SocketAddr, count: usize) -> io::Result<Vec<UdpSocket>> {
    // Sockets that share a port accept further ones from any process of the
    // same user. Bind without sharing first, so that a second server on this
    // port fails to start as usual, and does not take half of the clients.
    let first = UdpSocket::bind(addr)?;
    if count == 1 {
        return Ok(vec![first]);
    }
    let addr = first.local_addr()?;
    drop(first);

    (0..count)
        .map(|_| {
            let domain = socket2::Domain::for_address(addr);
            let socket = socket2::Socket::new(domain, socket2::Type::DGRAM, None)?;
            socket.set_reuse_port(true)?;
            socket.bind(&addr.into())?;
            Ok(socket.into())
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn bind_sockets(addr: SocketAddr, _count: usize) -> io::Result<Vec<UdpSocket>> {
    Ok(vec![UdpSocket::bind(addr)?])
}

pub struct Server {
    endpoint: Arc<ombrac_quic::Endpoint>,
    receiver: Receiver<Connection>,
    shutdown_sender: watch::Sender<()>,
}

impl Server {
    pub async fn new(socket: UdpSocket, config: Config) -> Result<Self> {
        let mut listeners = Listener::on_sockets(vec![socket], &config)?;
        listeners.remove(0).start()
    }

    /// Closes all connections and waits until the clients have been told, or
    /// until the time is over.
    pub async fn close(&self, limit: Duration) {
        self.endpoint.close(0u32.into(), CLOSE_REASON);
        let _ = tokio::time::timeout(limit, self.endpoint.wait_idle()).await;
    }
}

const CLOSE_REASON: &[u8] = b"Server shutting down";

async fn accept_loop(
    endpoint: Arc<ombrac_quic::Endpoint>,
    strangers: Arc<Strangers>,
    sender: Sender<Connection>,
    mut shutdown_receiver: watch::Receiver<()>,
) {
    loop {
        let endpoint = endpoint.clone();
        let sender_clone = sender.clone();

        tokio::select! {
            Some(incoming) = endpoint.accept() => {
                let address = incoming.remote_address();
                let stranger = match strangers.admit(address, incoming.remote_address_validated()) {
                    Admission::Accept(stranger) => stranger,
                    Admission::CheckAddress => {
                        debug!("asking {address} to confirm its address");
                        let _ = incoming.retry();
                        continue;
                    }
                    Admission::Ignore => {
                        debug!("ignoring {address}, too many clients have not authenticated yet");
                        incoming.ignore();
                        continue;
                    }
                };
                tokio::spawn(async move {
                    let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, establish(incoming));
                    let result = handshake
                        .await
                        .unwrap_or(Err(ombrac_quic::ConnectionError::TimedOut));
                    match result {
                        Ok(connection) => {
                            debug!("accepted connection from {address}");
                            let connection = Connection {
                                quic: connection,
                                stranger: Mutex::new(Some(stranger)),
                            };
                            if sender_clone.send(connection).await.is_err() {
                                warn!("connection receiver is closed, stopping accept loop");
                            }
                        }
                        Err(err) => {
                            error!("failed to establish connection: {err}");
                        }
                    }
                });
            }
            _ = shutdown_receiver.changed() => {
                endpoint.close(0u32.into(), CLOSE_REASON);
                break;
            }
        }
    }
}

/// Waits for the handshake, unless the client has sent requests along with it.
async fn establish(
    incoming: ombrac_quic::Incoming,
) -> std::result::Result<ombrac_quic::Connection, ombrac_quic::ConnectionError> {
    let mut connecting = incoming.accept()?;
    connecting.handshake_data().await?;
    if !connecting.has_0rtt() {
        return connecting.await;
    }
    match connecting.into_0rtt() {
        Ok((connection, _)) => Ok(connection),
        Err(connecting) => connecting.await,
    }
}

/// The connection of a client.
///
/// The number of clients that have not authenticated is limited. This is one of
/// them until [`trust_peer`](crate::Connection::trust_peer) is called.
pub struct Connection {
    quic: ombrac_quic::Connection,
    stranger: Mutex<Option<Stranger>>,
}

impl crate::Connection for Connection {
    type Stream = Stream;

    fn id(&self) -> usize {
        crate::Connection::id(&self.quic)
    }

    fn close(&self, error_code: u32, reason: &[u8]) {
        crate::Connection::close(&self.quic, error_code, reason);
    }

    fn remote_address(&self) -> io::Result<SocketAddr> {
        crate::Connection::remote_address(&self.quic)
    }

    fn binding(&self) -> io::Result<[u8; 32]> {
        crate::Connection::binding(&self.quic)
    }

    fn trust_peer(&self) {
        crate::Connection::trust_peer(&self.quic);
        let mut stranger = self.stranger.lock().unwrap_or_else(PoisonError::into_inner);
        *stranger = None;
    }

    async fn open_bidirectional(&self) -> io::Result<Self::Stream> {
        crate::Connection::open_bidirectional(&self.quic).await
    }

    async fn accept_bidirectional(&self) -> io::Result<Self::Stream> {
        crate::Connection::accept_bidirectional(&self.quic).await
    }

    #[cfg(feature = "datagram")]
    fn max_datagram_size(&self) -> Option<usize> {
        crate::Connection::max_datagram_size(&self.quic)
    }

    #[cfg(feature = "datagram")]
    async fn send_datagram(&self, data: bytes::Bytes) -> io::Result<()> {
        crate::Connection::send_datagram(&self.quic, data).await
    }

    #[cfg(feature = "datagram")]
    async fn read_datagram(&self) -> io::Result<bytes::Bytes> {
        crate::Connection::read_datagram(&self.quic).await
    }
}

impl crate::Acceptor for Server {
    type Connection = Connection;

    async fn accept(&self) -> io::Result<Self::Connection> {
        match self.receiver.recv().await {
            Ok(conn) => Ok(conn),
            Err(_) => Err(io::Error::other("acceptor is closed")),
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.shutdown_sender.send(());
    }
}
