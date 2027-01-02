//! Upgrading a 0.1.0-dev15 installation in place: a PostgreSQL schema created by the migrations of
//! that release (frozen in `tests/data/migrations-0.1.0-dev15`), with managed tokens and audit
//! events stored the way that release stored them, and an OIDC session in Valkey in its format. The
//! current binary starts on that state and the old credentials and records keep working.
//!
//! Needs `FASTMOCK_TEST_DATABASE_URL` and `FASTMOCK_TEST_VALKEY_URL`; skipped without them.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::Duration;

use fastmock_server::auth::hash_token;
use fastmock_server::config::{Config, StorageKind};
use serde_json::{Value, json};
use sqlx::{Connection, Row};

const STATIC_ADMIN: &str = "fm_static_admin_token_for_upgrade_tests_0123456789";
const OLD_ADMIN: &str = "fm_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OLD_ALPHA: &str = "fm_fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const OLD_REVOKED: &str = "fm_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const SESSION_ID: &str = "c2Vzc2lvbi1vZi0wLjEuMC1kZXYxNS1mb3ItdGVzdHM";

const ACCESS: &str = r#"
spaces:
  - name: alpha
    pathPrefixes: [/alpha/]
  - name: beta
    pathPrefixes: [/beta/]
bindings:
  - subject: group:qa
    role: viewer
    spaces: ["*"]
"#;

fn prom() -> metrics_exporter_prometheus::PrometheusHandle {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    static H: OnceLock<metrics_exporter_prometheus::PrometheusHandle> = OnceLock::new();
    H.get_or_init(|| fastmock_server::telemetry::prometheus().unwrap())
        .clone()
}

fn dev15_migrations() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/migrations-0.1.0-dev15")
}

async fn applied(url: &str) -> Vec<(i64, bool)> {
    let mut c = sqlx::PgConnection::connect(url).await.unwrap();
    sqlx::query("select version, success from _sqlx_migrations order by version")
        .fetch_all(&mut c)
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get::<i64, _>(0), r.get::<bool, _>(1)))
        .collect()
}

/// The state a 0.1.0-dev15 server leaves behind: its schema, three managed tokens (a global
/// admin, an editor in space alpha and a revoked one) and two audit events.
async fn dev15_database(admin_url: &str) -> String {
    let db = format!("fm_upg_{}", uuid::Uuid::new_v4().simple());
    let mut c = sqlx::PgConnection::connect(admin_url).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {db}")))
        .execute(&mut c)
        .await
        .unwrap();
    let url = format!("{}/{}", admin_url.rsplit_once('/').unwrap().0, db);
    let mut c = sqlx::PgConnection::connect(&url).await.unwrap();
    sqlx::migrate::Migrator::new(dev15_migrations())
        .await
        .unwrap()
        .run(&mut c)
        .await
        .unwrap();
    let token = |name: &str, value: &str, role: &str, spaces: &[&str], global: bool| {
        let spaces: Vec<String> = spaces.iter().map(|s| s.to_string()).collect();
        sqlx::query(
            "insert into fm_api_tokens (id, name, sha256, role, spaces, global, description, created_by, created_at, expires_at, last_used_at, revoked_at, revoked, parent_id)
             values ($1, $2, $3, $4, $5, $6, 'created by 0.1.0-dev15', 'ops', now() - interval '2 days', now() + interval '30 days', null, null, false, null)",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(name.to_string())
        .bind(hash_token(value))
        .bind(role.to_string())
        .bind(spaces)
        .bind(global)
    };
    token("ci-old", OLD_ADMIN, "admin", &[], true)
        .execute(&mut c)
        .await
        .unwrap();
    token("alpha-old", OLD_ALPHA, "editor", &["alpha"], false)
        .execute(&mut c)
        .await
        .unwrap();
    token("gone-old", OLD_REVOKED, "viewer", &[], true)
        .execute(&mut c)
        .await
        .unwrap();
    sqlx::query("update fm_api_tokens set revoked = true, revoked_at = now() - interval '1 day' where name = 'gone-old'")
        .execute(&mut c)
        .await
        .unwrap();
    for (action, principal, kind, space) in [
        ("token.create", "ops", "token", None),
        ("stub.create", "alpha-old", "apiToken", Some("alpha")),
    ] {
        sqlx::query(
            "insert into fm_audit (at, principal, role, action, detail, principal_kind, space)
             values (now() - interval '1 hour', $1, 'admin', $2, $3, $4, $5)",
        )
        .bind(principal)
        .bind(action)
        .bind(json!({"note": "written by 0.1.0-dev15"}))
        .bind(kind)
        .bind(space)
        .execute(&mut c)
        .await
        .unwrap();
    }
    url
}

#[tokio::test]
async fn a_dev15_installation_upgrades_in_place() {
    let (Ok(admin_url), Ok(valkey_url)) = (
        std::env::var("FASTMOCK_TEST_DATABASE_URL"),
        std::env::var("FASTMOCK_TEST_VALKEY_URL"),
    ) else {
        eprintln!(
            "FASTMOCK_TEST_DATABASE_URL/FASTMOCK_TEST_VALKEY_URL not set: upgrade test skipped"
        );
        return;
    };
    let url = dev15_database(&admin_url).await;
    let before = applied(&url).await;
    assert_eq!(before.len(), 17, "{before:?}");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin = format!("http://{}", listener.local_addr().unwrap());
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}/realms/old", closed.local_addr().unwrap());
    drop(closed);
    let vars: HashMap<&str, String> = HashMap::from([
        ("OIDC_ISSUER", issuer),
        ("OIDC_CLIENT_ID", "fastmock".to_string()),
        ("OIDC_CLIENT_SECRET", "upgrade-test-secret".to_string()),
        (
            "OIDC_REDIRECT_URL",
            format!("{admin}/__admin/auth/callback"),
        ),
        ("OIDC_INSECURE_COOKIE", "true".to_string()),
    ]);
    let mut cfg = Config::for_tests(
        StorageKind::Postgres {
            database_url: url.clone(),
            valkey_url,
            valkey_prefix: format!("upg:{}:", uuid::Uuid::new_v4().simple()),
            max_connections: 5,
            options: Default::default(),
        },
        vec![format!("ops:admin:{}", hash_token(STATIC_ADMIN))],
    );
    cfg.plugins = Some(vec![]);
    cfg.oidc = fastmock_server::oidc::settings::from_env(&|k| vars.get(k).cloned()).unwrap();
    let dir = std::env::temp_dir().join(format!("fm-upg-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("access.yaml"), ACCESS).unwrap();
    cfg.access_file = Some(dir.join("access.yaml"));
    let (app, _data, admin_router, _policy) = fastmock_server::build(cfg, prom()).await.unwrap();
    tokio::spawn(async move { axum::serve(listener, admin_router).await.unwrap() });
    app.ready.store(true, Ordering::SeqCst);

    let after = applied(&url).await;
    assert!(after.iter().all(|(_, ok)| *ok), "{after:?}");
    let versions: BTreeSet<i64> = after.iter().map(|(v, _)| *v).collect();
    assert!(
        before.iter().all(|(v, _)| versions.contains(v)),
        "{before:?} -> {after:?}"
    );

    let now = chrono::Utc::now().timestamp_millis();
    let record = json!({"name": "alice", "groups": ["qa"], "created": now, "lastSeen": now});
    app.stores
        .hot
        .set(
            &format!(
                "oidc:session:{}",
                fastmock_server::oidc::session::digest(SESSION_ID)
            ),
            &record.to_string(),
            Some(Duration::from_secs(600)),
        )
        .await
        .unwrap();

    let http = reqwest::Client::new();
    let get = |path: &str, auth: Option<&str>, cookie: Option<&str>| {
        let mut rb = http.get(format!("{admin}/__admin{path}"));
        if let Some(t) = auth {
            rb = rb.bearer_auth(t);
        }
        if let Some(c) = cookie {
            rb = rb.header("cookie", c);
        }
        rb.send()
    };
    let json_of = |r: reqwest::Response| async move {
        let status = r.status().as_u16();
        (status, r.json::<Value>().await.unwrap_or(Value::Null))
    };

    let (s, v) = json_of(get("/info", Some(OLD_ADMIN), None).await.unwrap()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["principal"]["name"], "ci-old");
    assert_eq!(v["principal"]["kind"], "apiToken");
    assert_eq!(v["principal"]["role"], "admin");
    assert_eq!(v["storage"], "postgres+valkey");

    let stub = json!({
        "request": {"method": "GET", "urlPath": "/alpha/upgraded"},
        "response": {"status": 200, "body": "ok"},
        "space": "alpha"
    });
    let r = http
        .post(format!("{admin}/__admin/stubs"))
        .bearer_auth(OLD_ALPHA)
        .json(&stub)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 201, "{}", r.text().await.unwrap());
    let (s, v) = json_of(get("/tokens/self", Some(OLD_ALPHA), None).await.unwrap()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["name"], "alpha-old");
    assert_eq!(v["spaces"], json!(["alpha"]));
    assert_eq!(v["global"], false);
    let (s, _) = json_of(get("/audit", Some(OLD_ALPHA), None).await.unwrap()).await;
    assert_eq!(s, 403);

    let r = get("/info", Some(OLD_REVOKED), None).await.unwrap();
    assert_eq!(r.status().as_u16(), 401);

    let (s, v) = json_of(get("/tokens", Some(STATIC_ADMIN), None).await.unwrap()).await;
    assert_eq!(s, 200, "{v}");
    let tokens = v["tokens"].as_array().unwrap();
    let by_name = |n: &str| tokens.iter().find(|t| t["name"] == n).unwrap().clone();
    assert_eq!(by_name("ci-old")["status"], "active");
    assert_eq!(by_name("ci-old")["description"], "created by 0.1.0-dev15");
    assert_eq!(by_name("alpha-old")["spaces"], json!(["alpha"]));
    assert_eq!(by_name("gone-old")["status"], "revoked");

    let mut used = false;
    for _ in 0..50 {
        let mut c = sqlx::PgConnection::connect(&url).await.unwrap();
        used =
            sqlx::query("select last_used_at is not null from fm_api_tokens where name = 'ci-old'")
                .fetch_one(&mut c)
                .await
                .unwrap()
                .get::<bool, _>(0);
        if used {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(used, "the last use of an old token is recorded");

    let (s, v) = json_of(
        get("/audit?action=stub.create", Some(STATIC_ADMIN), None)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let events = v["events"].as_array().unwrap();
    let old = events
        .iter()
        .find(|e| e["principal"] == "alpha-old" && !e["detail"]["note"].is_null())
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(old["space"], "alpha");
    assert_eq!(old["detail"]["note"], "written by 0.1.0-dev15");
    assert!(
        events
            .iter()
            .any(|e| e["principal"] == "alpha-old" && e["detail"]["note"].is_null()),
        "the stub created after the upgrade is audited next to the old event: {v}"
    );
    let (s, v) = json_of(
        get("/audit?action=token.create", Some(STATIC_ADMIN), None)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["principal"] == "ops" && e["detail"]["note"] == "written by 0.1.0-dev15"),
        "{v}"
    );

    let cookie = format!("fastmock_session={SESSION_ID}");
    let (s, v) = json_of(get("/info", None, Some(&cookie)).await.unwrap()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["principal"]["name"], "alice");
    assert_eq!(v["principal"]["kind"], "user");
    assert_eq!(v["principal"]["groups"], json!(["qa"]));
    assert_eq!(
        v["principal"]["permissions"]["allSpaces"]
            .as_array()
            .map(|a| a.contains(&json!("stubs:read"))),
        Some(true),
        "{v}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
