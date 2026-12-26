#[cfg(feature = "datagram")]
mod datagram;
mod stream;

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::{ArcSwap, Guard};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::codec::Framed;

use ombrac::codec::{ClientMessage, ServerMessage, length_codec};
use ombrac::metrics::Metrics;
use ombrac::protocol::{
    self, Address, ClientConnect, ClientHello, ConnectErrorKind, PROTOCOL_VERSION, Secret,
    ServerAuthResponse, ServerConnectResponse,
};
use ombrac_macros::{error, warn};
use ombrac_transport::{Connection, Initiator};

pub use stream::BufferedStream;

#[cfg(feature = "datagram")]
pub use datagram::{UdpDispatcher, UdpSession};

// --- Authentication & Connection ---
/// Timeout for the initial authentication with the server [default: 10 seconds]
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

// --- Reconnection Strategy ---
/// Initial backoff duration for reconnection attempts [default: 1 second]
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Maximum backoff duration for reconnection attempts [default: 60 seconds]
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(60);

/// Returns a multiplier in `[0.8, 1.2)` to add ±20% jitter to backoff durations.
///
/// Avoids the thundering-herd problem where many disconnected clients all
/// reconnect at the same time. Derived from the current wall clock subsec
/// nanos — non-cryptographic and dependency-free.
fn backoff_jitter() -> f64 {
    use std::time::SystemTime;
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    0.8 + (nanos as f64 / 1_000_000_000.0) * 0.4
}

/// Doubles the current backoff (capped at `MAX_RECONNECT_BACKOFF`) and applies ±20% jitter.
fn next_backoff(current: Duration) -> Duration {
    let doubled = (current * 2).min(MAX_RECONNECT_BACKOFF);
    let jittered = doubled.as_secs_f64() * backoff_jitter();
    let capped = jittered.min(MAX_RECONNECT_BACKOFF.as_secs_f64());
    Duration::from_secs_f64(capped)
}

struct ReconnectState {
    last_attempt: Option<Instant>,
    backoff: Duration,
}

impl Default for ReconnectState {
    fn default() -> Self {
        Self {
            last_attempt: None,
            backoff: INITIAL_RECONNECT_BACKOFF,
        }
    }
}

/// Manages the connection to the server, including authentication and reconnection logic.
///
/// This struct handles the lifecycle of a connection to the server, including
/// initial authentication, automatic reconnection on failures, and connection state management.
pub struct ClientConnection<T, C>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    transport: T,
    connection: ArcSwap<C>,
    connection_id: AtomicU64,
    reconnect_lock: Mutex<ReconnectState>,
    secret: Secret,
    options: Bytes,
    metrics: Metrics,
}

impl<T, C> ClientConnection<T, C>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    /// Creates a new `ClientConnection` and establishes a connection to the server.
    ///
    /// This involves performing authentication with the server.
    pub async fn new(transport: T, secret: Secret, options: Option<Bytes>) -> io::Result<Self> {
        let options = options.unwrap_or_default();
        let connection = match authenticate(&transport, secret, options.clone()).await {
            Ok(conn) => conn,
            Err(err) => {
                error!(
                    error = %err,
                    error_kind = ?err.kind(),
                    "failed to initialize connection"
                );
                return Err(err);
            }
        };

        Ok(Self {
            transport,
            connection: ArcSwap::new(Arc::new(connection)),
            connection_id: AtomicU64::new(0),
            reconnect_lock: Mutex::new(ReconnectState::default()),
            secret,
            options,
            metrics: Metrics::new(),
        })
    }

    /// Returns a clone-able handle to client-side runtime metrics.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Opens a new bidirectional stream for TCP-like communication.
    ///
    /// This method negotiates a new stream with the server, which will then
    /// connect to the specified destination address. It waits for the server's
    /// connection response before returning, ensuring proper TCP state handling.
    ///
    /// The returned stream is wrapped in a `BufferedStream` to ensure that any
    /// data remaining in the protocol framing buffer is read first, preventing
    /// data loss when transitioning from message-based to raw stream communication.
    pub async fn open_bidirectional(
        &self,
        dest_addr: Address,
    ) -> io::Result<BufferedStream<C::Stream>> {
        let mut stream = self
            .with_retry(|conn| async move { conn.open_bidirectional().await })
            .await?;

        // Use Framed codec for consistent message framing
        let mut framed = Framed::new(&mut stream, length_codec());

        // Send connection request
        let connect_message = ClientMessage::Connect(ClientConnect {
            address: dest_addr.clone(),
        });
        framed.send(protocol::encode(&connect_message)?).await?;

        // Wait for the server's connection response
        // Framed automatically reads the length prefix and validates frame size
        let payload = match framed.next().await {
            Some(Ok(payload)) => payload,
            Some(Err(e)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to read server response: {}", e),
                ));
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream closed before receiving server response",
                ));
            }
        };

        let message: ServerMessage = protocol::decode(&payload)?;
        let response = match message {
            ServerMessage::ConnectResponse(response) => response,
            #[allow(unreachable_patterns)]
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected connect response message",
                ));
            }
        };

        // Extract any buffered data from Framed before dropping it
        // This ensures we don't lose any data that might be in the read/write buffers.
        // In this request-response protocol, we expect:
        // - read_buf to be empty (we've read the complete response)
        // - write_buf to be empty (send() should have flushed the request)
        let parts = framed.into_parts();

        // Verify write buffer is empty (send() should have flushed, but verify for safety)
        if !parts.write_buf.is_empty() {
            // This indicates send() didn't complete properly - this is a serious error
            return Err(io::Error::other(format!(
                "write buffer not empty after send: {} bytes remaining - data may be lost",
                parts.write_buf.len()
            )));
        }

        // Extract any remaining buffered read data
        // This data may be present if the server sent additional data immediately after
        // the connection response. We preserve it by wrapping the stream in BufferedStream.
        let buffered_data = if !parts.read_buf.is_empty() {
            Bytes::copy_from_slice(&parts.read_buf)
        } else {
            Bytes::new()
        };

        match response {
            ServerConnectResponse::Ok => {
                // Connection successful - return the stream wrapped in BufferedStream
                // to ensure any buffered data is read first
                self.metrics
                    .counters()
                    .streams_opened
                    .fetch_add(1, Ordering::Relaxed);
                Ok(BufferedStream::new(stream, buffered_data))
            }
            ServerConnectResponse::Err { kind, message } => {
                // Connection failed - return appropriate error
                self.metrics
                    .counters()
                    .streams_failed
                    .fetch_add(1, Ordering::Relaxed);
                let error_kind = match kind {
                    ConnectErrorKind::ConnectionRefused => io::ErrorKind::ConnectionRefused,
                    ConnectErrorKind::NetworkUnreachable => io::ErrorKind::NetworkUnreachable,
                    ConnectErrorKind::HostUnreachable => io::ErrorKind::HostUnreachable,
                    ConnectErrorKind::TimedOut => io::ErrorKind::TimedOut,
                    ConnectErrorKind::Other => io::ErrorKind::Other,
                };
                Err(io::Error::new(error_kind, message))
            }
        }
    }

    /// Gets a reference to the current connection.
    pub fn connection(&self) -> Guard<Arc<C>> {
        self.connection.load()
    }

    /// Rebind the transport to a new socket to ensure a clean state for reconnection.
    pub async fn rebind(&self) -> io::Result<()> {
        self.transport.rebind().await
    }

    /// Closes the connection and waits until the server has been told, which
    /// lets the server free what it holds for this client right away.
    pub async fn close(&self) {
        self.transport.close().await
    }

    /// A wrapper function that adds retry/reconnect logic to a connection operation.
    ///
    /// It executes the provided `operation`. If the operation fails with a
    /// connection-related error, it attempts to reconnect and retries the
    /// operation once.
    ///
    /// # Errors
    ///
    /// Returns the original error if it's not a connection error, or the error
    /// from the retry attempt if reconnection fails.
    pub(crate) async fn with_retry<F, Fut, R>(&self, operation: F) -> io::Result<R>
    where
        F: Fn(Guard<Arc<C>>) -> Fut,
        Fut: Future<Output = io::Result<R>>,
    {
        let connection = self.connection.load();
        let old_conn_id = self.connection_id.load(Ordering::Acquire);

        match operation(connection).await {
            Ok(result) => Ok(result),
            Err(e) if is_connection_error(&e) => {
                // Log the connection error before attempting reconnection
                // This is a system-level error that should be logged
                log_connection_error(
                    ErrorContext::new("with_retry")
                        .with_details("attempting to reconnect".to_string()),
                    &e,
                );
                // Attempt reconnection - if it fails, return the reconnection error
                self.reconnect(old_conn_id).await?;
                // Retry the operation with the new connection
                let new_connection = self.connection.load();
                operation(new_connection).await
            }
            Err(e) => Err(e),
        }
    }

    /// Handles the reconnection logic with exponential backoff.
    ///
    /// It uses a mutex to prevent multiple tasks from trying to reconnect simultaneously.
    /// If another task has already reconnected, this function returns immediately.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Reconnection is throttled (too many attempts)
    /// - Transport rebind fails
    /// - Authentication fails
    async fn reconnect(&self, old_conn_id: u64) -> io::Result<()> {
        let mut state = self.reconnect_lock.lock().await;

        // Check if another task has already reconnected by comparing monotonic IDs
        let current_conn_id = self.connection_id.load(Ordering::Acquire);
        if current_conn_id != old_conn_id {
            // Another task already reconnected, we're done
            return Ok(());
        }

        // Apply exponential backoff if we've attempted recently
        if let Some(last) = state.last_attempt {
            let elapsed = last.elapsed();
            if elapsed < state.backoff {
                let wait_time = state.backoff - elapsed;
                let backoff_secs = state.backoff.as_secs();
                drop(state);
                tokio::time::sleep(wait_time).await;
                let err = io::Error::other("reconnect throttled");
                log_reconnect_error(ErrorContext::new("reconnect"), &err, Some(backoff_secs));
                return Err(err);
            }
        }

        state.last_attempt = Some(Instant::now());
        self.metrics
            .counters()
            .reconnect_attempts
            .fetch_add(1, Ordering::Relaxed);

        if let Err(e) = self.transport.rebind().await {
            state.backoff = next_backoff(state.backoff);
            log_reconnect_error(
                ErrorContext::new("reconnect").with_details("transport rebind failed".to_string()),
                &e,
                Some(state.backoff.as_secs()),
            );
            return Err(e);
        }

        match authenticate(&self.transport, self.secret, self.options.clone()).await {
            Ok(new_connection) => {
                state.backoff = INITIAL_RECONNECT_BACKOFF;
                state.last_attempt = None;

                self.connection.store(Arc::new(new_connection));
                self.connection_id.fetch_add(1, Ordering::Release);
                self.metrics
                    .counters()
                    .reconnect_succeeded
                    .fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                state.backoff = next_backoff(state.backoff);
                log_reconnect_error(
                    ErrorContext::new("reconnect")
                        .with_details("authentication failed".to_string()),
                    &e,
                    Some(state.backoff.as_secs()),
                );
                Err(e)
            }
        }
    }
}

/// Performs the initial authentication with the server.
async fn authenticate<T, C>(transport: &T, secret: Secret, options: Bytes) -> io::Result<C>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    let do_auth = async {
        let connection = transport.connect().await?;
        let mut stream = connection.open_bidirectional().await?;

        let hello_message = ClientMessage::Hello(ClientHello {
            version: PROTOCOL_VERSION,
            secret,
            options,
        });

        let encoded_bytes = protocol::encode(&hello_message)?;
        let mut framed = Framed::new(&mut stream, length_codec());

        framed.send(encoded_bytes).await?;

        match framed.next().await {
            Some(Ok(payload)) => {
                let response: ServerAuthResponse = protocol::decode(&payload)?;
                match response {
                    ServerAuthResponse::Ok => {
                        stream.shutdown().await?;
                        Ok(connection)
                    }
                    ServerAuthResponse::Err => Err(io::Error::other("authentication failed")),
                }
            }
            Some(Err(e)) => Err(e),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed by server during authentication",
            )),
        }
    };

    match tokio::time::timeout(AUTH_TIMEOUT, do_auth).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "client authentication timed out after {}s",
                AUTH_TIMEOUT.as_secs()
            ),
        )),
    }
}

// --- Error Handling ---
/// Error context for connection-related operations
struct ErrorContext {
    operation: &'static str,
    details: Option<String>,
}

impl ErrorContext {
    fn new(operation: &'static str) -> Self {
        Self {
            operation,
            details: None,
        }
    }

    fn with_details(mut self, details: String) -> Self {
        self.details = Some(details);
        self
    }
}

/// Logs and returns a connection error.
///
/// This is used for system-level connection errors that should be logged
/// at the point of occurrence (e.g., during automatic reconnection).
fn log_connection_error(ctx: ErrorContext, err: &io::Error) {
    if is_connection_error(err) {
        warn!(
            error = %err,
            error_kind = ?err.kind(),
            operation = ctx.operation,
            details = ctx.details.as_deref(),
            "connection error detected"
        );
    }
}

/// Logs and returns a reconnection error.
///
/// This is used for system-level reconnection errors that should be logged
/// at the point of occurrence.
fn log_reconnect_error(ctx: ErrorContext, err: &io::Error, backoff_secs: Option<u64>) {
    if err.kind() == io::ErrorKind::Other && err.to_string() == "reconnect throttled" {
        warn!(
            operation = ctx.operation,
            backoff_secs = backoff_secs,
            "reconnect throttled, too many attempts"
        );
    } else {
        error!(
            error = %err,
            error_kind = ?err.kind(),
            operation = ctx.operation,
            backoff_secs = backoff_secs,
            details = ctx.details.as_deref(),
            "reconnection failed"
        );
    }
}

/// Checks if an `io::Error` is related to a lost connection.
fn is_connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_connection_error_recognizes_all_transient_kinds() {
        let kinds = [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::NotConnected,
            io::ErrorKind::TimedOut,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::NetworkDown,
        ];
        for k in kinds {
            assert!(is_connection_error(&io::Error::new(k, "")), "missed {k:?}");
        }
    }

    #[test]
    fn is_connection_error_ignores_application_errors() {
        let kinds = [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidData,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::NotFound,
            io::ErrorKind::WouldBlock,
        ];
        for k in kinds {
            assert!(
                !is_connection_error(&io::Error::new(k, "")),
                "false positive on {k:?}"
            );
        }
    }

    #[test]
    fn backoff_jitter_is_in_expected_band() {
        // Run many samples; every one must land within [0.8, 1.2).
        for _ in 0..1000 {
            let j = backoff_jitter();
            assert!((0.8..1.2).contains(&j), "jitter {j} out of band");
            // Sleep a nanosecond to nudge SystemTime; ensures we exercise different inputs.
            std::thread::sleep(Duration::from_nanos(1));
        }
    }

    #[test]
    fn next_backoff_doubles_with_jitter_and_caps() {
        // Starting from 1s and doubling we should hit the cap quickly.
        // Cap is 60s; check both shape and saturation.
        let initial = INITIAL_RECONNECT_BACKOFF;
        let after_one = next_backoff(initial);
        // doubled=2s, jitter ±20% → [1.6, 2.4)
        assert!(after_one >= Duration::from_millis(1600));
        assert!(after_one < Duration::from_millis(2400));

        // Saturation test: enormous current value never exceeds MAX_RECONNECT_BACKOFF.
        let huge = Duration::from_secs(10_000);
        let result = next_backoff(huge);
        assert!(
            result <= MAX_RECONNECT_BACKOFF,
            "next_backoff saturated above cap: {result:?}"
        );
    }
}
