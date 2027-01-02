//! What one connection of an HTTP listener may hold while bytes arrive that no handler has seen yet:
//! unfinished headers and unfinished WebSocket messages.

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use fastmock_core::budget::{Budget, Client, Hold, Lane};
use hyper::body::Frame;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

tokio::task_local! {
    /// The connection a request came in on.
    pub static CONN: Arc<Conn>;
}

/// The budget share of the client whose request is handled now.
pub fn client(budget: &Budget) -> Client {
    CONN.try_with(|c| c.client.clone())
        .unwrap_or_else(|_| budget.unnamed(Lane::Http).clone())
}

/// The answer to a connection, or to unfinished headers, for which there is no room.
pub const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: 40\r\nretry-after: 1\r\nconnection: close\r\n\r\n{\"error\":\"server busy: try again later\"}";

/// Bytes a connection may have pending without being counted.
const FREE: usize = 8 * 1024;
/// Pending bytes are counted in steps of this size.
const STEP: usize = 16 * 1024;
/// The bytes after which hyper knows the protocol and applies its own timeouts.
const PREFACE: usize = 24;
/// What an HTTP/2 connection can hold: its flow control window.
const HTTP2_WINDOW: usize = 1024 * 1024;
/// Frame headers that come with a piece of an HTTP/2 body.
const FRAME_OVERHEAD: usize = 64;
/// Headers of a request on an HTTP/2 connection with other open requests.
const HTTP2_HEADERS: usize = 512;
/// How often and how long a connection waits for room before it is closed.
const RETRY: Duration = Duration::from_millis(50);
const RETRIES: u32 = 100;

/// A connection, shared by its stream and the requests on it.
#[derive(Debug)]
pub struct Conn {
    client: Client,
    /// The client, when the limits per address apply to it.
    address: Option<IpAddr>,
    /// Everything read so far is counted elsewhere or gone.
    taken: AtomicBool,
    /// Bytes of it that are.
    passed: AtomicUsize,
    /// Requests with a body that is not finished.
    bodies: AtomicUsize,
    /// The most that can be pending.
    most: AtomicUsize,
    session: AtomicBool,
    refused: AtomicBool,
}

impl Conn {
    pub fn new(client: Client, address: Option<IpAddr>, header_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            client,
            address,
            taken: AtomicBool::new(false),
            passed: AtomicUsize::new(0),
            bodies: AtomicUsize::new(0),
            most: AtomicUsize::new(header_bytes),
            session: AtomicBool::new(false),
            refused: AtomicBool::new(false),
        })
    }

    /// The budget share of the client address.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn address(&self) -> Option<IpAddr> {
        self.address
    }

    /// Everything read so far belongs to a request or message that is counted elsewhere.
    pub fn take(&self) {
        self.taken.store(true, Relaxed);
    }

    /// A request arrived; its body, if it has one, is counted by whoever reads it.
    pub fn request(self: &Arc<Self>, body: Body) -> Body {
        if self.bodies.load(Relaxed) == 0 {
            self.take();
        } else {
            self.passed.fetch_add(HTTP2_HEADERS, Relaxed);
        }
        if body.is_end_stream() {
            return body;
        }
        self.bodies.fetch_add(1, Relaxed);
        Body::new(Passing {
            inner: body,
            conn: self.clone(),
        })
    }

    /// The connection is a WebSocket now: up to `bytes` of an unfinished message may be pending.
    pub fn session(&self, bytes: usize) {
        self.most.store(bytes, Relaxed);
        self.session.store(true, Relaxed);
        self.take();
    }

    /// Reading stopped because there was no room for more.
    pub fn refused(&self) -> bool {
        self.refused.load(Relaxed)
    }
}

/// A request body that tells its connection what was read.
struct Passing {
    inner: Body,
    conn: Arc<Conn>,
}

impl Drop for Passing {
    fn drop(&mut self) {
        if self.conn.bodies.fetch_sub(1, Relaxed) == 1 {
            self.conn.take();
        }
    }
}

impl HttpBody for Passing {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(cx));
        if let Some(Ok(f)) = &frame
            && let Some(d) = f.data_ref()
        {
            self.conn
                .passed
                .fetch_add(d.len() + FRAME_OVERHEAD, Relaxed);
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// A stream that counts what it reads until somebody takes it over.
pub struct Metered<S> {
    inner: S,
    conn: Arc<Conn>,
    pending: usize,
    hold: Option<Hold>,
    /// Runs until the client has sent enough to tell its protocol.
    hello: Option<Pin<Box<Sleep>>>,
    /// Waiting for room, and how often it was tried.
    wait: Option<(Pin<Box<Sleep>>, u32)>,
    http2: bool,
}

impl<S> Metered<S> {
    pub fn new(inner: S, conn: Arc<Conn>, hello: Duration) -> Self {
        Self {
            inner,
            conn,
            pending: 0,
            hold: None,
            hello: Some(Box::pin(tokio::time::sleep(hello))),
            wait: None,
            http2: false,
        }
    }

    /// Updates what is pending and counts it; `false` when there is no room.
    fn count(&mut self) -> bool {
        if self.conn.taken.load(Relaxed) {
            self.conn.taken.store(false, Relaxed);
            self.conn.passed.store(0, Relaxed);
            self.pending = 0;
            self.hello = None;
        } else if self.conn.passed.load(Relaxed) > 0 {
            let passed = self.conn.passed.swap(0, Relaxed);
            self.pending = self.pending.saturating_sub(passed);
        }
        // The body of an HTTP/1.1 request is counted by its reader.
        if self.pending <= FREE || (!self.http2 && self.conn.bodies.load(Relaxed) > 0) {
            self.hold = None;
            return true;
        }
        let most = if self.http2 {
            HTTP2_WINDOW
        } else {
            self.conn.most.load(Relaxed)
        };
        let need = self.pending.next_multiple_of(STEP).min(most);
        let hold = self.hold.get_or_insert_with(|| self.conn.client.nothing());
        need == hold.bytes() || hold.try_set(need).is_ok()
    }

    fn poll_room(&mut self, cx: &mut Context<'_>) -> Poll<bool> {
        loop {
            if self.count() {
                self.wait = None;
                return Poll::Ready(true);
            }
            let (sleep, tries) = self
                .wait
                .get_or_insert_with(|| (Box::pin(tokio::time::sleep(RETRY)), 0));
            ready!(sleep.as_mut().poll(cx));
            *tries += 1;
            if *tries > RETRIES {
                return Poll::Ready(false);
            }
            sleep.as_mut().reset(tokio::time::Instant::now() + RETRY);
        }
    }
}

fn busy() -> std::io::Error {
    std::io::Error::other("server busy: too much data in flight")
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Metered<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.conn.refused() {
            return Poll::Ready(Err(busy()));
        }
        if !ready!(this.poll_room(cx)) {
            metrics::counter!("fastmock_requests_rejected_total", "reason" => "busy").increment(1);
            this.hold = None;
            this.conn.refused.store(true, Relaxed);
            if !this.http2 && !this.conn.session.load(Relaxed) {
                let _ = Pin::new(&mut this.inner).poll_write(cx, BUSY);
                let _ = Pin::new(&mut this.inner).poll_flush(cx);
            }
            return Poll::Ready(Err(busy()));
        }
        let before = buf.filled().len();
        let read = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Some(t) = &mut this.hello
            && read.is_pending()
            && t.as_mut().poll(cx).is_ready()
        {
            return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
        }
        ready!(read)?;
        let new = &buf.filled()[before..];
        if this.hello.is_some() {
            this.http2 |= this.pending == 0 && new.starts_with(b"PRI ");
            if this.pending + new.len() >= PREFACE {
                this.hello = None;
            }
        }
        this.pending = this.pending.saturating_add(new.len());
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastmock_core::budget::BudgetLimits;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn the_refusal_is_a_complete_answer() {
        let t = std::str::from_utf8(BUSY).unwrap();
        let (head, body) = t.split_once("\r\n\r\n").unwrap();
        assert!(head.contains(&format!("content-length: {}\r\n", body.len())));
        assert!(serde_json::from_str::<serde_json::Value>(body).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn pending_bytes_are_counted_until_they_are_taken_over() {
        let b = Budget::new(BudgetLimits::new(100 * 1024, 0));
        let conn = Conn::new(b.unnamed(Lane::Http).clone(), None, 64 * 1024);
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let mut s = Metered::new(server, conn.clone(), Duration::from_secs(5));
        let mut buf = vec![0u8; 40_000];
        client.write_all(&[b'a'; 30_000]).await.unwrap();
        s.read_exact(&mut buf[..30_000]).await.unwrap();
        assert!(s.count());
        assert_eq!(b.held(), 32 * 1024);
        conn.take();
        assert!(s.count());
        assert_eq!(b.held(), 0);
        let full = b.unnamed(Lane::Http).try_hold(60 * 1024).unwrap();
        client.write_all(&[b'a'; 40_001]).await.unwrap();
        s.read_exact(&mut buf[..40_000]).await.unwrap();
        assert!(s.read_u8().await.is_err() && conn.refused());
        let mut answer = vec![0u8; BUSY.len()];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, BUSY);
        drop(full);
        assert_eq!(b.held(), 0);
    }

    #[tokio::test]
    async fn bodies_are_left_to_their_reader() {
        let b = Budget::new(BudgetLimits::new(100 * 1024, 0));
        let conn = Conn::new(b.unnamed(Lane::Http).clone(), None, 64 * 1024);
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let mut s = Metered::new(server, conn.clone(), Duration::from_secs(5));
        let mut buf = vec![0u8; 40_000];
        let body = conn.request(Body::from("x"));
        client.write_all(&[b'a'; 30_000]).await.unwrap();
        s.read_exact(&mut buf[..30_000]).await.unwrap();
        assert!(s.count());
        assert_eq!(b.held(), 0);
        s.http2 = true;
        assert!(s.count());
        assert_eq!(b.held(), 32 * 1024);
        drop(body);
        assert!(s.count());
        assert_eq!(b.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_connections_time_out() {
        let b = Budget::new(BudgetLimits::new(1024, 0));
        let conn = Conn::new(b.unnamed(Lane::Http).clone(), None, 1024);
        let (_client, server) = tokio::io::duplex(64);
        let mut s = Metered::new(server, conn, Duration::from_secs(5));
        let e = s.read_u8().await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    }
}
