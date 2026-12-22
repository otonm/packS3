//! Ends transfers that hardly move (invariant I9), and connections properly.

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use hyper::body::Incoming;
use s3s::StdError;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, Waker, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep, sleep};
use tokio_rustls::server::TlsStream;

/// Bytes per second a client has to manage on average.
const MIN_RATE: usize = 1024;

/// Watches one direction of a transfer. The time runs only while waiting for the client.
struct Watch {
    timeout: Duration,
    /// Bytes that have to move within `timeout`.
    needed: usize,
    moved: usize,
    waiting: bool,
    sleep: Pin<Box<Sleep>>,
}

impl Watch {
    fn new(timeout: Duration) -> Self {
        let seconds = usize::try_from(timeout.as_secs()).unwrap_or(usize::MAX);
        Self {
            timeout,
            needed: seconds.saturating_mul(MIN_RATE),
            moved: 0,
            waiting: false,
            sleep: Box::pin(sleep(timeout)),
        }
    }

    fn moved(&mut self, bytes: usize) {
        self.moved = self.moved.saturating_add(bytes);
        if self.moved >= self.needed {
            self.restart();
        }
    }

    fn restart(&mut self) {
        self.moved = 0;
        self.waiting = false;
    }

    /// Call when nothing can move right now. Ready once that has lasted too long.
    fn poll_stalled(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        if !self.waiting {
            self.waiting = true;
            let now = Instant::now();
            let end = now.checked_add(self.timeout).unwrap_or(now);
            self.sleep.as_mut().reset(end);
        }
        ready!(self.sleep.as_mut().poll(cx));
        Poll::Ready(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client is too slow",
        ))
    }
}

/// The body of an upload.
pub(crate) struct Upload {
    body: Incoming,
    watch: Watch,
}

impl Upload {
    pub(crate) fn new(body: Incoming, timeout: Duration) -> Self {
        Self {
            body,
            watch: Watch::new(timeout),
        }
    }
}

impl Body for Upload {
    type Data = Bytes;
    type Error = StdError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, StdError>>> {
        match Pin::new(&mut self.body).poll_frame(cx) {
            Poll::Pending => self
                .watch
                .poll_stalled(cx)
                .map(|error| Some(Err(error.into()))),
            Poll::Ready(frame) => {
                if let Some(Ok(frame)) = &frame {
                    self.watch.moved(frame.data_ref().map_or(0, Bytes::len));
                }
                Poll::Ready(frame.map(|frame| frame.map_err(Into::into)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// A connection whose peer has to keep reading what is sent.
pub(crate) struct Connection {
    stream: TcpStream,
    watch: Watch,
}

impl Connection {
    pub(crate) fn new(stream: TcpStream, timeout: Duration) -> Self {
        Self {
            stream,
            watch: Watch::new(timeout),
        }
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.stream).poll_write(cx, buf) {
            Poll::Pending => self.watch.poll_stalled(cx).map(Err),
            Poll::Ready(result) => {
                if let Ok(len) = &result {
                    self.watch.moved(*len);
                }
                Poll::Ready(result)
            }
        }
    }

    /// TLS calls this once everything was written, so nothing is pending any more.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.watch.restart();
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Says goodbye when it is dropped. hyper just drops a connection that was idle for too long, and
/// a client could take that for an attack.
pub(crate) struct Polite(pub(crate) TlsStream<Connection>);

impl Drop for Polite {
    fn drop(&mut self) {
        // The message is so small that it does not have to wait. If it does, it is not sent.
        let mut cx = Context::from_waker(Waker::noop());
        let _ = Pin::new(&mut self.0).poll_shutdown(&mut cx);
    }
}

impl AsyncRead for Polite {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Polite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
