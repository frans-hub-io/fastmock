//! OIDC sign-in for the UI (authorization code flow with PKCE, backend for frontend) and OIDC bearer
//! JWTs for the admin API.

/// JWT validation from the platform crate `franshub-oidc`.
pub use franshub_oidc::jwt;
mod gate;
pub mod identity;
pub mod routes;
pub mod session;
pub mod settings;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use axum::http::{HeaderMap, header};
use reqwest::Url;
use serde_json::{Map, Value};

/// User identity from an ID token, userinfo or an API bearer token.
pub use franshub_oidc::Identity;
pub use franshub_oidc::{claim, cookie_value, groups_of, pkce_challenge};
pub use settings::OidcSettings;

use crate::access::PrincipalKind;
use crate::auth::{Authenticator, Principal};
use jwt::{Expect, JwkSet, JwtError};
use session::{Lifetimes, PendingLogin};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const JWKS_REFRESH_EVERY: Duration = Duration::from_secs(3600);
/// The same unknown `kid` triggers at most one JWKS refresh per this interval.
pub const JWKS_MIN_REFRESH: Duration = Duration::from_secs(60);
/// Refreshes for unknown keys are at least this far apart, whatever the `kid`.
pub const JWKS_MIN_AGE: Duration = Duration::from_secs(5);
const MAX_UNKNOWN_KIDS: usize = 256;

/// Refreshes triggered by unknown keys: when the last one ran, and the `kid`s it did not find.
#[derive(Default)]
struct Refreshes {
    last: Option<Instant>,
    unknown: HashMap<String, Instant>,
}
/// Audit entries about failed sign-ins without a user: anybody can cause them.
const UNKNOWN_FAILURES: f64 = 100.0;
const UNKNOWN_FAILURES_PER_SECOND: f64 = 10.0;

/// The endpoints of the provider, from its discovery document.
#[derive(Debug)]
pub struct Provider {
    authorization: Url,
    token: Url,
    jwks_uri: Url,
    userinfo: Option<Url>,
    end_session: Option<Url>,
    /// `client_secret_basic` (default) or `client_secret_post`.
    basic_auth: bool,
}

#[derive(Debug)]
enum DiscoveryError {
    /// Network trouble or an error status: retried.
    Unreachable(anyhow::Error),
    /// The provider answers with a document FastMock must not use.
    Invalid(anyhow::Error),
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

pub struct Oidc {
    pub settings: OidcSettings,
    http: reqwest::Client,
    /// For the token endpoint: never follows redirects, so the client credentials go only to the
    /// discovered endpoint.
    token_http: reqwest::Client,
    hosts: Arc<Vec<String>>,
    provider: RwLock<Option<Arc<Provider>>>,
    jwks: RwLock<Arc<JwkSet>>,
    refreshed: tokio::sync::Mutex<Refreshes>,
    unknown_failures: Mutex<Bucket>,
    exchanges: gate::ExchangeGate,
    /// `None` with `FASTMOCK_OIDC_BIND_IDENTITY=false`: only the user name counts.
    owners: Option<identity::Owners>,
    seal: franshub_oidc::LoginSeal,
    used: session::UsedLogins,
}

fn load_ca(path: &std::path::Path) -> anyhow::Result<Vec<reqwest::Certificate>> {
    let pem = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("reading FASTMOCK_OIDC_CA_FILE {}: {e}", path.display()))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|e| anyhow::anyhow!("parsing FASTMOCK_OIDC_CA_FILE {}: {e}", path.display()))?;
    if certs.is_empty() {
        bail!(
            "FASTMOCK_OIDC_CA_FILE {} contains no PEM certificates",
            path.display()
        );
    }
    Ok(certs)
}

fn host_of(u: &Url) -> Option<String> {
    u.host_str().map(str::to_ascii_lowercase)
}

/// Egress rule of the OIDC client: https to the issuer host or an allowed host; plain http only to
/// loopback addresses.
fn egress_ok(hosts: &[String], u: &Url) -> bool {
    let scheme_ok = match u.scheme() {
        "https" => true,
        "http" => settings::is_loopback(u),
        _ => false,
    };
    scheme_ok
        && u.username().is_empty()
        && u.password().is_none()
        && host_of(u).is_some_and(|h| hosts.contains(&h))
}

async fn read_limited(mut resp: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        bail!("response larger than {MAX_RESPONSE_BYTES} bytes");
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > MAX_RESPONSE_BYTES {
            bail!("response larger than {MAX_RESPONSE_BYTES} bytes");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn clean_name(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && s.len() <= session::MAX_NAME_BYTES && !s.chars().any(char::is_control))
        .then(|| s.to_string())
}

fn form_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// An OAuth error code from an IdP response, safe to log.
fn error_code(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
        .filter(|e| {
            e.len() <= 64
                && e.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .unwrap_or_else(|| "unknown".into())
}

/// Who a valid API bearer token stands for.
pub enum Bearer {
    Principal(Principal),
    /// No binding applies to the user or its groups.
    NoBinding(String),
    /// The user name belongs to another subject of the provider.
    OtherIdentity(String),
}

/// Why an API bearer token was not accepted.
pub enum BearerError {
    Invalid(JwtError),
    Store(anyhow::Error),
}

impl From<JwtError> for BearerError {
    fn from(e: JwtError) -> Self {
        Self::Invalid(e)
    }
}

impl Oidc {
    /// An OIDC client; `identities` remembers which subject a user name belongs to.
    pub fn new(
        settings: OidcSettings,
        identities: Arc<dyn identity::IdentityStore>,
    ) -> anyhow::Result<Arc<Self>> {
        let owners = settings
            .bind_identity
            .then(|| identity::Owners::new(identities));
        let mut hosts: Vec<String> =
            vec![host_of(&settings.issuer_url).context("FASTMOCK_OIDC_ISSUER has no host")?];
        for h in &settings.allowed_hosts {
            if !hosts.contains(h) {
                hosts.push(h.clone());
            }
        }
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let hosts = Arc::new(hosts);
        let roots = match &settings.ca_file {
            Some(p) => load_ca(p)?,
            None => vec![],
        };
        let client = |policy: reqwest::redirect::Policy| {
            let mut builder = reqwest::Client::builder();
            for c in &roots {
                builder = builder.add_root_certificate(c.clone());
            }
            builder
                .redirect(policy)
                .timeout(HTTP_TIMEOUT)
                .connect_timeout(Duration::from_secs(5))
                .user_agent(concat!("FastMock/", env!("CARGO_PKG_VERSION")))
                .build()
                .context("building the OIDC HTTP client")
        };
        let allowed = hosts.clone();
        let http = client(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 3 {
                attempt.error("too many redirects")
            } else if egress_ok(&allowed, attempt.url()) {
                attempt.follow()
            } else {
                attempt
                    .error("redirect to a host outside the issuer and FASTMOCK_OIDC_ALLOWED_HOSTS")
            }
        }))?;
        let token_http = client(reqwest::redirect::Policy::none())?;
        metrics::gauge!("fastmock_oidc_ready").set(0.0);
        let seal = franshub_oidc::LoginSeal::new(
            settings.issuer_url.as_str(),
            &settings.client_id,
            &settings.client_secret,
        );
        Ok(Arc::new(Self {
            settings,
            http,
            token_http,
            hosts,
            provider: RwLock::new(None),
            jwks: RwLock::new(Arc::new(JwkSet::default())),
            refreshed: tokio::sync::Mutex::new(Refreshes::default()),
            unknown_failures: Mutex::new(Bucket {
                tokens: UNKNOWN_FAILURES,
                at: Instant::now(),
            }),
            exchanges: gate::ExchangeGate::new(),
            owners,
            seal,
            used: session::UsedLogins::default(),
        }))
    }

    pub fn lifetimes(&self) -> Lifetimes {
        Lifetimes {
            ttl: self.settings.session_ttl,
            idle: self.settings.session_idle,
        }
    }

    pub fn provider(&self) -> Option<Arc<Provider>> {
        self.provider
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn keys(&self) -> Arc<JwkSet> {
        self.jwks.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn api_enabled(&self) -> bool {
        self.settings.api_audience.is_some()
    }

    fn check_egress(&self, u: &Url) -> anyhow::Result<()> {
        if !egress_ok(&self.hosts, u) {
            bail!(
                "{} is outside the issuer host and FASTMOCK_OIDC_ALLOWED_HOSTS",
                u.host_str().unwrap_or_default()
            );
        }
        Ok(())
    }

    async fn get_json(&self, u: &Url, bearer: Option<&str>) -> anyhow::Result<(u16, Vec<u8>)> {
        self.check_egress(u)?;
        let mut rb = self
            .http
            .get(u.clone())
            .header(header::ACCEPT, "application/json");
        if let Some(t) = bearer {
            rb = rb.bearer_auth(t);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.without_url()))?;
        let status = resp.status().as_u16();
        Ok((status, read_limited(resp).await?))
    }

    fn endpoint(
        &self,
        doc: &Value,
        name: &str,
        required: bool,
    ) -> Result<Option<Url>, DiscoveryError> {
        let Some(raw) = doc.get(name).and_then(Value::as_str) else {
            if required {
                return Err(DiscoveryError::Invalid(anyhow::anyhow!(
                    "the discovery document has no {name}"
                )));
            }
            return Ok(None);
        };
        let u = Url::parse(raw)
            .map_err(|e| DiscoveryError::Invalid(anyhow::anyhow!("{name} is not a URL: {e}")))?;
        if !egress_ok(&self.hosts, &u) {
            return Err(DiscoveryError::Invalid(anyhow::anyhow!(
                "{name} points to {}://{}, which is neither the issuer host nor listed in FASTMOCK_OIDC_ALLOWED_HOSTS (plain http is accepted only on loopback addresses)",
                u.scheme(),
                u.host_str().unwrap_or_default()
            )));
        }
        Ok(Some(u))
    }

    async fn fetch_jwks(&self, uri: &Url) -> anyhow::Result<JwkSet> {
        let (status, body) = self.get_json(uri, None).await?;
        if status != 200 {
            bail!("the JWKS endpoint answered {status}");
        }
        JwkSet::parse(&body)
    }

    async fn discover(&self) -> Result<(), DiscoveryError> {
        let base = self.settings.issuer.trim_end_matches('/');
        let url = Url::parse(&format!("{base}/.well-known/openid-configuration"))
            .map_err(|e| DiscoveryError::Invalid(e.into()))?;
        let (status, body) = self
            .get_json(&url, None)
            .await
            .map_err(DiscoveryError::Unreachable)?;
        if status != 200 {
            return Err(DiscoveryError::Unreachable(anyhow::anyhow!(
                "the discovery endpoint answered {status}"
            )));
        }
        let doc: Value = serde_json::from_slice(&body).map_err(|e| {
            DiscoveryError::Unreachable(anyhow::anyhow!("the discovery document is not JSON: {e}"))
        })?;
        if doc.get("issuer").and_then(Value::as_str) != Some(self.settings.issuer.as_str()) {
            return Err(DiscoveryError::Invalid(anyhow::anyhow!(
                "the discovery document names issuer {:?}, not FASTMOCK_OIDC_ISSUER {:?}",
                doc.get("issuer")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                self.settings.issuer
            )));
        }
        let strings = |name: &str| -> Option<Vec<String>> {
            doc.get(name).and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
        };
        if let Some(m) = strings("code_challenge_methods_supported")
            && !m.iter().any(|x| x == "S256")
        {
            return Err(DiscoveryError::Invalid(anyhow::anyhow!(
                "the provider does not support PKCE with S256"
            )));
        }
        let basic_auth = match strings("token_endpoint_auth_methods_supported") {
            None => true,
            Some(m) if m.iter().any(|x| x == "client_secret_basic") => true,
            Some(m) if m.iter().any(|x| x == "client_secret_post") => false,
            Some(_) => {
                return Err(DiscoveryError::Invalid(anyhow::anyhow!(
                    "the token endpoint supports neither client_secret_basic nor client_secret_post"
                )));
            }
        };
        let req = |n| self.endpoint(&doc, n, true).map(Option::unwrap);
        let provider = Provider {
            authorization: req("authorization_endpoint")?,
            token: req("token_endpoint")?,
            jwks_uri: req("jwks_uri")?,
            userinfo: self.endpoint(&doc, "userinfo_endpoint", false)?,
            end_session: self.endpoint(&doc, "end_session_endpoint", false)?,
            basic_auth,
        };
        let keys = self
            .fetch_jwks(&provider.jwks_uri)
            .await
            .map_err(DiscoveryError::Unreachable)?;
        tracing::info!(issuer = %self.settings.issuer, keys = keys.len(), "OIDC provider discovered");
        *self.jwks.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(keys);
        *self.provider.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(provider));
        metrics::gauge!("fastmock_oidc_ready").set(1.0);
        Ok(())
    }

    /// First discovery at start-up: a provider document FastMock must not use stops the start; an
    /// unreachable provider is retried in the background while the server runs (SSO answers 503).
    pub async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        match tokio::time::timeout(STARTUP_DISCOVERY_TIMEOUT, self.discover()).await {
            Ok(Ok(())) => {}
            Ok(Err(DiscoveryError::Invalid(e))) => {
                return Err(e.context(format!(
                    "OIDC discovery for {} failed",
                    self.settings.issuer
                )));
            }
            Ok(Err(DiscoveryError::Unreachable(e))) => {
                tracing::warn!(issuer = %self.settings.issuer, error = %e, "OIDC provider unreachable; retrying in the background, SSO answers 503 until then");
            }
            Err(_) => {
                tracing::warn!(issuer = %self.settings.issuer, "OIDC discovery timed out; retrying in the background, SSO answers 503 until then");
            }
        }
        tokio::spawn(background(Arc::downgrade(self)));
        Ok(())
    }

    /// Refreshes the JWKS when the token's `kid` is unknown: a `kid` that a refresh did not find waits
    /// [`JWKS_MIN_REFRESH`], any other at most [`JWKS_MIN_AGE`], so unknown keys cannot hold back a
    /// real key rotation for long.
    async fn refresh_for(&self, kid: Option<&str>) -> bool {
        let mut st = self.refreshed.lock().await;
        if let Some(k) = kid
            && self.keys().knows(k)
        {
            return true;
        }
        let key = kid.unwrap_or_default().to_string();
        if st
            .unknown
            .get(&key)
            .is_some_and(|t| t.elapsed() < JWKS_MIN_REFRESH)
            || st.last.is_some_and(|t| t.elapsed() < JWKS_MIN_AGE)
        {
            return false;
        }
        let Some(p) = self.provider() else {
            return false;
        };
        st.last = Some(Instant::now());
        match self.fetch_jwks(&p.jwks_uri).await {
            Ok(keys) => {
                tracing::info!(keys = keys.len(), "OIDC signing keys refreshed");
                if kid.is_none_or(|k| !keys.knows(k)) {
                    if st.unknown.len() >= MAX_UNKNOWN_KIDS {
                        st.unknown.retain(|_, t| t.elapsed() < JWKS_MIN_REFRESH);
                        if st.unknown.len() >= MAX_UNKNOWN_KIDS {
                            st.unknown.clear();
                        }
                    }
                    st.unknown.insert(key, Instant::now());
                }
                *self.jwks.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(keys);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "refreshing the OIDC signing keys failed");
                false
            }
        }
    }

    /// Validates a JWT; an unknown signing key triggers one rate-limited JWKS refresh.
    pub async fn validate(
        &self,
        token: &str,
        audience: &str,
        nonce: Option<&str>,
        id_token: bool,
    ) -> Result<Map<String, Value>, JwtError> {
        let expect = |now| Expect {
            issuer: &self.settings.issuer,
            audience,
            nonce,
            check_azp: id_token,
            require_iat: id_token,
            now,
            algs: &jwt::ALL_ALGS,
        };
        let now = chrono::Utc::now().timestamp();
        match jwt::verify(token, &self.keys(), &expect(now)) {
            Err(JwtError::UnknownKey) => {
                if self.refresh_for(jwt::kid_of(token).as_deref()).await {
                    jwt::verify(token, &self.keys(), &expect(now))
                } else {
                    Err(JwtError::UnknownKey)
                }
            }
            r => r,
        }
    }

    /// The user name and groups of a set of claims. With `email` as the username claim, the address
    /// counts only when `email_verified` is true.
    pub fn identity(&self, claims: &Map<String, Value>) -> (Option<String>, Option<Vec<String>>) {
        let verified = self.settings.username_claim != "email"
            || claims.get("email_verified") == Some(&Value::Bool(true));
        let name = claim(claims, &self.settings.username_claim)
            .filter(|_| verified)
            .and_then(Value::as_str)
            .and_then(clean_name);
        let groups = claim(claims, &self.settings.groups_claim).map(groups_of);
        (name, groups)
    }

    /// The principal of an API bearer JWT. The username claim falls back to `sub`.
    pub async fn bearer_principal(
        &self,
        auth: &Authenticator,
        token: &str,
    ) -> Result<Bearer, BearerError> {
        let audience = self.settings.api_audience.as_deref().unwrap_or_default();
        let claims = self.validate(token, audience, None, false).await?;
        let (name, groups) = self.identity(&claims);
        let name = name
            .or_else(|| {
                claims
                    .get("sub")
                    .and_then(Value::as_str)
                    .and_then(clean_name)
            })
            .ok_or(JwtError::Claims("sub"))?;
        let identity = Identity {
            name,
            groups: groups.unwrap_or_default(),
        };
        let principal = match user_principal(auth, identity) {
            Ok(p) => p,
            Err(id) => return Ok(Bearer::NoBinding(id.name)),
        };
        let owns = self.owns_name(audience, &principal.name, &claims).await;
        Ok(match owns.map_err(BearerError::Store)? {
            true => Bearer::Principal(principal),
            false => Bearer::OtherIdentity(principal.name),
        })
    }

    /// Whether the subject of `claims` may use the user name, for tokens of `audience` (the client id or
    /// the API audience). A name without a subject becomes this one's, so ask only for a user that has
    /// access.
    pub async fn owns_name(
        &self,
        audience: &str,
        name: &str,
        claims: &Map<String, Value>,
    ) -> anyhow::Result<bool> {
        let Some(owners) = &self.owners else {
            return Ok(true);
        };
        let sub = claims.get("sub").and_then(Value::as_str).unwrap_or("");
        // A sign-in starts a session of hours, so it always asks the store.
        let cached = audience != self.settings.client_id;
        let record = match cached && self.settings.pairwise_subjects {
            true => audience,
            false => "",
        };
        let ok = !sub.is_empty()
            && owners
                .owns(&self.settings.issuer, record, name, sub, cached)
                .await?;
        if !ok {
            metrics::counter!("fastmock_admin_auth_failures_total", "reason" => "identity")
                .increment(1);
            tracing::warn!(target: "audit", principal = %name, "request rejected: the user name belongs to another identity of the provider, or the token has no subject; an administrator can release the name");
        }
        Ok(ok)
    }

    /// Gives a user name free and ends its sessions: the next identity that signs in with the name gets
    /// it. Returns whether the name had an identity. Other replicas follow within ten seconds.
    pub async fn release_name(
        &self,
        hot: &dyn fastmock_core::HotStore,
        name: &str,
    ) -> anyhow::Result<bool> {
        let released = match &self.owners {
            Some(o) => o.release(name).await?,
            None => false,
        };
        let sessions = session::Sessions {
            hot,
            life: self.lifetimes(),
        };
        sessions.end_all(name).await?;
        Ok(released)
    }

    /// Waits for the turn to send a token request; `None` when none came in time.
    pub async fn exchange_turn(
        &self,
        client: franshub_http::ClientAddr,
    ) -> Option<gate::ExchangeTurn<'_>> {
        self.exchanges.turn(client).await
    }

    /// Whether one more failed sign-in without a user goes into the audit log (burst 100, 10 per second).
    pub fn audits_unknown_failure(&self) -> bool {
        let mut b = self
            .unknown_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        b.tokens = (b.tokens
            + now.duration_since(b.at).as_secs_f64() * UNKNOWN_FAILURES_PER_SECOND)
            .min(UNKNOWN_FAILURES);
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// The authorization request URL for a new pending login.
    pub fn authorization_url(&self, p: &Provider, state: &str, pending: &PendingLogin) -> Url {
        let mut u = p.authorization.clone();
        u.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.settings.client_id)
            .append_pair("redirect_uri", self.settings.redirect_url.as_str())
            .append_pair("scope", &self.settings.scopes.join(" "))
            .append_pair("state", state)
            .append_pair("nonce", &pending.nonce)
            .append_pair("code_challenge", &pkce_challenge(&pending.verifier))
            .append_pair("code_challenge_method", "S256");
        u
    }

    /// Exchanges the authorization code; returns the ID token and the access token.
    pub async fn exchange(
        &self,
        p: &Provider,
        code: &str,
        verifier: &str,
    ) -> anyhow::Result<(String, Option<String>)> {
        self.check_egress(&p.token)?;
        let redirect = self.settings.redirect_url.as_str();
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("code_verifier", verifier),
        ];
        let mut rb = self
            .token_http
            .post(p.token.clone())
            .header(header::ACCEPT, "application/json");
        if p.basic_auth {
            rb = rb.basic_auth(
                form_encode(&self.settings.client_id),
                Some(form_encode(&self.settings.client_secret)),
            );
        } else {
            form.push(("client_id", &self.settings.client_id));
            form.push(("client_secret", &self.settings.client_secret));
        }
        let resp = rb
            .form(&form)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("token request failed: {}", e.without_url()))?;
        let status = resp.status().as_u16();
        let body = read_limited(resp).await?;
        if status != 200 {
            bail!(
                "the token endpoint answered {status} ({})",
                error_code(&body)
            );
        }
        let v: Value = serde_json::from_slice(&body).context("the token response is not JSON")?;
        if v.get("token_type")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
        {
            bail!("the token response has an unexpected token_type");
        }
        let id = v
            .get("id_token")
            .and_then(Value::as_str)
            .context("the token response has no id_token")?
            .to_string();
        let access = v
            .get("access_token")
            .and_then(Value::as_str)
            .map(String::from);
        Ok((id, access))
    }

    /// Userinfo claims; their `sub` must be the ID token's.
    pub async fn userinfo(
        &self,
        p: &Provider,
        access_token: &str,
        sub: &str,
    ) -> anyhow::Result<Map<String, Value>> {
        let u = p
            .userinfo
            .as_ref()
            .context("the provider has no userinfo endpoint")?;
        let (status, body) = self.get_json(u, Some(access_token)).await?;
        if status != 200 {
            bail!("the userinfo endpoint answered {status}");
        }
        let v: Map<String, Value> =
            serde_json::from_slice(&body).context("the userinfo response is not a JSON object")?;
        if v.get("sub").and_then(Value::as_str) != Some(sub) {
            bail!("the userinfo sub differs from the ID token");
        }
        Ok(v)
    }

    /// Where the UI sends the browser after logout, when the provider supports RP-initiated logout.
    /// The provider's RP-initiated logout URL. With the ID token of the session as `id_token_hint` the
    /// provider ends its session without asking the user to confirm.
    pub fn logout_url(&self, id_token_hint: Option<&str>) -> Option<String> {
        let p = self.provider()?;
        let mut u = p.end_session.clone()?;
        let mut back = self.settings.redirect_url.clone();
        back.set_path("/ui/");
        back.set_query(None);
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("client_id", &self.settings.client_id)
                .append_pair("post_logout_redirect_uri", back.as_str());
            if let Some(t) = id_token_hint {
                q.append_pair("id_token_hint", t);
            }
        }
        Some(u.to_string())
    }

    pub fn session_cookie_name(&self) -> &'static str {
        if self.settings.insecure_cookie {
            "fastmock_session"
        } else {
            "__Host-fastmock_session"
        }
    }

    pub fn login_cookie_name(&self) -> &'static str {
        if self.settings.insecure_cookie {
            "fastmock_login"
        } else {
            "__Host-fastmock_login"
        }
    }

    pub fn cookie(&self, name: &str, value: &str, max_age: Duration) -> String {
        format!(
            "{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{}",
            max_age.as_secs(),
            if self.settings.insecure_cookie {
                ""
            } else {
                "; Secure"
            }
        )
    }

    pub fn session_id<'h>(&self, headers: &'h HeaderMap) -> Option<&'h str> {
        cookie_value(headers, self.session_cookie_name())
    }
}

/// The principal of an OIDC user, or the identity back when no binding applies.
pub fn user_principal(auth: &Authenticator, id: Identity) -> Result<Principal, Identity> {
    match auth.principal_for(PrincipalKind::User, &id.name, &id.groups) {
        Some(mut p) => {
            p.groups = Some(id.groups);
            Ok(p)
        }
        None => Err(id),
    }
}

const STRIPPED_COOKIES: &[&str] = &[
    "__Host-fastmock_session",
    "fastmock_session",
    "__Host-fastmock_login",
    "fastmock_login",
];

/// Removes `Set-Cookie` headers for the admin session and login cookies from a data-plane response:
/// cookies ignore ports, so a stub or a proxied upstream could otherwise replace the admin session
/// of a browser that uses the same host name for both ports.
pub fn strip_admin_set_cookies(headers: &mut HeaderMap) {
    let admin = |v: &header::HeaderValue| {
        let b = v.as_bytes();
        let end = b
            .iter()
            .position(|c| *c == b'=' || *c == b';')
            .unwrap_or(b.len());
        let name = b[..end].trim_ascii();
        STRIPPED_COOKIES
            .iter()
            .any(|c| c.as_bytes().eq_ignore_ascii_case(name))
    };
    if !headers.get_all(header::SET_COOKIE).iter().any(admin) {
        return;
    }
    let kept: Vec<header::HeaderValue> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter(|v| !admin(v))
        .cloned()
        .collect();
    headers.remove(header::SET_COOKIE);
    for v in kept {
        headers.append(header::SET_COOKIE, v);
    }
}

/// Removes the admin session cookies from a data-plane request: cookies ignore ports, so a browser
/// sends them to the mock port of the same host as well, where stubs could echo or forward them.
/// Headers are read as bytes; a `Cookie` header with an unparsable pair is dropped whole.
pub fn strip_admin_cookies(headers: &mut HeaderMap) {
    fn pairs(v: &[u8]) -> impl Iterator<Item = &[u8]> {
        v.split(|b| *b == b';').map(<[u8]>::trim_ascii)
    }
    fn name(pair: &[u8]) -> Option<&[u8]> {
        pair.iter()
            .position(|b| *b == b'=')
            .map(|i| pair[..i].trim_ascii())
    }
    let admin = |n: &[u8]| STRIPPED_COOKIES.iter().any(|c| c.as_bytes() == n);
    let values: Vec<Vec<u8>> = headers
        .get_all(header::COOKIE)
        .iter()
        .map(|v| v.as_bytes().to_vec())
        .collect();
    let mut changed = false;
    let mut kept: Vec<header::HeaderValue> = Vec::with_capacity(values.len());
    for v in &values {
        let mut out: Vec<&[u8]> = Vec::new();
        let mut drop_all = false;
        for pair in pairs(v).filter(|p| !p.is_empty()) {
            match name(pair) {
                Some(n) if admin(n) => changed = true,
                Some(n) if !n.is_empty() && n.iter().all(|b| b.is_ascii_graphic()) => {
                    out.push(pair)
                }
                _ => drop_all = true,
            }
        }
        if drop_all {
            changed = true;
            continue;
        }
        if out.is_empty() {
            continue;
        }
        match header::HeaderValue::from_bytes(&out.join(&b"; "[..])) {
            Ok(h) => kept.push(h),
            Err(_) => changed = true,
        }
    }
    if !changed {
        return;
    }
    headers.remove(header::COOKIE);
    for v in kept {
        headers.append(header::COOKIE, v);
    }
}

async fn background(weak: Weak<Oidc>) {
    let mut attempt: u32 = 0;
    loop {
        let wait = {
            let Some(o) = weak.upgrade() else { return };
            if o.provider().is_none() {
                match o.discover().await {
                    Ok(()) => {
                        attempt = 0;
                        JWKS_REFRESH_EVERY
                    }
                    Err(e) => {
                        attempt = attempt.saturating_add(1);
                        let (err, invalid) = match e {
                            DiscoveryError::Invalid(e) => (e, true),
                            DiscoveryError::Unreachable(e) => (e, false),
                        };
                        if invalid {
                            tracing::error!(issuer = %o.settings.issuer, error = %err, "OIDC discovery document rejected; SSO stays unavailable");
                        } else {
                            tracing::warn!(issuer = %o.settings.issuer, error = %err, attempt, "OIDC discovery failed; retrying");
                        }
                        let secs = 1u64 << attempt.saturating_sub(1).min(6);
                        Duration::from_secs(secs.min(60))
                    }
                }
            } else {
                if let Some(p) = o.provider() {
                    match o.fetch_jwks(&p.jwks_uri).await {
                        Ok(keys) => {
                            *o.jwks.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(keys);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "periodic OIDC key refresh failed")
                        }
                    }
                }
                JWKS_REFRESH_EVERY
            }
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn ids() -> Arc<dyn identity::IdentityStore> {
        Arc::new(identity::MemoryIdentityStore::default())
    }

    #[test]
    fn claims_by_name_or_path() {
        let c: Map<String, Value> = serde_json::from_value(json!({
            "preferred_username": "alice",
            "realm_access": {"roles": ["a", "b"]},
            "https://example.com/groups": ["x"],
            "groups": "single"
        }))
        .unwrap();
        assert_eq!(
            groups_of(claim(&c, "realm_access.roles").unwrap()),
            ["a", "b"]
        );
        assert_eq!(
            groups_of(claim(&c, "https://example.com/groups").unwrap()),
            ["x"]
        );
        assert_eq!(groups_of(claim(&c, "groups").unwrap()), ["single"]);
        assert!(claim(&c, "realm_access.missing").is_none());
        assert!(claim(&c, "preferred_username.x").is_none());
        let many: Vec<String> = (0..300).map(|i| format!("g{i}")).collect();
        assert_eq!(groups_of(&json!(many)).len(), session::MAX_GROUPS);
        assert_eq!(groups_of(&json!(["a", "a", " ", "b\nc", 3])), ["a"]);
    }

    #[test]
    fn egress_rule() {
        let hosts = vec!["idp.example.com".to_string(), "127.0.0.1".to_string()];
        let ok = |s: &str| egress_ok(&hosts, &Url::parse(s).unwrap());
        assert!(ok("https://idp.example.com/x"));
        assert!(ok("https://IDP.example.com:8443/x"));
        assert!(!ok("http://idp.example.com/x"));
        assert!(ok("http://127.0.0.1:8080/x"));
        assert!(!ok("https://evil.example.com/x"));
        assert!(!ok("https://user:pw@idp.example.com/x"));
        assert!(!ok("ftp://idp.example.com/x"));
    }

    #[test]
    fn pkce_s256() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn data_plane_loses_admin_cookies() {
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; __Host-fastmock_session=abc; b=2"),
        );
        h.append(header::COOKIE, HeaderValue::from_static("fastmock_login=x"));
        strip_admin_cookies(&mut h);
        assert_eq!(h.get_all(header::COOKIE).iter().count(), 1);
        assert_eq!(h.get(header::COOKIE).unwrap(), "a=1; b=2");
        let mut only = HeaderMap::new();
        only.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-fastmock_session=abc"),
        );
        strip_admin_cookies(&mut only);
        assert!(only.get(header::COOKIE).is_none());
        let mut other = HeaderMap::new();
        other.insert(header::COOKIE, HeaderValue::from_static("x=1;y=2"));
        strip_admin_cookies(&mut other);
        assert_eq!(other.get(header::COOKIE).unwrap(), "x=1;y=2");
        assert_eq!(cookie_value(&h, "a"), Some("1"));
    }

    #[test]
    fn data_plane_responses_cannot_set_admin_cookies() {
        let mut h = HeaderMap::new();
        for v in [
            "__Host-fastmock_session=attacker; Path=/; Secure; HttpOnly",
            "app=1; Path=/",
            " FASTMOCK_LOGIN = x",
            "fastmock_session",
            "other=2",
        ] {
            h.append(header::SET_COOKIE, HeaderValue::from_static(v));
        }
        strip_admin_set_cookies(&mut h);
        let left: Vec<_> = h
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(left, ["app=1; Path=/", "other=2"]);
        let mut none = HeaderMap::new();
        none.insert(header::SET_COOKIE, HeaderValue::from_static("a=1"));
        strip_admin_set_cookies(&mut none);
        assert_eq!(none.get(header::SET_COOKIE).unwrap(), "a=1");
    }

    #[test]
    fn email_names_need_a_verified_address() {
        let vars = |claim: &'static str| {
            move |k: &str| {
                match k {
                    "OIDC_ISSUER" => Some("https://idp.example.com/realms/test"),
                    "OIDC_CLIENT_ID" => Some("fastmock"),
                    "OIDC_CLIENT_SECRET" => Some("s3cret"),
                    "OIDC_REDIRECT_URL" => {
                        Some("https://mock-admin.example.com/__admin/auth/callback")
                    }
                    "OIDC_USERNAME_CLAIM" => Some(claim),
                    _ => None,
                }
                .map(String::from)
            }
        };
        let by_email =
            Oidc::new(settings::from_env(&vars("email")).unwrap().unwrap(), ids()).unwrap();
        let c = |v: Value| -> Map<String, Value> { serde_json::from_value(v).unwrap() };
        let mail = "alice@example.com";
        assert_eq!(by_email.identity(&c(json!({"email": mail}))).0, None);
        assert_eq!(
            by_email
                .identity(&c(json!({"email": mail, "email_verified": "true"})))
                .0,
            None
        );
        assert_eq!(
            by_email
                .identity(&c(json!({"email": mail, "email_verified": true})))
                .0
                .as_deref(),
            Some(mail)
        );
        let by_sub = Oidc::new(settings::from_env(&vars("sub")).unwrap().unwrap(), ids()).unwrap();
        assert_eq!(
            by_sub.identity(&c(json!({"sub": "u-1"}))).0.as_deref(),
            Some("u-1")
        );
    }

    #[test]
    fn admin_cookies_are_stripped_from_non_utf8_headers() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_bytes(b"__Host-fastmock_session=abc; x=\xc3\xa9").unwrap(),
        );
        strip_admin_cookies(&mut h);
        assert_eq!(h.get(header::COOKIE).unwrap().as_bytes(), b"x=\xc3\xa9");
        let mut garbled = HeaderMap::new();
        garbled.append(
            header::COOKIE,
            HeaderValue::from_bytes(b"a=1; \xc3\xa9=2; fastmock_session=abc").unwrap(),
        );
        garbled.append(header::COOKIE, HeaderValue::from_static("keep=1"));
        strip_admin_cookies(&mut garbled);
        assert_eq!(garbled.get_all(header::COOKIE).iter().count(), 1);
        assert_eq!(garbled.get(header::COOKIE).unwrap(), "keep=1");
        let mut flag = HeaderMap::new();
        flag.insert(
            header::COOKIE,
            HeaderValue::from_static("flag; __Host-fastmock_login=x"),
        );
        strip_admin_cookies(&mut flag);
        assert!(flag.get(header::COOKIE).is_none());
    }
}
