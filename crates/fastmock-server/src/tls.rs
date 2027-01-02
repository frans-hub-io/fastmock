use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;

use fastmock_core::budget::{Budget, Lane};

use crate::config::TlsSettings;
use crate::conn::{BUSY, CONN, Conn, Metered};
use crate::limits::{ConnectionLimits, Limits, REFUSAL_LINGER, Refused};

pub const CLIENT_CERT_HEADER: &str = "x-fastmock-client-cert-sha256";

#[derive(Clone, Debug)]
pub struct ClientCert(pub String);

/// The rustls configuration of the listeners (`FASTMOCK_TLS_*`): ring, TLS 1.2 and 1.3, ALPN h2 and
/// http/1.1, optional client certificates; built by the platform crate `franshub-http`.
pub fn server_config(s: &TlsSettings) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    franshub_http::server_config(&franshub_http::TlsFiles {
        cert_file: s.cert_file.clone(),
        key_file: s.key_file.clone(),
        client_ca_file: s.client_ca_file.clone(),
        client_auth_required: s.client_auth_required,
    })
}

async fn connection<I>(
    io: I,
    router: Router,
    fingerprint: Option<String>,
    builder: Builder<TokioExecutor>,
    watcher: hyper_util::server::graceful::Watcher,
    peer: std::net::SocketAddr,
    conn: Option<Arc<Conn>>,
) where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let slot = crate::dataplane::FaultSlot::default();
    let armed = slot.clone();
    let svc = tower::service_fn(move |mut req: hyper::Request<Incoming>| {
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        if let Some(fp) = &fingerprint {
            req.extensions_mut().insert(ClientCert(fp.clone()));
        }
        let h1 = req.version() < hyper::Version::HTTP_2;
        let armed = armed.clone();
        let conn = conn.clone();
        let req = req.map(Body::new);
        let req = match &conn {
            Some(c) => req.map(|b| c.request(b)),
            None => req,
        };
        let fut = router.clone().oneshot(req);
        async move {
            let resp = match conn {
                Some(c) => CONN.scope(c, fut).await,
                None => fut.await,
            };
            let resp = match resp {
                Ok(r) => r,
                Err(e) => match e {},
            };
            if h1 {
                armed.arm_from(&resp);
            } else if resp
                .extensions()
                .get::<crate::dataplane::AbortStream>()
                .is_some()
            {
                return Err(std::io::Error::other("fault: stream reset"));
            }
            Ok::<_, std::io::Error>(resp)
        }
    });
    let io = crate::dataplane::FaultIo::new(io, slot);
    let conn = builder
        .serve_connection_with_upgrades(io, TowerToHyperService::new(svc))
        .into_owned();
    if let Err(e) = watcher.watch(conn).await {
        tracing::debug!(%peer, error = %e, "connection closed with error");
    }
}

async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await.map(|_| ());
}

/// Default of `FASTMOCK_HTTP2_MAX_CONCURRENT_STREAMS`, the same as hyper's.
pub const DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS: u32 = 200;

pub async fn serve(
    listener: TcpListener,
    router: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: watch::Receiver<bool>,
    header_read_timeout: Duration,
    drain: Duration,
) {
    serve_with_streams(
        listener,
        router,
        tls,
        shutdown,
        header_read_timeout,
        drain,
        DEFAULT_HTTP2_MAX_CONCURRENT_STREAMS,
    )
    .await
}

/// [`serve`] with an explicit limit of concurrent HTTP/2 streams per connection.
pub async fn serve_with_streams(
    listener: TcpListener,
    router: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    shutdown: watch::Receiver<bool>,
    header_read_timeout: Duration,
    drain: Duration,
    max_concurrent_streams: u32,
) {
    let opts = ListenOptions {
        header_read_timeout,
        drain,
        max_concurrent_streams,
        bounds: None,
    };
    serve_with(listener, router, tls, shutdown, opts).await
}

/// How a listener serves its connections.
pub struct ListenOptions {
    pub header_read_timeout: Duration,
    pub drain: Duration,
    /// Concurrent HTTP/2 streams per connection.
    pub max_concurrent_streams: u32,
    /// Limits of connections and of what they hold; `None` for none.
    pub bounds: Option<Bounds>,
}

/// The limits of a listener.
pub struct Bounds {
    pub connections: Arc<ConnectionLimits>,
    pub budget: Budget,
    pub limits: Limits,
}

/// How often an idle HTTP/2 connection is checked, and how long it may take to answer.
const HTTP2_PING: Duration = Duration::from_secs(30);
/// Refused connections that are told so at the same time; further ones are just closed.
const REFUSALS: usize = 64;

/// Tells a plain HTTP client that there is no room, then closes.
async fn refuse(mut stream: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _ = tokio::time::timeout(REFUSAL_LINGER, async {
        stream.write_all(BUSY).await?;
        stream.shutdown().await?;
        // Closing with unread bytes would reset the connection before the answer is read.
        let mut buf = [0u8; 4096];
        while stream.read(&mut buf).await? > 0 {}
        std::io::Result::Ok(())
    })
    .await;
}

pub async fn serve_with(
    listener: TcpListener,
    router: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    mut shutdown: watch::Receiver<bool>,
    opts: ListenOptions,
) {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let graceful = hyper_util::server::graceful::GracefulShutdown::new();
    let refusals = Arc::new(tokio::sync::Semaphore::new(REFUSALS));
    let hello = opts.header_read_timeout;
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(opts.header_read_timeout);
    if let Some(b) = &opts.bounds {
        builder.http1().max_buf_size(b.limits.header_bytes);
    }
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(HTTP2_PING)
        .keep_alive_timeout(HTTP2_PING)
        .max_concurrent_streams(opts.max_concurrent_streams);
    loop {
        let (stream, peer) = tokio::select! {
            _ = stopped(&mut shutdown) => break,
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(e) => {
                    metrics::counter!("fastmock_accept_errors_total").increment(1);
                    tracing::warn!(error = %e, "accept failed; pausing");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            },
        };
        let (slot, conn) = match &opts.bounds {
            None => (None, None),
            Some(b) => match b.connections.acquire(peer.ip()) {
                Ok(slot) => {
                    let ip = Some(peer.ip()).filter(|ip| b.limits.per_address(*ip));
                    let client = match ip {
                        Some(ip) => b.budget.client(Lane::Http, ip),
                        None => b.budget.unnamed(Lane::Http).clone(),
                    };
                    (
                        Some(slot),
                        Some(Conn::new(client, ip, b.limits.header_bytes)),
                    )
                }
                Err(r) => {
                    let reason = match r {
                        Refused::Global => "connections",
                        Refused::PerIp => "connections_per_ip",
                    };
                    metrics::counter!("fastmock_connections_refused_total", "reason" => reason)
                        .increment(1);
                    tracing::debug!(%peer, reason, "connection refused: limit reached");
                    if acceptor.is_none()
                        && let Ok(turn) = refusals.clone().try_acquire_owned()
                    {
                        tokio::spawn(async move {
                            let _turn = turn;
                            refuse(stream).await;
                        });
                    }
                    continue;
                }
            },
        };
        let router = router.clone();
        let builder = builder.clone();
        let watcher = graceful.watcher();
        match acceptor.clone() {
            None => {
                tokio::spawn(async move {
                    let _slot = slot;
                    match conn {
                        None => {
                            let io = TokioIo::new(stream);
                            connection(io, router, None, builder, watcher, peer, None).await
                        }
                        Some(c) => {
                            let io = TokioIo::new(Metered::new(stream, c.clone(), hello));
                            connection(io, router, None, builder, watcher, peer, Some(c)).await
                        }
                    }
                });
            }
            Some(acceptor) => {
                tokio::spawn(async move {
                    let _slot = slot;
                    let tls = match tokio::time::timeout(
                        Duration::from_secs(10),
                        acceptor.accept(stream),
                    )
                    .await
                    {
                        Ok(Ok(t)) => t,
                        Ok(Err(e)) => {
                            metrics::counter!("fastmock_tls_handshake_failures_total").increment(1);
                            tracing::debug!(%peer, error = %e, "TLS handshake failed");
                            return;
                        }
                        Err(_) => {
                            metrics::counter!("fastmock_tls_handshake_failures_total").increment(1);
                            return;
                        }
                    };
                    let fingerprint = tls
                        .get_ref()
                        .1
                        .peer_certificates()
                        .and_then(|c| c.first())
                        .map(|c| hex::encode(Sha256::digest(c.as_ref())));
                    match conn {
                        None => {
                            let io = TokioIo::new(tls);
                            connection(io, router, fingerprint, builder, watcher, peer, None).await
                        }
                        Some(c) => {
                            let io = TokioIo::new(Metered::new(tls, c.clone(), hello));
                            connection(io, router, fingerprint, builder, watcher, peer, Some(c))
                                .await
                        }
                    }
                });
            }
        }
    }
    drop(listener);
    if tokio::time::timeout(opts.drain, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("open connections did not finish within the drain period");
    }
}
