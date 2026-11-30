//! The web server. `bind` refuses what cannot be served and listens; `serve_on` serves. `deltabadger serve` binds
//! before it takes the install over, then runs `serve_on` beside the engine (`supervisor::serve`).
use super::{router_with, App, WebError};
use axum::body::Body;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::ServiceExt;

/// What the server allows a client that has not yet been routed.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long a client may take to send a request's head.
    pub header_read_timeout: Duration,
    /// How long a client may take to send a form's body, once its head is in.
    pub body_read_timeout: Duration,
    /// How long a write may wait for the kernel to accept any of it. A client that asks for a large
    /// answer and stops reading is closed then, and its place is free; so is one that reads on, but
    /// less than a socket buffer's worth in this time (see `Counted`).
    pub write_stall_timeout: Duration,
    /// Connections open at once, WebSockets included.
    pub max_connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { header_read_timeout: Duration::from_secs(10), body_read_timeout: super::BODY_READ_TIMEOUT, write_stall_timeout: Duration::from_secs(30), max_connections: 1024 }
    }
}

static BINDING: std::sync::OnceLock<std::net::IpAddr> = std::sync::OnceLock::new();

/// `serve`'s `BINDING`, set once at start: the address the app, the refusal page and the starting page listen on. The
/// desktop sets 127.0.0.1, as 2.x passed `-b 127.0.0.1` to its server (PLAN-B6 §1.3); unset, 0.0.0.0 (Docker, Umbrel).
pub fn set_binding(ip: std::net::IpAddr) { let _ = BINDING.set(ip); }

pub fn binding() -> std::net::IpAddr { BINDING.get().copied().unwrap_or(std::net::Ipv4Addr::UNSPECIFIED.into()) }

/// Binds `port` at `binding()`. Nothing is served until `serve_on`: connections wait in the backlog meanwhile, while
/// `deltabadger serve` takes the install over. An install with no admin user yet is served too: every page then
/// sends the browser to /setup, which creates it (web::setup).
pub async fn bind(_app: &App, port: u16) -> Result<TcpListener, WebError> {
    let listener = TcpListener::bind(SocketAddr::from((binding(), port))).await
        .map_err(|e| WebError::Config(format!("cannot listen on port {port}: {e}")))?;
    Ok(listener)
}

/// A connection that holds one of the server's places for as long as it is open. The place is part
/// of the stream, so it also stays taken after an upgrade: a WebSocket on /cable is still a connection.
///
/// It also watches its own writes. A write the socket takes nothing of starts a clock; a write it
/// takes any part of stops it; a write still waiting when the clock runs out fails, which ends the
/// connection and gives the place back. A connection with no write waiting has no clock: an idle
/// keep-alive connection and a quiet WebSocket are not touched.
///
/// What the clock measures is the local write, not the reader. Nothing else writes to this socket,
/// so while the clock runs the kernel has accepted nothing more for it: its send buffer has stayed
/// full. The kernel accepts more only when the peer has acknowledged enough to free a share of that
/// buffer, and a peer acknowledges in steps of its own (a receive window opens by segments, not by
/// bytes). So a client that stopped reading is closed, and so is one that still reads but drains
/// less than those steps within the timeout: a byte now and then is not progress here. A reader
/// that takes a socket buffer's worth in the timeout, however slowly, is served to the end.
struct Counted {
    stream: TcpStream,
    _place: OwnedSemaphorePermit,
    write_stall_timeout: Duration,
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Counted {
    fn watched<T>(&mut self, cx: &mut Context<'_>, written: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        let timeout = self.write_stall_timeout;
        let clock = self.stalled.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        match clock.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "no part of a write was accepted in time"))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Counted {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Counted {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watched(cx, written)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watched(cx, written)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// Serves `app` on `listener` until the process is stopped. This is hyper's HTTP/1 connection, run
/// here instead of through `axum::serve`, which offers none of the three limits:
/// - a client has `header_read_timeout` to send a request's head, or the connection is closed
///   (hyper's `http1::Builder::header_read_timeout`). There is no deadline on a whole request: a
///   WebSocket on /cable stays open for as long as its page does;
/// - a write of which the kernel accepts nothing for `write_stall_timeout` ends the connection
///   (`Counted`): a client that stopped reading, or reads less than a socket buffer's worth in that
///   time. A slower reader than that would need hours for one page's script. /cable has its own,
///   shorter deadline for each message (`cable::SEND_DEADLINE`), so there this is the second line;
/// - at most `max_connections` connections are open. One more is not accepted until a place is
///   free: it waits in the listener's backlog.
///
/// Every request carries its peer's address (`ConnectInfo`), which the rate limiter keys on.
pub async fn serve_on(listener: TcpListener, app: App, limits: Limits) -> Result<(), WebError> {
    // The import toast follows the runner (web::sync_status), with the app as served.
    if let Ok(wakers) = app.job_wakers() { let watched = app.clone(); wakers.on_change(move |job, scope| super::sync_status::watch(&watched, job, scope)); }
    let router = router_with(app, limits.body_read_timeout);
    let places = Arc::new(Semaphore::new(limits.max_connections));
    // Dropped with this future (`supervisor::serve` drops it when the engine returns): every open connection then
    // answers the request in hand and closes, so no keep-alive connection serves without an engine.
    let (closing, _) = tokio::sync::watch::channel(());
    loop {
        let place = places.clone().acquire_owned().await.map_err(|e| WebError::Config(format!("the server stopped: {e}")))?;
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file descriptors, or the client was gone already: neither ends the server.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let router = router.clone();
        // Admission: a request dispatched once the server is closed (`closing` dropped: the engine returned) is
        // answered 503 without reaching the app; a request dispatched before finishes normally. An upgraded /cable
        // WebSocket has left the hyper connection, so neither this gate nor the close below reaches it: it lives until
        // the runtime's 5 s shutdown (`main.rs`), and only pushes to the page meanwhile.
        let gate = closing.subscribe();
        let mut closed = gate.clone();
        let service = service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            let (router, shut) = (router.clone(), gate.has_changed().is_err()); // Err: the sender is gone
            async move {
                if shut {
                    let mut stopped = axum::response::Response::new(Body::from("Service Unavailable"));
                    *stopped.status_mut() = axum::http::StatusCode::SERVICE_UNAVAILABLE;
                    stopped.headers_mut().insert(axum::http::header::CONNECTION, axum::http::HeaderValue::from_static("close"));
                    return Ok(stopped);
                }
                router.oneshot(request.map(Body::new)).await
            }
        });
        tokio::spawn(async move {
            let io = TokioIo::new(Counted { stream, _place: place, write_stall_timeout: limits.write_stall_timeout, stalled: None });
            // An error here is one client's broken connection; there is nobody to tell.
            let connection = http1::Builder::new().timer(TokioTimer::new()).header_read_timeout(limits.header_read_timeout)
                .serve_connection(io, service).with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => {}
                _ = closed.changed() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
        });
    }
}
