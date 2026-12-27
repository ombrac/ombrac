use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use ombrac_quic::{RecvStream, SendStream, VarInt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Tells the peer that a stream ended early. 0 stands for a regular end, see
/// [`is_clean_stream_close`](crate::io::is_clean_stream_close).
const ABORTED: VarInt = VarInt::from_u32(1);

pub struct Stream(pub(crate) SendStream, pub(crate) RecvStream);

impl crate::Stream for Stream {
    fn poll_read_pieces(
        &mut self,
        cx: &mut Context<'_>,
        pieces: &mut [Bytes],
    ) -> Poll<io::Result<usize>> {
        let pieces = ready!(self.1.poll_read_chunks(cx, pieces))?;
        Poll::Ready(Ok(pieces.unwrap_or(0)))
    }

    fn poll_write_piece(&mut self, cx: &mut Context<'_>, data: &mut Bytes) -> Poll<io::Result<()>> {
        ready!(self.0.poll_write_chunks(cx, std::slice::from_mut(data)))?;
        Poll::Ready(Ok(()))
    }

    fn abort(&mut self) {
        // Both fail if the direction has ended already
        let _ = self.0.reset(ABORTED);
        let _ = self.1.stop(ABORTED);
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().1), cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().0), cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().0), cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().0), cx)
    }
}
