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

use super::early::{Early, Half};

/// A stream through the tunnel to a destination
///
/// The server first says whether it reached the destination. If it did not,
/// reading fails with the reason. Writing does not wait for that, so data that
/// is written right away arrives together with the request. If it was sent with
/// 0-RTT and the server does not accept that, it is sent again.
pub struct TunnelStream<S> {
    stream: S,
    early: Early<S>,
    /// Until the response of the server has arrived
    response: Option<MessageReader>,
    metrics: Metrics,
}

impl<S: Stream> TunnelStream<S> {
    /// Wraps a stream on which the server was just asked to connect.
    pub(super) fn new(stream: S, early: Early<S>, metrics: Metrics) -> Self {
        Self {
            stream,
            early,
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
        let result = loop {
            let ready = self.early.poll_ready(cx, Half::Read, &mut self.stream);
            if let Err(e) = ready!(ready) {
                break Err(e);
            }
            match ready!(reader.poll_read(cx, &mut self.stream)) {
                Ok(ServerMessage::ConnectResponse(ServerConnectResponse::Ok)) => break Ok(()),
                Ok(ServerMessage::ConnectResponse(ServerConnectResponse::Err {
                    kind,
                    message,
                })) => break Err(io::Error::new(error_kind(kind), message)),
                Err(_) if self.early.send_again() => {}
                Err(e) => break Err(e),
            }
        };
        let counters = self.metrics.counters();
        match result {
            Ok(()) => {
                self.response = None;
                self.early = Early::Done;
                counters.streams_opened.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                counters.streams_failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        Poll::Ready(result)
    }

    /// Does something with the sending half. If that fails because the server has
    /// rejected what was sent so far, does it again on the new stream.
    fn poll_early<R>(
        &mut self,
        cx: &mut Context<'_>,
        mut step: impl FnMut(&mut S, &mut Context<'_>) -> Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        loop {
            ready!(self.early.poll_ready(cx, Half::Write, &mut self.stream))?;
            match ready!(step(&mut self.stream, cx)) {
                Err(_) if self.early.send_again() => {}
                result => return Poll::Ready(result),
            }
        }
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
        if self.early.is_done() {
            return self.stream.poll_write_piece(cx, data);
        }
        let mut sent = data.clone();
        ready!(self.poll_early(cx, |stream, cx| stream.poll_write_piece(cx, data)))?;
        sent.truncate(sent.len() - data.len());
        self.early.sent(sent);
        Poll::Ready(Ok(()))
    }

    fn abort(&mut self) {
        self.early = Early::Done;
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
        if self.early.is_done() {
            return Pin::new(&mut self.stream).poll_write(cx, buf);
        }
        let written =
            ready!(self.poll_early(cx, |stream, cx| Pin::new(stream).poll_write(cx, buf)))?;
        self.early.sent(Bytes::copy_from_slice(&buf[..written]));
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_early(cx, |stream, cx| Pin::new(stream).poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_early(cx, |stream, cx| Pin::new(stream).poll_shutdown(cx)))?;
        self.early.completed();
        Poll::Ready(Ok(()))
    }
}
