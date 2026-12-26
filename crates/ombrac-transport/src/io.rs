//! Passes data between a local connection and a stream of the tunnel

use std::array;
use std::future::{Future, poll_fn};
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, Sleep, sleep};
use tokio_util::io::poll_read_buf;

use crate::Stream;

/// Size of the first reads from the local connection. Most never need more.
const MIN_READ: usize = 8 * 1024;

/// Size that reads grow to while the local connection keeps filling them. Every
/// read is a system call, so bulk transfers are cheaper in large pieces.
#[cfg(not(target_os = "ios"))]
const MAX_READ: usize = 64 * 1024;
// A network extension on iOS has about 50 MB for everything.
#[cfg(target_os = "ios")]
const MAX_READ: usize = 16 * 1024;

/// Pieces to take from the tunnel at once. Most have the size of a packet, so
/// this is about as much as one write to a socket takes.
const PIECES: usize = 48;

/// Time without any data after which a connection ends that one side has
/// closed. The other side may have disappeared without telling us, and an
/// operating system does not wait longer in the same situation.
const HALF_CLOSED_TIMEOUT: Duration = Duration::from_secs(60);

/// Bytes that a relay passed on
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RelayStats {
    pub to_tunnel: u64,
    pub from_tunnel: u64,
}

/// Passes data in both directions until both have ended
///
/// When one side ends its direction, the other side is told, and may go on
/// sending. After an error the stream of the tunnel is aborted. The caller
/// should do the same with the local connection, so that nobody mistakes the
/// data for complete.
pub async fn relay<L, T>(local: &mut L, tunnel: &mut T) -> (RelayStats, io::Result<()>)
where
    L: AsyncRead + AsyncWrite + Unpin + ?Sized,
    T: Stream + ?Sized,
{
    let mut upload = Upload::new();
    let mut download = Download::new();
    let mut timeout: Option<Pin<Box<Sleep>>> = None;

    let result = poll_fn(|cx| {
        let before = upload.bytes + download.bytes;
        let uploaded = upload.poll(cx, local, tunnel)?.is_ready();
        let downloaded = download.poll(cx, local, tunnel)?.is_ready();
        if uploaded && downloaded {
            return Poll::Ready(Ok(()));
        }
        if !uploaded && !downloaded {
            return Poll::Pending;
        }

        let timeout = timeout.get_or_insert_with(|| Box::pin(sleep(HALF_CLOSED_TIMEOUT)));
        if upload.bytes + download.bytes != before {
            let deadline = Instant::now() + HALF_CLOSED_TIMEOUT;
            timeout.as_mut().reset(deadline);
        }
        ready!(timeout.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "one side closed the connection and the other one is idle",
        )))
    })
    .await;

    if result.is_err() {
        tunnel.abort();
    }
    let stats = RelayStats {
        to_tunnel: upload.bytes,
        from_tunnel: download.bytes,
    };
    (stats, result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The source has ended, the destination has to be told
    Closing,
    Closed,
}

/// From the local connection to the tunnel
struct Upload {
    state: State,
    bytes: u64,
    /// Read, but not sent yet
    data: Bytes,
    buf: BytesMut,
    read_size: usize,
}

impl Upload {
    fn new() -> Self {
        Self {
            state: State::Open,
            bytes: 0,
            data: Bytes::new(),
            buf: BytesMut::new(),
            read_size: MIN_READ,
        }
    }

    fn poll<L, T>(
        &mut self,
        cx: &mut Context<'_>,
        local: &mut L,
        tunnel: &mut T,
    ) -> Poll<io::Result<()>>
    where
        L: AsyncRead + Unpin + ?Sized,
        T: Stream + ?Sized,
    {
        loop {
            match self.state {
                State::Open if self.data.is_empty() => ready!(self.poll_fill(cx, local))?,
                State::Open => {
                    let waiting = self.data.len();
                    match ready!(tunnel.poll_write_piece(cx, &mut self.data)) {
                        Ok(()) => self.bytes += (waiting - self.data.len()) as u64,
                        // The other side has got all it needs, but may still send.
                        Err(e) if is_clean_stream_close(&e) => self.state = State::Closed,
                        Err(e) => return Poll::Ready(Err(e)),
                    }
                }
                State::Closing => {
                    ready!(Pin::new(&mut *tunnel).poll_shutdown(cx))?;
                    self.state = State::Closed;
                }
                State::Closed => {
                    self.data = Bytes::new();
                    self.buf = BytesMut::new();
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    fn poll_fill<L>(&mut self, cx: &mut Context<'_>, local: &mut L) -> Poll<io::Result<()>>
    where
        L: AsyncRead + Unpin + ?Sized,
    {
        // `buf` is empty here, what it has is only the room for more.
        if self.buf.capacity() < self.read_size / 4 {
            self.buf = BytesMut::with_capacity(self.read_size);
        }
        let room = self.buf.capacity();
        let read = ready!(poll_read_buf(Pin::new(local), cx, &mut self.buf))?;
        if read == 0 {
            self.state = State::Closing;
        } else if read == room {
            self.read_size = (self.read_size * 2).min(MAX_READ);
        } else if read < self.read_size / 8 {
            // The tunnel keeps the whole buffer until the data is acknowledged.
            self.read_size = (self.read_size / 2).max(MIN_READ);
        }
        self.data = self.buf.split().freeze();
        Poll::Ready(Ok(()))
    }
}

/// From the tunnel to the local connection
struct Download {
    state: State,
    bytes: u64,
    /// `pieces[next..end]` were received, but not written yet
    pieces: [Bytes; PIECES],
    next: usize,
    end: usize,
}

impl Download {
    fn new() -> Self {
        Self {
            state: State::Open,
            bytes: 0,
            pieces: array::from_fn(|_| Bytes::new()),
            next: 0,
            end: 0,
        }
    }

    fn poll<L, T>(
        &mut self,
        cx: &mut Context<'_>,
        local: &mut L,
        tunnel: &mut T,
    ) -> Poll<io::Result<()>>
    where
        L: AsyncWrite + Unpin + ?Sized,
        T: Stream + ?Sized,
    {
        loop {
            match self.state {
                State::Open if self.next == self.end => {
                    (self.next, self.end) = (0, 0);
                    self.end = ready!(tunnel.poll_read_pieces(cx, &mut self.pieces))?;
                    if self.end == 0 {
                        self.state = State::Closing;
                    }
                }
                State::Open => {
                    let written = ready!(self.poll_write(cx, local))?;
                    if written == 0 {
                        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                    }
                    self.advance(written);
                }
                State::Closing => {
                    ready!(Pin::new(&mut *local).poll_shutdown(cx))?;
                    self.state = State::Closed;
                }
                State::Closed => return Poll::Ready(Ok(())),
            }
        }
    }

    fn poll_write<L>(&self, cx: &mut Context<'_>, local: &mut L) -> Poll<io::Result<usize>>
    where
        L: AsyncWrite + Unpin + ?Sized,
    {
        let pieces = &self.pieces[self.next..self.end];
        if pieces.len() == 1 || !local.is_write_vectored() {
            return Pin::new(local).poll_write(cx, &pieces[0]);
        }
        let mut slices = [IoSlice::new(&[]); PIECES];
        for (slice, piece) in slices.iter_mut().zip(pieces) {
            *slice = IoSlice::new(piece);
        }
        Pin::new(local).poll_write_vectored(cx, &slices[..pieces.len()])
    }

    /// Removes what was written
    fn advance(&mut self, mut written: usize) {
        self.bytes += written as u64;
        while written > 0 {
            let piece = &mut self.pieces[self.next];
            if written < piece.len() {
                piece.advance(written);
                return;
            }
            written -= piece.len();
            *piece = Bytes::new();
            self.next += 1;
        }
    }
}

/// Returns `true` when the error is a clean peer-initiated stream close —
/// namely a QUIC `STOP_SENDING` frame with application error code 0 ("no error"
/// per RFC 9000). These are expected during normal operation and should be
/// logged at a lower severity than genuine transport errors.
///
/// The check works by downcasting the inner error source to [`ombrac_quic::WriteError`]
/// rather than string-matching, so it is robust across changes of the message.
pub fn is_clean_stream_close(error: &io::Error) -> bool {
    #[cfg(feature = "quic")]
    if let Some(inner) = error.get_ref() {
        if let Some(write_err) = inner.downcast_ref::<ombrac_quic::WriteError>() {
            return matches!(write_err, ombrac_quic::WriteError::Stopped(code) if *code == ombrac_quic::VarInt::from(0u32));
        }
    }
    #[cfg(not(feature = "quic"))]
    let _ = error;
    false
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf, duplex};

    use super::*;

    /// Stream that hands out small pieces and takes few bytes at once
    struct Tunnel {
        inner: DuplexStream,
        aborted: bool,
    }

    impl Stream for Tunnel {
        fn poll_read_pieces(
            &mut self,
            cx: &mut Context<'_>,
            pieces: &mut [Bytes],
        ) -> Poll<io::Result<usize>> {
            let mut buf = BytesMut::with_capacity(1000);
            ready!(poll_read_buf(Pin::new(&mut self.inner), cx, &mut buf))?;
            let mut data = buf.freeze();
            let mut count = 0;
            while !data.is_empty() && count < pieces.len() {
                pieces[count] = data.split_to(data.len().min(77));
                count += 1;
            }
            assert!(data.is_empty());
            Poll::Ready(Ok(count))
        }

        fn abort(&mut self) {
            self.aborted = true;
        }
    }

    impl AsyncRead for Tunnel {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Tunnel {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    type Relay = tokio::task::JoinHandle<(RelayStats, io::Result<()>, bool)>;

    /// Starts a relay, and returns the far ends of both sides
    fn start() -> (DuplexStream, DuplexStream, Relay) {
        let (app, mut local) = duplex(5000);
        let (inner, server) = duplex(5000);
        let relay = tokio::spawn(async move {
            let mut tunnel = Tunnel {
                inner,
                aborted: false,
            };
            let (stats, result) = relay(&mut local, &mut tunnel).await;
            (stats, result, tunnel.aborted)
        });
        (app, server, relay)
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    async fn send(mut stream: impl AsyncWrite + Unpin, data: Vec<u8>) {
        stream.write_all(&data).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    async fn receive(mut stream: impl AsyncRead + Unpin) -> Vec<u8> {
        let mut data = Vec::new();
        stream.read_to_end(&mut data).await.unwrap();
        data
    }

    #[tokio::test]
    async fn passes_everything_in_both_directions() {
        let (app, server, relay) = start();
        let (app_read, app_write) = tokio::io::split(app);
        let (server_read, server_write) = tokio::io::split(server);
        let (up, down) = (sample(1_000_003), sample(500_001));

        let (_, _, at_server, at_app) = tokio::join!(
            send(app_write, up.clone()),
            send(server_write, down.clone()),
            receive(server_read),
            receive(app_read),
        );
        assert!(at_server == up);
        assert!(at_app == down);

        let (stats, result, aborted) = relay.await.unwrap();
        assert!(result.is_ok() && !aborted);
        assert_eq!(stats.to_tunnel, up.len() as u64);
        assert_eq!(stats.from_tunnel, down.len() as u64);
    }

    #[tokio::test]
    async fn one_side_may_answer_after_the_other_has_closed() {
        let (mut app, mut server, relay) = start();

        app.write_all(b"question").await.unwrap();
        app.shutdown().await.unwrap();
        assert_eq!(receive(&mut server).await, b"question");

        server.write_all(b"answer").await.unwrap();
        server.shutdown().await.unwrap();
        assert_eq!(receive(&mut app).await, b"answer");
        assert!(relay.await.unwrap().1.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_half_closed_connection_ends_when_idle() {
        let (mut app, mut server, relay) = start();
        app.shutdown().await.unwrap();

        // Data keeps it open
        for _ in 0..3 {
            tokio::time::sleep(HALF_CLOSED_TIMEOUT / 2).await;
            server.write_all(b"data").await.unwrap();
            app.read_exact(&mut [0; 4]).await.unwrap();
        }
        let start = Instant::now();
        let (stats, result, aborted) = relay.await.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(aborted);
        assert_eq!(stats.from_tunnel, 12);
        assert!(start.elapsed() >= HALF_CLOSED_TIMEOUT);
    }

    #[tokio::test]
    async fn an_error_aborts_the_tunnel() {
        let (app, mut server, relay) = start();
        drop(app);
        // Writing to a closed duplex stream fails
        server.write_all(b"data").await.unwrap();

        let (stats, result, aborted) = relay.await.unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(aborted);
        assert_eq!(stats, RelayStats::default());
    }

    #[tokio::test]
    async fn reads_grow_with_the_amount_of_data() {
        let data = sample(MAX_READ * 8);
        let mut local = data.as_slice();
        let (inner, mut server) = duplex(data.len());
        let mut tunnel = Tunnel {
            inner,
            aborted: false,
        };
        let mut upload = Upload::new();
        poll_fn(|cx| upload.poll(cx, &mut local, &mut tunnel))
            .await
            .unwrap();
        assert_eq!(upload.read_size, MAX_READ);
        drop(tunnel);
        assert!(receive(&mut server).await == data);
    }
}
