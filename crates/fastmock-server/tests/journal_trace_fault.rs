//! Journal entries record the injected fault, and the journal filters by trace id. Runs on memory
//! storage and, with FASTMOCK_TEST_DATABASE_URL and FASTMOCK_TEST_VALKEY_URL, on PostgreSQL and Valkey.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fastmock_server::auth::hash_token;
use fastmock_server::config::{Config, StorageKind};
use serde_json::{Value, json};
use sqlx::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

const EDITOR: &str = "fm_journal_fault_editor_token_0123456789";
const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

fn prom() -> metrics_exporter_prometheus::PrometheusHandle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    static H: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| fastmock_server::telemetry::prometheus().unwrap())
        .clone()
}

async fn pg_storage() -> Option<StorageKind> {
    let admin_url = std::env::var("FASTMOCK_TEST_DATABASE_URL").ok()?;
    let valkey_url = std::env::var("FASTMOCK_TEST_VALKEY_URL").ok()?;
    let db = format!("fm_jtf_{}", uuid::Uuid::new_v4().simple());
    let mut c = sqlx::PgConnection::connect(&admin_url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {db}")))
        .execute(&mut c)
        .await
        .unwrap();
    Some(StorageKind::Postgres {
        database_url: format!("{}/{}", admin_url.rsplit_once('/').unwrap().0, db),
        valkey_url,
        valkey_prefix: format!("jtf:{}:", uuid::Uuid::new_v4().simple()),
        max_connections: 5,
        options: Default::default(),
    })
}

async fn storages() -> Vec<(&'static str, StorageKind)> {
    let mut v = vec![("memory", StorageKind::Memory)];
    match pg_storage().await {
        Some(p) => v.push(("postgres+valkey", p)),
        None => eprintln!(
            "FASTMOCK_TEST_DATABASE_URL/FASTMOCK_TEST_VALKEY_URL not set: PostgreSQL part skipped"
        ),
    }
    v
}

struct H {
    data: String,
    data_addr: std::net::SocketAddr,
    admin: String,
    http: reqwest::Client,
    _shutdown: watch::Sender<bool>,
}

impl H {
    async fn start(storage: StorageKind) -> H {
        H::start_with(storage, vec![], None).await
    }

    async fn start_with(storage: StorageKind, extra: Vec<String>, access: Option<&str>) -> H {
        let mut tokens = vec![format!("ci:editor:{}", hash_token(EDITOR))];
        tokens.extend(extra);
        let mut cfg = Config::for_tests(storage, tokens);
        cfg.plugins = Some(vec![]);
        if let Some(doc) = access {
            let dir = std::env::temp_dir().join(format!("fm-jtf-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let f = dir.join("access.yaml");
            std::fs::write(&f, doc).unwrap();
            cfg.access_file = Some(f);
        }
        let (app, data, admin, _policy) = fastmock_server::build(cfg, prom()).await.unwrap();
        let (tx, rx) = watch::channel(false);
        let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (da, aa) = (dl.local_addr().unwrap(), al.local_addr().unwrap());
        tokio::spawn(fastmock_server::tls::serve(
            dl,
            data,
            None,
            rx.clone(),
            Duration::from_secs(5),
            Duration::from_secs(1),
        ));
        tokio::spawn(async move { axum::serve(al, admin).await.unwrap() });
        app.ready.store(true, Ordering::SeqCst);
        H {
            data: format!("http://{da}"),
            data_addr: da,
            admin: format!("http://{aa}"),
            http: reqwest::Client::new(),
            _shutdown: tx,
        }
    }

    async fn admin(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.admin_as(EDITOR, method, path, body).await
    }

    async fn admin_as(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut rb = self
            .http
            .request(method, format!("{}/__admin{path}", self.admin))
            .bearer_auth(token);
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let r = rb.send().await.unwrap();
        let st = r.status().as_u16();
        let text = r.text().await.unwrap();
        (
            st,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn stub(&self, path: &str, response: Value) {
        let (st, v) = self
            .admin(
                reqwest::Method::POST,
                "/stubs",
                Some(json!({"request": {"urlPath": path}, "response": response})),
            )
            .await;
        assert_eq!(st, 201, "{v}");
    }

    async fn call(&self, path: &str, trace: &str) -> Result<u16, reqwest::Error> {
        self.http
            .get(format!("{}{path}", self.data))
            .header("traceparent", format!("00-{trace}-00f067aa0ba902b7-01"))
            .send()
            .await
            .map(|r| r.status().as_u16())
    }

    async fn raw(&self, path: &str, trace: &str) -> Vec<u8> {
        let mut s = tokio::net::TcpStream::connect(self.data_addr)
            .await
            .unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nhost: x\r\ntraceparent: 00-{trace}-00f067aa0ba902b7-01\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        out
    }

    async fn entries(&self, query: &str, n: usize) -> Vec<Value> {
        for _ in 0..100 {
            let (st, v) = self
                .admin(reqwest::Method::GET, &format!("/requests?{query}"), None)
                .await;
            assert_eq!(st, 200, "{v}");
            if v["requests"].as_array().is_some_and(|l| l.len() >= n) {
                return v["requests"].as_array().unwrap().clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("journal never reached {n} entries for {query}");
    }

    async fn fault_of(&self, trace: &str) -> Value {
        let e = self.entries(&format!("traceId={trace}"), 1).await;
        assert_eq!(e.len(), 1, "{e:?}");
        e[0]["fault"].clone()
    }
}

fn tid(n: u8) -> String {
    format!("{n:02x}").repeat(16)
}

#[tokio::test]
async fn stub_faults_and_delays_are_recorded() {
    for (label, storage) in storages().await {
        let h = H::start(storage).await;
        h.stub("/plain", json!({"status": 200, "body": "ok"})).await;
        h.stub("/five", json!({"status": 503, "body": "stub error"}))
            .await;
        h.stub("/slow", json!({"status": 200, "delay": {"fixedMs": 120}}))
            .await;
        h.stub(
            "/dribble",
            json!({"status": 200, "body": "abcdefghij", "chunkedDribbleDelay": {"numberOfChunks": 5, "totalDurationMs": 100}}),
        )
        .await;
        h.stub("/malformed", json!({"fault": "MALFORMED_JSON"}))
            .await;
        h.stub(
            "/slowreset",
            json!({"fault": "CONNECTION_RESET", "delay": {"fixedMs": 60}}),
        )
        .await;
        for (n, path) in [
            (1u8, "/reset"),
            (2, "/empty"),
            (3, "/chunk"),
            (4, "/random"),
        ] {
            let fault = [
                "CONNECTION_RESET",
                "EMPTY_RESPONSE",
                "MALFORMED_RESPONSE_CHUNK",
                "RANDOM_DATA_THEN_CLOSE",
            ][(n - 1) as usize];
            h.stub(path, json!({"fault": fault})).await;
        }

        assert_eq!(h.call("/plain", &tid(10)).await.unwrap(), 200);
        assert_eq!(h.call("/five", &tid(11)).await.unwrap(), 503);
        assert_eq!(h.call("/slow", &tid(12)).await.unwrap(), 200);
        assert_eq!(h.call("/dribble", &tid(13)).await.unwrap(), 200);
        assert_eq!(h.call("/malformed", &tid(14)).await.unwrap(), 200);
        assert!(h.call("/reset", &tid(15)).await.is_err());
        assert!(h.call("/slowreset", &tid(16)).await.is_err());
        for (n, path) in [(17u8, "/empty"), (18, "/chunk"), (19, "/random")] {
            let _ = h.raw(path, &tid(n)).await;
        }

        assert_eq!(h.fault_of(&tid(10)).await, Value::Null, "{label}: plain");
        assert_eq!(
            h.fault_of(&tid(11)).await,
            Value::Null,
            "{label}: a stub 5xx is not a fault"
        );
        let slow = h.fault_of(&tid(12)).await;
        assert_eq!(
            slow,
            json!({"kind": "delay", "origin": "config", "ms": 120}),
            "{label}"
        );
        let dribble = h.fault_of(&tid(13)).await;
        assert_eq!(
            dribble,
            json!({"kind": "dribble", "origin": "config", "ms": 100, "chunks": 5}),
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(14)).await,
            json!({"kind": "malformed_json", "origin": "config"}),
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(15)).await,
            json!({"kind": "connection_reset", "origin": "config"}),
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(16)).await,
            json!({"kind": "connection_reset", "origin": "config", "ms": 60}),
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(17)).await["kind"],
            "empty_response",
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(18)).await["kind"],
            "malformed_response_chunk",
            "{label}"
        );
        assert_eq!(
            h.fault_of(&tid(19)).await["kind"],
            "random_data_then_close",
            "{label}"
        );

        let all = h.entries("limit=100", 10).await;
        assert_eq!(
            all.iter().filter(|e| e.get("fault").is_some()).count(),
            8,
            "{label}"
        );
        assert!(
            all.iter()
                .filter(|e| e.get("fault").is_none())
                .all(|e| e["traceId"].is_string()),
            "{label}: entries without a fault carry no fault key"
        );
    }
}

#[tokio::test]
async fn global_settings_delay_is_recorded() {
    let h = H::start(StorageKind::Memory).await;
    let (st, v) = h
        .admin(
            reqwest::Method::PUT,
            "/settings",
            Some(json!({"fixedDelayMs": 70})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    h.stub("/g", json!({"status": 200})).await;
    assert_eq!(h.call("/g", &tid(30)).await.unwrap(), 200);
    assert_eq!(
        h.fault_of(&tid(30)).await,
        json!({"kind": "delay", "origin": "config", "ms": 70})
    );
}

#[tokio::test]
async fn chaos_injections_are_recorded_with_the_rule() {
    for (label, storage) in storages().await {
        let h = H::start(storage).await;
        h.stub("/c", json!({"status": 200, "body": "fine"})).await;
        let put = |rules: Value| {
            h.admin(
                reqwest::Method::PUT,
                "/chaos",
                Some(json!({"rules": rules})),
            )
        };

        let (st, v) =
            put(json!([{"id": "lag", "probability": 1.0, "delay": {"fixedMs": 80}}])).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(h.call("/c", &tid(40)).await.unwrap(), 200);
        assert_eq!(
            h.fault_of(&tid(40)).await,
            json!({"kind": "delay", "origin": "chaos", "rule": "lag", "ms": 80}),
            "{label}"
        );

        let (st, v) =
            put(json!([{"id": "boom", "probability": 1.0, "status": 502, "body": "chaos"}])).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(h.call("/c", &tid(41)).await.unwrap(), 502);
        assert_eq!(
            h.fault_of(&tid(41)).await,
            json!({"kind": "error_status", "origin": "chaos", "rule": "boom", "status": 502}),
            "{label}"
        );

        let (st, v) = put(json!([{"id": "cut", "probability": 1.0, "fault": "CONNECTION_RESET", "delay": {"fixedMs": 30}}])).await;
        assert_eq!(st, 200, "{v}");
        assert!(h.call("/c", &tid(42)).await.is_err());
        assert_eq!(
            h.fault_of(&tid(42)).await,
            json!({"kind": "connection_reset", "origin": "chaos", "rule": "cut", "ms": 30}),
            "{label}"
        );

        let (st, v) = put(json!([
            {"id": "lag2", "probability": 1.0, "delay": {"fixedMs": 40}, "source": "stubs"}
        ]))
        .await;
        assert_eq!(st, 200, "{v}");
        h.stub("/both", json!({"status": 200, "delay": {"fixedMs": 50}}))
            .await;
        assert_eq!(h.call("/both", &tid(43)).await.unwrap(), 200);
        let f = h.fault_of(&tid(43)).await;
        assert_eq!(
            (f["kind"].as_str(), f["ms"].as_u64()),
            (Some("delay"), Some(90)),
            "{label}: {f}"
        );
    }
}

#[tokio::test]
async fn journal_filters_by_trace_id() {
    for (label, storage) in storages().await {
        let h = H::start(storage).await;
        h.stub("/t", json!({"status": 200})).await;
        let other = tid(51);
        for _ in 0..3 {
            assert_eq!(h.call("/t", TRACE).await.unwrap(), 200);
        }
        assert_eq!(h.call("/t", &other).await.unwrap(), 200);
        assert_eq!(h.call("/t", &tid(52)).await.unwrap(), 200);
        h.entries("limit=100", 5).await;

        let by = |t: &str| format!("traceId={t}&limit=100");
        let got = h.entries(&by(TRACE), 3).await;
        assert_eq!(got.len(), 3, "{label}");
        assert!(got.iter().all(|e| e["traceId"] == TRACE), "{label}");
        let upper = TRACE.to_uppercase();
        assert_eq!(h.entries(&by(&upper), 3).await.len(), 3, "{label}: case");
        let tp = format!("00-{TRACE}-00f067aa0ba902b7-01");
        assert_eq!(
            h.entries(&by(&tp), 3).await.len(),
            3,
            "{label}: traceparent"
        );
        assert_eq!(h.entries(&by(&other), 1).await.len(), 1, "{label}");
        assert_eq!(h.entries(&by(&tid(99)), 0).await.len(), 0, "{label}");

        let (st, v) = h
            .admin(
                reqwest::Method::GET,
                &format!("/requests?traceId={TRACE}&limit=2&offset=2"),
                None,
            )
            .await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["total"], 3, "{label}");
        assert_eq!(
            v["requests"].as_array().unwrap().len(),
            1,
            "{label}: pagination"
        );

        let (st, v) = h
            .admin(
                reqwest::Method::GET,
                &format!("/requests/count?traceId={TRACE}"),
                None,
            )
            .await;
        assert_eq!((st, v["count"].clone()), (200, json!(3)), "{label}");
        let (st, v) = h
            .admin(
                reqwest::Method::POST,
                "/requests/count",
                Some(json!({"traceId": upper})),
            )
            .await;
        assert_eq!((st, v["count"].clone()), (200, json!(3)), "{label}");

        for bad in ["nope", &"0".repeat(32), "00-abc-def-01"] {
            let (st, v) = h
                .admin(
                    reqwest::Method::GET,
                    &format!("/requests?traceId={bad}"),
                    None,
                )
                .await;
            assert_eq!(st, 400, "{label}: {v}");
            assert!(
                v["error"].as_str().unwrap().contains("traceId"),
                "{label}: {v}"
            );
        }
        let (st, _) = h
            .admin(
                reqwest::Method::POST,
                "/requests/count",
                Some(json!({"traceId": "zzz"})),
            )
            .await;
        assert_eq!(st, 400, "{label}");
    }
}

#[tokio::test]
async fn mcp_find_requests_filters_by_trace_id_and_shows_the_fault() {
    for (label, storage) in storages().await {
        let h = H::start(storage).await;
        h.stub("/m", json!({"status": 200, "delay": {"fixedMs": 25}}))
            .await;
        h.stub("/n", json!({"status": 200})).await;
        h.call("/m", TRACE).await.unwrap();
        h.call("/n", &tid(60)).await.unwrap();
        h.entries("limit=100", 2).await;
        let hr = &h;
        let call = |args: Value| async move {
            let h = hr;
            let r = h
                .http
                .post(format!("{}/mcp", h.admin))
                .bearer_auth(EDITOR)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "find_requests", "arguments": args}}))
                .send()
                .await
                .unwrap();
            let text = r.text().await.unwrap();
            let data = text
                .lines()
                .find_map(|l| l.strip_prefix("data:"))
                .map(|d| d.trim().to_string())
                .unwrap_or(text);
            serde_json::from_str::<Value>(&data).unwrap()["result"].clone()
        };
        let r = call(json!({"traceId": TRACE.to_uppercase()})).await;
        assert_ne!(r["isError"], true, "{label}: {r}");
        let list = r["structuredContent"]["requests"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(list.len(), 1, "{label}: {r}");
        assert_eq!(list[0]["path"], "/m", "{label}");
        assert_eq!(list[0]["fault"]["kind"], "delay", "{label}");
        let r = call(json!({"traceId": "bad"})).await;
        assert_eq!(r["isError"], true, "{label}: {r}");
        let r = call(json!({"traceId": TRACE, "pattern": {"urlPath": "/m"}})).await;
        assert_eq!(
            r["isError"], true,
            "{label}: the pattern search takes no traceId"
        );
    }
}

const PAY_VIEWER: &str = "fm_journal_fault_pay_viewer_token_0123456";
const SPACES: &str = r#"
spaces:
  - name: pay
    pathPrefixes: [/pay/]
bindings:
  - subject: token:payv
    role: viewer
    spaces: [pay]
"#;

/// A viewer bound to a space finds only its space's entries by trace id (REST, count and MCP), and
/// does not see the ids of the global chaos rules it may not read.
#[tokio::test]
async fn trace_queries_stay_in_the_space_and_hide_chaos_rule_ids() {
    for (label, storage) in storages().await {
        let h = H::start_with(
            storage,
            vec![format!("payv::{}", hash_token(PAY_VIEWER))],
            Some(SPACES),
        )
        .await;
        let (st, v) = h
            .admin(
                reqwest::Method::POST,
                "/stubs",
                Some(json!({"request": {"urlPath": "/pay/x"}, "response": {"status": 200}, "space": "pay"})),
            )
            .await;
        assert_eq!(st, 201, "{label}: {v}");
        h.stub("/open", json!({"status": 200})).await;
        let (st, v) = h
            .admin(
                reqwest::Method::PUT,
                "/chaos",
                Some(json!({"rules": [{"id": "secret-drill", "probability": 1.0, "delay": {"fixedMs": 5}}]})),
            )
            .await;
        assert_eq!(st, 200, "{label}: {v}");
        let (mine, other) = (tid(70), tid(71));
        assert_eq!(h.call("/pay/x", &mine).await.unwrap(), 200);
        assert_eq!(h.call("/open", &other).await.unwrap(), 200);
        h.entries("limit=100", 2).await;

        let global = h.fault_of(&mine).await;
        assert_eq!(global["rule"], "secret-drill", "{label}: {global}");

        let hr = &h;
        let get = |path: String| async move {
            hr.admin_as(PAY_VIEWER, reqwest::Method::GET, &path, None)
                .await
        };
        let (st, v) = get(format!("/requests?traceId={mine}")).await;
        assert_eq!(st, 200, "{label}: {v}");
        let list = v["requests"].as_array().unwrap();
        assert_eq!(list.len(), 1, "{label}: {v}");
        assert_eq!(list[0]["fault"]["kind"], "delay", "{label}: {v}");
        assert!(list[0]["fault"].get("rule").is_none(), "{label}: {v}");
        let id = list[0]["id"].as_i64().unwrap();
        let (st, v) = get(format!("/requests/{id}")).await;
        assert_eq!(st, 200, "{label}: {v}");
        assert!(v["fault"].get("rule").is_none(), "{label}: {v}");
        let (st, v) = h
            .admin_as(
                PAY_VIEWER,
                reqwest::Method::POST,
                "/requests/find",
                Some(json!({"urlPath": "/pay/x"})),
            )
            .await;
        assert_eq!(st, 200, "{label}: {v}");
        assert_eq!(v["requests"][0]["fault"]["kind"], "delay", "{label}: {v}");
        assert!(
            v["requests"][0]["fault"].get("rule").is_none(),
            "{label}: {v}"
        );

        let (st, v) = get(format!("/requests?traceId={other}")).await;
        assert_eq!(st, 200, "{label}: {v}");
        assert_eq!(v["requests"], json!([]), "{label}: another space's trace");
        assert_eq!(v["total"], 0, "{label}");
        let (st, v) = get(format!("/requests/count?traceId={other}")).await;
        assert_eq!((st, v["count"].clone()), (200, json!(0)), "{label}");
        let (st, v) = h
            .admin_as(
                PAY_VIEWER,
                reqwest::Method::POST,
                "/requests/count",
                Some(json!({"traceId": other})),
            )
            .await;
        assert_eq!((st, v["count"].clone()), (200, json!(0)), "{label}");

        let mcp = |args: Value| {
            h.http
                .post(format!("{}/mcp", h.admin))
                .bearer_auth(PAY_VIEWER)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-06-18")
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "find_requests", "arguments": args}}))
                .send()
        };
        for (trace, want) in [(&mine, 1), (&other, 0)] {
            let text = mcp(json!({"traceId": trace}))
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            let data = text
                .lines()
                .find_map(|l| l.strip_prefix("data:"))
                .map(|d| d.trim().to_string())
                .unwrap_or(text);
            let r = serde_json::from_str::<Value>(&data).unwrap()["result"].clone();
            assert_ne!(r["isError"], true, "{label}: {r}");
            let list = r["structuredContent"]["requests"].as_array().unwrap();
            assert_eq!(list.len(), want, "{label}: {r}");
            if want == 1 {
                assert!(list[0]["fault"].get("rule").is_none(), "{label}: {r}");
            }
        }
    }
}
