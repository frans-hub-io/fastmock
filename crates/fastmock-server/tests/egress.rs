use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::{HeaderMap, Uri};
use fastmock_server::auth::hash_token;
use fastmock_server::config::{Config, StorageKind};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::watch;

const ADMIN: &str = "fm_admin_token_for_egress_tests_0123456789";
const PAY: &str = "fm_pay_token_for_egress_tests_0123456789ab";
const SHOP: &str = "fm_shop_token_for_egress_tests_0123456789a";
const OPEN: &str = "fm_open_token_for_egress_tests_0123456789a";

fn prom() -> metrics_exporter_prometheus::PrometheusHandle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    static H: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| fastmock_server::telemetry::prometheus().unwrap())
        .clone()
}

fn tokens() -> Vec<String> {
    vec![
        format!("ops:admin:{}", hash_token(ADMIN)),
        format!("pay::{}", hash_token(PAY)),
        format!("shop::{}", hash_token(SHOP)),
        format!("open::{}", hash_token(OPEN)),
    ]
}

type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

/// A receiver on 127.0.0.1 that records the path and headers of every request.
async fn receiver() -> (u16, Seen) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let s = s.clone();
        async move {
            s.lock().unwrap().push((uri.path().to_string(), headers));
            "ok"
        }
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (port, seen)
}

fn seen_paths(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|(p, _)| p.clone())
        .collect()
}

struct H {
    data: String,
    admin: String,
    http: reqwest::Client,
    _dir: std::path::PathBuf,
    _shutdown: watch::Sender<bool>,
}

impl H {
    async fn start(access: &str, edit: impl FnOnce(&mut Config)) -> H {
        let dir = std::env::temp_dir().join(format!("fm-egress-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("access.yaml"), access).unwrap();
        std::fs::write(dir.join("secrets/pay-key"), "pay-secret").unwrap();
        std::fs::write(dir.join("secrets/shared-key"), "shared-secret").unwrap();
        let mut cfg = if access.is_empty() {
            Config::for_tests(StorageKind::Memory, tokens()[..1].to_vec())
        } else {
            let mut c = Config::for_tests(StorageKind::Memory, tokens());
            c.access_file = Some(dir.join("access.yaml"));
            c
        };
        cfg.plugins = Some(vec![]);
        cfg.secrets_dir = Some(dir.join("secrets"));
        cfg.stub_secrets = vec!["pay-key".into(), "shared-key".into()];
        edit(&mut cfg);
        let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (da, aa) = (dl.local_addr().unwrap(), al.local_addr().unwrap());
        cfg.listen = da;
        cfg.admin_listen = aa;
        let (app, data, admin, policy) = fastmock_server::build(cfg, prom()).await.unwrap();
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move { axum::serve(dl, data).await.unwrap() });
        tokio::spawn(async move { axum::serve(al, admin).await.unwrap() });
        tokio::spawn(fastmock_server::outbox::run(app.clone(), policy, rx));
        app.ready.store(true, Ordering::SeqCst);
        H {
            data: format!("http://{da}"),
            admin: format!("http://{aa}"),
            http: reqwest::Client::new(),
            _dir: dir,
            _shutdown: tx,
        }
    }

    async fn call(&self, m: Method, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        let mut rb = self
            .http
            .request(m, format!("{}/__admin{path}", self.admin))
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

    async fn stub(&self, token: &str, space: &str, stub: Value) -> (u16, Value) {
        let q = if space.is_empty() {
            String::new()
        } else {
            format!("?space={space}")
        };
        self.call(Method::POST, &format!("/stubs{q}"), token, Some(stub))
            .await
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.http
            .get(format!("{}{path}", self.data))
            .send()
            .await
            .unwrap()
    }

    /// Waits until `done` holds for the callback list, then returns the list.
    async fn callbacks_until(&self, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (st, v) = self.call(Method::GET, "/callbacks", ADMIN, None).await;
            assert_eq!(st, 200, "{v}");
            let list = v["callbacks"].as_array().cloned().unwrap_or_default();
            if done(&list) || Instant::now() > deadline {
                return list;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

fn access(port: u16) -> String {
    format!(
        r#"spaces:
  - name: payments
    pathPrefixes: [/payments/]
    egress:
      cidrs: [127.0.0.0/8]
      ports: [{port}]
    stubSecrets: [pay-key]
  - name: shop
    pathPrefixes: [/shop/]
    egress:
      hosts: [api.example.com]
  - name: open
    pathPrefixes: [/open/]
bindings:
  - {{subject: 'token:pay', role: editor, spaces: [payments]}}
  - {{subject: 'token:shop', role: editor, spaces: [shop]}}
  - {{subject: 'token:open', role: editor, spaces: [open]}}
"#
    )
}

fn finished(list: &[Value], n: usize) -> bool {
    list.len() >= n && list.iter().all(|c| c["status"] != "pending")
}

#[tokio::test]
async fn space_egress_lists_apply_to_proxies_callbacks_and_contract_tests() {
    let (port, seen) = receiver().await;
    let (other_port, _) = receiver().await;
    let h = H::start(&access(port), |_| {}).await;
    let target = format!("http://127.0.0.1:{port}");

    let (st, v) = h
        .stub(PAY, "payments", json!({"request": {"urlPath": "/payments/proxied"}, "response": {"proxy": {"baseUrl": target}}}))
        .await;
    assert_eq!(st, 201, "{v}");
    let r = h.get("/payments/proxied").await;
    assert_eq!(r.status(), 200);
    assert!(seen_paths(&seen).contains(&"/payments/proxied".to_string()));

    let (st, v) = h
        .stub(PAY, "payments", json!({"request": {"urlPath": "/payments/other-port"}, "response": {"proxy": {"baseUrl": format!("http://127.0.0.1:{other_port}")}}}))
        .await;
    assert_eq!(st, 400, "{v}");
    assert!(
        v.to_string().contains(&format!(
            "port {other_port} is not in the egress list of space payments"
        )),
        "{v}"
    );

    let (st, v) = h
        .stub(
            SHOP,
            "shop",
            json!({"request": {"urlPath": "/shop/p"}, "response": {"proxy": {"baseUrl": target}}}),
        )
        .await;
    assert_eq!(st, 400, "{v}");
    assert!(v.to_string().contains("egress list of space shop"), "{v}");

    let (st, v) = h
        .stub(SHOP, "shop", json!({"request": {"urlPath": "/shop/cb"}, "response": {"status": 200}, "callbacks": [{"url": "{{request.query.u}}"}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    let r = h.get(&format!("/shop/cb?u={target}/shop-hook")).await;
    assert_eq!(r.status(), 200);

    let (st, v) = h
        .stub(OPEN, "open", json!({"request": {"urlPath": "/open/x"}, "response": {"proxy": {"baseUrl": format!("http://localhost:{other_port}")}}}))
        .await;
    assert_eq!(st, 201, "{v}");
    assert_eq!(h.get("/open/x").await.status(), 200);

    let (st, v) = h
        .stub(PAY, "payments", json!({"request": {"urlPath": "/payments/cb"}, "response": {"status": 200}, "callbacks": [{"url": format!("http://localhost:{port}/payments-hook")}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    assert_eq!(h.get("/payments/cb").await.status(), 200);

    let list = h.callbacks_until(|l| finished(l, 2)).await;
    let shop = list
        .iter()
        .find(|c| c["space"] == "shop")
        .expect("the shop callback");
    assert_eq!(shop["status"], "failed", "{shop}");
    let err = shop["lastError"].as_str().unwrap();
    assert!(err.starts_with("blocked by egress policy"), "{err}");
    assert!(err.contains("egress list of space shop"), "{err}");
    let pay = list.iter().find(|c| c["space"] == "payments").unwrap();
    assert_eq!(pay["status"], "sent", "{pay}");
    let paths = seen_paths(&seen);
    assert!(paths.contains(&"/payments-hook".to_string()), "{paths:?}");
    assert!(!paths.contains(&"/shop-hook".to_string()), "{paths:?}");

    let spec = json!({"openapi": "3.0.3", "info": {"title": "t", "version": "1"},
        "paths": {"/x": {"get": {"responses": {"200": {"description": "ok"}}}}}});
    let (st, v) = h
        .call(
            Method::POST,
            "/contract-tests?space=shop",
            SHOP,
            Some(json!({"spec": spec, "targetUrl": target})),
        )
        .await;
    assert_eq!(st, 400, "{v}");
    assert!(v.to_string().contains("egress list of space shop"), "{v}");
    let (st, v) = h
        .call(
            Method::POST,
            "/contract-tests?space=payments",
            PAY,
            Some(json!({"spec": spec, "targetUrl": format!("http://127.0.0.1:{other_port}")})),
        )
        .await;
    assert_eq!(st, 400, "{v}");
    assert!(
        v.to_string().contains("egress list of space payments"),
        "{v}"
    );
    let (st, v) = h
        .call(
            Method::POST,
            "/contract-tests?space=payments",
            PAY,
            Some(json!({"spec": spec, "targetUrl": target})),
        )
        .await;
    assert_eq!(st, 202, "{v}");
}

#[tokio::test]
async fn a_templated_host_is_found_in_every_form_of_a_url() {
    let (port, seen) = receiver().await;
    let h = H::start("", |_| {}).await;
    let forms = [
        "http:///{{request.query.h}}/a",
        "http:////{{request.query.h}}/b",
        "http://\\{{request.query.h}}/c",
        "http:/{{request.query.h}}/d",
    ];
    for (i, url) in forms.iter().enumerate() {
        let (st, v) = h
            .stub(ADMIN, "", json!({"request": {"urlPath": format!("/{i}")}, "response": {"status": 200}, "callbacks": [{"url": url, "maxAttempts": 1}]}))
            .await;
        assert_eq!(st, 201, "{v}");
        h.get(&format!("/{i}?h=127.0.0.1:{port}")).await;
    }
    let list = h.callbacks_until(|l| finished(l, forms.len())).await;
    for c in &list {
        assert_eq!(c["status"], "failed", "{c}");
        assert_eq!(c["templatedHost"], true, "{c}");
    }
    assert!(seen_paths(&seen).is_empty());
}

#[tokio::test]
async fn templated_callback_hosts_reach_private_addresses_only_when_listed() {
    let (port, seen) = receiver().await;
    let h = H::start("", |_| {}).await;
    let (st, v) = h
        .stub(ADMIN, "", json!({"request": {"urlPath": "/t"}, "response": {"status": 200}, "callbacks": [{"url": "{{request.query.u}}"}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    let (st, v) = h
        .stub(ADMIN, "", json!({"request": {"urlPath": "/s"}, "response": {"status": 200}, "callbacks": [{"url": format!("http://127.0.0.1:{port}/static")}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    let (st, v) = h
        .stub(ADMIN, "", json!({"request": {"urlPath": "/p"}, "response": {"status": 200}, "callbacks": [{"url": format!("http://127.0.0.1:{port}/{{{{request.query.p}}}}")}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    h.get("/s").await;
    h.get("/p?p=path-only").await;
    h.get(&format!("/t?u=http://127.0.0.1:{port}/literal"))
        .await;
    h.get(&format!("/t?u=http://localhost:{port}/resolved"))
        .await;
    let list = h.callbacks_until(|l| finished(l, 4)).await;
    assert_eq!(list.len(), 4, "{list:?}");
    let by_url = |part: &str| {
        list.iter()
            .find(|c| c["url"].as_str().unwrap().ends_with(part))
            .unwrap_or_else(|| panic!("{part}: {list:?}"))
    };
    assert_eq!(by_url("/static")["status"], "sent");
    assert!(by_url("/static").get("templatedHost").is_none());
    assert_eq!(by_url("/path-only")["status"], "sent");
    for part in ["/literal", "/resolved"] {
        let c = by_url(part);
        assert_eq!(c["status"], "failed", "{c}");
        assert_eq!(c["templatedHost"], true, "{c}");
        let err = c["lastError"].as_str().unwrap();
        assert!(
            err.starts_with("blocked by egress policy: the host"),
            "{err}"
        );
        assert!(err.contains("FASTMOCK_CALLBACK_ALLOWED_HOSTS"), "{err}");
        assert_eq!(c["attempts"], 1, "not retried: {c}");
    }
    assert!(
        by_url("/resolved")["lastError"]
            .as_str()
            .unwrap()
            .contains("localhost")
    );
    let paths = seen_paths(&seen);
    assert!(paths.contains(&"/static".to_string()));
    assert!(
        !paths.iter().any(|p| p == "/literal" || p == "/resolved"),
        "{paths:?}"
    );
    let hops = seen.lock().unwrap()[0]
        .1
        .get("x-fastmock-proxy-hops")
        .cloned();
    assert_eq!(hops.as_ref().and_then(|v| v.to_str().ok()), Some("1"));

    let listed = H::start("", |c| c.callback_allowed_hosts = vec!["localhost".into()]).await;
    let (st, v) = listed
        .stub(ADMIN, "", json!({"request": {"urlPath": "/t"}, "response": {"status": 200}, "callbacks": [{"url": "{{request.query.u}}"}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    listed
        .get(&format!("/t?u=http://localhost:{port}/listed"))
        .await;
    let list = listed.callbacks_until(|l| finished(l, 1)).await;
    assert_eq!(list[0]["status"], "sent", "{list:?}");
    assert!(seen_paths(&seen).contains(&"/listed".to_string()));
}

#[tokio::test]
async fn callbacks_that_loop_stop_at_the_hop_limit() {
    let h = H::start("", |_| {}).await;
    let (st, v) = h
        .stub(ADMIN, "", json!({"request": {"urlPath": "/loop"}, "response": {"status": 200}, "callbacks": [{"url": format!("{}/loop", h.data), "method": "GET"}]}))
        .await;
    assert_eq!(st, 201, "{v}");
    h.get("/loop").await;
    let list = h.callbacks_until(|l| finished(l, 4)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (_, v) = h.call(Method::GET, "/callbacks", ADMIN, None).await;
    let after = v["callbacks"].as_array().unwrap();
    assert_eq!(after.len(), 4, "{after:?}");
    assert_eq!(list.len(), 4);
    let failed: Vec<&Value> = after.iter().filter(|c| c["status"] == "failed").collect();
    assert_eq!(failed.len(), 1, "{after:?}");
    let err = failed[0]["lastError"].as_str().unwrap();
    assert!(err.contains("callback loop"), "{err}");
    assert_eq!(failed[0]["hops"], 4);
    assert_eq!(after.iter().filter(|c| c["status"] == "sent").count(), 3);
}

#[tokio::test]
async fn stub_secrets_bind_to_spaces() {
    let (port, seen) = receiver().await;
    let h = H::start(&access(port), |_| {}).await;
    let signed = |space: &str, path: &str, secret: &str| {
        json!({"request": {"urlPath": format!("/{space}/{path}")}, "response": {"status": 200},
            "callbacks": [{"url": format!("http://127.0.0.1:{port}/{space}-{path}"), "body": "x",
                "hmac": {"secretRef": secret, "header": "x-sig"}}]})
    };
    let (st, v) = h.stub(OPEN, "open", signed("open", "a", "pay-key")).await;
    assert_eq!(st, 400, "{v}");
    assert!(v.to_string().contains("not available to space open"), "{v}");
    let (st, v) = h
        .stub(PAY, "payments", signed("payments", "b", "shared-key"))
        .await;
    assert_eq!(st, 400, "{v}");
    let (st, v) = h
        .stub(OPEN, "open", signed("open", "c", "shared-key"))
        .await;
    assert_eq!(st, 201, "{v}");
    let (st, v) = h
        .stub(PAY, "payments", signed("payments", "d", "pay-key"))
        .await;
    assert_eq!(st, 201, "{v}");
    let (st, v) = h
        .stub(
            ADMIN,
            "",
            json!({"request": {"urlPath": "/global"}, "response": {"status": 200},
            "callbacks": [{"url": format!("http://127.0.0.1:{port}/global"), "body": "x",
                "hmac": {"secretRef": "pay-key", "header": "x-sig"}}]}),
        )
        .await;
    assert_eq!(st, 201, "{v}");
    for p in ["/open/c", "/payments/d", "/global"] {
        assert_eq!(h.get(p).await.status(), 200);
    }
    let list = h.callbacks_until(|l| finished(l, 3)).await;
    assert!(list.iter().all(|c| c["status"] == "sent"), "{list:?}");
    let seen = seen.lock().unwrap();
    for p in ["/open-c", "/payments-d", "/global"] {
        let (_, headers) = seen.iter().find(|(x, _)| x == p).expect(p);
        assert!(headers.contains_key("x-sig"), "{p}");
    }
}
