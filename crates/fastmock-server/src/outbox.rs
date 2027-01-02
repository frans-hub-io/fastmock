use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use fastmock_core::CallbackJob;
use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::sync::{Semaphore, watch};
use tracing::Instrument;

use crate::state::AppState;
use crate::telemetry;

/// A callback job header that marks `body` as base64 of binary content (mail webhooks with binary
/// attachments); the outbox decodes the body of mail webhook jobs and never sends the header.
pub const BODY_BASE64_HEADER: &str = "x-fastmock-body-base64";

/// The egress allow-list of a space (`egress` in the access file), parsed. An absent `hosts` and
/// `cidrs` leave destinations to the server-wide policy; with either, a destination must match one of
/// them. An absent `ports` allows every port.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpaceEgress {
    pub hosts: Option<Vec<String>>,
    pub cidrs: Option<Vec<IpNet>>,
    pub ports: Option<Vec<u16>>,
}

impl SpaceEgress {
    fn limits_destinations(&self) -> bool {
        self.hosts.is_some() || self.cidrs.is_some()
    }

    fn host_listed(&self, host: &str) -> bool {
        self.hosts.as_ref().is_some_and(|h| host_in(h, host))
    }

    fn ip_listed(&self, ip: IpAddr) -> bool {
        let canonical = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
            v4 => v4,
        };
        self.cidrs
            .as_ref()
            .is_some_and(|c| c.iter().any(|n| n.contains(&ip) || n.contains(&canonical)))
    }
}

/// The outbound policy of a call: the server-wide `FASTMOCK_CALLBACK_ALLOWED_HOSTS` and
/// `FASTMOCK_CALLBACK_DENIED_CIDRS`, the egress list of the space the call is made for, and whether the
/// destination came from a template.
#[derive(Clone, Debug, Default)]
pub struct EgressPolicy {
    pub allowed_hosts: Vec<String>,
    /// Ranges of `FASTMOCK_CALLBACK_DENIED_CIDRS`.
    pub denied: Vec<IpNet>,
    /// Ranges that are closed by default, and the addresses `FASTMOCK_CALLBACK_OPEN_BUILTIN_CIDRS`
    /// takes out of them.
    pub builtin: Vec<IpNet>,
    pub open: Vec<IpNet>,
    /// The space the call is made for and its egress list; the destination must match it as well.
    pub space: Option<(String, Arc<SpaceEgress>)>,
    /// The scheme, host or port came from a template: private addresses are reachable only for hosts
    /// listed in `FASTMOCK_CALLBACK_ALLOWED_HOSTS`.
    pub templated_host: bool,
}

/// An outbound call refused by the egress policy when the host was resolved; reqwest keeps it in the
/// source chain of its error.
#[derive(Debug)]
pub struct EgressDenied(pub String);

impl std::fmt::Display for EgressDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EgressDenied {}

/// The reason of an [`EgressDenied`] somewhere in the source chain of `e`.
pub fn egress_denial(e: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut cur = Some(e);
    while let Some(err) = cur {
        if let Some(d) = err.downcast_ref::<EgressDenied>() {
            return Some(d.0.clone());
        }
        cur = err.source();
    }
    None
}

fn host_in(list: &[String], host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    list.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        match a.strip_prefix("*.") {
            Some(suffix) => host.ends_with(&format!(".{suffix}")),
            None => host == a.trim_start_matches('[').trim_end_matches(']'),
        }
    })
}

/// The address and the IPv4 addresses embedded in it (IPv4-mapped and -compatible, NAT64, 6to4).
fn candidates(ip: IpAddr) -> Vec<IpAddr> {
    let mut out = vec![ip];
    if let IpAddr::V6(v6) = ip {
        let seg = v6.segments();
        let o = v6.octets();
        let tail = IpAddr::V4(std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]));
        if let Some(v4) = v6.to_ipv4_mapped() {
            out.push(IpAddr::V4(v4));
        }
        if seg[..6] == [0, 0, 0, 0, 0, 0]
            || (seg[..4] == [0, 0, 0, 0] && seg[4] == 0xffff && seg[5] == 0)
            || (seg[0] == 0x64 && seg[1] == 0xff9b)
        {
            out.push(tail);
        }
        if seg[0] == 0x2002 {
            out.push(IpAddr::V4(std::net::Ipv4Addr::new(o[2], o[3], o[4], o[5])));
        }
    }
    out
}

/// Private, shared, loopback and link-local ranges: a host taken from a template may reach them only
/// when it is listed in `FASTMOCK_CALLBACK_ALLOWED_HOSTS`.
pub const PRIVATE_CIDRS: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "fc00::/7",
    "fe80::/10",
    "::1/128",
];

fn is_private(ip: IpAddr) -> bool {
    static NETS: std::sync::LazyLock<Vec<IpNet>> = std::sync::LazyLock::new(|| {
        PRIVATE_CIDRS
            .iter()
            .filter_map(|c| c.parse().ok())
            .collect()
    });
    candidates(ip)
        .iter()
        .any(|c| NETS.iter().any(|n| n.contains(c)))
}

impl EgressPolicy {
    /// The server-wide policy.
    pub fn new(allowed_hosts: Vec<String>, denied: Vec<IpNet>) -> Self {
        Self {
            allowed_hosts,
            denied,
            ..Self::default()
        }
    }

    /// This policy with the ranges that are closed by default, except for the addresses in `open`.
    pub fn with_builtin(mut self, builtin: Vec<IpNet>, open: Vec<IpNet>) -> Self {
        self.builtin = builtin;
        self.open = open;
        self
    }

    /// This policy for a call made for `space` with its egress list, and for a destination that came
    /// from a template when `templated_host` is set.
    pub fn scoped(&self, space: Option<(String, Arc<SpaceEgress>)>, templated_host: bool) -> Self {
        Self {
            allowed_hosts: self.allowed_hosts.clone(),
            denied: self.denied.clone(),
            builtin: self.builtin.clone(),
            open: self.open.clone(),
            space,
            templated_host,
        }
    }

    /// The host is in `FASTMOCK_CALLBACK_ALLOWED_HOSTS` (always true when the list is empty).
    pub fn host_allowed(&self, host: &str) -> bool {
        self.allowed_hosts.is_empty() || host_in(&self.allowed_hosts, host)
    }

    /// The address is outside `FASTMOCK_CALLBACK_DENIED_CIDRS` and the built-in ranges (in all its IPv4
    /// forms).
    pub fn ip_allowed(&self, ip: IpAddr) -> bool {
        if ip.is_unspecified() || ip.is_multicast() {
            return false;
        }
        let open = self.open.iter().any(|n| n.contains(&ip));
        candidates(ip).iter().all(|c| {
            (open || (!c.is_unspecified() && !self.builtin.iter().any(|n| n.contains(c))))
                && !self.denied.iter().any(|n| n.contains(c))
        })
    }

    /// Checks one address `host` resolved to (or the address in the URL): the denied ranges, the egress
    /// list of the space, and the private ranges for hosts that came from a template. The reason does not
    /// name an address that only DNS gave; the log does.
    pub fn addr_check(&self, host: &str, ip: IpAddr) -> Result<(), String> {
        if !self.ip_allowed(ip) {
            return Err(format!(
                "address {ip} is denied by FASTMOCK_CALLBACK_DENIED_CIDRS or the built-in ranges"
            ));
        }
        if let Some((name, rules)) = &self.space
            && rules.limits_destinations()
            && !rules.host_listed(host)
            && !rules.ip_listed(ip)
        {
            return Err(format!("{host} is not in the egress list of space {name}"));
        }
        if self.templated_host
            && is_private(ip)
            && (self.allowed_hosts.is_empty() || !host_in(&self.allowed_hosts, host))
        {
            return Err(format!(
                "the host {host} comes from a template and resolves to a private address; a templated host may reach private addresses only when it is listed in FASTMOCK_CALLBACK_ALLOWED_HOSTS"
            ));
        }
        Ok(())
    }

    /// The addresses of `host` that pass [`Self::addr_check`]; an error names why none did.
    pub fn filter_addrs(
        &self,
        host: &str,
        addrs: Vec<SocketAddr>,
    ) -> Result<Vec<SocketAddr>, String> {
        let mut first = None;
        let mut allowed = Vec::with_capacity(addrs.len());
        for a in addrs {
            match self.addr_check(host, a.ip()) {
                Ok(()) => allowed.push(a),
                Err(e) => {
                    tracing::debug!(%host, address = %a.ip(), reason = %e, "outbound address refused");
                    if first.is_none() && self.ip_allowed(a.ip()) {
                        first = Some(e);
                    }
                }
            }
        }
        if allowed.is_empty() {
            return Err(first.unwrap_or_else(|| {
                format!(
                    "all addresses of {host} are denied by FASTMOCK_CALLBACK_DENIED_CIDRS or the built-in ranges"
                )
            }));
        }
        Ok(allowed)
    }

    /// Checks a URL before it is resolved: scheme, credentials, allowed hosts, the ports and hosts of the
    /// space's egress list, and an address in the URL itself. Addresses a name resolves to are checked
    /// when the connection is made (see [`Self::filter_addrs`]).
    pub fn check_url(&self, url: &reqwest::Url) -> Result<(), String> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("scheme {} is not allowed", url.scheme()));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("credentials in callback URLs are not allowed".into());
        }
        let host = url.host_str().ok_or("callback URL has no host")?;
        if !self.host_allowed(host) {
            return Err(format!(
                "host {host} is not in FASTMOCK_CALLBACK_ALLOWED_HOSTS"
            ));
        }
        let literal = host.trim_start_matches('[').trim_end_matches(']');
        let ip = literal.parse::<IpAddr>().ok();
        if let Some((name, rules)) = &self.space {
            if let Some(ports) = &rules.ports {
                let port = url.port_or_known_default().unwrap_or(0);
                if !ports.contains(&port) {
                    return Err(format!(
                        "port {port} is not in the egress list of space {name}"
                    ));
                }
            }
            if ip.is_none()
                && rules.limits_destinations()
                && !rules.host_listed(host)
                && rules.cidrs.as_ref().is_none_or(|c| c.is_empty())
            {
                return Err(format!(
                    "host {host} is not in the egress list of space {name}"
                ));
            }
        }
        if let Some(ip) = ip {
            self.addr_check(literal, ip)?;
        }
        Ok(())
    }
}

struct GuardedResolver(Arc<EgressPolicy>);

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.0.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed = policy.filter_addrs(&host, addrs).map_err(|m| {
                Box::new(EgressDenied(m)) as Box<dyn std::error::Error + Send + Sync>
            })?;
            let it: Addrs = Box::new(allowed.into_iter());
            Ok(it)
        })
    }
}

/// A space with an egress list (or none) and whether the destination came from a template.
type ScopeKey = (Option<String>, bool);

/// The policies and HTTP clients of outbound calls, per space egress list and for templated
/// destinations. Each combination gets its own client, so connections are never shared between
/// policies.
pub struct Egress {
    global: Arc<EgressPolicy>,
    http: reqwest::Client,
    spaces: std::collections::HashMap<String, Arc<SpaceEgress>>,
    timeout: Duration,
    roots: Vec<reqwest::Certificate>,
    scoped:
        std::sync::Mutex<std::collections::HashMap<ScopeKey, (Arc<EgressPolicy>, reqwest::Client)>>,
}

impl Egress {
    /// `global` and `http` serve calls outside any space egress list; `spaces` are the egress lists of
    /// the access file.
    pub fn new(
        global: Arc<EgressPolicy>,
        http: reqwest::Client,
        spaces: std::collections::HashMap<String, Arc<SpaceEgress>>,
        timeout: Duration,
        roots: Vec<reqwest::Certificate>,
    ) -> Self {
        Self {
            global,
            http,
            spaces,
            timeout,
            roots,
            scoped: Default::default(),
        }
    }

    /// The egress list of a space, if the access file gives it one.
    pub fn space(&self, space: Option<&str>) -> Option<Arc<SpaceEgress>> {
        space.and_then(|s| self.spaces.get(s).cloned())
    }

    fn entry(
        &self,
        space: Option<&str>,
        templated_host: bool,
    ) -> Option<Result<(Arc<EgressPolicy>, reqwest::Client), String>> {
        let rules = space.and_then(|s| self.spaces.get_key_value(s));
        if rules.is_none() && !templated_host {
            return None;
        }
        let key = (rules.map(|(k, _)| k.clone()), templated_host);
        let mut map = self.scoped.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = map.get(&key) {
            return Some(Ok(e.clone()));
        }
        let policy = Arc::new(
            self.global
                .scoped(rules.map(|(k, v)| (k.clone(), v.clone())), templated_host),
        );
        Some(
            match http_client(policy.clone(), self.timeout, &self.roots) {
                Ok(client) => {
                    map.insert(key, (policy.clone(), client.clone()));
                    Ok((policy, client))
                }
                Err(e) => {
                    tracing::error!(error = %e, "building an outbound HTTP client failed");
                    Err(format!("building the outbound HTTP client failed: {e}"))
                }
            },
        )
    }

    /// The policy of a call made for `space` (`None`: the global area) to a destination that came from
    /// a template when `templated_host` is set.
    pub fn policy(&self, space: Option<&str>, templated_host: bool) -> Arc<EgressPolicy> {
        let rules = space.and_then(|s| self.spaces.get_key_value(s));
        if rules.is_none() && !templated_host {
            return self.global.clone();
        }
        Arc::new(
            self.global
                .scoped(rules.map(|(k, v)| (k.clone(), v.clone())), templated_host),
        )
    }

    /// The policy and the HTTP client of a call: the client's resolver enforces [`Self::policy`] when
    /// it connects.
    pub fn client(
        &self,
        space: Option<&str>,
        templated_host: bool,
    ) -> Result<(Arc<EgressPolicy>, reqwest::Client), String> {
        match self.entry(space, templated_host) {
            Some(r) => r,
            None => Ok((self.global.clone(), self.http.clone())),
        }
    }
}

pub fn load_outbound_ca(
    path: Option<&std::path::Path>,
) -> anyhow::Result<Vec<reqwest::Certificate>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let pem = std::fs::read(path).map_err(|e| {
        anyhow::anyhow!("reading FASTMOCK_OUTBOUND_CA_FILE {}: {e}", path.display())
    })?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).map_err(|e| {
        anyhow::anyhow!("parsing FASTMOCK_OUTBOUND_CA_FILE {}: {e}", path.display())
    })?;
    if certs.is_empty() {
        anyhow::bail!(
            "FASTMOCK_OUTBOUND_CA_FILE {} contains no PEM certificates",
            path.display()
        );
    }
    Ok(certs)
}

pub fn http_client(
    policy: Arc<EgressPolicy>,
    timeout: Duration,
    extra_roots: &[reqwest::Certificate],
) -> anyhow::Result<reqwest::Client> {
    Ok(client_builder(policy, timeout, extra_roots).build()?)
}

pub fn client_builder(
    policy: Arc<EgressPolicy>,
    timeout: Duration,
    extra_roots: &[reqwest::Certificate],
) -> reqwest::ClientBuilder {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut builder = reqwest::Client::builder();
    for c in extra_roots {
        builder = builder.add_root_certificate(c.clone());
    }
    builder
        .dns_resolver(Arc::new(GuardedResolver(policy)))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(5)))
        .user_agent(concat!("FastMock/", env!("CARGO_PKG_VERSION")))
}

pub fn backoff(attempt: u32) -> Duration {
    let ms = 500u64.saturating_mul(1u64 << attempt.saturating_sub(1).min(10));
    Duration::from_millis(ms.min(60_000))
}

/// Delivers due callbacks until `shutdown`. Each job is checked against the policy of its space and
/// destination ([`Egress`] in `app`); `_global` is the server-wide policy that `build` returns.
pub async fn run(app: AppState, _global: Arc<EgressPolicy>, mut shutdown: watch::Receiver<bool>) {
    let sem = Arc::new(Semaphore::new(app.cfg.callback_workers));
    let lease = app.cfg.callback_timeout * 2 + Duration::from_secs(5);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(app.cfg.callback_poll) => {}
        }
        let free = sem.available_permits().min(app.cfg.callback_batch as usize) as i64;
        if free == 0 {
            continue;
        }
        let jobs = match app.stores.outbox.claim_due(Utc::now(), free, lease).await {
            Ok(j) => j,
            Err(e) => {
                metrics::counter!("fastmock_store_errors_total", "store" => "outbox").increment(1);
                tracing::error!(error = %e, "claiming callbacks failed");
                continue;
            }
        };
        for job in jobs {
            let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
            let app = app.clone();
            tokio::spawn(async move {
                deliver(&app, job).await;
                drop(permit);
            });
        }
    }
    let _ = sem.acquire_many(app.cfg.callback_workers as u32).await;
}

async fn deliver(app: &AppState, job: CallbackJob) {
    let span = tracing::info_span!(
        "fastmock.callback",
        otel.name = %format!("{} callback", job.source),
        otel.kind = "client",
        http.request.method = %job.method,
        url.full = tracing::field::Empty,
        fastmock.source = %job.source,
        fastmock.callback_id = %job.id,
        fastmock.attempt = job.attempts,
        http.response.status_code = tracing::field::Empty,
    );
    telemetry::attach_parent_traceparent(&span, job.traceparent.as_deref());
    async {
        let start = Instant::now();
        let source = job.source.clone();
        let outcome = send(app, &job).await;
        metrics::histogram!("fastmock_callback_duration_seconds", "source" => source.clone()).record(start.elapsed().as_secs_f64());
        let result = match outcome {
            Ok(status) => {
                tracing::Span::current().record("http.response.status_code", status);
                match app.stores.outbox.mark_sent(job.id, job.attempts, status).await {
                    Ok(true) => {}
                    Ok(false) => {
                        metrics::counter!("fastmock_callbacks_stale_results_total").increment(1);
                        tracing::warn!(callback_id = %job.id, "delivery result ignored: the lease expired and another attempt owns the callback");
                    }
                    Err(e) => tracing::error!(error = %e, "marking callback sent failed"),
                }
                tracing::info!(callback_id = %job.id, status, "callback delivered");
                "sent"
            }
            Err(Failure { message, status, retryable }) => {
                let retry_at = (retryable && job.attempts < job.max_attempts)
                    .then(|| Utc::now() + chrono::Duration::from_std(backoff(job.attempts)).unwrap_or_default());
                match app.stores.outbox.mark_attempt_failed(job.id, job.attempts, &message, status, retry_at).await {
                    Ok(true) => {}
                    Ok(false) => metrics::counter!("fastmock_callbacks_stale_results_total").increment(1),
                    Err(e) => tracing::error!(error = %e, "marking callback failure failed"),
                }
                tracing::warn!(callback_id = %job.id, attempt = job.attempts, error = %message, retry = retry_at.is_some(), "callback attempt failed");
                if !retryable && message.starts_with("blocked") {
                    "blocked"
                } else if retry_at.is_some() {
                    "retry"
                } else {
                    "failed"
                }
            }
        };
        metrics::counter!("fastmock_callbacks_total", "source" => source, "result" => result).increment(1);
    }
    .instrument(span)
    .await
}

struct Failure {
    message: String,
    status: Option<u16>,
    retryable: bool,
}

async fn send(app: &AppState, job: &CallbackJob) -> Result<u16, Failure> {
    let url = reqwest::Url::parse(&job.url).map_err(|e| Failure {
        message: format!("invalid url: {e}"),
        status: None,
        retryable: false,
    })?;
    let (policy, client) = app
        .egress
        .client(job.space.as_deref(), job.templated_host)
        .map_err(|message| Failure {
            message,
            status: None,
            retryable: true,
        })?;
    policy.check_url(&url).map_err(|m| Failure {
        message: format!("blocked by egress policy: {m}"),
        status: None,
        retryable: false,
    })?;
    let mut shown = url.clone();
    shown.set_query(None);
    shown.set_fragment(None);
    tracing::Span::current().record("url.full", app.redactor.url(shown.as_str()));
    let method = reqwest::Method::from_bytes(job.method.as_bytes()).map_err(|_| Failure {
        message: "invalid method".into(),
        status: None,
        retryable: false,
    })?;
    let mut rb = client.request(method, url);
    let mut base64_body = false;
    let mail = job.source == crate::mail_webhooks::SOURCE;
    for (k, v) in &job.headers {
        if mail && k.eq_ignore_ascii_case(BODY_BASE64_HEADER) {
            base64_body = true;
            continue;
        }
        if mail && k.eq_ignore_ascii_case(crate::mail_webhook_secrets::SEALED_AUTH_HEADER) {
            let plain = app
                .mail_sealer
                .as_ref()
                .and_then(|s| s.open(v))
                .ok_or(Failure {
                    message: "the webhook credentials cannot be opened (mail-webhook-key changed?)"
                        .into(),
                    status: None,
                    retryable: false,
                })?;
            rb = rb.header(reqwest::header::AUTHORIZATION, plain);
            continue;
        }
        if fastmock_core::outbound::blocked_outbound_header(k)
            || k.eq_ignore_ascii_case("traceparent")
        {
            continue;
        }
        rb = rb.header(k, v);
    }
    rb = rb.header("x-fastmock-delivery-id", job.id.to_string());
    rb = rb.header("x-fastmock-delivery-attempt", job.attempts.to_string());
    rb = rb.header(
        fastmock_core::outbound::HOPS_HEADER,
        job.hops.max(1).to_string(),
    );
    if let Some(tp) =
        telemetry::outgoing_traceparent(&tracing::Span::current(), job.traceparent.as_deref())
    {
        rb = rb.header("traceparent", tp);
    }
    if base64_body {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(job.body.as_bytes())
            .map_err(|_| Failure {
                message: "invalid base64 body".into(),
                status: None,
                retryable: false,
            })?;
        rb = rb.body(bytes);
    } else if !job.body.is_empty() {
        rb = rb.body(job.body.clone());
    }
    let resp = rb.send().await.map_err(|e| match egress_denial(&e) {
        Some(m) => Failure {
            message: format!("blocked by egress policy: {m}"),
            status: None,
            retryable: false,
        },
        None => Failure {
            message: format!("request failed: {}", without_url(&e)),
            status: None,
            retryable: true,
        },
    })?;
    let status = resp.status().as_u16();
    if resp.status().is_success() {
        Ok(status)
    } else {
        Err(Failure {
            message: format!("unexpected status {status}"),
            status: Some(status),
            retryable: status >= 500 || status == 408 || status == 429,
        })
    }
}

/// The text of an error and its causes without the URL, which may hold secrets of a caller.
pub fn without_url(e: &reqwest::Error) -> String {
    let mut s = e.to_string();
    if let Some(u) = e.url() {
        s = s.replace(u.as_str(), "<url>");
    }
    let mut src = std::error::Error::source(e);
    while let Some(inner) = src {
        s.push_str(": ");
        s.push_str(&inner.to_string());
        src = inner.source();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(allowed: &[&str]) -> EgressPolicy {
        EgressPolicy::new(allowed.iter().map(|s| s.to_string()).collect(), vec![])
            .with_builtin(crate::config::builtin_denied_cidrs(), vec![])
    }

    fn space(
        hosts: Option<&[&str]>,
        cidrs: Option<&[&str]>,
        ports: Option<&[u16]>,
    ) -> EgressPolicy {
        policy(&[]).scoped(
            Some((
                "payments".into(),
                Arc::new(SpaceEgress {
                    hosts: hosts.map(|h| h.iter().map(|s| s.to_string()).collect()),
                    cidrs: cidrs.map(|c| c.iter().map(|s| s.parse().unwrap()).collect()),
                    ports: ports.map(|p| p.to_vec()),
                }),
            )),
            false,
        )
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn configured_ranges_come_on_top_of_the_built_in_ones() {
        let nets = |l: &[&str]| l.iter().map(|n| n.parse().unwrap()).collect::<Vec<IpNet>>();
        let builtin = crate::config::builtin_denied_cidrs();
        let p = EgressPolicy::new(vec![], nets(&["10.0.0.0/8"]));
        let closed = p.clone().with_builtin(builtin.clone(), vec![]);
        for a in [
            "10.1.2.3",
            "127.0.0.1",
            "::1",
            "::7f00:1",
            "::ffff:127.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::7f00:1",
            "fec0::1",
            "169.254.169.254",
            "168.63.129.16",
        ] {
            assert!(!closed.ip_allowed(ip(a)), "{a}");
        }
        assert!(closed.ip_allowed(ip("203.0.113.5")));
        assert!(
            closed.ip_allowed(ip("64:ff9b::cb00:7105")),
            "public IPv4 hosts stay reachable through NAT64"
        );
        let open = p.with_builtin(
            builtin,
            nets(&["127.0.0.0/8", "::1/128", "169.254.20.10/32", "10.0.0.0/8"]),
        );
        for a in ["127.0.0.1", "::1", "169.254.20.10"] {
            assert!(open.ip_allowed(ip(a)), "{a}");
        }
        for a in ["169.254.169.254", "10.1.2.3", "0.0.0.0", "::"] {
            assert!(!open.ip_allowed(ip(a)), "{a}");
        }
    }

    #[test]
    fn templated_hosts_reach_private_addresses_only_when_listed() {
        let open = policy(&[]).scoped(None, true);
        for private in [
            "10.1.2.3",
            "172.16.0.9",
            "192.168.1.5",
            "100.64.0.1",
            "fd00::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:c0a8:0101::",
        ] {
            let e = open
                .addr_check("hooks.example.com", ip(private))
                .unwrap_err();
            assert!(
                e.contains("FASTMOCK_CALLBACK_ALLOWED_HOSTS"),
                "{private}: {e}"
            );
        }
        assert!(
            open.addr_check("hooks.example.com", ip("203.0.113.7"))
                .is_ok()
        );
        assert!(
            open.check_url(&"http://10.0.0.1/cb".parse().unwrap())
                .unwrap_err()
                .contains("template")
        );
        let listed = policy(&["*.svc.cluster.local"]).scoped(None, true);
        assert!(
            listed
                .addr_check("receiver.app.svc.cluster.local", ip("10.0.0.5"))
                .is_ok()
        );
        assert!(
            listed
                .addr_check("other.example.com", ip("10.0.0.5"))
                .is_err()
        );
        let fixed = policy(&[]);
        assert!(
            fixed
                .addr_check("hooks.example.com", ip("10.1.2.3"))
                .is_ok()
        );
    }

    #[test]
    fn space_egress_lists_narrow_the_global_policy() {
        let p = space(
            Some(&["api.example.com", "*.payments.svc"]),
            Some(&["10.20.0.0/16"]),
            None,
        );
        assert!(
            p.check_url(&"https://api.example.com/x".parse().unwrap())
                .is_ok()
        );
        assert!(
            p.check_url(&"http://a.payments.svc/x".parse().unwrap())
                .is_ok()
        );
        assert!(p.check_url(&"http://10.20.1.1/x".parse().unwrap()).is_ok());
        assert!(
            p.check_url(&"http://[::ffff:10.20.1.1]/x".parse().unwrap())
                .is_ok()
        );
        assert!(p.check_url(&"http://10.21.1.1/x".parse().unwrap()).is_err());
        assert!(
            p.addr_check("internal.example.com", ip("10.20.3.4"))
                .is_ok()
        );
        assert!(
            p.addr_check("internal.example.com", ip("10.30.3.4"))
                .is_err()
        );
        assert!(p.addr_check("api.example.com", ip("198.51.100.1")).is_ok());
        assert!(
            p.addr_check("api.example.com", ip("169.254.169.254"))
                .is_err()
        );
        let hosts_only = space(Some(&["api.example.com"]), None, None);
        let e = hosts_only
            .check_url(&"https://other.example.com/".parse().unwrap())
            .unwrap_err();
        assert!(e.contains("egress list of space payments"), "{e}");
        assert!(
            hosts_only
                .check_url(&"http://10.20.1.1/".parse().unwrap())
                .is_err()
        );
        let ports = space(None, None, Some(&[443]));
        assert!(
            ports
                .check_url(&"https://any.example.com/".parse().unwrap())
                .is_ok()
        );
        assert!(
            ports
                .check_url(&"http://any.example.com/".parse().unwrap())
                .is_err()
        );
        assert!(
            ports
                .check_url(&"https://any.example.com:8443/".parse().unwrap())
                .is_err()
        );
        let nothing = space(Some(&[]), Some(&[]), None);
        assert!(
            nothing
                .check_url(&"https://api.example.com/".parse().unwrap())
                .is_err()
        );
        let global = policy(&["api.example.com"])
            .scoped(space(Some(&["other.example.com"]), None, None).space, false);
        assert!(
            global
                .check_url(&"https://other.example.com/".parse().unwrap())
                .is_err()
        );
        assert!(
            global
                .check_url(&"https://api.example.com/".parse().unwrap())
                .is_err()
        );
    }

    #[test]
    fn resolver_denials_survive_in_the_error_chain() {
        #[derive(Debug)]
        struct Wrap(Box<dyn std::error::Error + Send + Sync>);
        impl std::fmt::Display for Wrap {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("dns error")
            }
        }
        impl std::error::Error for Wrap {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(self.0.as_ref())
            }
        }
        let wrapped = Wrap(Box::new(EgressDenied("no".into())));
        assert_eq!(egress_denial(&wrapped).as_deref(), Some("no"));
        assert_eq!(egress_denial(&std::io::Error::other("x")), None);
        let addrs = vec![SocketAddr::new(ip("127.0.0.1"), 80)];
        assert!(
            policy(&[])
                .filter_addrs("localhost", addrs)
                .unwrap_err()
                .contains("FASTMOCK_CALLBACK_DENIED_CIDRS")
        );
    }

    #[test]
    fn allowlist_and_cidrs() {
        let p = policy(&["*.svc.cluster.local", "hooks.example.com"]);
        assert!(
            p.check_url(&"http://receiver.app.svc.cluster.local/cb".parse().unwrap())
                .is_ok()
        );
        assert!(
            p.check_url(&"https://hooks.example.com/x".parse().unwrap())
                .is_ok()
        );
        assert!(
            p.check_url(&"https://evil.example.com/x".parse().unwrap())
                .is_err()
        );
        assert!(
            p.check_url(&"https://svc.cluster.local.evil.com/x".parse().unwrap())
                .is_err()
        );
        let open = policy(&[]);
        assert!(
            open.check_url(&"http://169.254.169.254/latest/meta-data".parse().unwrap())
                .is_err()
        );
        assert!(
            open.check_url(&"http://[::ffff:169.254.169.254]/".parse().unwrap())
                .is_err()
        );
        assert!(
            open.check_url(&"file:///etc/passwd".parse().unwrap())
                .is_err()
        );
        assert!(
            open.check_url(&"http://user:pw@example.com/".parse().unwrap())
                .is_err()
        );
        assert!(open.check_url(&"http://10.1.2.3/".parse().unwrap()).is_ok());
        for bad in [
            "http://[::]:80/",
            "http://[0:0:0:0:0:0:0:0]/",
            "http://[::127.0.0.1]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[2002:7f00:1::]/",
            "http://[::ffff:0:7f00:1]/",
            "http://[::ffff:0:a9fe:a9fe]/",
            "http://168.63.129.16/",
            "http://192.0.0.192/",
            "http://[fd20:ce::254]/",
            "http://0.0.0.0/",
            "http://224.0.0.1/",
        ] {
            assert!(open.check_url(&bad.parse().unwrap()).is_err(), "{bad}");
        }
        let lab = EgressPolicy::new(vec![], vec![]);
        assert!(
            lab.check_url(&"http://127.0.0.1:9/".parse().unwrap())
                .is_ok()
        );
        assert!(lab.check_url(&"http://[::]:9/".parse().unwrap()).is_err());
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(1), Duration::from_millis(500));
        assert_eq!(backoff(2), Duration::from_millis(1000));
        assert_eq!(backoff(30), Duration::from_secs(60));
    }
}
