use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Semaphore, broadcast};
use tokio::task::JoinHandle;

use ombrac::metrics::Metrics;
use ombrac::protocol::Secret;
use ombrac_macros::{error, info, warn};
use ombrac_transport::quic::TransportConfig as QuicTransportConfig;
use ombrac_transport::quic::error::Error as QuicError;
use ombrac_transport::quic::server::Config as QuicConfig;
use ombrac_transport::quic::server::{Listener as QuicListener, Server as QuicServer};
use ombrac_transport::worker::Worker;

use crate::config::{ServiceConfig, TlsMode};
use crate::connection::ConnectionAcceptor;

type Acceptor = ConnectionAcceptor<QuicServer, Secret>;

/// How long to wait for clients to learn that the server goes away.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("{0}")]
    Config(String),

    #[error(transparent)]
    Quic(#[from] QuicError),
}

pub type Result<T> = std::result::Result<T, Error>;

macro_rules! require_config {
    ($config_opt:expr, $field_name:expr) => {
        $config_opt.ok_or_else(|| {
            Error::Config(format!(
                "'{}' is required but was not provided",
                $field_name
            ))
        })
    };
}

/// OmbracServer provides a simple, easy-to-use API for starting and managing
/// the ombrac server using QUIC transport.
///
/// This struct hides all transport-specific implementation details and provides
/// a clean interface for external users.
///
/// # Example
///
/// ```no_run
/// use ombrac_server::{OmbracServer, ServiceConfig};
/// use std::sync::Arc;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = Arc::new(ServiceConfig {
///     secret: "my-secret".to_string(),
///     listen: "0.0.0.0:8080".parse()?,
///     transport: Default::default(),
///     connection: Default::default(),
///     logging: Default::default(),
/// });
///
/// let server = OmbracServer::build(config).await?;
/// // ... use server ...
/// server.shutdown().await;
/// # Ok(())
/// # }
/// ```
///
/// The server runs on threads of its own, one for each CPU unless configured
/// otherwise. A client stays on one of them.
pub struct OmbracServer {
    workers: Vec<ServerWorker>,
    shutdown_tx: broadcast::Sender<()>,
    metrics: Metrics,
}

/// A thread with its own socket, and the clients that the kernel assigned to it.
struct ServerWorker {
    accept_loop: JoinHandle<io::Result<()>>,
    acceptor: Arc<Acceptor>,
    worker: Worker,
}

impl OmbracServer {
    /// Builds a new server instance from the configuration.
    ///
    /// This method:
    /// 1. Binds the QUIC sockets from the transport configuration
    /// 2. Sets up connection validation using the secret
    /// 3. Starts the threads that accept and serve clients
    /// 4. Returns an OmbracServer handle for lifecycle management
    ///
    /// # Arguments
    ///
    /// * `config` - The service configuration containing transport, connection, and secret settings
    ///
    /// # Returns
    ///
    /// A configured `OmbracServer` instance ready to accept connections, or an error
    /// if configuration is invalid or server setup fails.
    pub async fn build(config: Arc<ServiceConfig>) -> Result<Self> {
        let quic_config = quic_config(&config)?;
        let secret = ombrac::auth::derive_secret(&config.secret);
        let connection_config = Arc::new(config.connection.clone());
        for (field, limit) in [
            ("max_connections", connection_config.max_connections()),
            (
                "max_concurrent_streams",
                connection_config.max_concurrent_streams(),
            ),
            (
                "max_concurrent_datagrams",
                connection_config.max_concurrent_datagrams(),
            ),
        ] {
            // Nothing would ever get through.
            if limit == 0 {
                return Err(Error::Config(format!(
                    "'connection.{field}' must be greater than zero"
                )));
            }
        }

        // Shared, so that limits and counters are those of the whole server.
        let connections = Arc::new(Semaphore::new(connection_config.max_connections()));
        let metrics = Metrics::new();
        let (shutdown_tx, _) = broadcast::channel(1);

        info!("binding udp socket to {}", config.listen);
        let listeners =
            QuicListener::bind(config.listen, &quic_config, config.transport.workers())?;
        info!("serving clients on {} threads", listeners.len());

        let mut workers = Vec::with_capacity(listeners.len());
        for (index, listener) in listeners.into_iter().enumerate() {
            let worker = Worker::spawn(&format!("ombrac-{index}"))?;
            let transport = worker.run(async move { listener.start() }).await??;
            let acceptor = Arc::new(Acceptor::with_shared(
                transport,
                secret,
                connection_config.clone(),
                connections.clone(),
                metrics.clone(),
            ));
            let accept_loop = worker.spawn_task({
                let acceptor = acceptor.clone();
                let shutdown_rx = shutdown_tx.subscribe();
                async move { acceptor.accept_loop(shutdown_rx).await }
            });
            workers.push(ServerWorker {
                accept_loop,
                acceptor,
                worker,
            });
        }

        Ok(OmbracServer {
            workers,
            shutdown_tx,
            metrics,
        })
    }

    /// Returns a clone-able handle to runtime metrics for this server.
    ///
    /// Callers can snapshot or read individual counters at any time:
    /// `server.metrics().snapshot()`.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Gracefully shuts down the server.
    ///
    /// This method will:
    /// 1. Send a shutdown signal to stop accepting new connections
    /// 2. Wait for the accept loop to finish gracefully
    /// 3. Wait for existing connections to close
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use ombrac_server::OmbracServer;
    /// # use std::sync::Arc;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let config = Arc::new(ombrac_server::ServiceConfig {
    /// #     secret: "test".to_string(),
    /// #     listen: "0.0.0.0:0".parse()?,
    /// #     transport: Default::default(),
    /// #     connection: Default::default(),
    /// #     logging: Default::default(),
    /// # });
    /// # let server = OmbracServer::build(config).await?;
    /// server.shutdown().await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(());
        self.stop_workers().await;
    }

    /// Waits for the accept loops, closes what is still open and ends the threads.
    async fn stop_workers(self) {
        let mut closing = Vec::with_capacity(self.workers.len());
        for ServerWorker {
            accept_loop,
            acceptor,
            worker,
        } in self.workers
        {
            closing.push(async move {
                match accept_loop.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => error!("a server task exited with an error: {e}"),
                    Err(e) => error!("a server task failed to shut down cleanly: {e}"),
                }
                acceptor.transport().close(CLOSE_TIMEOUT).await;
                drop(worker);
            });
        }
        futures::future::join_all(closing).await;
    }

    /// Stops accepting new connections, then waits up to `drain_timeout` for
    /// in-flight streams to close naturally before returning.
    ///
    /// Returns `true` if all streams drained within the timeout, `false` if
    /// the timeout elapsed with active streams still in flight. Those are
    /// closed.
    ///
    /// Use this for rolling restarts where you want existing client requests
    /// to complete before the process exits.
    pub async fn shutdown_with_drain(self, drain_timeout: Duration) -> bool {
        let _ = self.shutdown_tx.send(());

        // Poll the stream counter until balanced (no active streams) or timeout.
        let deadline = tokio::time::Instant::now() + drain_timeout;
        let mut interval = tokio::time::interval(Duration::from_millis(50));
        let drained = loop {
            interval.tick().await;
            let snap = self.metrics.snapshot();
            let active_streams = snap.streams_opened.saturating_sub(snap.streams_closed);
            if active_streams == 0 {
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(
                    active_streams = active_streams,
                    timeout_ms = drain_timeout.as_millis() as u64,
                    "drain timed out with streams still active"
                );
                break false;
            }
        };

        self.stop_workers().await;

        drained
    }
}

fn quic_config(config: &ServiceConfig) -> Result<QuicConfig> {
    let transport_cfg = &config.transport;
    let mut quic_config = QuicConfig::new();

    quic_config.enable_zero_rtt = transport_cfg.zero_rtt();
    quic_config.alpn_protocols = transport_cfg.alpn_protocols();

    match transport_cfg.tls_mode() {
        TlsMode::Tls => {
            let cert_path = require_config!(transport_cfg.tls_cert.clone(), "transport.tls_cert")?;
            let key_path = require_config!(transport_cfg.tls_key.clone(), "transport.tls_key")?;
            quic_config.tls_cert_key_paths = Some((cert_path, key_path));
        }
        TlsMode::MTls => {
            let cert_path = require_config!(
                transport_cfg.tls_cert.clone(),
                "transport.tls_cert for mTLS"
            )?;
            let key_path =
                require_config!(transport_cfg.tls_key.clone(), "transport.tls_key for mTLS")?;
            quic_config.tls_cert_key_paths = Some((cert_path, key_path));
            quic_config.root_ca_path = Some(require_config!(
                transport_cfg.ca_cert.clone(),
                "transport.ca_cert for mTLS"
            )?);
        }
        TlsMode::Insecure => {
            warn!("================================================================");
            warn!("TLS IS IN INSECURE MODE — self-signed certificates will be used.");
            warn!("Only the secret shows clients whether this is the right server.");
            warn!("Somebody who answers in its place can try to guess the secret, so");
            warn!("it has to be long and random. Use certificates outside of tests.");
            warn!("================================================================");
            quic_config.enable_self_signed = true;
        }
    }

    let mut transport_config = QuicTransportConfig::default();
    let map_transport_err = |e: QuicError| Error::Quic(e);
    transport_config
        .max_idle_timeout(Duration::from_millis(transport_cfg.idle_timeout()))
        .map_err(map_transport_err)?;
    transport_config
        .keep_alive_period(Duration::from_millis(transport_cfg.keep_alive()))
        .map_err(map_transport_err)?;
    transport_config
        .max_open_bidirectional_streams(transport_cfg.max_streams())
        .map_err(map_transport_err)?;
    transport_config
        .stream_receive_window(transport_cfg.stream_receive_window())
        .map_err(map_transport_err)?;
    if let Some(window) = transport_cfg.receive_window {
        transport_config
            .receive_window(window)
            .map_err(map_transport_err)?;
    }
    transport_config
        .send_window(transport_cfg.send_window())
        .map_err(map_transport_err)?;
    transport_config
        .congestion(transport_cfg.congestion(), transport_cfg.cwnd_init)
        .map_err(map_transport_err)?;
    quic_config.transport_config(transport_config);

    Ok(quic_config)
}
