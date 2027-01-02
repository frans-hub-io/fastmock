//! Limits of connections and of the data in flight, through the listeners as the server starts them.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fastmock_core::budget::Budget;
use fastmock_server::auth::hash_token;
use fastmock_server::config::{Config, StorageKind};
use fastmock_server::limits::ConnectionLimits;
use fastmock_server::tls::{Bounds, ListenOptions, serve_with};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::watch;

const ADMIN: &str = "fm_admin_token_for_limit_tests_00001";
const MIB: usize = 1024 * 1024;

fn prom() -> metrics_exporter_prometheus::PrometheusHandle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    static H: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| fastmock_server::telemetry::prometheus().unwrap())
        .clone()
}

fn config() -> Config {
    Config::for_tests(
        StorageKind::Memory,
        vec![format!("ops:admin:{}", hash_token(ADMIN))],
    )
}

struct Server {
    data: SocketAddr,
    budget: Budget,
    _shutdown: watch::Sender<bool>,
}

impl Server {
    async fn start(cfg: Config, stubs: &[Value]) -> Self {
        let dl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let al = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (da, aa) = (dl.local_addr().unwrap(), al.local_addr().unwrap());
        let (app, data, admin, _) = fastmock_server::build(cfg, prom()).await.unwrap();
        let (tx, rx) = watch::channel(false);
        let l = app.cfg.limits.clone();
        let opts = ListenOptions {
            header_read_timeout: Duration::from_secs(30),
            drain: Duration::from_secs(1),
            max_concurrent_streams: 100,
            bounds: Some(Bounds {
                connections: ConnectionLimits::new(
                    "fastmock_connections",
                    "data",
                    l.connections,
                    l.connections_per_ip,
                    l.proxy_cidrs.clone(),
                ),
                budget: app.budget.clone(),
                limits: l,
            }),
        };
        tokio::spawn(serve_with(dl, data, None, rx, opts));
        tokio::spawn(async move { axum::serve(al, admin).await.unwrap() });
        app.ready.store(true, Ordering::SeqCst);
        for s in stubs {
            let r = reqwest::Client::new()
                .post(format!("http://{aa}/__admin/stubs"))
                .bearer_auth(ADMIN)
                .json(s)
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success(), "{}", r.text().await.unwrap());
        }
        Self {
            data: da,
            budget: app.budget.clone(),
            _shutdown: tx,
        }
    }

    /// A connection from `127.0.0.<from>`.
    async fn connect(&self, from: u8) -> TcpStream {
        let s = TcpSocket::new_v4().unwrap();
        s.bind(SocketAddr::from(([127, 0, 0, from], 0))).unwrap();
        s.connect(self.data).await.unwrap()
    }

    async fn post(&self, from: u8, body: usize) -> u16 {
        let mut s = self.connect(from).await;
        s.write_all(&head("/echo", body)).await.unwrap();
        let _ = s.write_all(&vec![b'x'; body]).await;
        status(&mut s).await
    }
}

fn ok_stub() -> Value {
    json!({"request": {"urlPath": "/echo"}, "response": {"status": 200, "body": "ok"}})
}

fn head(path: &str, length: usize) -> Vec<u8> {
    format!("POST {path} HTTP/1.1\r\nhost: mock.example.com\r\ncontent-length: {length}\r\n\r\n")
        .into_bytes()
}

/// The status of the next answer, 0 when the connection closed without one.
async fn status(s: &mut TcpStream) -> u16 {
    let mut buf = vec![0; 1024];
    let n = tokio::time::timeout(Duration::from_secs(15), s.read(&mut buf))
        .await
        .expect("an answer in time")
        .unwrap_or(0);
    std::str::from_utf8(&buf[..n])
        .ok()
        .and_then(|t| t.split(' ').nth(1)?.parse().ok())
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn one_address_gets_only_its_connections() {
    let mut cfg = config();
    cfg.limits.connections = 6;
    cfg.limits.connections_per_ip = 3;
    let s = Server::start(cfg, &[ok_stub()]).await;
    let mut held = Vec::new();
    for _ in 0..3 {
        let mut c = s.connect(1).await;
        c.write_all(&head("/echo", 0)).await.unwrap();
        assert_eq!(status(&mut c).await, 200);
        held.push(c);
    }
    assert_eq!(s.post(1, 10).await, 503);
    assert_eq!(s.post(2, 10).await, 200);
    held.pop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.post(1, 10).await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn proxies_are_not_limited_per_address() {
    let mut cfg = config();
    cfg.limits.connections_per_ip = 1;
    cfg.limits.proxy_cidrs = vec!["127.0.0.1/32".parse().unwrap()];
    let s = Server::start(cfg, &[ok_stub()]).await;
    let _held = s.connect(1).await;
    assert_eq!(s.post(1, 10).await, 200);
    let _held = s.connect(2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.post(2, 10).await, 503);
}

#[tokio::test(flavor = "multi_thread")]
async fn unfinished_requests_of_one_address_leave_room_for_others() {
    let mut cfg = config();
    cfg.max_body_bytes = 2 * MIB;
    cfg.max_inflight_body_bytes = 16 * MIB;
    let s = Server::start(cfg, &[ok_stub()]).await;
    let mut held = Vec::new();
    for n in 0..60 {
        let mut c = s.connect(1).await;
        let sent = if n % 2 == 0 {
            c.write_all(&head("/echo", 2 * MIB)).await.unwrap();
            vec![b'x'; 2 * MIB - 1]
        } else {
            c.write_all(b"GET /echo HTTP/1.1\r\nhost: x\r\nx-long: ")
                .await
                .unwrap();
            vec![b'x'; 60_000]
        };
        let (read, mut write) = c.into_split();
        tokio::spawn(async move {
            let _ = write.write_all(&sent).await;
            std::future::pending::<()>().await;
        });
        held.push(read);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let used = s.budget.held();
    assert!((4 * MIB..=8 * MIB).contains(&used), "{used}");
    assert_eq!(s.post(2, 2 * MIB).await, 200);
    assert_eq!(s.post(1, 2 * MIB).await, 503);
    drop(held);
}

#[tokio::test(flavor = "multi_thread")]
async fn unfinished_grpc_messages_are_counted() {
    let mut cfg = config();
    cfg.max_body_bytes = 2 * MIB;
    cfg.max_inflight_body_bytes = 16 * MIB;
    let s = Server::start(cfg, &[ok_stub()]).await;
    let mut held = Vec::new();
    for _ in 0..150 {
        let mut c = s.connect(1).await;
        let n = 64 * 1024;
        let head = format!(
            "POST /grpc.reflection.v1.ServerReflection/ServerReflectionInfo HTTP/1.1\r\nhost: x\r\ncontent-type: application/grpc-web+proto\r\ncontent-length: {}\r\n\r\n",
            n + 5
        );
        c.write_all(head.as_bytes()).await.unwrap();
        c.write_all(&[0, 0, 1, 0, 0]).await.unwrap();
        c.write_all(&vec![0; n - 10]).await.unwrap();
        held.push(c);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let used = s.budget.held();
    assert!((6 * MIB..=8 * MIB).contains(&used), "{used}");
    assert_eq!(s.post(2, MIB).await, 200);
    drop(held);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(s.budget.held() < MIB, "{}", s.budget.held());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_websocket_upgrade_has_a_small_body() {
    let ws = json!({"request": {"urlPath": "/ws"},
        "response": {"websocket": {"echo": true}}});
    let s = Server::start(config(), &[ws]).await;
    let upgrade = |n: usize| {
        format!(
            "GET /ws HTTP/1.1\r\nhost: x\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\ncontent-length: {n}\r\n\r\n{}",
            "x".repeat(n)
        )
    };
    let mut small = s.connect(1).await;
    small.write_all(upgrade(0).as_bytes()).await.unwrap();
    assert_eq!(status(&mut small).await, 101);
    assert!(s.budget.held() > 0);
    let mut large = s.connect(1).await;
    large.write_all(upgrade(100_000).as_bytes()).await.unwrap();
    assert_eq!(status(&mut large).await, 413);
}
