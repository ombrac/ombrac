use std::io;
use std::net::SocketAddr;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use ombrac_macros::{debug, error, warn};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::sync::watch;

use super::error::{Error, Result};
use super::route::{Route, RoutedSocket};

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
            transport_config: Arc::new(ombrac_quic::TransportConfig::default()),
        }
    }

    pub fn transport_config(&mut self, config: crate::quic::TransportConfig) {
        self.transport_config = Arc::new(config.0)
    }

    fn build_endpoint_config(&self) -> Result<ombrac_quic::EndpointConfig> {
        Ok(ombrac_quic::EndpointConfig::default())
    }

    fn build_server_config(&self) -> Result<ombrac_quic::ServerConfig> {
        use ombrac_quic::crypto::rustls::QuicServerConfig;

        let server_crypto = self.build_tls_config()?;
        let mut server_config = ombrac_quic::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_crypto)?,
        ));

        server_config.transport_config(self.transport_config.clone());

        Ok(server_config)
    }

    fn build_tls_config(&self) -> Result<rustls::ServerConfig> {
        let (certs, key) = if self.enable_self_signed {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
            let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into();
            let certs = vec![CertificateDer::from(cert.cert)];
            (certs, key)
        } else {
            let (cert, key) = self
                .tls_cert_key_paths
                .as_ref()
                .ok_or(Error::ServerMissingCertificate)?;
            let certs = super::load_certificates(cert)?;
            let key = super::load_private_key(key)?;
            (certs, key)
        };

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
            tls_config.send_half_rtt_data = true;
            tls_config.max_early_data_size = u32::MAX;
        }

        Ok(tls_config)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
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
}

impl Listener {
    /// Binds one listener for every worker, all on the same address.
    ///
    /// The kernel spreads clients over them. Only Linux and Android do that, so
    /// there is a single listener on other systems, whatever `workers` says.
    pub fn bind(addr: SocketAddr, config: &Config, workers: usize) -> Result<Vec<Self>> {
        let sockets = bind_sockets(addr, workers.clamp(1, MAX_WORKERS.into()))?;
        // Sessions and tokens issued by one worker are valid for all.
        let server_config = config.build_server_config()?;
        let endpoint_config = config.build_endpoint_config()?;

        if sockets.len() == 1 {
            return Ok(sockets
                .into_iter()
                .map(|socket| Self {
                    socket,
                    route: None,
                    server_config: server_config.clone(),
                    endpoint_config: endpoint_config.clone(),
                })
                .collect());
        }

        let routes = Route::between(sockets.len() as u8);
        Ok(sockets
            .into_iter()
            .zip(routes)
            .map(|(socket, route)| {
                let mut endpoint_config = endpoint_config.clone();
                let generator = route.cid_generator();
                endpoint_config.cid_generator(move || Box::new(generator.clone()));
                Self {
                    socket,
                    route: Some(route),
                    server_config: server_config.clone(),
                    endpoint_config,
                }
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

        tokio::spawn(accept_loop(endpoint.clone(), sender, shutdown_receiver));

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
    receiver: Receiver<ombrac_quic::Connection>,
    shutdown_sender: watch::Sender<()>,
}

impl Server {
    pub async fn new(socket: UdpSocket, config: Config) -> Result<Self> {
        Listener {
            socket,
            route: None,
            server_config: config.build_server_config()?,
            endpoint_config: config.build_endpoint_config()?,
        }
        .start()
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
    sender: Sender<ombrac_quic::Connection>,
    mut shutdown_receiver: watch::Receiver<()>,
) {
    loop {
        let endpoint = endpoint.clone();
        let sender_clone = sender.clone();

        tokio::select! {
            Some(accept) = endpoint.accept() => {
                tokio::spawn(async move {
                    match accept.await {
                        Ok(connection) => {
                            debug!("Accept connection from {}", connection.remote_address());
                            if sender_clone.send(connection).await.is_err() {
                                warn!("Connection receiver is closed, stopping accept loop");
                            }
                        }
                        Err(_err) => {
                            error!("Connection error {}", _err);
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

impl crate::Acceptor for Server {
    type Connection = ombrac_quic::Connection;

    async fn accept(&self) -> io::Result<Self::Connection> {
        match self.receiver.recv().await {
            Ok(conn) => Ok(conn),
            Err(_) => Err(io::Error::other("Acceptor is closed")),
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
