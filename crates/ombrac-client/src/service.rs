use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use ombrac_macros::{error, info, warn};
use ombrac_transport::quic::Connection as QuicConnection;
use ombrac_transport::quic::TransportConfig as QuicTransportConfig;
use ombrac_transport::quic::client::Client as QuicClient;
use ombrac_transport::quic::client::Config as QuicConfig;
use ombrac_transport::quic::client::Resolver;
use ombrac_transport::quic::error::Error as QuicError;
use ombrac_transport::worker::Worker;

use crate::client::Client;
use crate::config::{ServiceConfig, TlsMode};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("{0}")]
    Config(String),

    #[error(transparent)]
    Quic(#[from] QuicError),

    #[error("{0}")]
    Endpoint(String),
}

/// OmbracClient provides a simple, easy-to-use API for starting and managing
/// the ombrac client using QUIC transport.
///
/// This struct hides all transport-specific implementation details and provides
/// a clean interface for external users.
///
/// # Example
///
/// ```no_run
/// use ombrac_client::{OmbracClient, ServiceConfig};
/// use std::sync::Arc;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = Arc::new(ServiceConfig {
///     secret: "my-secret".to_string(),
///     server: "server.example.com:8080".to_string(),
///     auth_option: None,
///     endpoint: Default::default(),
///     transport: Default::default(),
///     logging: Default::default(),
/// });
///
/// let client = OmbracClient::build(config).await?;
/// // ... use client ...
/// client.shutdown().await;
/// # Ok(())
/// # }
/// ```
///
/// The client runs on a thread of its own, which ends when this is dropped.
pub struct OmbracClient {
    client: Arc<Client<QuicClient, QuicConnection>>,
    handles: Vec<JoinHandle<()>>,
    shutdown_tx: broadcast::Sender<()>,
    worker: Worker,
}

impl OmbracClient {
    /// Builds a new client instance from the configuration.
    ///
    /// This method:
    /// 1. Creates a QUIC client from the transport configuration
    /// 2. Opens the ports of the endpoints
    /// 3. Connects to the server. If it can't be reached, the client goes on
    ///    without it and tries again in the background
    /// 4. Spawns the endpoint tasks
    /// 5. Returns an OmbracClient handle for lifecycle management
    ///
    /// # Arguments
    ///
    /// * `config` - The service configuration containing transport, endpoint, and secret settings
    ///
    /// # Returns
    ///
    /// A configured `OmbracClient` instance ready to use, or an error if the
    /// configuration is invalid, no endpoint could open its port, or the server
    /// and this client refuse each other, for example because of a wrong secret.
    pub async fn build(config: Arc<ServiceConfig>) -> Result<Self> {
        let (shutdown_tx, _) = broadcast::channel(1);
        let worker = Worker::spawn("ombrac-client")?;
        let (client, handles) = worker
            .run(Self::start(config, shutdown_tx.clone()))
            .await??;

        Ok(OmbracClient {
            client,
            handles,
            shutdown_tx,
            worker,
        })
    }

    /// Opens the endpoints and connects, on the runtime this is called from.
    async fn start(
        config: Arc<ServiceConfig>,
        shutdown_tx: broadcast::Sender<()>,
    ) -> Result<(Arc<Client<QuicClient, QuicConnection>>, Vec<JoinHandle<()>>)> {
        // Build QUIC client from config
        let transport = quic_client_from_config(&config)?;

        info!("binding udp socket to {}", transport.local_addr()?);

        let endpoints = Endpoint::open_all(&config).await?;

        let secret = ombrac::auth::derive_secret(&config.secret);
        let client = Arc::new(
            Client::new_or_retry(
                transport,
                secret,
                config.auth_option.clone().map(Into::into),
            )
            .await
            .map_err(Error::Io)?,
        );

        let handles = endpoints
            .into_iter()
            .map(|(endpoint, listener)| {
                let served = endpoint.serve(
                    listener,
                    config.clone(),
                    client.clone(),
                    shutdown_tx.subscribe(),
                );
                tokio::spawn(async move {
                    if let Err(e) = served.await {
                        let name = endpoint.name();
                        error!("the {name} endpoint shut down due to an error: {e}");
                    }
                })
            })
            .collect();

        Ok((client, handles))
    }

    /// Rebind the transport to a new socket to ensure a clean state for reconnection.
    pub async fn rebind(&self) -> io::Result<()> {
        self.client.rebind().await
    }

    pub fn client(&self) -> &Arc<Client<QuicClient, QuicConnection>> {
        &self.client
    }

    /// Returns a clone-able handle to runtime metrics for this client.
    pub fn metrics(&self) -> ombrac::metrics::Metrics {
        self.client.metrics()
    }

    /// Gracefully shuts down the client.
    ///
    /// This method will:
    /// 1. Send a shutdown signal to stop accepting new connections
    /// 2. Wait for all endpoint tasks to finish gracefully
    /// 3. Close existing connections
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use ombrac_client::OmbracClient;
    /// # use std::sync::Arc;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let config = Arc::new(ombrac_client::ServiceConfig {
    /// #     secret: "test".to_string(),
    /// #     server: "server:8080".to_string(),
    /// #     auth_option: None,
    /// #     endpoint: Default::default(),
    /// #     transport: Default::default(),
    /// #     logging: Default::default(),
    /// # });
    /// # let client = OmbracClient::build(config).await?;
    /// client.shutdown().await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(());

        for handle in self.handles {
            if let Err(err) = handle.await {
                error!("task failed to shut down cleanly: {:?}", err);
            }
        }

        let client = self.client;
        let _ = self.worker.run(async move { client.close().await }).await;
    }
}

/// A proxy that applications on this computer connect to.
#[derive(Debug, Clone, Copy)]
enum Endpoint {
    #[cfg(feature = "endpoint-http")]
    Http,
    #[cfg(feature = "endpoint-socks")]
    Socks,
}

// Without endpoints, there is nothing that the arguments are needed for.
#[cfg_attr(
    not(any(feature = "endpoint-http", feature = "endpoint-socks")),
    allow(unused_variables)
)]
impl Endpoint {
    fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "endpoint-http")]
            Self::Http => "HTTP",
            #[cfg(feature = "endpoint-socks")]
            Self::Socks => "SOCKS",
        }
    }

    /// Opens the ports of all endpoints that are configured.
    ///
    /// # Errors
    ///
    /// Returns an error if there is none that could be used. One that can't open
    /// its port does not keep the others from working.
    async fn open_all(config: &ServiceConfig) -> Result<Vec<(Self, TcpListener)>> {
        let configured: Vec<(Self, Option<SocketAddr>)> = vec![
            #[cfg(feature = "endpoint-http")]
            (Self::Http, config.endpoint.http),
            #[cfg(feature = "endpoint-socks")]
            (Self::Socks, config.endpoint.socks),
        ];

        let mut opened = Vec::new();
        let mut failure = None;
        for (endpoint, addr) in configured {
            let Some(addr) = addr else { continue };
            match TcpListener::bind(addr).await {
                Ok(listener) => opened.push((endpoint, listener)),
                Err(e) => {
                    let name = endpoint.name();
                    let message = format!("the {name} endpoint can't listen on {addr}: {e}");
                    error!("{message}");
                    failure = Some(Error::Endpoint(message));
                }
            }
        }

        if opened.is_empty() {
            return Err(failure.unwrap_or_else(|| {
                Error::Config(
                    "no endpoints were configured or enabled, the service has nothing to do."
                        .to_string(),
                )
            }));
        }
        Ok(opened)
    }

    /// Serves applications until the client is shut down.
    async fn serve(
        self,
        listener: TcpListener,
        config: Arc<ServiceConfig>,
        client: Arc<Client<QuicClient, QuicConnection>>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        let addr = listener.local_addr()?;
        info!("starting {} endpoint, listening on {addr}", self.name());

        let shutdown = async move {
            let _ = shutdown_rx.recv().await;
        };
        match self {
            #[cfg(feature = "endpoint-http")]
            Self::Http => crate::endpoint::http::Server::new(client)
                .fast_open(config.endpoint.fast_open.unwrap_or(true))
                .accept_loop(listener, shutdown)
                .await
                .map_err(|e| Error::Endpoint(format!("http server failed to run: {}", e))),
            #[cfg(feature = "endpoint-socks")]
            Self::Socks => crate::endpoint::socks::Server::new(client)
                .fast_open(config.endpoint.fast_open.unwrap_or(true))
                .run(listener, shutdown)
                .await
                .map_err(|e| Error::Endpoint(format!("socks server failed to run: {}", e))),
        }
    }
}

/// The host in `host:port`. An IPv6 address comes without its brackets, as
/// certificates are checked against the address itself.
fn host_of(server: &str) -> Option<&str> {
    let (host, _port) = server.rsplit_once(':')?;
    Some(
        host.strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host),
    )
}

/// Looks up the server, and orders its addresses by how well they fit to the
/// address that the client binds to.
async fn lookup_server(server: &str, bind: Option<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    let mut addrs: Vec<_> = tokio::net::lookup_host(server).await?.collect();
    if let Some(bind) = bind {
        if bind.ip().is_unspecified() {
            addrs.sort_by_key(|addr| addr.is_ipv4() != bind.is_ipv4());
        } else {
            addrs.retain(|addr| addr.is_ipv4() == bind.is_ipv4());
        }
    }
    Ok(addrs)
}

/// Looks up the server at first, and again whenever the connection was lost.
fn server_resolver(config: &ServiceConfig) -> Resolver {
    let server = config.server.clone();
    let bind = config.transport.bind;
    Resolver::new(move || {
        let server = server.clone();
        async move { lookup_server(&server, bind).await }
    })
}

fn quic_client_from_config(config: &ServiceConfig) -> io::Result<QuicClient> {
    let server = &config.server;
    let transport_cfg = &config.transport;

    let server_name = match &transport_cfg.server_name {
        Some(value) => value.clone(),
        None => host_of(server)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid server address: {}", server),
                )
            })?
            .to_string(),
    };

    let mut quic_config = match server.parse() {
        Ok(server_addr) => QuicConfig::new(server_addr, server_name),
        Err(_) => QuicConfig::with_resolver(server_resolver(config), server_name),
    };
    if let Some(addr) = transport_cfg.bind {
        quic_config.bind_addr = addr;
    }

    quic_config.enable_zero_rtt = transport_cfg.zero_rtt.unwrap_or(true);
    if let Some(protocols) = &transport_cfg.alpn_protocols {
        quic_config.alpn_protocols = protocols.clone();
    }

    match transport_cfg.tls_mode.unwrap_or_default() {
        TlsMode::Tls => {
            quic_config.root_ca_path = transport_cfg.ca_cert.clone();
        }
        TlsMode::MTls => {
            let required = |path: &Option<PathBuf>, name: &str| {
                path.clone().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{name} is required for mutual tls mode"),
                    )
                })
            };
            quic_config.root_ca_path = Some(required(&transport_cfg.ca_cert, "ca cert")?);
            quic_config.client_cert_key_paths = Some((
                required(&transport_cfg.client_cert, "client cert")?,
                required(&transport_cfg.client_key, "client key")?,
            ));
        }
        TlsMode::Insecure => {
            warn!("================================================================");
            warn!("TLS IS IN INSECURE MODE — SERVER CERTIFICATE VERIFICATION DISABLED.");
            warn!("Only the secret shows whether this is the right server. Somebody");
            warn!("who answers in its place can try to guess the secret, so it has");
            warn!("to be long and random. Use certificates outside of tests.");
            warn!("================================================================");
            quic_config.skip_server_verification = true;
        }
    }

    let mut transport_config = QuicTransportConfig::default();
    if let Some(timeout) = transport_cfg.idle_timeout {
        transport_config.max_idle_timeout(Duration::from_millis(timeout))?;
    }
    if let Some(interval) = transport_cfg.keep_alive {
        transport_config.keep_alive_period(Duration::from_millis(interval))?;
    }
    if let Some(max_streams) = transport_cfg.max_streams {
        transport_config.max_open_bidirectional_streams(max_streams)?;
    }
    if let Some(window) = transport_cfg.stream_receive_window {
        transport_config.stream_receive_window(window)?;
    }
    if let Some(window) = transport_cfg.receive_window {
        transport_config.receive_window(window)?;
    }
    if let Some(window) = transport_cfg.send_window {
        transport_config.send_window(window)?;
    }
    if let Some(congestion) = transport_cfg.congestion {
        transport_config.congestion(congestion, transport_cfg.cwnd_init)?;
    }
    quic_config.transport_config(transport_config);

    Ok(QuicClient::new(quic_config)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_a_server_address() {
        assert_eq!(host_of("example.com:443"), Some("example.com"));
        assert_eq!(host_of("192.0.2.1:443"), Some("192.0.2.1"));
        assert_eq!(host_of("[2001:db8::1]:443"), Some("2001:db8::1"));
        assert_eq!(host_of("example.com"), None);
    }
}
