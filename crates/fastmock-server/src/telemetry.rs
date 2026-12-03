use std::collections::HashMap;

use metrics_exporter_prometheus::PrometheusHandle;
use opentelemetry::propagation::{Extractor, Injector};
use opentelemetry::trace::TraceContextExt;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::config::LogFormat;

pub use franshub_observe::Telemetry;

/// Installs the Prometheus recorder (latency buckets for every `_seconds` histogram); once per
/// process.
pub fn prometheus() -> anyhow::Result<PrometheusHandle> {
    franshub_observe::install_prometheus()
}

/// Logs (`FASTMOCK_LOG_FORMAT`, `RUST_LOG`), OTLP traces and logs when an
/// `OTEL_EXPORTER_OTLP_*ENDPOINT` is set, the Prometheus recorder and `fastmock_build_info`.
pub fn init(format: LogFormat) -> anyhow::Result<Telemetry> {
    let mut cfg = franshub_observe::TelemetryConfig::new(
        "fastmock",
        match format {
            LogFormat::Json => franshub_observe::LogFormat::Json,
            LogFormat::Text => franshub_observe::LogFormat::Text,
        },
    );
    cfg.build_info = Some((
        "fastmock_build_info".into(),
        env!("CARGO_PKG_VERSION").into(),
    ));
    franshub_observe::init(cfg)
}

struct HeaderExtract<'a>(&'a http::HeaderMap);

impl Extractor for HeaderExtract<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

struct MapInject<'a>(&'a mut HashMap<String, String>);

impl Injector for MapInject<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.to_string(), value);
    }
}

struct MapExtract<'a>(&'a HashMap<String, String>);

impl Extractor for MapExtract<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceIds {
    pub trace_id: String,
    pub span_id: String,
}

impl TraceIds {
    pub fn traceparent(&self) -> String {
        format!("00-{}-{}-01", self.trace_id, self.span_id)
    }
}

fn random_hex(bytes: usize) -> String {
    loop {
        let v: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
        if v.iter().any(|b| *b != 0) {
            return hex::encode(v);
        }
    }
}

pub fn parse_traceparent(tp: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = tp.trim().split('-').collect();
    if parts.len() < 4 || parts[0].len() != 2 || parts[0] == "ff" {
        return None;
    }
    let (trace, span) = (parts[1], parts[2]);
    let hex_ok = |s: &str, n: usize| {
        s.len() == n
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && s.bytes().any(|b| b != b'0')
    };
    (hex_ok(trace, 32) && hex_ok(span, 16) && parts[3].len() == 2)
        .then(|| (trace.to_string(), span.to_string()))
}

pub fn attach_parent(span: &tracing::Span, headers: &http::HeaderMap) {
    let cx = opentelemetry::global::get_text_map_propagator(|p| p.extract(&HeaderExtract(headers)));
    let _ = span.set_parent(cx);
}

pub fn attach_parent_traceparent(span: &tracing::Span, traceparent: Option<&str>) {
    if let Some(tp) = traceparent {
        let map = HashMap::from([("traceparent".to_string(), tp.to_string())]);
        let cx = opentelemetry::global::get_text_map_propagator(|p| p.extract(&MapExtract(&map)));
        let _ = span.set_parent(cx);
    }
}

pub fn ids_for(span: &tracing::Span, incoming: Option<&str>) -> TraceIds {
    let cx = span.context();
    let sc = cx.span().span_context().clone();
    if sc.is_valid() {
        return TraceIds {
            trace_id: sc.trace_id().to_string(),
            span_id: sc.span_id().to_string(),
        };
    }
    let trace_id = incoming
        .and_then(parse_traceparent)
        .map(|(t, _)| t)
        .unwrap_or_else(|| random_hex(16));
    TraceIds {
        trace_id,
        span_id: random_hex(8),
    }
}

pub fn outgoing_traceparent(span: &tracing::Span, parent: Option<&str>) -> Option<String> {
    let mut map = HashMap::new();
    let cx = span.context();
    if cx.span().span_context().is_valid() {
        opentelemetry::global::get_text_map_propagator(|p| {
            p.inject_context(&cx, &mut MapInject(&mut map))
        });
        return map.remove("traceparent");
    }
    parent.and_then(parse_traceparent).map(|(t, _)| {
        TraceIds {
            trace_id: t,
            span_id: random_hex(8),
        }
        .traceparent()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_parsing() {
        let tp = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        assert_eq!(
            parse_traceparent(tp).unwrap().0,
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert!(
            parse_traceparent("00-00000000000000000000000000000000-b7ad6b7169203331-01").is_none()
        );
        assert!(
            parse_traceparent("ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").is_none()
        );
        assert!(
            parse_traceparent("00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01").is_none()
        );
        assert!(parse_traceparent("garbage").is_none());
    }

    #[test]
    fn fallback_ids_keep_incoming_trace() {
        let span = tracing::Span::none();
        let ids = ids_for(
            &span,
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        assert_eq!(ids.trace_id, "0af7651916cd43dd8448eb211c80319c");
        assert_eq!(ids.span_id.len(), 16);
        let fresh = ids_for(&span, None);
        assert_eq!(fresh.trace_id.len(), 32);
        let child = outgoing_traceparent(&span, Some(&ids.traceparent())).unwrap();
        assert!(child.starts_with("00-0af7651916cd43dd8448eb211c80319c-"));
    }
}
