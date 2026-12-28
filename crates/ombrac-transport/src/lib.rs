use std::future::Future;
use std::io::Result;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use auto_impl::auto_impl;
use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::io::poll_read_buf;

pub mod io;
#[cfg(feature = "quic")]
pub mod quic;
pub mod worker;

#[auto_impl(&, Arc, Box)]
pub trait Initiator: Send + Sync + 'static {
    type Connection: Connection;

    fn local_addr(&self) -> Result<SocketAddr>;
    fn rebind(&self) -> impl Future<Output = Result<()>> + Send;
    /// Connects to the server.
    ///
    /// The connection may be usable before the server has answered, see
    /// [`Connection::early_data_rejected`].
    fn connect(&self) -> impl Future<Output = Result<Self::Connection>> + Send;

    /// Whether [`connect`](Self::connect) fails if somebody else answers in place
    /// of the server. If not, that has to be found out on the connection, before
    /// it is trusted with anything.
    fn verifies_server(&self) -> bool {
        false
    }

    /// Closes all connections and waits until the peer has been told.
    fn close(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

#[auto_impl(&, Arc, Box)]
pub trait Acceptor: Send + Sync + 'static {
    type Connection: Connection;

    fn local_addr(&self) -> Result<SocketAddr>;
    fn accept(&self) -> impl Future<Output = Result<Self::Connection>> + Send;
}

/// A stream of a [`Connection`]
///
/// Data is usually kept in pieces that can be passed on without copying them.
/// The provided methods copy, and are enough for streams that can't do that.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + Sync {
    /// Takes received data, at most one piece per element of `pieces`
    ///
    /// Returns the number of pieces, which is 0 only at the end of the stream.
    fn poll_read_pieces(
        &mut self,
        cx: &mut Context<'_>,
        pieces: &mut [Bytes],
    ) -> Poll<Result<usize>> {
        let mut buf = BytesMut::with_capacity(16 * 1024);
        if ready!(poll_read_buf(Pin::new(self), cx, &mut buf))? == 0 {
            return Poll::Ready(Ok(0));
        }
        pieces[0] = buf.freeze();
        Poll::Ready(Ok(1))
    }

    /// Sends the first part of `data`, as much as there is room for, and
    /// removes it
    fn poll_write_piece(&mut self, cx: &mut Context<'_>, data: &mut Bytes) -> Poll<Result<()>> {
        let written = ready!(Pin::new(self).poll_write(cx, data))?;
        data.advance(written);
        Poll::Ready(Ok(()))
    }

    /// Ends both directions without completing them, so that the peer does not
    /// mistake what it received for everything
    fn abort(&mut self) {}
}

#[auto_impl(&, Arc, Box)]
pub trait Connection: Send + Sync + 'static {
    type Stream: Stream;
    fn id(&self) -> usize;
    fn close(&self, error_code: u32, reason: &[u8]);
    fn remote_address(&self) -> Result<SocketAddr>;

    /// A value that only the two ends of this connection know.
    ///
    /// It ties credentials to the connection: if they are relayed to another one,
    /// they do not match its value.
    fn binding(&self) -> Result<[u8; 32]>;

    /// Lifts the limits for somebody who has just connected, and may be anybody.
    ///
    /// To be called by a server when the client has authenticated. Before that,
    /// the transport may limit how many of these connections there are.
    fn trust_peer(&self) {}

    /// Whether the server may still not accept what is sent now.
    ///
    /// Once this is `false`, [`early_data_rejected`](Self::early_data_rejected)
    /// says whether it has.
    fn is_early(&self) -> bool {
        false
    }

    /// Whether the connection was closed because the server did not accept what
    /// was sent before it had answered.
    ///
    /// The server has seen nothing of it, and another attempt will not send
    /// anything that early.
    fn early_data_rejected(&self) -> bool {
        false
    }

    fn open_bidirectional(&self) -> impl Future<Output = Result<Self::Stream>> + Send;
    fn accept_bidirectional(&self) -> impl Future<Output = Result<Self::Stream>> + Send;

    #[cfg(feature = "datagram")]
    fn max_datagram_size(&self) -> Option<usize>;
    #[cfg(feature = "datagram")]
    fn send_datagram(&self, data: Bytes) -> impl Future<Output = Result<()>> + Send;
    #[cfg(feature = "datagram")]
    fn read_datagram(&self) -> impl Future<Output = Result<Bytes>> + Send;
}
