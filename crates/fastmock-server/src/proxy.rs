use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use fastmock_core::outbound::blocked_outbound_header;
use fastmock_core::{ProxyDef, RequestPattern, ResponseDef, Stub};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;

const HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
];
const MAX_UPSTREAM_BODY: usize = 16 * 1024 * 1024;
pub const RECORDING_KEY: &str = "recording:active";

pub struct Upstream {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// The share of `FASTMOCK_MAX_INFLIGHT_BODY_BYTES` the body holds until it has been sent.
    pub permit: Option<BodyPermit>,
}

/// Budget permits of a buffered upstream body. The response keeps one copy in its extensions and
/// one in its body, so the bytes stay charged until the body is written or dropped.
#[derive(Clone)]
pub struct BodyPermit {
    _permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
}

impl BodyPermit {
    pub fn wrap(self, body: Body) -> Body {
        Body::new(Held {
            inner: body,
            _permit: self,
        })
    }
}

struct Held {
    inner: Body,
    _permit: BodyPermit,
}

impl axum::body::HttpBody for Held {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        std::pin::Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Error text of a proxied call refused because the in-flight body budget is used up.
const BUSY: &str = "server busy: too many large bodies in flight";

/// `.` and `..` segments, also percent-encoded or after a backslash, which URL parsing would
/// resolve and so move the request out of the path the stub matched.
fn has_dot_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|seg| {
        let d = seg.replace("%2e", ".").replace("%2E", ".");
        d == "." || d == ".."
    })
}

/// The upstream URL of a proxied request: `baseUrl` + the path without `stripPrefix` + the query.
pub fn target_url(def: &ProxyDef, path: &str, query: Option<&str>) -> Result<reqwest::Url, String> {
    if has_dot_segment(path) {
        return Err("invalid upstream url: the path has a `.` or `..` segment".into());
    }
    let rel = match &def.strip_prefix {
        Some(p) => {
            let p = p.trim_end_matches('/');
            match path.strip_prefix(p) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
                _ => path,
            }
        }
        None => path,
    };
    let mut url = format!(
        "{}{}",
        def.base_url.trim_end_matches('/'),
        if rel.starts_with('/') {
            rel.to_string()
        } else {
            format!("/{rel}")
        }
    );
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(q);
    }
    reqwest::Url::parse(&url).map_err(|e| format!("invalid upstream url: {e}"))
}

/// Forwards a request to the upstream of `def` for a stub of `space` (`None`: the global area or a
/// recording), checked against the egress policy of that area.
#[allow(clippy::too_many_arguments)]
pub async fn forward(
    app: &AppState,
    space: Option<&str>,
    def: &ProxyDef,
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Upstream, String> {
    let hop = crate::grpc_proxy::hops(headers);
    if hop >= fastmock_core::outbound::MAX_HOPS {
        return Err(format!(
            "proxy loop: the request already went through {hop} FastMock proxies"
        ));
    }
    let parsed = target_url(def, path, query)?;
    let (policy, client) = app.egress.client(space, false)?;
    policy
        .check_url(&parsed)
        .map_err(|e| format!("blocked by egress policy: {e}"))?;
    let m =
        reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| "invalid method".to_string())?;
    let mut rb = client.request(m, parsed).timeout(Duration::from_secs(30));
    let removed: Vec<String> = def
        .remove_headers
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect();
    for (k, v) in headers {
        let name = k.as_str();
        if blocked_outbound_header(name)
            || removed.iter().any(|r| r == name)
            || name.starts_with("x-fastmock-")
        {
            continue;
        }
        rb = rb.header(name, v.as_bytes());
    }
    for (k, v) in &def.additional_headers {
        if blocked_outbound_header(k) || k.eq_ignore_ascii_case(crate::grpc_proxy::HOPS_HEADER) {
            continue;
        }
        rb = rb.header(k, v);
    }
    let resp = rb
        .header(crate::grpc_proxy::HOPS_HEADER, (hop + 1).to_string())
        .body(body)
        .send()
        .await
        .map_err(|e| match crate::outbox::egress_denial(&e) {
            Some(m) => format!("blocked by egress policy: {m}"),
            None => format!(
                "upstream request failed: {}",
                crate::outbox::without_url(&e)
            ),
        })?;
    let status = resp.status().as_u16();
    let hdrs: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| !HOP.contains(&k.as_str()) && !k.as_str().starts_with("x-fastmock-"))
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_UPSTREAM_BODY as u64)
    {
        return Err("upstream body exceeds 16 MiB".into());
    }
    let mut resp = resp;
    let mut buf = bytes::BytesMut::new();
    let mut permit: Option<tokio::sync::OwnedSemaphorePermit> = None;
    let mut charged = 0usize;
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        format!(
            "reading upstream body failed: {}",
            crate::outbox::without_url(&e)
        )
    })? {
        if buf.len() + chunk.len() > MAX_UPSTREAM_BODY {
            return Err("upstream body exceeds 16 MiB".into());
        }
        buf.extend_from_slice(&chunk);
        let need = buf.len().div_ceil(1024);
        if need > charged {
            let more = app
                .body_budget
                .clone()
                .try_acquire_many_owned((need - charged) as u32)
                .map_err(|_| {
                    metrics::counter!("fastmock_requests_rejected_total", "reason" => "busy")
                        .increment(1);
                    BUSY.to_string()
                })?;
            charged = need;
            match permit.as_mut() {
                Some(p) => p.merge(more),
                None => permit = Some(more),
            }
        }
    }
    Ok(Upstream {
        status,
        headers: hdrs,
        body: buf.freeze(),
        permit: permit.map(|p| BodyPermit {
            _permit: std::sync::Arc::new(p),
        }),
    })
}

pub fn to_response(u: Upstream) -> Response {
    let body = Body::from(u.body);
    let mut r = Response::new(match &u.permit {
        Some(p) => p.clone().wrap(body),
        None => body,
    });
    if let Some(p) = u.permit {
        r.extensions_mut().insert(p);
    }
    *r.status_mut() = StatusCode::from_u16(u.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (k, v) in u.headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            r.headers_mut().append(n, v);
        }
    }
    r
}

pub fn bad_gateway(msg: &str) -> Response {
    metrics::counter!("fastmock_proxy_errors_total").increment(1);
    tracing::warn!(error = %msg, "proxying failed");
    if msg == BUSY {
        let mut r = (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({"error": "proxy failed", "detail": "server busy"})),
        )
            .into_response();
        r.headers_mut()
            .insert("retry-after", HeaderValue::from_static("1"));
        return r;
    }
    let reason = if msg.starts_with("blocked by egress policy") {
        "blocked by egress policy"
    } else if msg.starts_with("proxy loop") {
        "proxy loop"
    } else if msg.contains("exceeds") {
        "upstream body too large"
    } else {
        "upstream unavailable"
    };
    (
        StatusCode::BAD_GATEWAY,
        axum::Json(json!({"error": "proxy failed", "detail": reason})),
    )
        .into_response()
}

#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Recording {
    pub target_base_url: String,
    /// Upstream of gRPC calls when it differs from `targetBaseUrl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_target_base_url: Option<String>,
    pub tag: String,
    #[serde(default)]
    pub capture_headers: Vec<String>,
    #[serde(default)]
    pub request_headers: Vec<String>,
    #[serde(default)]
    pub started_by: String,
    #[serde(default)]
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Recording {
    /// The recording as it is shown and logged: secrets in the URLs of its targets are masked.
    pub fn shown(mut self, r: &crate::redact::Redactor) -> Self {
        self.target_base_url = r.url(&self.target_base_url);
        self.grpc_target_base_url = self.grpc_target_base_url.map(|u| r.url(&u));
        self
    }
}

/// Stores a stub recorded from a proxied exchange, unless a request with the same `identity` was recorded
/// already or the daily limit (`FASTMOCK_RECORDING_MAX_STUBS`) is reached; returns the stored stub.
pub async fn store_recorded(app: &AppState, identity: &str, stub: Stub) -> Option<Stub> {
    let key = format!(
        "recording:seen:{}",
        fastmock_core::template::hmac_bytes("sha256", b"rec", identity.as_bytes())
            .map(hex::encode)
            .unwrap_or_default()
    );
    let fresh = app.stores.hot.get(&key).await.ok().flatten().is_none();
    if !fresh {
        return None;
    }
    let within_limit = app
        .stores
        .hot
        .incr("recording:count", Some(Duration::from_secs(86_400)))
        .await
        .map(|n| n <= app.cfg.recording_max_stubs)
        .unwrap_or(false);
    if !within_limit {
        metrics::counter!("fastmock_recording_skipped_total", "reason" => "limit").increment(1);
        return None;
    }
    let saved = match app.engine.validate(&stub) {
        Err(e) => Err(anyhow::anyhow!(e)),
        Ok(()) => app.stores.stubs.upsert(&stub).await,
    };
    match saved {
        Ok(()) => {
            let _ = app
                .stores
                .hot
                .set(
                    &key,
                    &stub.id.to_string(),
                    Some(Duration::from_secs(86_400)),
                )
                .await;
            metrics::counter!("fastmock_recorded_stubs_total").increment(1);
            if let Err(e) = app.engine.refresh_if_changed().await {
                tracing::warn!(error = %e, "stub refresh after recording failed");
            }
            Some(stub)
        }
        Err(e) => {
            metrics::counter!("fastmock_recording_skipped_total", "reason" => "invalid")
                .increment(1);
            let path = stub.request.url_path.as_deref().unwrap_or_default();
            tracing::warn!(error = %e, path = %app.redactor.path(path), "recorded exchange could not be stored");
            None
        }
    }
}

pub async fn active_recording(app: &AppState) -> Option<Recording> {
    let raw = app.stores.hot.get(RECORDING_KEY).await.ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

#[allow(clippy::too_many_arguments)]
pub fn recorded_stub(
    redactor: &crate::redact::Redactor,
    rec: &Recording,
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &Bytes,
    up: &Upstream,
) -> Stub {
    let mut req = RequestPattern {
        method: Some(method.to_string()),
        url_path: Some(path.to_string()),
        ..Default::default()
    };
    let shown = redactor.path(path);
    if shown != path {
        req.url_path = None;
        req.url_path_pattern = Some(crate::redact::any_masked(&shown));
    }
    for (k, v) in fastmock_core::request::parse_query(query.unwrap_or("")) {
        let m = redactor.recorded_value(redactor.sensitive_key(&k), &v);
        req.query.insert(k, m);
    }
    for h in &rec.request_headers {
        if let Some(v) = headers.get(h.as_str()).and_then(|v| v.to_str().ok()) {
            req.headers.insert(
                h.to_ascii_lowercase(),
                redactor.recorded_value(redactor.sensitive_header(h), v),
            );
        }
    }
    if !body.is_empty() {
        match serde_json::from_slice::<Value>(body) {
            Ok(v) => req.body.push(redactor.recorded_json(v)),
            Err(_) => {
                let text = String::from_utf8_lossy(body);
                let form = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| {
                        v.trim_start()
                            .to_ascii_lowercase()
                            .starts_with("application/x-www-form-urlencoded")
                    });
                if form && redactor.query(&text) != text {
                    for (k, v) in fastmock_core::request::parse_query(&text) {
                        let m = redactor.recorded_value(redactor.sensitive_key(&k), &v);
                        req.form_parameters.insert(k, m);
                    }
                } else {
                    req.body.extend(redactor.recorded_text(&text));
                }
            }
        }
    }
    let mut resp = ResponseDef {
        status: up.status,
        templated: false,
        ..Default::default()
    };
    let keep: Vec<String> = rec
        .capture_headers
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .chain(["content-type".to_string()])
        .collect();
    let mut hm = BTreeMap::new();
    for (k, v) in &up.headers {
        if keep.contains(&k.to_ascii_lowercase()) {
            hm.insert(k.clone(), v.clone());
        }
    }
    resp.headers = hm;
    let is_json = up
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("json"));
    match (is_json, std::str::from_utf8(&up.body)) {
        (true, Ok(t)) if serde_json::from_str::<Value>(t).is_ok() => {
            resp.json_body = serde_json::from_str(t).ok()
        }
        (_, Ok(t)) => resp.body = Some(t.to_string()),
        (_, Err(_)) => {
            use base64::Engine as _;
            resp.base64_body = Some(base64::engine::general_purpose::STANDARD.encode(&up.body));
        }
    }
    Stub {
        id: Uuid::now_v7(),
        name: Some(format!("recorded {method} {path}")),
        priority: 5,
        request: req,
        response: resp,
        scenario: None,
        callbacks: vec![],
        messages: vec![],
        tags: vec![rec.tag.clone(), "recorded".into()],
        metadata: None,
        enabled: true,
        updated_at: None,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(base: &str) -> ProxyDef {
        ProxyDef {
            base_url: base.into(),
            additional_headers: Default::default(),
            remove_headers: vec![],
            strip_prefix: Some("/public".into()),
        }
    }

    #[test]
    fn dot_segments_never_leave_the_matched_path() {
        let d = def("http://backend.example.com/api/v1");
        assert_eq!(
            target_url(&d, "/public/items/1", Some("a=1"))
                .unwrap()
                .as_str(),
            "http://backend.example.com/api/v1/items/1?a=1"
        );
        for p in [
            "/public/../admin/x",
            "/public/%2e%2e/admin/x",
            "/public/%2E%2e/admin",
            "/public/..\\admin",
            "/public/./x",
            "/public/x/..",
        ] {
            assert!(target_url(&d, p, None).is_err(), "{p}");
        }
        assert!(target_url(&d, "/public/a..b/.x/x.", None).is_ok());
    }
}
