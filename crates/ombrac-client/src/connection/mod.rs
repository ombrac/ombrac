#[cfg(feature = "datagram")]
mod datagram;
mod early;
mod stream;

use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwapOption;
use bytes::Bytes;
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard};
use tokio::time::Instant;
use tokio_util::codec::Framed;

use ombrac::auth::{self, Binding};
use ombrac::codec::{ClientMessage, encode_message, length_codec};
use ombrac::metrics::Metrics;
use ombrac::protocol::{
    self, Address, ClientConnect, ClientHello, PROTOCOL_VERSION, Refusal, Secret,
    ServerAuthResponse,
};
use ombrac_macros::{debug, error, warn};
use ombrac_transport::{Connection, Initiator, Stream};

use early::{Early, RequestState};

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

/// Time between two warnings that requests have to wait for others [default: 1 minute]
const STREAM_LIMIT_WARNING_INTERVAL: Duration = Duration::from_secs(60);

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
    /// The last connection. Nothing until the server was reached for the first time.
    connection: ArcSwapOption<C>,
    connection_id: AtomicU64,
    /// Held during an attempt to reconnect, until the server has accepted the secret.
    reconnect_lock: Arc<Mutex<()>>,
    backoff: Arc<std::sync::Mutex<Backoff>>,
    /// Wakes those who wait to reconnect, after there is a new connection or the
    /// backoff was reset.
    changed: Notify,
    secret: Secret,
    options: Bytes,
    metrics: Metrics,
    /// When a request had to wait because of the limit of streams, and that was logged.
    last_limit_warning: std::sync::Mutex<Option<Instant>>,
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
        let client = Self::unconnected(transport, secret, options);
        match client.connect().await {
            Ok(()) => Ok(client),
            Err(err) => {
                error!(
                    error = %err,
                    error_kind = ?err.kind(),
                    "failed to initialize connection"
                );
                Err(err)
            }
        }
    }

    /// Like [`new`](Self::new), but does without the server for now if it can't
    /// be reached. Whatever needs it then tries again, as after a connection was
    /// lost.
    ///
    /// # Errors
    ///
    /// Returns an error if trying again would not help, for example because the
    /// secret is wrong.
    pub async fn new_or_retry(
        transport: T,
        secret: Secret,
        options: Option<Bytes>,
    ) -> io::Result<Self> {
        let client = Self::unconnected(transport, secret, options);
        let started = Instant::now();
        match client.connect().await {
            Ok(()) => Ok(client),
            Err(err) if may_work_later(&err) => {
                warn!(
                    error = %err,
                    error_kind = ?err.kind(),
                    "can't reach the server yet, trying again"
                );
                lock(&client.backoff).failed(started, &err);
                Ok(client)
            }
            Err(err) => Err(err),
        }
    }

    fn unconnected(transport: T, secret: Secret, options: Option<Bytes>) -> Self {
        Self {
            transport,
            connection: ArcSwapOption::empty(),
            connection_id: AtomicU64::new(0),
            reconnect_lock: Default::default(),
            backoff: Default::default(),
            changed: Notify::new(),
            secret,
            options: options.unwrap_or_default(),
            metrics: Metrics::new(),
            last_limit_warning: Default::default(),
        }
    }

    /// Connects for the first time, and waits until the server has accepted the secret.
    async fn connect(&self) -> io::Result<()> {
        let deadline = Instant::now() + AUTH_TIMEOUT;
        let connection = before(deadline, async {
            let (connection, answer) =
                say_hello(&self.transport, self.secret, self.options.clone()).await?;
            answer.accepted().await?;
            Ok(connection)
        })
        .await?;
        self.connection.store(Some(Arc::new(connection)));
        Ok(())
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
        let request = connect_request(dest_addr)?;
        let mut stream = self.send_request(&request).await?;
        match stream.connected().await {
            Ok(()) => Ok(stream),
            // The connection was lost, maybe long before. That shows only now if the
            // server was restarted. It has got nothing but the request, so ask again.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => {
                let mut stream = self.send_request(&request).await?;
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
    pub async fn open_early(
        self: &Arc<Self>,
        dest_addr: Address,
    ) -> io::Result<TunnelStream<C::Stream>> {
        let request = connect_request(dest_addr)?;
        let (stream, connection) = self.open_stream(&request, &[]).await?;
        let early = Early::new(EarlyRequest {
            client: self.clone(),
            connection,
            request,
        });
        Ok(TunnelStream::new(stream, early, self.metrics()))
    }

    /// Sends a request, for somebody who waits for the answer and asks again.
    async fn send_request(&self, request: &Bytes) -> io::Result<TunnelStream<C::Stream>> {
        let (stream, _) = self.open_stream(request, &[]).await?;
        Ok(TunnelStream::new(stream, Early::Done, self.metrics()))
    }

    /// Opens a stream that starts with a request and some data.
    async fn open_stream(
        &self,
        request: &Bytes,
        data: &[Bytes],
    ) -> io::Result<(C::Stream, Arc<C>)> {
        self.with_retry(|conn| async move {
            let mut stream = self.next_stream(&conn).await?;
            stream.write_all(request).await?;
            for piece in data {
                stream.write_all(piece).await?;
            }
            Ok((stream, conn))
        })
        .await
    }

    /// Opens a stream, which has to wait while the server allows no more of them.
    async fn next_stream(&self, connection: &C) -> io::Result<C::Stream> {
        let mut opening = pin!(connection.open_bidirectional());
        if let Some(stream) = (&mut opening).now_or_never() {
            return stream;
        }
        self.warn_of_stream_limit();
        opening.await
    }

    fn warn_of_stream_limit(&self) {
        let now = Instant::now();
        let mut last_warning = lock(&self.last_limit_warning);
        if last_warning.is_some_and(|last| now - last < STREAM_LIMIT_WARNING_INTERVAL) {
            return;
        }
        *last_warning = Some(now);
        warn!(
            "the server allows no more connections of this client at once, so new ones wait \
             until others end, see 'transport.max_streams' of the server"
        );
    }

    /// Gets the current connection, which may be lost by now. There is none if
    /// the server was never reached, see [`new_or_retry`](Self::new_or_retry).
    pub fn connection(&self) -> Option<Arc<C>> {
        self.connection.load_full()
    }

    /// Rebind the transport to a new socket to ensure a clean state for reconnection.
    ///
    /// Called when the network has changed, so the next attempt to reconnect does
    /// not wait for the backoff of the old one.
    pub async fn rebind(&self) -> io::Result<()> {
        self.transport.rebind().await?;
        lock(&self.backoff).reset();
        self.changed.notify_waiters();
        Ok(())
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
        F: Fn(Arc<C>) -> Fut,
        Fut: Future<Output = io::Result<R>>,
    {
        // The id comes first. If the connection is replaced in between, this finds
        // that out in `reconnect` instead of replacing the new one again.
        let old_conn_id = self.connection_id.load(Ordering::Acquire);
        if let Some(connection) = self.connection() {
            match operation(connection).await {
                Err(e) if is_connection_error(&e) => warn!(
                    error = %e,
                    error_kind = ?e.kind(),
                    "connection lost, attempting to reconnect"
                ),
                result => return result,
            }
        }
        // Attempt reconnection - if it fails, return the reconnection error
        self.reconnect(old_conn_id).await?;
        // Retry the operation with the new connection
        let new_connection = self.connection().ok_or(io::ErrorKind::NotConnected)?;
        operation(new_connection).await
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
        let failures = lock(&self.backoff).failures;

        loop {
            // Before anything is looked at, so that no change is missed.
            let changed = self.changed.notified();

            // Check if another task has already reconnected by comparing monotonic IDs
            if self.connection_id.load(Ordering::Acquire) != old_conn_id {
                return Ok(());
            }
            let wait = async {
                let attempt = self.reconnect_lock.clone().lock_owned().await;
                let next_attempt = {
                    let backoff = lock(&self.backoff);
                    if backoff.failures != failures {
                        return Err(backoff.last_error());
                    }
                    backoff.next_attempt
                };
                if let Some(at) = next_attempt
                    && at > Instant::now()
                {
                    drop(attempt);
                    tokio::time::sleep_until(at).await;
                    return Ok(None);
                }
                Ok(Some(attempt))
            };
            let attempt = tokio::select! {
                attempt = wait => attempt?,
                _ = changed => None,
            };
            // The connection may have been replaced while this waited for the lock.
            if let Some(attempt) = attempt
                && self.connection_id.load(Ordering::Acquire) == old_conn_id
            {
                return self.try_reconnect(attempt).await;
            }
        }
    }

    /// Makes one attempt to reconnect, which lasts as long as `attempt` is held.
    ///
    /// Requests may use the new connection right away. Waiting for the server to
    /// accept the secret would cost them a round trip, and it does not look at
    /// their streams before that. If TLS does not say who has answered, they have
    /// to wait until the server has proven that it knows the secret too.
    async fn try_reconnect(&self, attempt: OwnedMutexGuard<()>) -> io::Result<()> {
        let started = Instant::now();
        let deadline = started + AUTH_TIMEOUT;
        self.metrics
            .counters()
            .reconnect_attempts
            .fetch_add(1, Ordering::Relaxed);

        let connected = before(deadline, async {
            self.transport.rebind().await?;
            let (connection, answer) =
                say_hello(&self.transport, self.secret, self.options.clone()).await?;
            if self.transport.verifies_server() {
                return Ok((connection, Some(answer)));
            }
            answer.accepted().await?;
            Ok((connection, None))
        });
        let (connection, answer) = match connected.await {
            Ok(connected) => connected,
            Err(e) => {
                lock(&self.backoff).failed(started, &e);
                error!(error = %e, error_kind = ?e.kind(), "reconnection failed");
                return Err(e);
            }
        };

        let connection = Arc::new(connection);
        self.connection.store(Some(connection.clone()));
        self.connection_id.fetch_add(1, Ordering::Release);
        self.changed.notify_waiters();

        let backoff = self.backoff.clone();
        let metrics = self.metrics();
        tokio::spawn(async move {
            let _attempt = attempt;
            let accepted = match answer {
                Some(answer) => before(deadline, answer.accepted()).await,
                None => Ok(()),
            };
            match accepted {
                Ok(()) => {
                    lock(&backoff).reset();
                    metrics
                        .counters()
                        .reconnect_succeeded
                        .fetch_add(1, Ordering::Relaxed);
                }
                // The server is there, so the next attempt does not have to wait.
                Err(_) if connection.early_data_rejected() => {
                    debug!("the server did not accept early requests");
                }
                Err(e) => {
                    lock(&backoff).failed(started, &e);
                    error!(error = %e, error_kind = ?e.kind(), "reconnection failed");
                    // Nobody should wait for answers on it any longer.
                    connection.close(0, b"");
                }
            }
        });
        Ok(())
    }
}

fn connect_request(address: Address) -> io::Result<Bytes> {
    encode_message(&ClientMessage::Connect(ClientConnect { address }))
}

/// A request that may have been sent with 0-RTT.
struct EarlyRequest<T, C>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    client: Arc<ClientConnection<T, C>>,
    connection: Arc<C>,
    request: Bytes,
}

impl<T, C> early::Request<C::Stream> for EarlyRequest<T, C>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    fn state(&self) -> RequestState {
        // In this order, as the server may answer in between.
        if self.connection.is_early() {
            RequestState::Undecided
        } else if self.connection.early_data_rejected() {
            RequestState::Rejected
        } else {
            RequestState::Decided
        }
    }

    fn send_again(&self, data: early::Data) -> BoxFuture<'static, io::Result<C::Stream>> {
        let client = self.client.clone();
        let request = self.request.clone();
        async move {
            let (mut stream, _) = client.open_stream(&request, &data.pieces).await?;
            if data.is_complete {
                stream.shutdown().await?;
            }
            Ok(stream)
        }
        .boxed()
    }
}

fn lock<S>(state: &std::sync::Mutex<S>) -> MutexGuard<'_, S> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs a part of the authentication, which has to be done by the deadline.
async fn before<R>(deadline: Instant, step: impl Future<Output = io::Result<R>>) -> io::Result<R> {
    match tokio::time::timeout_at(deadline, step).await {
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

/// Connects to the server and proves to it that this client knows the secret, on
/// the first stream of the connection. The server answers on the same stream.
async fn say_hello<T, C>(
    transport: &T,
    secret: Secret,
    options: Bytes,
) -> io::Result<(C, PendingAnswer<C::Stream>)>
where
    T: Initiator<Connection = C>,
    C: Connection,
{
    let connection = transport.connect().await?;
    let binding = connection.binding()?;
    let hello = ClientMessage::Hello(ClientHello {
        version: PROTOCOL_VERSION,
        proof: auth::client_proof(&secret, &binding),
        options,
    });
    let hello = encode_message(&hello)?;

    let sent = async {
        let mut stream = connection.open_bidirectional().await?;
        stream.write_all(&hello).await?;
        Ok(stream)
    };
    let stream = sent.await.map_err(explain_refusal)?;
    let answer = PendingAnswer {
        stream,
        secret,
        binding,
    };
    Ok((connection, answer))
}

/// What the server is going to answer to the hello.
struct PendingAnswer<S> {
    stream: S,
    secret: Secret,
    binding: Binding,
}

impl<S: Stream> PendingAnswer<S> {
    /// Waits until the server has accepted this client, and has proven that it
    /// knows the secret as well.
    async fn accepted(mut self) -> io::Result<()> {
        let answer = Framed::new(&mut self.stream, length_codec())
            .next()
            .await
            .unwrap_or_else(|| Err(io::ErrorKind::UnexpectedEof.into()))
            .map_err(explain_refusal)?;
        match protocol::decode(&answer)? {
            ServerAuthResponse::Ok { proof } => {
                let expected = auth::server_proof(&self.secret, &self.binding);
                if !auth::matches(&proof, &expected) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "this is not the server: it does not know the secret, \
                         somebody may be intercepting the connection",
                    ));
                }
                self.stream.shutdown().await.map_err(explain_refusal)
            }
            ServerAuthResponse::Err(refusal) => {
                let kind = match refusal {
                    Refusal::Version(_) => io::ErrorKind::Unsupported,
                    Refusal::TooManyConnections | Refusal::Other => {
                        io::ErrorKind::ConnectionRefused
                    }
                };
                Err(io::Error::new(kind, refusal.to_string()))
            }
        }
    }
}

/// A server that does not know the secret of a client closes the connection, and
/// does not say why. One of version 1 does the same for this version.
fn explain_refusal(e: io::Error) -> io::Error {
    // Without an answer, the server is only out of reach.
    if !is_connection_error(&e) || e.kind() == io::ErrorKind::TimedOut {
        return e;
    }
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "the server closed the connection during authentication, \
             check that both sides have the same secret and version ({e})"
        ),
    )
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

/// Whether the first attempt to connect may have failed because of the network, or
/// because the server is not running. Anything else needs somebody to look at it.
fn may_work_later(e: &io::Error) -> bool {
    !matches!(
        e.kind(),
        // The other side refuses the secret, or does not know it.
        io::ErrorKind::PermissionDenied
            // It speaks another version.
            | io::ErrorKind::Unsupported
            // It has the wrong certificate, or is something else.
            | io::ErrorKind::InvalidData
            // The address of the server is misspelt.
            | io::ErrorKind::InvalidInput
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
