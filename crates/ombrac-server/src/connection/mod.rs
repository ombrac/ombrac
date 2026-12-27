#[cfg(feature = "datagram")]
mod datagram;
mod dns;
mod stream;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::{Semaphore, broadcast};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
#[cfg(feature = "tracing")]
use tracing::Instrument;

use ombrac::auth::{self, Binding};
use ombrac::codec;
use ombrac::metrics::Metrics;
use ombrac::protocol::{self, PROTOCOL_VERSION, Refusal, Secret, ServerAuthResponse};
use ombrac_macros::{debug, error, warn};
use ombrac_transport::{Acceptor, Connection};

use crate::config::ConnectionConfig;

/// How many clients at a time are told that there are too many connections.
/// Beyond that, they are turned away without a reason.
const MAX_REFUSALS: usize = 32;

/// How long a client may take to receive why it was refused.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(3);

/// Processes a single client connection, handling authentication and tunnel management.
///
/// This struct manages the lifecycle of a client connection after it has been
/// accepted by the server. It performs authentication, sets up tunnel handlers
/// for streams and datagrams, and manages the connection until it closes.
pub struct ClientConnectionProcessor<C: Connection> {
    transport_connection: Arc<C>,
    shutdown_token: CancellationToken,
    metrics: Metrics,
    config: Arc<ConnectionConfig>,
}

impl<C: Connection> ClientConnectionProcessor<C> {
    /// Handles a new client connection from authentication through tunnel setup.
    ///
    /// This method:
    /// 1. Performs the authentication
    /// 2. Notifies the authenticator that the connection is accepted
    /// 3. Sets up and runs tunnel loops for streams and datagrams
    pub async fn handle<A>(
        connection: C,
        authenticator: &A,
        config: Arc<ConnectionConfig>,
        metrics: &Metrics,
    ) -> io::Result<()>
    where
        A: Authenticator<C>,
    {
        let (auth_context, connection) =
            Self::perform_authentication(connection, authenticator, &config, None).await?;

        let transport_connection = Arc::new(connection);

        authenticator
            .accept(
                auth_context,
                ConnectionHandle {
                    inner: transport_connection.clone(),
                },
            )
            .await;

        let processor = Self {
            transport_connection,
            shutdown_token: CancellationToken::new(),
            metrics: metrics.clone(),
            config,
        };

        processor.run_tunnel_loops().await;

        Ok(())
    }

    /// Turns a client away. It is told why if it knows the secret.
    async fn refuse<A>(
        connection: C,
        authenticator: &A,
        config: &ConnectionConfig,
        refusal: Refusal,
    ) where
        A: Authenticator<C>,
    {
        let _ =
            Self::perform_authentication(connection, authenticator, config, Some(refusal)).await;
    }

    /// Lets the client prove that it knows the secret, and does the same.
    ///
    /// With a `refusal`, the client gets this as an answer in any case. The method
    /// always fails then.
    async fn perform_authentication<A: Authenticator<C>>(
        connection: C,
        authenticator: &A,
        config: &ConnectionConfig,
        refusal: Option<Refusal>,
    ) -> io::Result<(A::AuthContext, C)> {
        let auth_timeout = Duration::from_secs(config.auth_timeout_secs());

        // The client must open the control stream and send its hello before this
        // deadline, otherwise an idle connection would hold a connection permit.
        let hello_deadline = Instant::now() + auth_timeout;

        // Accept control stream
        let mut control_stream =
            tokio::time::timeout_at(hello_deadline, connection.accept_bidirectional())
                .await
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "authentication timeout: client did not open a stream within {:?}",
                            auth_timeout
                        ),
                    )
                })?
                .map_err(|e| {
                    io::Error::other(format!("failed to accept bidirectional stream: {}", e))
                })?;
        let mut control_frame = Framed::new(&mut control_stream, codec::length_codec());

        let result = async {
            let binding = connection.binding()?;

            // Read and parse hello message
            let hello = Self::read_hello_message(&mut control_frame, hello_deadline).await?;

            // Verify authentication
            let verified =
                tokio::time::timeout(auth_timeout, authenticator.verify(&hello, &binding))
                    .await?
                    .map_err(|e| explain_failure(e, &hello))?;
            let proof = auth::server_proof(&verified.secret, &binding);
            io::Result::Ok((hello.version, verified.context, proof))
        }
        .await;

        // The client is not told what was wrong. Whoever does not know the secret
        // should not find out what kind of server this is.
        let (version, auth_context, proof) = match result {
            Ok(result) => result,
            Err(e) => {
                Self::disconnect_with_random_delay(&mut control_stream).await;
                return Err(e);
            }
        };

        let refusal = if version == PROTOCOL_VERSION {
            refusal
        } else {
            Some(Refusal::Version(PROTOCOL_VERSION))
        };
        if let Some(refusal) = refusal {
            let error = io::Error::new(
                io::ErrorKind::ConnectionRefused,
                format!("told the client that {refusal}"),
            );
            let response = ServerAuthResponse::Err(refusal);
            Self::send_auth_response(&mut control_frame, &response, auth_timeout).await?;
            // The client closes the connection when it has got the answer. If this
            // side was first, the answer might get lost.
            let _ = tokio::time::timeout(REFUSAL_TIMEOUT, control_frame.next()).await;
            return Err(error);
        }

        connection.trust_peer();
        let response = ServerAuthResponse::Ok { proof };
        Self::send_auth_response(&mut control_frame, &response, auth_timeout).await?;
        Ok((auth_context, connection))
    }

    /// Reads and parses the hello message from the client.
    async fn read_hello_message(
        control_frame: &mut Framed<&mut <C as Connection>::Stream, codec::LengthDelimitedCodec>,
        deadline: Instant,
    ) -> io::Result<protocol::ClientHello>
    where
        C: Connection,
    {
        // Read payload before the deadline
        let payload = tokio::time::timeout_at(deadline, control_frame.next())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "authentication timeout: failed to receive hello message in time",
                )
            })?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::UnexpectedEof, "stream closed before hello")
            })??;

        // Decode message
        let message: codec::ClientMessage = protocol::decode(&payload).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to decode client message: {}", e),
            )
        })?;

        // Extract hello message
        match message {
            codec::ClientMessage::Hello(hello) => Ok(hello),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "authentication failed: invalid message type (expected Hello)",
            )),
        }
    }

    /// Sends authentication response with timeout.
    async fn send_auth_response(
        control_frame: &mut Framed<&mut <C as Connection>::Stream, codec::LengthDelimitedCodec>,
        response: &ServerAuthResponse,
        timeout: Duration,
    ) -> io::Result<()>
    where
        C: Connection,
    {
        tokio::time::timeout(timeout, control_frame.send(protocol::encode(response)?))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "authentication timeout: failed to send response within {:?}",
                        timeout
                    ),
                )
            })??;
        Ok(())
    }

    /// Disconnects the stream with a random delay to prevent timing attacks.
    ///
    /// This function introduces a random delay (100-500ms) before closing the stream,
    /// making it harder for attackers to distinguish between different failure modes
    /// based on response timing. Every failure goes through here for that reason.
    async fn disconnect_with_random_delay(stream: &mut C::Stream) {
        use rand::RngExt;

        let delay_ms = {
            let mut rng = rand::rng();
            rng.random_range(100..=500)
        };

        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(stream).await;
    }

    /// Runs the tunnel loops for streams and datagrams until the connection closes.
    async fn run_tunnel_loops(&self) {
        let stream_tunnel_handle = self.spawn_stream_tunnel();
        #[cfg(feature = "datagram")]
        let datagram_tunnel_handle = self.spawn_datagram_tunnel();

        #[cfg(not(feature = "datagram"))]
        let result = stream_tunnel_handle.await;

        #[cfg(feature = "datagram")]
        let result = tokio::select! {
            res = stream_tunnel_handle => res,
            res = datagram_tunnel_handle => res,
        };

        // Signal all related tasks to shut down
        self.shutdown_token.cancel();

        match result {
            Ok(Ok(_)) => debug!("connection closed gracefully"),
            Ok(Err(e)) => debug!("connection closed with internal error: {}", e),
            Err(e) => warn!("tunnel handler task panicked or failed: {}", e),
        }
    }

    fn spawn_stream_tunnel(&self) -> JoinHandle<io::Result<()>> {
        use crate::connection::stream::StreamTunnel;

        let connection = Arc::clone(&self.transport_connection);
        let shutdown = self.shutdown_token.child_token();
        let tunnel = StreamTunnel::new(
            connection,
            shutdown,
            self.metrics.clone(),
            self.config.max_concurrent_streams(),
        );

        #[cfg(not(feature = "tracing"))]
        let handle = tokio::spawn(tunnel.accept_loop());
        #[cfg(feature = "tracing")]
        let handle = tokio::spawn(tunnel.accept_loop().in_current_span());

        handle
    }

    #[cfg(feature = "datagram")]
    fn spawn_datagram_tunnel(&self) -> JoinHandle<io::Result<()>> {
        use crate::connection::datagram::DatagramTunnel;

        let connection = Arc::clone(&self.transport_connection);
        let shutdown = self.shutdown_token.child_token();
        let tunnel = DatagramTunnel::new(
            connection,
            shutdown,
            self.metrics.clone(),
            self.config.max_concurrent_datagrams(),
        );

        #[cfg(not(feature = "tracing"))]
        let handle = tokio::spawn(tunnel.accept_loop());
        #[cfg(feature = "tracing")]
        let handle = tokio::spawn(tunnel.accept_loop().in_current_span());

        handle
    }
}

/// Says in the log of the server why a client has failed to authenticate.
fn explain_failure(error: ConnectionAuthError, hello: &protocol::ClientHello) -> io::Error {
    if error == ConnectionAuthError::InvalidSecret && hello.version != PROTOCOL_VERSION {
        return io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the client speaks version {} of the protocol and this server \
                 version {PROTOCOL_VERSION}, update the older one",
                hello.version
            ),
        );
    }
    error.into()
}

/// ConnectionAcceptor manages incoming connections with resource limits and lifecycle control.
///
/// This struct handles accepting new connections from the transport layer,
/// limiting concurrent connections, and delegating each connection to a processor.
///
/// Generic parameters:
/// - `T`: The acceptor type that accepts new connections from the transport
/// - `A`: The authenticator type that handles connection authentication
pub struct ConnectionAcceptor<T, A> {
    acceptor: Arc<T>,
    authenticator: Arc<A>,
    connection_semaphore: Arc<Semaphore>,
    refusals: Arc<Semaphore>,
    config: Arc<ConnectionConfig>,
    metrics: Metrics,
}

impl<T: Acceptor, A: Authenticator<T::Connection> + 'static> ConnectionAcceptor<T, A> {
    /// Creates a new connection acceptor with the given acceptor and authenticator.
    ///
    /// The acceptor will use default connection configuration if not provided.
    pub fn new(acceptor: T, authenticator: A) -> Self {
        Self::with_config(
            acceptor,
            authenticator,
            Arc::new(ConnectionConfig::default()),
        )
    }

    /// Creates a new connection acceptor with custom connection configuration.
    pub fn with_config(acceptor: T, authenticator: A, config: Arc<ConnectionConfig>) -> Self {
        let connections = Arc::new(Semaphore::new(config.max_connections()));
        Self::with_shared(acceptor, authenticator, config, connections, Metrics::new())
    }

    /// Creates one of several acceptors that share the limit on connections and
    /// the metrics.
    pub fn with_shared(
        acceptor: T,
        authenticator: A,
        config: Arc<ConnectionConfig>,
        connections: Arc<Semaphore>,
        metrics: Metrics,
    ) -> Self {
        Self {
            acceptor: Arc::new(acceptor),
            authenticator: Arc::new(authenticator),
            connection_semaphore: connections,
            refusals: Arc::new(Semaphore::new(MAX_REFUSALS)),
            config,
            metrics,
        }
    }

    /// The transport that connections are accepted from.
    pub fn transport(&self) -> &T {
        &self.acceptor
    }

    /// Returns a clone-able handle to runtime metrics.
    ///
    /// Counters are incremented as connections/streams flow through this acceptor;
    /// callers can `metrics.snapshot()` at any time to read them.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Main accept loop that accepts incoming connections and manages them with resource limits.
    ///
    /// This method will:
    /// 1. Accept new connections from the acceptor
    /// 2. Acquire a semaphore permit to limit total concurrent connections
    /// 3. Spawn a task to handle each connection
    /// 4. Gracefully handle shutdown signals
    pub async fn accept_loop(&self, mut shutdown_rx: broadcast::Receiver<()>) -> io::Result<()> {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    break;
                },
                accepted = self.acceptor.accept() => {
                    Self::handle_incoming_connection(
                        accepted,
                        Arc::clone(&self.authenticator),
                        Arc::clone(&self.connection_semaphore),
                        Arc::clone(&self.refusals),
                        Arc::clone(&self.config),
                        self.metrics.clone(),
                    );
                },
            }
        }

        Ok(())
    }

    /// Handles an incoming connection, either spawning a processor or rejecting it.
    fn handle_incoming_connection(
        result: io::Result<<T as Acceptor>::Connection>,
        authenticator: Arc<A>,
        semaphore: Arc<Semaphore>,
        refusals: Arc<Semaphore>,
        config: Arc<ConnectionConfig>,
        metrics: Metrics,
    ) {
        match result {
            Ok(connection) => match semaphore.try_acquire_owned() {
                Ok(permit) => {
                    metrics
                        .counters()
                        .connections_accepted
                        .fetch_add(1, Ordering::Relaxed);
                    #[cfg(not(feature = "tracing"))]
                    tokio::spawn(Self::process_connection_with_permit(
                        connection,
                        authenticator,
                        permit,
                        config,
                        metrics,
                    ));
                    #[cfg(feature = "tracing")]
                    tokio::spawn(
                        Self::process_connection_with_permit(
                            connection,
                            authenticator,
                            permit,
                            config,
                            metrics,
                        )
                        .in_current_span(),
                    );
                }
                Err(_) => {
                    metrics
                        .counters()
                        .connections_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "connection rejected: maximum concurrent connections ({}) reached",
                        config.max_connections()
                    );
                    if let Ok(permit) = refusals.try_acquire_owned() {
                        tokio::spawn(async move {
                            let _permit = permit;
                            ClientConnectionProcessor::refuse(
                                connection,
                                authenticator.as_ref(),
                                &config,
                                Refusal::TooManyConnections,
                            )
                            .await;
                        });
                    }
                }
            },
            Err(err) => {
                error!("failed to accept connection: {}", err);
            }
        }
    }

    /// Processes a connection with a semaphore permit.
    ///
    /// The permit is automatically released when the connection is closed.
    async fn process_connection_with_permit(
        connection: <T as Acceptor>::Connection,
        authenticator: Arc<A>,
        _permit: OwnedSemaphorePermit,
        config: Arc<ConnectionConfig>,
        metrics: Metrics,
    ) {
        // Permit is held for the lifetime of this function
        Self::process_connection(connection, authenticator, config, metrics).await;
        // Permit is automatically released when dropped
    }

    #[cfg_attr(feature = "tracing",
        tracing::instrument(
            name = "connection",
            skip_all,
            fields(
                id = connection.id(),
                from = tracing::field::Empty,
                reason = tracing::field::Empty
            )
        )
    )]
    async fn process_connection(
        connection: <T as Acceptor>::Connection,
        authenticator: Arc<A>,
        config: Arc<ConnectionConfig>,
        metrics: Metrics,
    ) {
        #[cfg(feature = "tracing")]
        if let Ok(addr) = connection.remote_address() {
            tracing::Span::current().record("from", tracing::field::display(addr));
        }

        let _result =
            ClientConnectionProcessor::handle(connection, authenticator.as_ref(), config, &metrics)
                .await;

        if _result.is_err() {
            metrics
                .counters()
                .connections_auth_failed
                .fetch_add(1, Ordering::Relaxed);
        }

        #[cfg(feature = "tracing")]
        match _result {
            Ok(_) => {
                tracing::Span::current().record("reason", "ok");
                tracing::info!("connection closed");
            }
            Err(e) => {
                tracing::Span::current().record("reason", tracing::field::display(&e));
                tracing::error!(error = %e, "connection closed with error");
            }
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.acceptor.local_addr()
    }
}

pub struct ConnectionHandle<C> {
    inner: Arc<C>,
}

impl<C: Connection> ConnectionHandle<C> {
    pub fn downgrade_inner(&self) -> Weak<C> {
        Arc::downgrade(&self.inner)
    }

    pub fn close(&self, error_code: u32, reason: &[u8]) {
        self.inner.close(error_code, reason);
    }
}

/// Authentication error types returned by the server during authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionAuthError {
    /// Authentication secret is invalid or incorrect.
    InvalidSecret,
    /// Internal server error during authentication processing.
    ServerError,
    /// Other error
    Other(String),
}

impl From<ConnectionAuthError> for io::Error {
    fn from(value: ConnectionAuthError) -> Self {
        match value {
            ConnectionAuthError::InvalidSecret => io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid authentication secret",
            ),
            ConnectionAuthError::ServerError => io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "internal server error during auth",
            ),
            ConnectionAuthError::Other(msg) => io::Error::other(msg),
        }
    }
}

/// A client that has proven to know a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified<T> {
    /// The secret of the client. The server proves that it knows it as well.
    pub secret: Secret,
    /// Passed on to [`Authenticator::accept`].
    pub context: T,
}

/// Authenticator trait for verifying and accepting client connections.
///
/// This trait provides authentication logic for incoming connections.
/// Implementations should verify the client's credentials and optionally
/// perform any setup needed when a connection is accepted.
pub trait Authenticator<T>: Send + Sync {
    /// Context type that can be passed from verification to acceptance.
    type AuthContext: Send;

    /// Finds out which secret the client knows, if any.
    ///
    /// That is the one for which [`client_proof`](ombrac::auth::client_proof) with
    /// the binding of the connection matches the proof in the hello message.
    ///
    /// The version in the message may be another one than that of the server. The
    /// client is told so if it knows the secret.
    fn verify(
        &self,
        hello: &protocol::ClientHello,
        binding: &Binding,
    ) -> impl Future<Output = Result<Verified<Self::AuthContext>, ConnectionAuthError>> + Send;

    /// Called after successful authentication to handle the accepted connection.
    ///
    /// This method is called with the authentication context from `verify` and
    /// a handle to the connection. Implementations can use this to perform any
    /// additional setup or logging.
    fn accept(
        &self,
        auth_context: Self::AuthContext,
        connection: ConnectionHandle<T>,
    ) -> impl Future<Output = ()> + Send;
}

impl<T: Send + Sync> Authenticator<T> for Secret {
    type AuthContext = ();

    async fn verify(
        &self,
        hello: &protocol::ClientHello,
        binding: &Binding,
    ) -> Result<Verified<()>, ConnectionAuthError> {
        if auth::matches(&hello.proof, &auth::client_proof(self, binding)) {
            Ok(Verified {
                secret: *self,
                context: (),
            })
        } else {
            Err(ConnectionAuthError::InvalidSecret)
        }
    }

    async fn accept(&self, _auth_context: Self::AuthContext, _connection: ConnectionHandle<T>) {}
}
