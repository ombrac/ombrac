use std::io;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use ombrac::codec::{MessageReader, ServerMessage};
use ombrac::metrics::Metrics;
use ombrac::protocol::{ConnectErrorKind, ServerConnectResponse};
use ombrac_transport::Stream;

/// A stream through the tunnel to a destination
///
/// The server first says whether it reached the destination. If it did not,
/// reading fails with the reason. Writing does not wait for that, so data that
/// is written right away arrives together with the request.
pub struct TunnelStream<S> {
    stream: S,
    /// Until the response of the server has arrived
    response: Option<MessageReader>,
    metrics: Metrics,
}

impl<S: Stream> TunnelStream<S> {
    /// Wraps a stream on which the server was just asked to connect.
    pub(super) fn new(stream: S, metrics: Metrics) -> Self {
        Self {
            stream,
            response: Some(MessageReader::default()),
            metrics,
        }
    }

    /// Waits until the server is connected to the destination.
    ///
    /// # Errors
    ///
    /// Returns the reason if the server could not reach it.
    pub async fn connected(&mut self) -> io::Result<()> {
        std::future::poll_fn(|cx| self.poll_connected(cx)).await
    }

    fn poll_connected(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(reader) = &mut self.response else {
            return Poll::Ready(Ok(()));
        };
        let result = match ready!(reader.poll_read(cx, &mut self.stream)) {
            Ok(ServerMessage::ConnectResponse(ServerConnectResponse::Ok)) => Ok(()),
            Ok(ServerMessage::ConnectResponse(ServerConnectResponse::Err { kind, message })) => {
                Err(io::Error::new(error_kind(kind), message))
            }
            Err(e) => Err(e),
        };
        let counters = self.metrics.counters();
        match result {
            Ok(()) => {
                self.response = None;
                counters.streams_opened.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                counters.streams_failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        Poll::Ready(result)
    }
}

fn error_kind(kind: ConnectErrorKind) -> io::ErrorKind {
    match kind {
        ConnectErrorKind::ConnectionRefused => io::ErrorKind::ConnectionRefused,
        ConnectErrorKind::NetworkUnreachable => io::ErrorKind::NetworkUnreachable,
        ConnectErrorKind::HostUnreachable => io::ErrorKind::HostUnreachable,
        ConnectErrorKind::TimedOut => io::ErrorKind::TimedOut,
        ConnectErrorKind::Other => io::ErrorKind::Other,
    }
}

impl<S: Stream> Stream for TunnelStream<S> {
    fn poll_read_pieces(
        &mut self,
        cx: &mut Context<'_>,
        pieces: &mut [Bytes],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_connected(cx))?;
        self.stream.poll_read_pieces(cx, pieces)
    }

    fn poll_write_piece(&mut self, cx: &mut Context<'_>, data: &mut Bytes) -> Poll<io::Result<()>> {
        self.stream.poll_write_piece(cx, data)
    }

    fn abort(&mut self) {
        self.stream.abort();
    }
}

impl<S: Stream> AsyncRead for TunnelStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_connected(cx))?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: Stream> AsyncWrite for TunnelStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
