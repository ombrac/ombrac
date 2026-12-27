use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker, ready};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::task::AtomicWaker;

/// How much of a stream is kept to be sent again. The server takes no more than
/// this from all streams together before it knows the client.
const LIMIT: usize = 1024 * 1024;

/// How to repeat a request that was sent before the server had answered.
pub(super) trait Request<S>: Send + Sync {
    fn state(&self) -> RequestState;

    /// Opens another stream, and sends the request and the data on it.
    fn send_again(&self, data: Data) -> BoxFuture<'static, io::Result<S>>;
}

pub(super) enum RequestState {
    /// The server has not answered yet.
    Undecided,
    /// The server has thrown away everything that was sent on the connection.
    Rejected,
    /// The server has accepted the connection, or it was lost.
    Decided,
}

/// What an application has written to a stream.
#[derive(Default)]
pub(super) struct Data {
    pub(super) pieces: Vec<Bytes>,
    length: usize,
    /// Whether nothing follows
    pub(super) is_complete: bool,
}

/// Sends the data of a stream again if the server rejects 0-RTT.
///
/// The server does that when it does not know the session any more, for instance
/// after a restart. The application should not notice.
pub(super) enum Early<S> {
    /// The server may still reject the data.
    Undecided {
        request: Box<dyn Request<S>>,
        data: Data,
    },
    SendingAgain {
        // Never locked, only there because a stream has to be `Sync`.
        stream: Mutex<BoxFuture<'static, io::Result<S>>>,
        wakers: Arc<Wakers>,
    },
    /// Nothing will be sent again.
    Done,
}

/// The two halves of a stream may belong to different tasks.
#[derive(Clone, Copy)]
pub(super) enum Half {
    Read,
    Write,
}

#[derive(Default)]
pub(super) struct Wakers {
    read: AtomicWaker,
    write: AtomicWaker,
}

impl Wake for Wakers {
    fn wake(self: Arc<Self>) {
        self.read.wake();
        self.write.wake();
    }
}

impl<S> Early<S> {
    pub(super) fn new(request: impl Request<S> + 'static) -> Self {
        match request.state() {
            RequestState::Decided => Self::Done,
            RequestState::Undecided | RequestState::Rejected => Self::Undecided {
                request: Box::new(request),
                data: Data::default(),
            },
        }
    }

    pub(super) fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }

    /// Notes that data was sent.
    pub(super) fn sent(&mut self, piece: Bytes) {
        let Self::Undecided { request, data } = self else {
            return;
        };
        data.length += piece.len();
        if data.length > LIMIT || matches!(request.state(), RequestState::Decided) {
            *self = Self::Done;
        } else {
            data.pieces.push(piece);
        }
    }

    /// Notes that no more data will be sent.
    pub(super) fn completed(&mut self) {
        if let Self::Undecided { data, .. } = self {
            data.is_complete = true;
        }
    }

    /// Starts to send everything again, if the server has rejected it.
    ///
    /// Returns whether it did. To be called after the stream has failed.
    pub(super) fn send_again(&mut self) -> bool {
        let Self::Undecided { request, data } = self else {
            return false;
        };
        if !matches!(request.state(), RequestState::Rejected) {
            return false;
        }
        *self = Self::SendingAgain {
            stream: Mutex::new(request.send_again(std::mem::take(data))),
            wakers: Default::default(),
        };
        true
    }

    /// Waits until everything was sent again, if necessary, and replaces the stream.
    pub(super) fn poll_ready(
        &mut self,
        cx: &mut Context<'_>,
        half: Half,
        stream: &mut S,
    ) -> Poll<io::Result<()>> {
        let Self::SendingAgain {
            stream: new_stream,
            wakers,
        } = self
        else {
            return Poll::Ready(Ok(()));
        };
        match half {
            Half::Read => wakers.read.register(cx.waker()),
            Half::Write => wakers.write.register(cx.waker()),
        }
        let waker = Waker::from(wakers.clone());
        let new_stream = new_stream.get_mut().unwrap_or_else(PoisonError::into_inner);
        let result = ready!(Pin::new(new_stream).poll(&mut Context::from_waker(&waker)));

        // The other half may be waiting too.
        waker.wake();
        *self = Self::Done;
        *stream = result?;
        Poll::Ready(Ok(()))
    }
}
