use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Utc;
use fastmock_core::plugin::{HOPS, SPACE, TRACEPARENT};
use fastmock_core::{
    CapturedRequest, Correlation, Fault, FaultOrigin, InjectedFault, InjectedFaultKind,
    JournalEntry,
};
use futures::{StreamExt, stream};
use serde_json::json;
use tracing::Instrument;
use uuid::Uuid;

use crate::state::AppState;
use crate::telemetry;

#[derive(Clone, Debug)]
pub struct StubHit {
    pub id: Uuid,
    pub name: Option<String>,
    pub space: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Unmatched;

#[derive(Clone, Copy, Debug)]
struct ResetMarker;

pub const TRACE_HEADER: &str = "x-fastmock-trace-id";
const MAX_JOURNAL_RESPONSE: usize = 16 * 1024 * 1024;

fn status_class(s: u16) -> &'static str {
    match s {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        _ => "5xx",
    }
}

/// Longest wait for the whole request body once the headers have arrived.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Budget permits (KiB) for a body of `len` bytes: three copies of it while the request is handled,
/// at least one permit and at most the whole budget.
fn permits_for(len: usize, inflight: usize) -> u32 {
    (len.saturating_mul(3) / 1024).clamp(1, (inflight / 1024).max(1)) as u32
}

enum BodyError {
    TooLarge,
    Busy,
}

/// Reads a request body of at most `FASTMOCK_MAX_BODY_BYTES`. A body whose length was not known in
/// advance (chunked, or HTTP/2 without `content-length`) charges the in-flight budget as it arrives,
/// so requests without a body never hold a share of it.
async fn read_body(
    app: &AppState,
    mut body: Body,
    mut held: Option<&mut tokio::sync::OwnedSemaphorePermit>,
) -> Result<Bytes, BodyError> {
    use http_body_util::BodyExt;
    let max = app.cfg.max_body_bytes;
    let mut buf = bytes::BytesMut::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return Err(BodyError::TooLarge);
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if buf.len() + data.len() > max {
            return Err(BodyError::TooLarge);
        }
        buf.extend_from_slice(&data);
        if let Some(p) = held.as_deref_mut() {
            let need = permits_for(buf.len(), app.cfg.max_inflight_body_bytes) as usize;
            if need > p.num_permits() {
                let more = tokio::time::timeout(
                    Duration::from_secs(10),
                    app.body_budget
                        .clone()
                        .acquire_many_owned((need - p.num_permits()) as u32),
                )
                .await;
                match more {
                    Ok(Ok(m)) => p.merge(m),
                    _ => return Err(BodyError::Busy),
                }
            }
        }
    }
    Ok(buf.freeze())
}

pub async fn data_plane_middleware(
    State(app): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let (mut parts, body) = req.into_parts();
    parts.headers.remove(crate::tls::CLIENT_CERT_HEADER);
    if app.oidc.is_some() {
        crate::oidc::strip_admin_cookies(&mut parts.headers);
    }
    if let Some(c) = parts.extensions.get::<crate::tls::ClientCert>()
        && let Ok(v) = HeaderValue::from_str(&c.0)
    {
        parts
            .headers
            .insert(HeaderName::from_static(crate::tls::CLIENT_CERT_HEADER), v);
    }
    let source = app.source_for(parts.uri.path());
    let grpc = source == fastmock_core::engine::STUB_SOURCE && crate::grpc::is_grpc(&parts.headers);
    let declared = parts
        .headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if !grpc && declared.is_some_and(|n| n > app.cfg.max_body_bytes) {
        metrics::counter!("fastmock_requests_rejected_total", "reason" => "body_too_large")
            .increment(1);
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(json!({"error": "request body too large"})),
        )
            .into_response();
    }
    let exact = axum::body::HttpBody::size_hint(&body).exact();
    let reserve = declared
        .or(exact.map(|n| n as usize))
        .unwrap_or(0)
        .min(app.cfg.max_body_bytes);
    let permits = permits_for(reserve, app.cfg.max_inflight_body_bytes);
    let budget = if grpc {
        None
    } else {
        Some(
            tokio::time::timeout(
                Duration::from_secs(10),
                app.body_budget.clone().acquire_many_owned(permits),
            )
            .await,
        )
    };
    let mut held = match budget {
        None => None,
        Some(Ok(Ok(p))) => Some(p),
        _ => {
            metrics::counter!("fastmock_requests_rejected_total", "reason" => "busy").increment(1);
            let mut r = (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"error": "server busy: too many large requests in flight"})),
            )
                .into_response();
            r.headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
            return r;
        }
    };
    let (bytes, grpc_body) = match grpc {
        true => (Bytes::new(), Some(body)),
        false => {
            match tokio::time::timeout(BODY_READ_TIMEOUT, read_body(&app, body, held.as_mut()))
                .await
            {
                Err(_) => {
                    metrics::counter!("fastmock_requests_rejected_total", "reason" => "body_timeout")
                    .increment(1);
                    return (
                        StatusCode::REQUEST_TIMEOUT,
                        axum::Json(json!({"error": "request body not received in time"})),
                    )
                        .into_response();
                }
                Ok(Ok(b)) => (b, None),
                Ok(Err(BodyError::Busy)) => {
                    metrics::counter!("fastmock_requests_rejected_total", "reason" => "busy")
                        .increment(1);
                    let mut r = (
                        StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(
                            json!({"error": "server busy: too many large requests in flight"}),
                        ),
                    )
                        .into_response();
                    r.headers_mut()
                        .insert("retry-after", HeaderValue::from_static("1"));
                    return r;
                }
                Ok(Err(BodyError::TooLarge)) => {
                    metrics::counter!("fastmock_requests_rejected_total", "reason" => "body_too_large")
                    .increment(1);
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        axum::Json(json!({"error": "request body too large"})),
                    )
                        .into_response();
                }
            }
        }
    };
    let incoming_tp = parts
        .headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let span = tracing::info_span!(
        "fastmock.request",
        otel.name = %format!("{} {}", parts.method, source),
        otel.kind = "server",
        http.request.method = %parts.method,
        url.path = %app.redactor.path(parts.uri.path()),
        fastmock.source = %source,
        http.response.status_code = tracing::field::Empty,
        fastmock.stub_id = tracing::field::Empty,
        trace_id = tracing::field::Empty,
    );
    telemetry::attach_parent(&span, &parts.headers);
    let ids = telemetry::ids_for(&span, incoming_tp.as_deref());
    span.record("trace_id", ids.trace_id.as_str());
    let journal_headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let method = parts.method.to_string();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or("").to_string();
    let content_type = parts
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let chaos = crate::extras::chaos(&app, &source, parts.method.as_str(), parts.uri.path()).await;
    let req = Request::from_parts(
        parts,
        match grpc_body {
            Some(b) => b,
            None => Body::from(bytes.clone()),
        },
    );
    let tp = Some(ids.traceparent());
    let (host, port) = match req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
    {
        Some(h) => {
            let (h, p) = fastmock_core::request::split_host_port(h);
            (Some(h), p)
        }
        None => (None, None),
    };
    let space = app.engine.owner(req.uri().path(), host.as_deref(), port);
    let hops = crate::grpc_proxy::hops(req.headers());
    let mut chaos_rule = None;
    let mut chaos_fault = None;
    let mut resp = match chaos {
        crate::extras::ChaosOutcome::Respond(r, id) => {
            chaos_rule = Some(id);
            r
        }
        crate::extras::ChaosOutcome::Delay(d, id) => {
            chaos_rule = Some(id);
            if !d.is_zero() {
                chaos_fault = Some(InjectedFault {
                    rule: chaos_rule.clone(),
                    ..InjectedFault::delay(d.as_millis() as u64, FaultOrigin::Chaos)
                });
            }
            tokio::time::sleep(d).await;
            SPACE
                .scope(
                    space,
                    HOPS.scope(
                        hops,
                        TRACEPARENT.scope(tp, next.run(req).instrument(span.clone())),
                    ),
                )
                .await
        }
        crate::extras::ChaosOutcome::None => {
            SPACE
                .scope(
                    space,
                    HOPS.scope(
                        hops,
                        TRACEPARENT.scope(tp, next.run(req).instrument(span.clone())),
                    ),
                )
                .await
        }
    };
    if let Some(rule) = &chaos_rule
        && let Ok(v) = HeaderValue::from_str(rule)
    {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-fastmock-chaos"), v);
    }
    if app.oidc.is_some() {
        crate::oidc::strip_admin_set_cookies(resp.headers_mut());
    }
    let status = resp.status().as_u16();
    span.record("http.response.status_code", status);
    let stub = resp.extensions().get::<StubHit>().cloned();
    let mail_space = resp
        .extensions()
        .get::<crate::mail_providers::JournalSpace>()
        .and_then(|s| s.0.clone());
    if let Some(s) = &stub {
        span.record("fastmock.stub_id", s.id.to_string().as_str());
    }
    let injected = InjectedFault::merge(
        chaos_fault,
        resp.extensions().get::<InjectedFault>().cloned(),
    );
    let matched = resp.extensions().get::<Unmatched>().is_none();
    let correlation = resp.extensions().get::<Correlation>().map(|c| c.0.clone());
    let reset = resp.extensions().get::<ResetMarker>().is_some()
        || resp
            .extensions()
            .get::<crate::extras::Streaming>()
            .is_some();
    let grpc_log = resp
        .extensions()
        .get::<crate::grpc_call::GrpcCallLog>()
        .cloned();
    let skip_journal = resp
        .extensions()
        .get::<crate::grpc_call::SkipJournal>()
        .is_some();
    if let Ok(v) = HeaderValue::from_str(&ids.trace_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static(TRACE_HEADER), v);
    }
    let exact = axum::body::HttpBody::size_hint(resp.body()).exact();
    let (resp, response_body) = if reset
        || !app.cfg.journal_enabled
        || !exact.is_some_and(|n| n as usize <= MAX_JOURNAL_RESPONSE)
    {
        (resp, Bytes::new())
    } else {
        let (rparts, rbody) = resp.into_parts();
        let rewrap = |b: Body| match rparts.extensions.get::<crate::proxy::BodyPermit>() {
            Some(p) => p.clone().wrap(b),
            None => b,
        };
        match to_bytes(rbody, MAX_JOURNAL_RESPONSE).await {
            Ok(b) => {
                let body = rewrap(Body::from(b.clone()));
                (Response::from_parts(rparts, body), b)
            }
            Err(e) => {
                tracing::warn!(error = %e, "reading the response for the journal failed");
                (Response::from_parts(rparts, Body::empty()), Bytes::new())
            }
        }
    };
    let elapsed = start.elapsed();
    let labels = [
        ("source", source.clone()),
        ("matched", matched.to_string()),
        ("status_class", status_class(status).to_string()),
    ];
    metrics::counter!("fastmock_requests_total", &labels).increment(1);
    metrics::histogram!("fastmock_request_duration_seconds", "source" => source.clone())
        .record(elapsed.as_secs_f64());
    if !matched {
        metrics::counter!("fastmock_unmatched_requests_total", "source" => source.clone())
            .increment(1);
    }
    if let Some(s) = &stub {
        let label = s.name.clone().unwrap_or_else(|| s.id.to_string());
        metrics::counter!(
            "fastmock_stub_hits_total",
            app.engine.metric_label("stub", &label)
        )
        .increment(1);
    }
    if !app.cfg.journal_enabled || skip_journal {
        return resp;
    }
    if let Some(log) = grpc_log {
        let entry = JournalEntry {
            id: 0,
            at: Utc::now(),
            source,
            method,
            path: app.redactor.path(&path),
            query: app.redactor.query(&raw_query),
            headers: app.redactor.headers(
                journal_headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            ),
            body: String::new(),
            status,
            response_body: String::new(),
            stub_id: stub.as_ref().map(|s| s.id),
            space: stub.and_then(|s| s.space).or(mail_space),
            correlation,
            matched,
            duration_ms: 0,
            trace_id: Some(ids.trace_id),
            grpc: None,
            fault: injected,
        };
        tokio::spawn(finish_grpc_journal(app.clone(), log, entry, start));
        return resp;
    }
    let slot = if app.cfg.journal_enabled {
        match app.journal_tx.clone().try_reserve_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                metrics::counter!("fastmock_journal_dropped_total").increment(1);
                None
            }
        }
    } else {
        None
    };
    if let Some(slot) = slot {
        let r = &app.redactor;
        let resp_ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok());
        let entry = JournalEntry {
            id: 0,
            at: Utc::now(),
            source,
            method,
            path: r.path(&path),
            query: r.query(&raw_query),
            headers: r.headers(
                journal_headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            ),
            body: r.body(&bytes, content_type.as_deref(), app.cfg.journal_max_body),
            status,
            response_body: r.body(&response_body, resp_ct, app.cfg.journal_max_body),
            stub_id: stub.as_ref().map(|s| s.id),
            space: stub.and_then(|s| s.space).or(mail_space),
            correlation,
            matched,
            duration_ms: elapsed.as_millis() as u64,
            trace_id: Some(ids.trace_id),
            grpc: None,
            fault: injected,
        };
        slot.send(entry);
    }
    resp
}

/// Writes the journal entry of a gRPC call once the call is over: the request and response messages as
/// JSON and the final status.
async fn finish_grpc_journal(
    app: AppState,
    log: crate::grpc_call::GrpcCallLog,
    mut entry: JournalEntry,
    start: Instant,
) {
    log.0.finished().await;
    let (body, response_body, info, injected) = log
        .0
        .with(|r| (r.body(), r.response_body(), r.info(), r.injected.clone()));
    let r = &app.redactor;
    entry.body = r.body(
        body.as_bytes(),
        Some("application/json"),
        app.cfg.journal_max_body,
    );
    entry.response_body = r.body(
        response_body.as_bytes(),
        Some("application/json"),
        app.cfg.journal_max_body,
    );
    entry.grpc = Some(fastmock_core::model::GrpcCallInfo {
        message: info.message.as_deref().map(|m| r.mask_text(&r.scrub(m))),
        ..info
    });
    entry.fault = InjectedFault::merge(entry.fault.take(), injected);
    entry.duration_ms = start.elapsed().as_millis() as u64;
    match app.journal_tx.clone().try_reserve_owned() {
        Ok(slot) => {
            slot.send(entry);
        }
        Err(_) => metrics::counter!("fastmock_journal_dropped_total").increment(1),
    }
}

#[derive(Clone, Debug)]
pub struct RawFault(pub Bytes);

/// On HTTP/2 the stream is reset before any frame of the response is sent.
#[derive(Clone, Copy, Debug)]
pub struct AbortStream;

#[derive(Clone, Default)]
pub struct FaultSlot(std::sync::Arc<std::sync::Mutex<Option<Bytes>>>);

impl FaultSlot {
    pub fn arm(&self, bytes: Bytes) {
        if let Ok(mut g) = self.0.lock() {
            *g = Some(bytes);
        }
    }

    fn take(&self) -> Option<Bytes> {
        self.0.lock().ok().and_then(|mut g| g.take())
    }

    pub fn arm_from<B>(&self, resp: &http::Response<B>) {
        if let Some(f) = resp.extensions().get::<RawFault>() {
            self.arm(f.0.clone());
        }
    }
}

pub struct FaultIo<I> {
    inner: I,
    slot: FaultSlot,
    pending: Option<(Bytes, usize)>,
    closed: bool,
}

impl<I> FaultIo<I> {
    pub fn new(inner: I, slot: FaultSlot) -> Self {
        Self {
            inner,
            slot,
            pending: None,
            closed: false,
        }
    }
}

impl<I: hyper::rt::Read + Unpin> hyper::rt::Read for FaultIo<I> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.closed {
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<I: hyper::rt::Write + Unpin> FaultIo<I> {
    fn poll_fault(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> Option<std::task::Poll<std::io::Result<usize>>> {
        use std::task::Poll;
        if self.closed {
            return Some(Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "fault injected",
            ))));
        }
        if self.pending.is_none()
            && let Some(b) = self.slot.take()
        {
            self.pending = Some((b, 0));
        }
        let (bytes, offset) = self.pending.as_mut()?;
        while *offset < bytes.len() {
            match std::pin::Pin::new(&mut self.inner).poll_write(cx, &bytes[*offset..]) {
                Poll::Ready(Ok(0)) => break,
                Poll::Ready(Ok(n)) => *offset += n,
                Poll::Ready(Err(e)) => return Some(Poll::Ready(Err(e))),
                Poll::Pending => return Some(Poll::Pending),
            }
        }
        if std::pin::Pin::new(&mut self.inner)
            .poll_shutdown(cx)
            .is_pending()
        {
            return Some(Poll::Pending);
        }
        self.closed = true;
        self.pending = None;
        Some(Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "fault injected",
        ))))
    }
}

impl<I: hyper::rt::Write + Unpin> hyper::rt::Write for FaultIo<I> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if let Some(p) = this.poll_fault(cx) {
            return p;
        }
        std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if let Some(p) = this.poll_fault(cx) {
            return p;
        }
        std::pin::Pin::new(&mut this.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub const MALFORMED_CHUNK: &[u8] =
    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nlskdu018973t09sylgasjkfg1][]'./.sdlv";

pub fn fault_bytes(f: Fault) -> Bytes {
    match f {
        Fault::MalformedResponseChunk => Bytes::from_static(MALFORMED_CHUNK),
        Fault::EmptyResponse => Bytes::new(),
        _ => Bytes::from((0..128).map(|_| rand::random::<u8>()).collect::<Vec<u8>>()),
    }
}

pub fn raw_fault_response(f: Fault) -> Response {
    let raw = fault_bytes(f);
    let fallback = match f {
        Fault::MalformedResponseChunk => {
            Bytes::from_static(b"lskdu018973t09sylgasjkfg1][]'./.sdlv")
        }
        _ => raw.clone(),
    };
    let body = Body::from_stream(
        stream::once(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok::<Bytes, std::io::Error>(fallback)
        })
        .chain(stream::once(async {
            Err(std::io::Error::other("fault: connection closed"))
        })),
    );
    let mut r = Response::new(body);
    if f == Fault::EmptyResponse {
        r.extensions_mut().insert(AbortStream);
    }
    r.extensions_mut().insert(RawFault(raw));
    r.extensions_mut().insert(ResetMarker);
    r
}

pub fn dribble_body(
    body: Bytes,
    d: &fastmock_core::ChunkedDribbleDelay,
    max_delay: Duration,
) -> Body {
    let n = (d.number_of_chunks.max(1) as usize).min(body.len().max(1));
    let total = Duration::from_millis(d.total_duration_ms).min(max_delay);
    let interval = total / n as u32;
    let size = body.len().div_ceil(n).max(1);
    let chunks: Vec<Bytes> = (0..n)
        .map(|i| body.slice((i * size).min(body.len())..((i + 1) * size).min(body.len())))
        .collect();
    Body::from_stream(stream::unfold(
        chunks.into_iter(),
        move |mut it| async move {
            let c = it.next()?;
            if !interval.is_zero() {
                tokio::time::sleep(interval).await;
            }
            Some((Ok::<Bytes, std::io::Error>(c), it))
        },
    ))
}

fn reset_response() -> Response {
    let body = Body::from_stream(stream::once(async {
        Err::<Bytes, std::io::Error>(std::io::Error::other("fault: connection reset"))
    }));
    let mut r = Response::new(body);
    r.extensions_mut().insert(ResetMarker);
    r
}

/// The response of a matched stub: messages, delay, faults, chunked dribble, status and headers.
pub async fn stub_response(app: &AppState, r: fastmock_core::EngineResponse) -> Response {
    if !r.messages.is_empty() {
        app.brokers
            .publish_in_background(r.messages.clone(), Some(r.stub_id));
    }
    let delay = Duration::from_millis(r.delay_ms).min(app.cfg.max_delay);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let injected = config_fault(&r, delay, app.cfg.max_delay);
    if r.callbacks > 0 {
        metrics::counter!("fastmock_callbacks_scheduled_total", "source" => "stubs")
            .increment(r.callbacks as u64);
    }
    let hit = StubHit {
        id: r.stub_id,
        name: r.stub_name.clone(),
        space: r.space.clone(),
    };
    let mut resp = match r.fault {
        Some(Fault::ConnectionReset) => reset_response(),
        Some(
            f @ (Fault::RandomDataThenClose | Fault::MalformedResponseChunk | Fault::EmptyResponse),
        ) => raw_fault_response(f),
        Some(Fault::MalformedJson) => {
            let mut x = Response::new(Body::from("{\"fastmock\": [1, 2,"));
            x.headers_mut()
                .insert("content-type", HeaderValue::from_static("application/json"));
            x
        }
        None => {
            let mut x = match &r.chunked_dribble_delay {
                Some(d) => {
                    let mut x = Response::new(dribble_body(r.body.clone(), d, app.cfg.max_delay));
                    x.extensions_mut().insert(crate::extras::Streaming);
                    x
                }
                None => Response::new(Body::from(r.body)),
            };
            if let Some(m) = &r.status_message
                && let Ok(p) = hyper::ext::ReasonPhrase::try_from(m.as_bytes().to_vec())
            {
                x.extensions_mut().insert(p);
            }
            for (k, v) in &r.headers {
                match (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    (Ok(n), Ok(v)) => {
                        x.headers_mut().append(n, v);
                    }
                    _ => {
                        metrics::counter!("fastmock_invalid_response_headers_total").increment(1);
                        tracing::warn!(header = %k, stub_id = %r.stub_id, "rendered response header is invalid and was dropped");
                    }
                }
            }
            x
        }
    };
    if !matches!(
        r.fault,
        Some(
            Fault::ConnectionReset
                | Fault::RandomDataThenClose
                | Fault::MalformedResponseChunk
                | Fault::EmptyResponse
        )
    ) {
        *resp.status_mut() = StatusCode::from_u16(r.status).unwrap_or(StatusCode::OK);
    }
    if let Some(f) = r.fault {
        metrics::counter!("fastmock_faults_total", "fault" => format!("{f:?}")).increment(1);
    }
    resp.extensions_mut().insert(hit);
    if let Some(f) = injected {
        resp.extensions_mut().insert(f);
    }
    if let Some(c) = r.correlation {
        resp.extensions_mut().insert(Correlation(c));
    }
    resp
}

/// A configured delay as an injected fault; `None` when there was no delay.
pub fn delay_fault(delay: Duration) -> Option<InjectedFault> {
    (!delay.is_zero()).then(|| InjectedFault::delay(delay.as_millis() as u64, FaultOrigin::Config))
}

/// The fault a stub's response injects on purpose: its fault kind, the chunked dribble or a delay.
/// A delay that comes before a fault or a dribble is kept in `ms` for a fault and dropped for a dribble.
pub fn config_fault(
    r: &fastmock_core::EngineResponse,
    delay: Duration,
    max_delay: Duration,
) -> Option<InjectedFault> {
    let delay_ms = delay.as_millis() as u64;
    let mut f = if let Some(f) = r.fault {
        InjectedFault::new(InjectedFaultKind::of_fault(f), FaultOrigin::Config)
    } else if let Some(d) = &r.chunked_dribble_delay {
        InjectedFault {
            ms: Some(
                Duration::from_millis(d.total_duration_ms)
                    .min(max_delay)
                    .as_millis() as u64,
            ),
            chunks: Some(d.number_of_chunks),
            ..InjectedFault::new(InjectedFaultKind::Dribble, FaultOrigin::Config)
        }
    } else {
        return (delay_ms > 0).then(|| InjectedFault::delay(delay_ms, FaultOrigin::Config));
    };
    if f.kind != InjectedFaultKind::Dribble && delay_ms > 0 {
        f.ms = Some(delay_ms);
    }
    Some(f)
}

pub async fn stub_handler(State(app): State<AppState>, req: Request) -> Response {
    let (mut parts, body) = req.into_parts();
    if crate::grpc::is_grpc(&parts.headers) {
        return crate::grpc_call::handle(&app, parts, body).await;
    }
    let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let headers = parts
        .headers
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let cr = CapturedRequest::new(
        parts.method.as_str(),
        parts.uri.path(),
        parts.uri.query(),
        headers,
        bytes.clone(),
    )
    .with_origin(
        parts.uri.scheme_str().unwrap_or(if app.cfg.tls.is_some() {
            "https"
        } else {
            "http"
        }),
        parts.uri.authority().map(|a| a.as_str()),
        Some(app.cfg.listen.port()).filter(|p| *p != 0),
    );
    if let Some(r) = crate::mcp_mock::handle(&app, &parts.method, &cr).await {
        return r;
    }
    match app.engine.handle(&cr).await {
        Ok(Some(r)) if crate::websocket::wants_upgrade(&app, &parts.headers, r.stub_id) => {
            crate::websocket::upgrade(&app, &mut parts, &cr, r).await
        }
        Ok(Some(r)) if r.sse.is_some() => {
            if !r.messages.is_empty() {
                app.brokers
                    .publish_in_background(r.messages.clone(), Some(r.stub_id));
            }
            let delay = Duration::from_millis(r.delay_ms).min(app.cfg.max_delay);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut resp = crate::extras::sse_response(
                r.sse.clone().unwrap_or_default(),
                r.status,
                app.cfg.max_delay,
            );
            resp.extensions_mut().insert(StubHit {
                id: r.stub_id,
                name: r.stub_name.clone(),
                space: r.space.clone(),
            });
            if let Some(f) = delay_fault(delay) {
                resp.extensions_mut().insert(f);
            }
            if let Some(c) = r.correlation {
                resp.extensions_mut().insert(Correlation(c));
            }
            resp
        }
        Ok(Some(r)) if r.proxy.is_some() && !app.engine.settings().await.proxy_pass_through => {
            metrics::counter!("fastmock_proxy_pass_through_blocked_total").increment(1);
            let mut resp = (
                StatusCode::NOT_FOUND,
                axum::Json(json!({"error": "proxy pass-through is disabled", "method": cr.method, "path": cr.path})),
            )
                .into_response();
            resp.extensions_mut().insert(StubHit {
                id: r.stub_id,
                name: r.stub_name.clone(),
                space: r.space.clone(),
            });
            resp
        }
        Ok(Some(r)) if r.proxy.is_some() => {
            let delay = Duration::from_millis(r.delay_ms).min(app.cfg.max_delay);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let def = r.proxy.clone().unwrap();
            let mut resp = match crate::proxy::forward(
                &app,
                r.space.as_deref(),
                &def,
                parts.method.as_str(),
                parts.uri.path(),
                parts.uri.query(),
                &parts.headers,
                bytes,
            )
            .await
            {
                Ok(u) => crate::proxy::to_response(u),
                Err(e) => crate::proxy::bad_gateway(&e),
            };
            resp.extensions_mut().insert(StubHit {
                id: r.stub_id,
                name: r.stub_name.clone(),
                space: r.space.clone(),
            });
            if let Some(f) = delay_fault(delay) {
                resp.extensions_mut().insert(f);
            }
            resp
        }
        Ok(Some(r)) => stub_response(&app, r).await,
        Ok(None) if crate::proxy::active_recording(&app).await.is_some() => {
            let rec = crate::proxy::active_recording(&app).await.unwrap();
            let def = fastmock_core::ProxyDef {
                base_url: rec.target_base_url.clone(),
                additional_headers: Default::default(),
                remove_headers: vec![],
                strip_prefix: None,
            };
            match crate::proxy::forward(
                &app,
                None,
                &def,
                parts.method.as_str(),
                parts.uri.path(),
                parts.uri.query(),
                &parts.headers,
                bytes.clone(),
            )
            .await
            {
                Ok(u) => {
                    let stub = crate::proxy::recorded_stub(
                        &app.redactor,
                        &rec,
                        parts.method.as_str(),
                        parts.uri.path(),
                        parts.uri.query(),
                        &parts.headers,
                        &bytes,
                        &u,
                    );
                    let identity = format!(
                        "{}|{}|{}|{}",
                        cr.method,
                        cr.path,
                        cr.raw_query(),
                        cr.body_text()
                    );
                    let hit = crate::proxy::store_recorded(&app, &identity, stub)
                        .await
                        .map(|stub| StubHit {
                            id: stub.id,
                            name: stub.name.clone(),
                            space: None,
                        });
                    let mut resp = crate::proxy::to_response(u);
                    if let Some(h) = hit {
                        resp.extensions_mut().insert(h);
                    }
                    resp
                }
                Err(e) => crate::proxy::bad_gateway(&e),
            }
        }
        Ok(None) => {
            let mut body =
                json!({"error": "no stub matched", "method": cr.method, "path": cr.path});
            if app.cfg.unmatched_details {
                body["nearMisses"] = serde_json::to_value(app.engine.near_misses(
                    &cr,
                    3,
                    &fastmock_core::SpaceFilter::Any,
                ))
                .unwrap_or_default();
            }
            let mut resp = (StatusCode::NOT_FOUND, axum::Json(body)).into_response();
            resp.extensions_mut().insert(Unmatched);
            resp
        }
        Err(e)
            if e.downcast_ref::<fastmock_core::engine::BodyFileMissing>()
                .is_some() =>
        {
            tracing::error!(path = %cr.path, file = %e.downcast_ref::<fastmock_core::engine::BodyFileMissing>().map(|f| f.0.as_str()).unwrap_or(""), "response body file is missing");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": "response body file is not available", "detail": "see the server log and the request journal for this trace id"})),
            )
                .into_response()
        }
        Err(e) => {
            metrics::counter!("fastmock_stub_errors_total").increment(1);
            tracing::error!(error = %e, path = %cr.path, "stub evaluation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": "stub evaluation failed", "detail": "see the server log and the request journal for this trace id"})),
            )
                .into_response()
        }
    }
}

pub async fn health() -> impl IntoResponse {
    axum::Json(json!({"status": "ok"}))
}

pub async fn ready(State(app): State<AppState>) -> Response {
    if !app.ready.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"status": "starting"})),
        )
            .into_response();
    }
    let hot = app.stores.hot.ping().await;
    let data = app.stores.data.ping().await;
    let ok = hot.is_ok() && data.is_ok();
    let state = |r: &anyhow::Result<()>, name: &str| match r {
        Ok(()) => "ok",
        Err(e) => {
            tracing::warn!(store = name, error = %e, "readiness check failed");
            "unavailable"
        }
    };
    let body = json!({
        "status": if ok { "ready" } else { "degraded" },
        "valkey": state(&hot, "valkey"),
        "database": state(&data, "database"),
    });
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        axum::Json(body),
    )
        .into_response()
}

#[cfg(test)]
mod fault_io_tests {
    use super::*;
    use std::io::IoSlice;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    #[derive(Default)]
    struct VecWriter {
        out: Vec<u8>,
        vectored_calls: usize,
        shut: bool,
    }

    impl hyper::rt::Write for VecWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.out.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            self.vectored_calls += 1;
            let mut n = 0;
            for b in bufs {
                self.out.extend_from_slice(b);
                n += b.len();
            }
            Poll::Ready(Ok(n))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.shut = true;
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn fault_io_keeps_vectored_writes() {
        use hyper::rt::Write;
        let slot = FaultSlot::default();
        let mut io = FaultIo::new(VecWriter::default(), slot.clone());
        assert!(io.is_write_vectored());
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let bufs = [IoSlice::new(b"head"), IoSlice::new(b"body")];
        let r = Pin::new(&mut io).poll_write_vectored(&mut cx, &bufs);
        assert!(matches!(r, Poll::Ready(Ok(8))));
        assert_eq!(io.inner.out, b"headbody");
        assert_eq!(io.inner.vectored_calls, 1);

        slot.arm(Bytes::from_static(b"garbage"));
        let r = Pin::new(&mut io).poll_write_vectored(&mut cx, &bufs);
        assert!(matches!(r, Poll::Ready(Err(_))));
        assert_eq!(io.inner.out, b"headbodygarbage");
        assert!(io.inner.shut);
        let r = Pin::new(&mut io).poll_write_vectored(&mut cx, &bufs);
        assert!(matches!(r, Poll::Ready(Err(_))));
        assert_eq!(io.inner.vectored_calls, 1);
    }
}
