#[cfg(feature = "datagram")]
mod datagram;
mod stream;

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use arc_swap::{ArcSwap, Guard};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tokio_util::codec::Framed;

use ombrac::codec::{ClientMessage, encode_message, length_codec};
use ombrac::metrics::Metrics;
use ombrac::protocol::{
    self, Address, ClientConnect, ClientHello, PROTOCOL_VERSION, Secret, ServerAuthResponse,
};
use ombrac_macros::{error, warn};
use ombrac_transport::{Connection, Initiator};

pub use stream::TunnelStream;

#[cfg(feature = "datagram")]
pub use datagram::{UdpDispatcher, UdpSession};

// --- Authentication & Connection ---
/// Timeout for the initial authentication with the server [default: 10 seconds]
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

// --- Reconnection Strategy ---
/// Initial backoff duration for reconnection attempts [default: 1 second]
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Maximum backoff duration for reconnection attempts [default: 10 seconds]
///
/// This is how long the client may stay offline after the server is back, and an
/// attempt costs no more than a few packets.
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(10);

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

/// When to try to reconnect, and what became of the last attempt.
struct Backoff {
    /// Time between the start of the next attempt, if it fails, and the one after.
    delay: Duration,
    next_attempt: Option<Instant>,
    /// Counts failed attempts, so that those who wait notice one.
    failures: u64,
    last_error: Option<(io::ErrorKind, String)>,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: INITIAL_RECONNECT_BACKOFF,
            next_attempt: None,
            failures: 0,
            last_error: None,
        }
    }
}

impl Backoff {
    /// Allows an attempt right away.
    fn reset(&mut self) {
        self.delay = INITIAL_RECONNECT_BACKOFF;
        self.next_attempt = None;
    }

    /// Notes that an attempt has failed.
    ///
    /// The delay counts from its start. An attempt that got no answer has taken
    /// long enough, and the server may have come back just after it was asked.
    fn failed(&mut self, started: Instant, error: &io::Error) {
        self.next_attempt = Some(started + self.delay);
        self.delay = next_backoff(self.delay);
        self.failures += 1;
        self.last_error = Some((error.kind(), error.to_string()));
    }

    fn last_error(&self) -> io::Error {
        match &self.last_error {
            Some((kind, message)) => io::Error::new(*kind, message.clone()),
            None => io::ErrorKind::NotConnected.into(),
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
    /// Held during an attempt to reconnect.
    reconnect_lock: Mutex<()>,
    backoff: std::sync::Mutex<Backoff>,
    /// Wakes those who wait for the next attempt after the backoff was reset.
    backoff_reset: Notify,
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
            reconnect_lock: Mutex::new(()),
            backoff: Default::default(),
            backoff_reset: Notify::new(),
            secret,
            options,
            metrics: Metrics::new(),
        })
    }

    /// Returns a clone-able handle to client-side runtime metrics.
    pub fn metrics(&self) -> Metrics {
        self.metrics.clone()
    }

    /// Opens a stream to a destination, and waits until the server is connected
    /// to it.
    ///
    /// # Errors
    ///
    /// Returns the reason if the server could not reach the destination.
    pub async fn open_bidirectional(
        &self,
        dest_addr: Address,
    ) -> io::Result<TunnelStream<C::Stream>> {
        let mut stream = self.open_early(dest_addr.clone()).await?;
        match stream.connected().await {
            Ok(()) => Ok(stream),
            // The connection was lost, maybe long before. That shows only now if the
            // server was restarted. It has got nothing but the request, so ask again.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => {
                let mut stream = self.open_early(dest_addr).await?;
                stream.connected().await?;
                Ok(stream)
            }
            Err(e) => Err(e),
        }
    }

    /// Opens a stream to a destination without waiting for the server, which
    /// saves a round trip.
    ///
    /// Data can be written right away. If the server can't reach the
    /// destination, reading from the stream fails with the reason.
    pub async fn open_early(&self, dest_addr: Address) -> io::Result<TunnelStream<C::Stream>> {
        let request = ClientMessage::Connect(ClientConnect { address: dest_addr });
        let request = &encode_message(&request)?;

        let stream = self
            .with_retry(|conn| async move {
                let mut stream = conn.open_bidirectional().await?;
                stream.write_all(request).await?;
                Ok(stream)
            })
            .await?;
        Ok(TunnelStream::new(stream, self.metrics()))
    }

    /// Gets a reference to the current connection.
    pub fn connection(&self) -> Guard<Arc<C>> {
        self.connection.load()
    }

    /// Rebind the transport to a new socket to ensure a clean state for reconnection.
    ///
    /// Called when the network has changed, so the next attempt to reconnect does
    /// not wait for the backoff of the old one.
    pub async fn rebind(&self) -> io::Result<()> {
        self.transport.rebind().await?;
        self.backoff().reset();
        self.backoff_reset.notify_waiters();
        Ok(())
    }

    fn backoff(&self) -> MutexGuard<'_, Backoff> {
        self.backoff.lock().unwrap_or_else(PoisonError::into_inner)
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
        // The id comes first. If the connection is replaced in between, this finds
        // that out in `reconnect` instead of replacing the new one again.
        let old_conn_id = self.connection_id.load(Ordering::Acquire);
        let connection = self.connection.load();

        match operation(connection).await {
            Ok(result) => Ok(result),
            Err(e) if is_connection_error(&e) => {
                warn!(
                    error = %e,
                    error_kind = ?e.kind(),
                    "connection lost, attempting to reconnect"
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

    /// Replaces a lost connection, with exponential backoff between the attempts.
    ///
    /// Only one task tries at a time, and the others share its result. A task that
    /// comes while the backoff lasts waits for the next attempt.
    ///
    /// # Errors
    ///
    /// Returns why the first attempt that ends after this was called has failed.
    async fn reconnect(&self, old_conn_id: u64) -> io::Result<()> {
        let failures = self.backoff().failures;

        loop {
            // Before the backoff is read, so that no reset is missed.
            let reset = self.backoff_reset.notified();
            let next_attempt = {
                let _attempt = self.reconnect_lock.lock().await;

                // Check if another task has already reconnected by comparing monotonic IDs
                if self.connection_id.load(Ordering::Acquire) != old_conn_id {
                    return Ok(());
                }
                let next_attempt = {
                    let backoff = self.backoff();
                    if backoff.failures != failures {
                        return Err(backoff.last_error());
                    }
                    backoff.next_attempt
                };
                match next_attempt {
                    Some(at) if at > Instant::now() => at,
                    _ => return self.try_reconnect().await,
                }
            };

            tokio::select! {
                _ = tokio::time::sleep_until(next_attempt) => {}
                _ = reset => {}
            }
        }
    }

    /// Makes one attempt to reconnect. The caller holds `reconnect_lock`.
    async fn try_reconnect(&self) -> io::Result<()> {
        let started = Instant::now();
        self.metrics
            .counters()
            .reconnect_attempts
            .fetch_add(1, Ordering::Relaxed);

        let result = match self.transport.rebind().await {
            Ok(()) => authenticate(&self.transport, self.secret, self.options.clone()).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(new_connection) => {
                self.backoff().reset();
                self.connection.store(Arc::new(new_connection));
                self.connection_id.fetch_add(1, Ordering::Release);
                self.metrics
                    .counters()
                    .reconnect_succeeded
                    .fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                self.backoff().failed(started, &e);
                error!(error = %e, error_kind = ?e.kind(), "reconnection failed");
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
    let handshake = async |connection: &C| {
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
                    ServerAuthResponse::Ok => stream.shutdown().await,
                    ServerAuthResponse::Err => Err(io::Error::other("authentication failed")),
                }
            }
            Some(Err(e)) => Err(e),
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    };
    let do_auth = async {
        let connection = transport.connect().await?;
        match handshake(&connection).await {
            Ok(()) => Ok(connection),
            // The server does not say what it did not like.
            Err(e) if is_connection_error(&e) => Err(io::Error::new(
                e.kind(),
                format!(
                    "the server closed the connection during authentication, \
                     check that the secret and the versions match ({e})"
                ),
            )),
            Err(e) => Err(e),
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
        // Check both shape and saturation.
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
