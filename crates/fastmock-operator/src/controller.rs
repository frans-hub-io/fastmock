use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastmock_core::yaml::{Bounds, from_str_bounded, json_from_str_bounded};
use futures::StreamExt;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{ConfigMap, Secret, Service, ServiceAccount};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, DynamicObject, Patch, PatchParams, Preconditions};
use kube::core::{ApiResource, GroupVersionKind, PartialObjectMeta};
use kube::runtime::controller::{self, Action};
use kube::runtime::finalizer::{Event, finalizer};
use kube::runtime::reflector::ObjectRef;
use kube::runtime::{Controller, WatchStreamExt, reflector, watcher};
use kube::{Client, Resource, ResourceExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;

use crate::crd::{
    Condition, DocumentSource, FastMock, FastMockSpec, FastMockStatus, MockApi, MockApiSpec,
    MockApiStatus, condition, merge_conditions, status_changed,
};
use crate::manifests::{self, MANAGER};
use crate::policy::{
    ALLOW_MOUNT_LABEL, ImagePolicy, denied_env_keys, referenced_secrets, secret_allowed,
    use_problem,
};

pub const FINALIZER: &str = "fastmock.franshub.io/stubs";

const RESYNC: Duration = Duration::from_secs(300);

#[derive(Debug, Error)]
pub enum Error {
    #[error("kubernetes: {0}")]
    Kube(#[from] kube::Error),
    #[error("admin api: {0}")]
    Admin(String),
    #[error("admin api: {0}")]
    AdminNotFound(String),
    #[error("invalid spec: {0}")]
    Spec(String),
    #[error("finalizer: {0}")]
    Finalizer(String),
    #[error("{1}")]
    Refused(&'static str, String),
}

pub struct Ctx {
    pub client: Client,
    pub http: reqwest::Client,
    pub admin_url_template: String,
    pub images: ImagePolicy,
    pub space_from_namespace: bool,
    pub failures: Mutex<HashMap<String, u32>>,
}

fn secret_value(s: &Secret, key: &str) -> Option<String> {
    s.data
        .as_ref()?
        .get(key)
        .map(|b| String::from_utf8_lossy(&b.0).into_owned())
}

async fn apply<K>(api: &Api<K>, name: &str, v: &Value) -> Result<(), Error>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
{
    api.patch(name, &PatchParams::apply(MANAGER).force(), &Patch::Apply(v))
        .await?;
    Ok(())
}

/// Whether this FastMock (by uid) is the controller owner of an object.
fn controlled_by(meta: &ObjectMeta, owner_uid: &str) -> bool {
    !owner_uid.is_empty()
        && meta.owner_references.as_ref().is_some_and(|refs| {
            refs.iter()
                .any(|r| r.uid == owner_uid && r.controller == Some(true))
        })
}

/// Whether the object exists without being controlled by this FastMock, so the operator must leave it alone.
async fn foreign<K>(api: &Api<K>, name: &str, owner_uid: &str) -> Result<bool, Error>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
{
    Ok(api
        .get_metadata_opt(name)
        .await?
        .is_some_and(|o| !controlled_by(&o.metadata, owner_uid)))
}

/// The first object the FastMock would create or update that already exists and belongs to something else.
async fn conflicting_object(
    client: &Client,
    ns: &str,
    name: &str,
    owner_uid: &str,
    spec: &FastMockSpec,
) -> Result<Option<String>, Error> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), ns);
    for n in [
        format!("{name}-operator-token"),
        format!("{name}-admin-tokens"),
    ] {
        if foreign(&secrets, &n, owner_uid).await? {
            return Ok(Some(format!("Secret {n}")));
        }
    }
    let cms: Api<ConfigMap> = Api::namespaced(client.clone(), ns);
    let config = format!("{name}-config");
    if foreign(&cms, &config, owner_uid).await? {
        return Ok(Some(format!("ConfigMap {config}")));
    }
    let sas: Api<ServiceAccount> = Api::namespaced(client.clone(), ns);
    if foreign(&sas, name, owner_uid).await? {
        return Ok(Some(format!("ServiceAccount {name}")));
    }
    let deployments: Api<Deployment> = Api::namespaced(client.clone(), ns);
    if foreign(&deployments, name, owner_uid).await? {
        return Ok(Some(format!("Deployment {name}")));
    }
    let svcs: Api<Service> = Api::namespaced(client.clone(), ns);
    let mut services = vec![name.to_string(), format!("{name}-admin")];
    if spec.mail_on().is_some() {
        services.push(format!("{name}-mail"));
    }
    for n in services {
        if foreign(&svcs, &n, owner_uid).await? {
            return Ok(Some(format!("Service {n}")));
        }
    }
    if spec.replicas > 1 {
        let pdbs: Api<PodDisruptionBudget> = Api::namespaced(client.clone(), ns);
        if foreign(&pdbs, name, owner_uid).await? {
            return Ok(Some(format!("PodDisruptionBudget {name}")));
        }
    }
    if spec.route.is_some() {
        let routes: Api<DynamicObject> =
            Api::namespaced_with(client.clone(), ns, &http_route_resource());
        if matches!(foreign(&routes, name, owner_uid).await, Ok(true)) {
            return Ok(Some(format!("HTTPRoute {name}")));
        }
    }
    Ok(None)
}

fn http_route_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "gateway.networking.k8s.io",
        "v1",
        "HTTPRoute",
    ))
}

/// Names of FastMocks must leave room for the suffixes of the derived objects (`<name>-admin` is a
/// Service, so a DNS-1035 label of at most 63 characters).
pub const MAX_NAME_LEN: usize = 57;

pub fn name_problem(name: &str) -> Option<String> {
    let b = name.as_bytes();
    let ok = !b.is_empty()
        && b.len() <= MAX_NAME_LEN
        && b[0].is_ascii_lowercase()
        && b[b.len() - 1] != b'-'
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-');
    (!ok).then(|| {
        format!(
            "metadata.name must start with a lowercase letter, contain only lowercase letters, digits and '-', not end with '-' and have at most {MAX_NAME_LEN} characters"
        )
    })
}

async fn delete_owned<K>(api: &Api<K>, name: &str, owner_uid: &str) -> Result<(), Error>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
{
    let Some(obj) = api.get_opt(name).await? else {
        return Ok(());
    };
    let owned = obj
        .meta()
        .owner_references
        .as_ref()
        .is_some_and(|refs| refs.iter().any(|r| r.uid == owner_uid));
    if !owned {
        return Ok(());
    }
    let dp = DeleteParams {
        preconditions: Some(Preconditions {
            uid: obj.meta().uid.clone(),
            resource_version: None,
        }),
        ..Default::default()
    };
    match api.delete(name, &dp).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(s)) if s.is_not_found() => Ok(()),
        Err(e) => Err(e.into()),
    }
}

async fn write_status<K, S>(
    api: &Api<K>,
    name: &str,
    prev: Option<&S>,
    next: &S,
) -> Result<(), Error>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
    S: Serialize + PartialEq,
{
    if !status_changed(prev, next) {
        return Ok(());
    }
    api.patch_status(
        name,
        &PatchParams::default(),
        &Patch::Merge(json!({"status": next})),
    )
    .await?;
    Ok(())
}

fn generate_token() -> String {
    let b: [u8; 32] = rand::random();
    format!("fm_op_{}", hex::encode(b))
}

fn observe(kind: &str, start: Instant, result: &Result<Action, Error>) {
    let outcome = if result.is_ok() { "ok" } else { "error" };
    metrics::counter!("fastmock_operator_reconciles_total", "kind" => kind.to_string(), "result" => outcome).increment(1);
    metrics::histogram!("fastmock_operator_reconcile_duration_seconds", "kind" => kind.to_string())
        .record(start.elapsed().as_secs_f64());
}

fn object_key<K: Resource<DynamicType = ()>>(obj: &K) -> String {
    format!(
        "{}/{}/{}",
        K::kind(&()),
        obj.meta().namespace.as_deref().unwrap_or_default(),
        obj.meta().name.as_deref().unwrap_or_default()
    )
}

pub fn backoff_delay(failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(16);
    Duration::from_secs(5u64.saturating_mul(1u64 << exp).min(300))
}

fn reset_failures<K: Resource<DynamicType = ()>>(ctx: &Ctx, obj: &K, r: &Result<Action, Error>) {
    if r.is_ok()
        && let Ok(mut f) = ctx.failures.lock()
    {
        f.remove(&object_key(obj));
    }
}

pub fn trigger_hash<K: Resource>(obj: &K) -> Option<u64> {
    let m = obj.meta();
    let mut h = DefaultHasher::new();
    m.generation.hash(&mut h);
    m.finalizers.hash(&mut h);
    m.deletion_timestamp.is_some().hash(&mut h);
    Some(h.finish())
}

pub async fn reconcile_server(ms: Arc<FastMock>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let start = Instant::now();
    let r = reconcile_server_inner(&ms, &ctx).await;
    observe("FastMock", start, &r);
    reset_failures(&ctx, ms.as_ref(), &r);
    r
}

fn oidc_problem(spec: &FastMockSpec) -> Option<&'static str> {
    let o = spec.oidc.as_ref()?;
    if !o.issuer.starts_with("https://") {
        Some("oidc.issuer must be an https URL")
    } else if o.client_id.trim().is_empty() {
        Some("oidc.clientId is required")
    } else if !o.redirect_url.starts_with("https://")
        || !o.redirect_url.ends_with("/__admin/auth/callback")
    {
        Some(
            "oidc.redirectUrl must be the public https admin URL followed by /__admin/auth/callback",
        )
    } else if o
        .api_audience
        .as_deref()
        .is_some_and(|a| a.trim().is_empty())
    {
        Some("oidc.apiAudience must not be empty: remove it to turn bearer JWTs off")
    } else if o
        .api_audience
        .as_deref()
        .is_some_and(|a| a.trim() == o.client_id.trim())
    {
        Some("oidc.apiAudience must differ from oidc.clientId")
    } else {
        None
    }
}

fn duration_ok(v: &str) -> bool {
    let v = v.trim();
    let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &v[digits.len()..];
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.bytes().any(|b| b != b'0')
        && matches!(unit, "" | "ms" | "s" | "m" | "h" | "d")
}

/// Mail settings the server would refuse at start-up.
pub fn mail_problem(spec: &FastMockSpec) -> Option<String> {
    let m = spec.mail_on()?;
    let ports = m.ports.enabled();
    let mut seen: Vec<(i32, &str)> = vec![(8080, "the data plane"), (9090, "the admin API")];
    for (n, p, _, tls) in &ports {
        if !(1..=65535).contains(p) {
            return Some(format!(
                "mail.ports.{n} must be 0 (off) or a port from 1 to 65535"
            ));
        }
        if let Some((_, other)) = seen.iter().find(|(q, _)| q == p) {
            return Some(format!(
                "mail.ports.{n} ({p}) uses the same port as {other}"
            ));
        }
        if *tls && m.tls_secret_ref.is_none() {
            return Some(format!(
                "mail.ports.{n} needs a certificate: set mail.tlsSecretRef"
            ));
        }
        seen.push((*p, n));
    }
    if let Some(h) = &m.hostname {
        let h = h.trim();
        if h.is_empty()
            || h.len() > 253
            || !h
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return Some("mail.hostname must be a host name".into());
        }
    }
    let l = m.limits.clone().unwrap_or_default();
    for (n, v) in [
        ("maxMessageBytes", l.max_message_bytes),
        ("maxMessages", l.max_messages),
        ("maxBytes", l.max_bytes),
        ("maxMailboxes", l.max_mailboxes),
        ("maxConnections", l.max_connections),
        ("maxConnectionsPerIp", l.max_connections_per_ip),
    ] {
        if v.is_some_and(|v| v < 1) {
            return Some(format!("mail.limits.{n} must be greater than zero"));
        }
    }
    if l.login_failure_limit.is_some_and(|v| v < 0) {
        return Some("mail.limits.loginFailureLimit must not be negative".into());
    }
    if l.max_message_bytes.is_some_and(|v| v > 512 * 1024 * 1024) {
        return Some("mail.limits.maxMessageBytes must be at most 536870912".into());
    }
    if l.max_bytes.unwrap_or(256 * 1024 * 1024) < l.max_message_bytes.unwrap_or(10 * 1024 * 1024) {
        return Some("mail.limits.maxBytes must be at least mail.limits.maxMessageBytes".into());
    }
    if l.max_connections_per_ip.unwrap_or(32) > l.max_connections.unwrap_or(256) {
        return Some(
            "mail.limits.maxConnectionsPerIp must not exceed mail.limits.maxConnections".into(),
        );
    }
    for (n, v) in [
        ("maxAge", &l.max_age),
        ("idleTimeout", &l.idle_timeout),
        ("sessionTimeout", &l.session_timeout),
        ("imapIdleTimeout", &l.imap_idle_timeout),
    ] {
        if v.as_deref().is_some_and(|v| !duration_ok(v)) {
            return Some(format!(
                "mail.limits.{n} must be a positive duration such as 30s, 10m, 2h or 7d"
            ));
        }
    }
    None
}

/// A digest of the mail certificate and SMTP users of a `FastMock` (it goes into the pod checksum, so a
/// rotated certificate or user list rolls the pods): `Ok(None)` without mail or without these Secrets.
async fn mail_secrets(
    secrets: &Api<Secret>,
    spec: &FastMockSpec,
) -> Result<Result<Option<String>, (&'static str, String)>, Error> {
    let Some(m) = spec.mail_on() else {
        return Ok(Ok(None));
    };
    let mut wanted: Vec<(&str, &str, &str)> = vec![];
    if let Some(r) = &m.tls_secret_ref {
        wanted.push(("mail.tlsSecretRef", &r.name, &r.cert_key));
        wanted.push(("mail.tlsSecretRef", &r.name, &r.key_key));
    }
    if let Some(r) = &m.users_secret_ref {
        wanted.push(("mail.usersSecretRef", &r.name, &r.key));
    }
    if wanted.is_empty() {
        return Ok(Ok(None));
    }
    let mut basis = String::new();
    for (field, name, key) in wanted {
        let secret = secrets.get_opt(name).await?;
        match mail_secret_value(field, name, key, secret.as_ref()) {
            Ok(d) => {
                basis.push_str(&d);
                basis.push('|');
            }
            Err(e) => return Ok(Err(e)),
        }
    }
    Ok(Ok(Some(manifests::sha256_hex(&basis))))
}

fn mail_secret_value(
    field: &str,
    name: &str,
    key: &str,
    secret: Option<&Secret>,
) -> Result<String, (&'static str, String)> {
    let Some(secret) = secret else {
        return Err((
            "SecretNotFound",
            format!("referenced Secrets not found: {field}={name}"),
        ));
    };
    match secret.data.as_ref().and_then(|d| d.get(key)) {
        Some(v) if !String::from_utf8_lossy(&v.0).trim().is_empty() => {
            Ok(manifests::sha256_hex_bytes(&v.0))
        }
        Some(_) => Err((
            "SecretKeyNotFound",
            format!("Secret {name} key {key} is empty ({field})"),
        )),
        None => Err((
            "SecretKeyNotFound",
            format!("Secret {name} has no key {key} ({field})"),
        )),
    }
}

fn storage_problem(spec: &FastMockSpec) -> Option<&'static str> {
    let invalid = match spec.storage.mode.as_str() {
        "memory" => None,
        "postgres" if spec.storage.database.is_none() || spec.storage.valkey.is_none() => {
            Some("storage.mode postgres requires storage.database and storage.valkey")
        }
        "postgres" => None,
        _ => Some("storage.mode must be memory or postgres"),
    };
    invalid.or_else(|| {
        (spec.replicas > 1 && spec.storage.mode == "memory")
            .then_some("memory storage cannot be shared: use replicas 1 or postgres storage")
    })
}

async fn check_secrets(
    secrets: &Api<Secret>,
    spec: &FastMockSpec,
) -> Result<Option<(&'static str, String)>, Error> {
    let mut denied = vec![];
    for (field, name) in referenced_secrets(spec) {
        match secrets.get_opt(&name).await? {
            Some(s) if secret_allowed(s.metadata.labels.as_ref()) => {
                if let Some(p) = use_problem(s.metadata.annotations.as_ref(), &field, spec) {
                    return Ok(Some(("SecretNotAllowed", format!("{field}={name}: {p}"))));
                }
            }
            _ => denied.push(format!("{field}={name}")),
        }
    }
    if denied.is_empty() {
        return Ok(None);
    }
    Ok(Some((
        "SecretNotAllowed",
        format!(
            "referenced Secrets must exist and carry the label {ALLOW_MOUNT_LABEL}=true: {}",
            denied.join(", ")
        ),
    )))
}

/// A referenced ConfigMap when it exists and carries the label; a status does not tell which is missing.
async fn labelled_config_map(
    cms: &Api<ConfigMap>,
    name: &str,
    field: &str,
) -> Result<Result<ConfigMap, (&'static str, String)>, Error> {
    Ok(cms
        .get_opt(name)
        .await?
        .filter(|cm| secret_allowed(cm.metadata.labels.as_ref()))
        .ok_or_else(|| {
            (
                "ConfigMapNotAllowed",
                format!(
                    "referenced ConfigMaps must exist and carry the label {ALLOW_MOUNT_LABEL}=true: {field}{name}"
                ),
            )
        }))
}

/// The CA ConfigMap of `spec.oidc`: present, labelled for mounting, with the key.
async fn check_oidc_ca(
    cms: &Api<ConfigMap>,
    spec: &FastMockSpec,
) -> Result<Option<(&'static str, String)>, Error> {
    let Some(r) = spec
        .oidc
        .as_ref()
        .and_then(|o| o.ca_config_map_ref.as_ref())
    else {
        return Ok(None);
    };
    Ok(
        match labelled_config_map(cms, &r.name, "oidc.caConfigMapRef=").await? {
            Err(e) => Some(e),
            Ok(cm) if !cm.data.as_ref().is_some_and(|d| d.contains_key(&r.key)) => Some((
                "ConfigMapNotFound",
                format!("ConfigMap {} has no key {}", r.name, r.key),
            )),
            Ok(_) => None,
        },
    )
}

/// The OIDC client secret of a `FastMock`: `Ok(None)` without `spec.oidc`, otherwise a digest of the
/// configured key's value (it goes into the pod checksum, so a rotated secret rolls the pods).
async fn oidc_client_secret(
    secrets: &Api<Secret>,
    spec: &FastMockSpec,
) -> Result<Result<Option<String>, (&'static str, String)>, Error> {
    let Some(r) = spec.oidc.as_ref().map(|o| &o.client_secret_ref) else {
        return Ok(Ok(None));
    };
    let secret = secrets.get_opt(&r.name).await?;
    Ok(oidc_secret_digest(r, secret.as_ref()).map(Some))
}

fn oidc_secret_digest(
    r: &crate::crd::OidcSecretRef,
    secret: Option<&Secret>,
) -> Result<String, (&'static str, String)> {
    let Some(secret) = secret else {
        return Err((
            "SecretNotFound",
            format!(
                "referenced Secrets not found: oidc.clientSecretRef={}",
                r.name
            ),
        ));
    };
    match secret.data.as_ref().and_then(|d| d.get(&r.key)) {
        Some(v) if !String::from_utf8_lossy(&v.0).trim().is_empty() => {
            Ok(manifests::sha256_hex_bytes(&v.0))
        }
        Some(_) => Err((
            "SecretKeyNotFound",
            format!(
                "Secret {} key {} is empty (oidc.clientSecretRef)",
                r.name, r.key
            ),
        )),
        None => Err((
            "SecretKeyNotFound",
            format!(
                "Secret {} has no key {} (oidc.clientSecretRef)",
                r.name, r.key
            ),
        )),
    }
}

/// The access file of a `FastMock`: `Ok(None)` without `spec.access`, `Err((reason, message))` when the
/// ConfigMap is missing, lacks the key or is not labelled for mounting.
async fn access_file(
    cms: &Api<ConfigMap>,
    spec: &FastMockSpec,
) -> Result<Result<Option<String>, (&'static str, String)>, Error> {
    let Some(a) = &spec.access else {
        return Ok(Ok(None));
    };
    let r = &a.config_map_ref;
    Ok(
        match labelled_config_map(cms, &r.name, "access.configMapRef=").await? {
            Err(e) => Err(e),
            Ok(cm) => match cm.data.and_then(|d| d.get(&r.key).cloned()) {
                Some(doc) => Ok(Some(doc)),
                None => Err((
                    "ConfigMapNotFound",
                    format!("ConfigMap {} has no key {}", r.name, r.key),
                )),
            },
        },
    )
}

async fn reconcile_server_inner(ms: &FastMock, ctx: &Ctx) -> Result<Action, Error> {
    let ns = ms
        .namespace()
        .ok_or_else(|| Error::Spec("FastMock must be namespaced".into()))?;
    let name = ms.name_any();
    let owner = ms
        .controller_owner_ref(&())
        .ok_or_else(|| Error::Spec("missing uid".into()))?;
    let spec = &ms.spec;
    let generation = ms.metadata.generation.unwrap_or(0);
    let prev = ms.status.as_ref();
    let servers: Api<FastMock> = Api::namespaced(ctx.client.clone(), &ns);
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), &ns);
    let cms: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), &ns);
    let blocked = |reason: &str, msg: &str| {
        let base = prev.cloned().unwrap_or_default();
        FastMockStatus {
            observed_generation: generation,
            conditions: merge_conditions(
                &base.conditions,
                vec![condition("Ready", false, reason, msg)],
            ),
            ..base
        }
    };
    let image = ctx.images.resolve(&spec.image);
    let denied_env = denied_env_keys(&spec.env);
    let mut access_doc = None;
    let mut oidc_digest = None;
    let mut mail_digest = None;
    let refusal: Option<(&str, String, Duration)> = if let Some(msg) = name_problem(&name)
        .or_else(|| storage_problem(spec).map(String::from))
        .or_else(|| oidc_problem(spec).map(String::from))
        .or_else(|| mail_problem(spec))
    {
        Some(("InvalidSpec", msg, RESYNC))
    } else if let Err(msg) = &image {
        Some(("ImageNotAllowed", msg.clone(), RESYNC))
    } else if !denied_env.is_empty() {
        Some((
            "EnvNotAllowed",
            format!(
                "spec.env must not set {}; use the dedicated spec fields",
                denied_env.join(", ")
            ),
            RESYNC,
        ))
    } else if let Some((r, m)) = check_secrets(&secrets, spec).await? {
        Some((r, m, Duration::from_secs(60)))
    } else if let Some((r, m)) = check_oidc_ca(&cms, spec).await? {
        Some((r, m, Duration::from_secs(60)))
    } else {
        match oidc_client_secret(&secrets, spec).await? {
            Err((r, m)) => Some((r, m, Duration::from_secs(60))),
            Ok(d) => {
                oidc_digest = d;
                match access_file(&cms, spec).await? {
                    Ok(doc) => {
                        access_doc = doc;
                        match mail_secrets(&secrets, spec).await? {
                            Ok(d) => {
                                mail_digest = d;
                                conflicting_object(&ctx.client, &ns, &name, &owner.uid, spec)
                                    .await?
                                    .map(|obj| {
                                        (
                                            "ResourceConflict",
                                            format!(
                                                "{obj} already exists and is not controlled by this FastMock; remove it or rename the FastMock"
                                            ),
                                            Duration::from_secs(60),
                                        )
                                    })
                            }
                            Err((r, m)) => Some((r, m, Duration::from_secs(60))),
                        }
                    }
                    Err((r, m)) => Some((r, m, Duration::from_secs(60))),
                }
            }
        }
    };
    if let Some((reason, msg, requeue)) = refusal {
        tracing::warn!(fastmock = %name, namespace = %ns, %reason, %msg, "FastMock refused");
        write_status(&servers, &name, prev, &blocked(reason, &msg)).await?;
        return Ok(Action::requeue(requeue));
    }
    let image = image.unwrap_or_default();
    let owner_uid = owner.uid.clone();
    let token_name = format!("{name}-operator-token");
    let token = match secrets
        .get_opt(&token_name)
        .await?
        .filter(|s| controlled_by(&s.metadata, &owner_uid))
        .and_then(|s| secret_value(&s, "token"))
    {
        Some(t) => t,
        None => {
            let t = generate_token();
            apply(
                &secrets,
                &token_name,
                &manifests::operator_token_secret(&name, &ns, &owner, &t),
            )
            .await?;
            t
        }
    };
    let user_lines = match &spec.admin_tokens_secret {
        Some(r) => secrets
            .get_opt(&r.name)
            .await?
            .and_then(|s| secret_value(&s, &r.key))
            .unwrap_or_default(),
        None => String::new(),
    };
    let tokens = manifests::tokens_file(&user_lines, &token);
    apply(
        &secrets,
        &format!("{name}-admin-tokens"),
        &manifests::tokens_secret(&name, &ns, &owner, &tokens),
    )
    .await?;
    let env = manifests::env_map(&name, spec);
    apply(
        &cms,
        &format!("{name}-config"),
        &manifests::config_map(&name, &ns, &owner, &env),
    )
    .await?;
    let sas: Api<ServiceAccount> = Api::namespaced(ctx.client.clone(), &ns);
    apply(&sas, &name, &manifests::service_account(&name, &ns, &owner)).await?;
    let checksum = manifests::config_checksum(
        &env,
        &tokens,
        access_doc.as_deref(),
        oidc_digest.as_deref(),
        mail_digest.as_deref(),
    );
    let deployments: Api<Deployment> = Api::namespaced(ctx.client.clone(), &ns);
    apply(
        &deployments,
        &name,
        &manifests::deployment(&name, &ns, &owner, spec, &image, &checksum),
    )
    .await?;
    let svcs: Api<Service> = Api::namespaced(ctx.client.clone(), &ns);
    let [data, admin] = manifests::services(&name, &ns, &owner);
    apply(&svcs, &name, &data).await?;
    apply(&svcs, &format!("{name}-admin"), &admin).await?;
    let mail_svc = format!("{name}-mail");
    match manifests::mail_service(&name, &ns, &owner, spec) {
        Some(svc) => apply(&svcs, &mail_svc, &svc).await?,
        None => {
            if let Err(e) = delete_owned(&svcs, &mail_svc, &owner_uid).await {
                tracing::warn!(fastmock = %name, namespace = %ns, error = %e, "removing the mail Service failed");
            }
        }
    }
    let pdbs: Api<PodDisruptionBudget> = Api::namespaced(ctx.client.clone(), &ns);
    if spec.replicas > 1 {
        apply(&pdbs, &name, &manifests::pdb(&name, &ns, &owner)).await?;
    } else {
        delete_owned(&pdbs, &name, &owner_uid).await?;
    }
    let route_condition = reconcile_route(ctx, ms, &ns, &name, &owner).await;
    let ready = deployments
        .get_opt(&name)
        .await?
        .and_then(|d| d.status)
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);
    let ok = ready >= 1;
    let route_ok = route_condition.as_ref().is_none_or(|c| c.status == "True");
    let mut conditions = vec![condition(
        "Ready",
        ok,
        if ok { "Available" } else { "Progressing" },
        &format!("{ready}/{} replicas ready", spec.replicas),
    )];
    conditions.extend(route_condition);
    let st = FastMockStatus {
        ready_replicas: ready,
        observed_generation: generation,
        admin_url: format!("http://{name}-admin.{ns}.svc:9090"),
        data_url: format!("http://{name}.{ns}.svc:8080"),
        conditions: merge_conditions(
            prev.map(|p| p.conditions.as_slice()).unwrap_or_default(),
            conditions,
        ),
    };
    write_status(&servers, &name, prev, &st).await?;
    Ok(Action::requeue(if !ok {
        Duration::from_secs(10)
    } else if !route_ok {
        Duration::from_secs(60)
    } else {
        RESYNC
    }))
}

async fn reconcile_route(
    ctx: &Ctx,
    ms: &FastMock,
    ns: &str,
    name: &str,
    owner: &k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference,
) -> Option<Condition> {
    let routes: Api<DynamicObject> =
        Api::namespaced_with(ctx.client.clone(), ns, &http_route_resource());
    let Some(route) = &ms.spec.route else {
        if let Err(e) = delete_owned(&routes, name, &owner.uid).await {
            tracing::warn!(fastmock = %name, namespace = %ns, error = %e, "removing HTTPRoute failed");
        }
        return None;
    };
    let manifest = manifests::http_route(name, ns, owner, &route.hostnames, &route.parent_refs);
    Some(
        match routes
            .patch(
                name,
                &PatchParams::apply(MANAGER).force(),
                &Patch::Apply(manifest),
            )
            .await
        {
            Ok(_) => condition("RouteReady", true, "Applied", "HTTPRoute applied"),
            Err(e) => {
                tracing::warn!(fastmock = %name, namespace = %ns, error = %e, "applying HTTPRoute failed");
                condition(
                    "RouteReady",
                    false,
                    "ApplyFailed",
                    &format!("applying HTTPRoute failed (is Gateway API installed?): {e}"),
                )
            }
        },
    )
}

fn tag_of(api: &MockApi) -> String {
    api.spec
        .tag
        .clone()
        .unwrap_or_else(|| format!("{}.{}", api.namespace().unwrap_or_default(), api.name_any()))
}

fn api_tags(tag: &str) -> [String; 3] {
    [
        tag.to_string(),
        format!("{tag}:openapi"),
        format!("{tag}:wiremock"),
    ]
}

async fn document(ctx: &Ctx, ns: &str, src: &DocumentSource) -> Result<String, Error> {
    if let Some(i) = &src.inline {
        return Ok(i.clone());
    }
    let r = src
        .config_map_ref
        .as_ref()
        .ok_or_else(|| Error::Spec("set inline or configMapRef".into()))?;
    let cms: Api<ConfigMap> = Api::namespaced(ctx.client.clone(), ns);
    let cm = labelled_config_map(&cms, &r.name, "")
        .await?
        .map_err(|(reason, msg)| Error::Refused(reason, msg))?;
    cm.data.and_then(|d| d.get(&r.key).cloned()).ok_or_else(|| {
        Error::Refused(
            "ConfigMapNotFound",
            format!("ConfigMap {} has no key {}", r.name, r.key),
        )
    })
}

#[derive(Debug, Default)]
pub struct OpenApiInput {
    pub doc: String,
    pub path_prefix: String,
    pub validate_requests: bool,
}

#[derive(Debug, Default)]
pub struct ApiInputs {
    pub openapi: Option<OpenApiInput>,
    pub wiremock: Option<Value>,
    pub space: Option<String>,
}

/// The space a MockApi's stubs go to: `spec.space`, or the namespace when the operator forces
/// spaces from namespaces (a different `spec.space` is then an error).
pub fn effective_space(
    from_namespace: bool,
    ns: &str,
    requested: Option<&str>,
) -> Result<Option<String>, Error> {
    match (from_namespace, requested) {
        (true, Some(s)) if s != ns => Err(Error::Spec(format!(
            "spec.space must be empty or {ns}: the operator puts the stubs of a namespace into the space of the same name"
        ))),
        (true, _) => Ok(Some(ns.to_string())),
        (false, s) => Ok(s.map(String::from)),
    }
}

fn space_param(space: Option<&str>) -> String {
    space.map(|s| format!("space={s}")).unwrap_or_default()
}

/// What a document of a `MockApi` may expand into; the operator works for all namespaces at once.
const DOCUMENT_BOUNDS: Bounds = Bounds {
    values: 200_000,
    text: 4 * 1024 * 1024,
};

fn wiremock_document(doc: &str) -> Result<Value, Error> {
    let parsed = if doc.trim_start().starts_with(['{', '[']) {
        json_from_str_bounded(doc, DOCUMENT_BOUNDS)
    } else {
        from_str_bounded(doc, DOCUMENT_BOUNDS)
    };
    parsed.map_err(|e| Error::Spec(format!("wiremock: {e}")))
}

async fn resolve_inputs(ctx: &Ctx, ns: &str, spec: &MockApiSpec) -> Result<ApiInputs, Error> {
    let space = effective_space(ctx.space_from_namespace, ns, spec.space.as_deref())?;
    let openapi = match &spec.openapi {
        Some(o) => Some(OpenApiInput {
            doc: document(ctx, ns, &o.source).await?,
            path_prefix: o.path_prefix.clone(),
            validate_requests: o.validate_requests,
        }),
        None => None,
    };
    let wiremock = match &spec.wiremock {
        Some(w) => {
            let doc = document(ctx, ns, w).await?;
            Some(wiremock_document(&doc)?)
        }
        None => None,
    };
    Ok(ApiInputs {
        openapi,
        wiremock,
        space,
    })
}

fn canonical_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(k.clone()).to_string());
                out.push(':');
                canonical_json(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

pub fn inputs_hash(stubs: &[Value], tag: &str, server_uid: &str, inputs: &ApiInputs) -> String {
    let v = json!({
        "version": 1,
        "tag": tag,
        "server": server_uid,
        "stubs": stubs,
        "openapi": inputs.openapi.as_ref().map(|o| json!({
            "doc": o.doc,
            "pathPrefix": o.path_prefix,
            "validateRequests": o.validate_requests,
        })),
        "wiremock": inputs.wiremock,
    });
    let mut v = v;
    if let Some(space) = &inputs.space {
        v["space"] = json!(space);
    }
    let mut s = String::new();
    canonical_json(&v, &mut s);
    manifests::sha256_hex(&s)
}

pub fn count_tagged(listing: &Value, tags: &[String]) -> i64 {
    listing["stubs"]
        .as_array()
        .map(|stubs| {
            stubs
                .iter()
                .filter(|s| {
                    s["tags"].as_array().is_some_and(|t| {
                        t.iter()
                            .any(|x| x.as_str().is_some_and(|x| tags.iter().any(|w| w == x)))
                    })
                })
                .count() as i64
        })
        .unwrap_or(0)
}

struct Admin<'a> {
    http: &'a reqwest::Client,
    base: String,
    token: String,
}

impl Admin<'_> {
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, Error> {
        let mut rb = self
            .http
            .request(method, format!("{}/__admin/{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let r = rb.send().await.map_err(|e| Error::Admin(e.to_string()))?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::AdminNotFound(admin_error_text(status, &v)));
        }
        if !status.is_success() {
            return Err(Error::Admin(admin_error_text(status, &v)));
        }
        Ok(v)
    }

    /// Deletes the stubs with this tag in every space (the operator token is a global admin and the
    /// tag belongs to one MockApi); 404 counts as done.
    async fn delete_tag(&self, tag: &str) -> Result<(), Error> {
        let q = tag.replace('/', "%2F").replace(':', "%3A");
        match self
            .call(reqwest::Method::DELETE, &format!("stubs?tag={q}"), None)
            .await
        {
            Ok(_) | Err(Error::AdminNotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn delete_api_stubs(&self, tag: &str) -> Result<(), Error> {
        for t in api_tags(tag) {
            self.delete_tag(&t).await?;
        }
        Ok(())
    }

    /// Whether the server defines the space; a server without `/spaces` has none.
    async fn space_exists(&self, space: &str) -> Result<bool, Error> {
        match self.call(reqwest::Method::GET, "spaces", None).await {
            Ok(v) => Ok(v["spaces"]
                .as_array()
                .is_some_and(|l| l.iter().any(|s| s["name"] == space))),
            Err(Error::AdminNotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The instance id of the server process answering; `None` for servers that do not report one.
    async fn instance(&self) -> Result<Option<String>, Error> {
        match self.call(reqwest::Method::GET, "info", None).await {
            Ok(v) => Ok(v["instanceId"].as_str().map(String::from)),
            Err(Error::AdminNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn count_tagged(&self, tags: &[String], space: Option<&str>) -> Result<i64, Error> {
        let s = space_param(space);
        let path = if s.is_empty() {
            "stubs".to_string()
        } else {
            format!("stubs?{s}")
        };
        let v = self.call(reqwest::Method::GET, &path, None).await?;
        Ok(count_tagged(&v, tags))
    }
}

pub const ADMIN_ERROR_MAX: usize = 200;

/// A short description of an admin API error for logs and status: the status code and the `error` field
/// of the body, truncated; the rest of the body is not repeated.
pub fn admin_error_text(status: reqwest::StatusCode, body: &Value) -> String {
    let detail: String = body["error"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(ADMIN_ERROR_MAX)
        .collect();
    if detail.is_empty() {
        status.to_string()
    } else {
        format!("{status}: {detail}")
    }
}

/// The admin client of a FastMock, with the token from `<name>-operator-token`; the Secret is trusted only
/// when this FastMock controls it.
async fn admin_for<'a>(
    ctx: &'a Ctx,
    ns: &str,
    server: &FastMock,
) -> Result<Option<Admin<'a>>, Error> {
    let name = server.name_any();
    let uid = server.metadata.uid.as_deref().unwrap_or_default();
    let secrets: Api<Secret> = Api::namespaced(ctx.client.clone(), ns);
    let Some(token) = secrets
        .get_opt(&format!("{name}-operator-token"))
        .await?
        .filter(|s| controlled_by(&s.metadata, uid))
        .and_then(|s| secret_value(&s, "token"))
    else {
        return Ok(None);
    };
    let server = name.as_str();
    let base = ctx
        .admin_url_template
        .replace("{name}", server)
        .replace("{namespace}", ns);
    Ok(Some(Admin {
        http: &ctx.http,
        base,
        token,
    }))
}

/// Whether a Deployment has finished rolling out: every pod runs the current template and is ready, and
/// no pod of an earlier template is left. Only then does the admin Service reach the one in-memory server
/// that data-plane requests reach too.
pub fn deployment_settled(d: &Deployment) -> bool {
    let want = d.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
    let Some(st) = &d.status else {
        return false;
    };
    st.observed_generation.unwrap_or(0) >= d.metadata.generation.unwrap_or(0)
        && st.replicas.unwrap_or(0) == want
        && st.updated_replicas.unwrap_or(0) == want
        && st.ready_replicas.unwrap_or(0) == want
        && st.unavailable_replicas.unwrap_or(0) == 0
}

/// What the Deployment of an in-memory server is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rollout {
    /// A new pod is being started to replace the running one.
    Replacing,
    /// The pod is not ready (starting, restarted after a crash, failing its probe), or there is no
    /// Deployment.
    NotReady,
    /// Only the current, ready pod is left.
    Settled,
}

pub fn rollout_of(d: Option<&Deployment>) -> Rollout {
    let Some(d) = d else {
        return Rollout::NotReady;
    };
    if deployment_settled(d) {
        return Rollout::Settled;
    }
    let want = d.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
    let st = d.status.clone().unwrap_or_default();
    if st.observed_generation.unwrap_or(0) < d.metadata.generation.unwrap_or(0)
        || st.replicas.unwrap_or(0) > want
        || st.updated_replicas.unwrap_or(0) < want
    {
        Rollout::Replacing
    } else {
        Rollout::NotReady
    }
}

async fn server_rollout(ctx: &Ctx, ns: &str, server: &str) -> Result<Rollout, Error> {
    let deployments: Api<Deployment> = Api::namespaced(ctx.client.clone(), ns);
    Ok(rollout_of(deployments.get_opt(server).await?.as_ref()))
}

/// What a MockApi on an in-memory server does next, from its status, the server's Deployment and the
/// instance id the admin Service answers with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartStep {
    /// The server is rolling out or not ready: report `ServerRestarting` and remember the instance being
    /// replaced.
    Wait { replaced: Option<String> },
    /// The instance being replaced still answers (its pod is shutting down): report `ServerRestarting` and
    /// look again shortly.
    ReplacedAnswers,
    /// The instance the stubs were imported into answers: count them. With `pending` a restart is being
    /// confirmed, and only a matching count reports `Synced` again.
    Check { pending: bool },
    /// Another instance answers: import into it and confirm that later.
    Reimport { replaced: Option<String> },
    /// First import, or a server that reports no instance id: no restart handling.
    Plain,
}

fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

pub fn restart_step(st: &MockApiStatus, rollout: Rollout, answering: Option<&str>) -> RestartStep {
    let current = st.server_instance.as_str();
    let replaced = st.replaced_instance.clone().filter(|r| !r.is_empty());
    let pending = replaced.is_some() || synced_reason(st) == Some("ServerRestarting");
    match (rollout, answering) {
        (Rollout::Replacing, _) => RestartStep::Wait {
            replaced: non_empty(current).or(replaced),
        },
        (Rollout::NotReady, _) => RestartStep::Wait { replaced },
        (Rollout::Settled, None) => RestartStep::Plain,
        (Rollout::Settled, Some(x)) if replaced.as_deref() == Some(x) => {
            RestartStep::ReplacedAnswers
        }
        (Rollout::Settled, Some(x)) if x == current => RestartStep::Check { pending },
        (Rollout::Settled, Some(_)) if current.is_empty() && !pending => RestartStep::Plain,
        (Rollout::Settled, Some(_)) => RestartStep::Reimport {
            replaced: replaced.or(non_empty(current)),
        },
    }
}

/// How soon a restarted in-memory server is checked again: after an import into it, and while the
/// instance it replaces still answers.
const VERIFY_AFTER_IMPORT: Duration = Duration::from_secs(5);

fn space_not_found_message(space: &str, server: &str) -> String {
    format!(
        "space {space} is not defined on FastMock {server}: add it to the server's access file or choose another space; the stubs were left unchanged"
    )
}

fn synced(st: &MockApiStatus) -> bool {
    st.conditions
        .iter()
        .any(|c| c.type_ == "Synced" && c.status == "True")
}

fn synced_reason(st: &MockApiStatus) -> Option<&str> {
    st.conditions
        .iter()
        .find(|c| c.type_ == "Synced")
        .map(|c| c.reason.as_str())
}

fn warnings_of(r: &Value) -> impl Iterator<Item = String> + '_ {
    r["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w.as_str().map(String::from))
}

async fn import_all(
    admin: &Admin<'_>,
    spec: &MockApiSpec,
    tag: &str,
    inputs: &ApiInputs,
    imported: &mut i64,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    let [stub_tag, openapi_tag, wm_tag] = api_tags(tag);
    let space = inputs.space.as_deref();
    let q = match space_param(space) {
        s if s.is_empty() => s,
        s => format!("?{s}"),
    };
    if spec.stubs.is_empty() {
        admin.delete_tag(&stub_tag).await?;
    } else {
        let r = admin
            .call(
                reqwest::Method::POST,
                &format!("stubs/import{q}"),
                Some(json!({"stubs": spec.stubs, "replaceTag": stub_tag})),
            )
            .await?;
        *imported += r["imported"].as_i64().unwrap_or(0);
    }
    match &inputs.openapi {
        Some(o) => {
            let r = admin
                .call(
                    reqwest::Method::POST,
                    &format!("import/openapi{q}"),
                    Some(json!({"spec": o.doc, "tag": openapi_tag, "pathPrefix": o.path_prefix, "validateRequests": o.validate_requests})),
                )
                .await?;
            *imported += r["imported"].as_i64().unwrap_or(0);
            warnings.extend(warnings_of(&r));
        }
        None => admin.delete_tag(&openapi_tag).await?,
    }
    match &inputs.wiremock {
        Some(parsed) => {
            let r = admin
                .call(
                    reqwest::Method::POST,
                    &format!("import/wiremock{q}"),
                    Some(json!({"mappings": parsed, "tag": wm_tag})),
                )
                .await?;
            *imported += r["imported"].as_i64().unwrap_or(0);
            warnings.extend(warnings_of(&r));
        }
        None => admin.delete_tag(&wm_tag).await?,
    }
    Ok(())
}

async fn sync_api(api: Arc<MockApi>, ctx: &Ctx) -> Result<Action, Error> {
    let ns = api.namespace().unwrap_or_default();
    let name = api.name_any();
    let apis: Api<MockApi> = Api::namespaced(ctx.client.clone(), &ns);
    let servers: Api<FastMock> = Api::namespaced(ctx.client.clone(), &ns);
    let generation = api.metadata.generation.unwrap_or(0);
    let prev = api.status.as_ref();
    let base = prev.cloned().unwrap_or_default();
    let make = |imported: i64,
                warnings: Vec<String>,
                hash: String,
                synced_at: String,
                ok: bool,
                reason: &str,
                msg: &str| MockApiStatus {
        imported_stubs: imported,
        warnings,
        observed_generation: generation,
        last_sync_time: synced_at,
        applied_hash: hash,
        space: base.space.clone(),
        server_instance: base.server_instance.clone(),
        replaced_instance: base.replaced_instance.clone(),
        conditions: merge_conditions(&base.conditions, vec![condition("Synced", ok, reason, msg)]),
    };
    let server_name = &api.spec.server_ref.name;
    let server = servers.get_opt(server_name).await?.filter(|s| {
        s.status.as_ref().is_some_and(|st| st.ready_replicas >= 1)
            && s.metadata.deletion_timestamp.is_none()
    });
    let admin = match &server {
        Some(s) => admin_for(ctx, &ns, s).await?,
        None => None,
    };
    let (Some(server), Some(admin)) = (server, admin) else {
        let st = make(
            0,
            vec![],
            String::new(),
            base.last_sync_time.clone(),
            false,
            "ServerNotReady",
            &format!("FastMock {server_name} is missing or not ready"),
        );
        write_status(&apis, &name, prev, &st).await?;
        return Ok(Action::requeue(Duration::from_secs(15)));
    };
    let mut instance = None;
    let mut step = RestartStep::Plain;
    if server.spec.storage.mode == "memory" {
        let rollout = server_rollout(ctx, &ns, server_name).await?;
        if rollout == Rollout::Settled {
            instance = admin.instance().await?;
        }
        step = restart_step(&base, rollout, instance.as_deref());
        let waiting = match &step {
            RestartStep::Wait { replaced } => Some((
                replaced.clone(),
                format!(
                    "FastMock {server_name} is restarting; its in-memory stubs are imported again once the new pod is the only one"
                ),
                Duration::from_secs(60),
            )),
            RestartStep::ReplacedAnswers => Some((
                base.replaced_instance.clone(),
                format!(
                    "FastMock {server_name} has restarted, but the replaced pod still answers; the stubs are imported once only the new pod answers"
                ),
                VERIFY_AFTER_IMPORT,
            )),
            _ => None,
        };
        if let Some((replaced, msg, after)) = waiting {
            let st = MockApiStatus {
                replaced_instance: replaced,
                ..make(
                    base.imported_stubs,
                    base.warnings.clone(),
                    base.applied_hash.clone(),
                    base.last_sync_time.clone(),
                    false,
                    "ServerRestarting",
                    &msg,
                )
            };
            write_status(&apis, &name, prev, &st).await?;
            return Ok(Action::requeue(after));
        }
    }
    let pending = matches!(
        step,
        RestartStep::Reimport { .. } | RestartStep::Check { pending: true }
    );
    let tag = tag_of(&api);
    let synced_message = |imported: i64, space: &Option<String>| match space {
        Some(s) => format!("{imported} stubs applied with tag {tag} in space {s}"),
        None => format!("{imported} stubs applied with tag {tag}"),
    };
    let inputs = match resolve_inputs(ctx, &ns, &api.spec).await {
        Ok(i) => i,
        Err(e) => {
            let reason = match &e {
                Error::Refused(r, _) => r,
                _ => "SyncFailed",
            };
            let st = make(
                base.imported_stubs,
                base.warnings.clone(),
                String::new(),
                base.last_sync_time.clone(),
                false,
                reason,
                &e.to_string(),
            );
            write_status(&apis, &name, prev, &st).await?;
            return match e {
                Error::Spec(_) => Ok(Action::requeue(RESYNC)),
                Error::Refused(..) => Ok(Action::requeue(Duration::from_secs(60))),
                e => Err(e),
            };
        }
    };
    let hash = inputs_hash(
        &api.spec.stubs,
        &tag,
        server.metadata.uid.as_deref().unwrap_or_default(),
        &inputs,
    );
    let mut space_found = true;
    let unchanged = base.applied_hash == hash && base.observed_generation == generation;
    if let RestartStep::Reimport { .. } = step {
        tracing::info!(mockapi = %name, namespace = %ns, server = %server_name, "in-memory server restarted; re-importing")
    } else if unchanged && (synced(&base) || pending) {
        match admin
            .count_tagged(&api_tags(&tag), inputs.space.as_deref())
            .await
        {
            Ok(present) if present >= base.imported_stubs && !pending => {
                return Ok(Action::requeue(RESYNC));
            }
            Ok(present) if present >= base.imported_stubs => {
                if admin.instance().await?.as_deref() != instance.as_deref() {
                    return Ok(Action::requeue(VERIFY_AFTER_IMPORT));
                }
                tracing::info!(mockapi = %name, namespace = %ns, server = %server_name, "stubs confirmed on the restarted in-memory server");
                let st = MockApiStatus {
                    replaced_instance: None,
                    ..make(
                        base.imported_stubs,
                        base.warnings.clone(),
                        hash,
                        base.last_sync_time.clone(),
                        true,
                        "Synced",
                        &synced_message(base.imported_stubs, &base.space),
                    )
                };
                write_status(&apis, &name, prev, &st).await?;
                return Ok(Action::requeue(VERIFY_AFTER_IMPORT));
            }
            Ok(present) => {
                tracing::info!(mockapi = %name, namespace = %ns, present, expected = base.imported_stubs, "stubs missing on the server; re-importing")
            }
            Err(Error::AdminNotFound(_)) if inputs.space.is_some() => space_found = false,
            Err(e) => return Err(e),
        }
    }
    if let Some(space) = &inputs.space
        && !(space_found && admin.space_exists(space).await?)
    {
        tracing::warn!(mockapi = %name, namespace = %ns, %space, "space not defined on the server; stubs left unchanged");
        let st = MockApiStatus {
            applied_hash: base.applied_hash.clone(),
            ..make(
                base.imported_stubs,
                base.warnings.clone(),
                String::new(),
                base.last_sync_time.clone(),
                false,
                "SpaceNotFound",
                &space_not_found_message(space, server_name),
            )
        };
        write_status(&apis, &name, prev, &st).await?;
        return Ok(Action::requeue(Duration::from_secs(60)));
    }
    let mut imported = 0i64;
    let mut warnings: Vec<String> = vec![];
    if !base.applied_hash.is_empty() && base.space != inputs.space {
        admin.delete_api_stubs(&tag).await?;
    }
    let outcome = import_all(
        &admin,
        &api.spec,
        &tag,
        &inputs,
        &mut imported,
        &mut warnings,
    )
    .await;
    let st = match &outcome {
        Ok(()) if pending => MockApiStatus {
            space: inputs.space.clone(),
            server_instance: instance.clone().unwrap_or_default(),
            replaced_instance: match &step {
                RestartStep::Reimport { replaced } => replaced.clone(),
                _ => base.replaced_instance.clone(),
            },
            ..make(
                imported,
                warnings,
                hash,
                chrono::Utc::now().to_rfc3339(),
                false,
                "ServerRestarting",
                &format!(
                    "{}; checking that they are on the restarted server",
                    synced_message(imported, &inputs.space)
                ),
            )
        },
        Ok(()) => MockApiStatus {
            space: inputs.space.clone(),
            server_instance: instance.clone().unwrap_or_default(),
            replaced_instance: None,
            ..make(
                imported,
                warnings,
                hash,
                chrono::Utc::now().to_rfc3339(),
                true,
                "Synced",
                &synced_message(imported, &inputs.space),
            )
        },
        Err(e) => make(
            imported,
            warnings,
            String::new(),
            base.last_sync_time.clone(),
            false,
            "SyncFailed",
            &e.to_string(),
        ),
    };
    write_status(&apis, &name, prev, &st).await?;
    match outcome {
        Ok(()) if pending => Ok(Action::requeue(VERIFY_AFTER_IMPORT)),
        Ok(()) => Ok(Action::requeue(RESYNC)),
        Err(Error::Spec(_)) => Ok(Action::requeue(RESYNC)),
        Err(e) => Err(e),
    }
}

async fn cleanup_api(api: Arc<MockApi>, ctx: &Ctx) -> Result<Action, Error> {
    let ns = api.namespace().unwrap_or_default();
    let name = api.name_any();
    let server_name = &api.spec.server_ref.name;
    let servers: Api<FastMock> = Api::namespaced(ctx.client.clone(), &ns);
    let server = match servers.get_opt(server_name).await? {
        Some(s) if s.metadata.deletion_timestamp.is_none() => s,
        _ => {
            tracing::info!(mockapi = %name, namespace = %ns, server = %server_name, "FastMock is gone; releasing MockApi without stub cleanup");
            return Ok(Action::await_change());
        }
    };
    let Some(admin) = admin_for(ctx, &ns, &server).await? else {
        tracing::info!(mockapi = %name, namespace = %ns, server = %server_name, "operator token is gone; releasing MockApi without stub cleanup");
        return Ok(Action::await_change());
    };
    admin.delete_api_stubs(&tag_of(&api)).await?;
    Ok(Action::await_change())
}

pub async fn reconcile_api(api: Arc<MockApi>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let start = Instant::now();
    let ns = api.namespace().unwrap_or_default();
    let apis: Api<MockApi> = Api::namespaced(ctx.client.clone(), &ns);
    let c = ctx.clone();
    let obj = api.clone();
    let r = finalizer(&apis, FINALIZER, api, |event| async move {
        match event {
            Event::Apply(a) => sync_api(a, &c).await,
            Event::Cleanup(a) => cleanup_api(a, &c).await,
        }
    })
    .await
    .map_err(|e| Error::Finalizer(e.to_string()));
    observe("MockApi", start, &r);
    reset_failures(&ctx, obj.as_ref(), &r);
    r
}

fn error_policy<K: Resource<DynamicType = ()>>(obj: Arc<K>, err: &Error, ctx: Arc<Ctx>) -> Action {
    let key = object_key(obj.as_ref());
    let failures = match ctx.failures.lock() {
        Ok(mut f) => {
            let n = f.entry(key.clone()).or_insert(0);
            *n = n.saturating_add(1);
            *n
        }
        Err(_) => 1,
    };
    let delay = backoff_delay(failures);
    tracing::warn!(object = %key, error = %err, failures, retry_in_secs = delay.as_secs(), "reconcile failed; retrying");
    Action::requeue(delay)
}

/// The FastMocks whose pods depend on this opted-in ConfigMap, so that its edits apply without
/// waiting for the resync. Secrets are not watched: a rotated Secret is picked up by the next
/// reconcile (the resync, or any change of the FastMock).
pub fn servers_using(servers: &[Arc<FastMock>], ns: &str, name: &str) -> Vec<ObjectRef<FastMock>> {
    servers
        .iter()
        .filter(|s| s.namespace().as_deref() == Some(ns))
        .filter(|s| {
            let spec = &s.spec;
            spec.access
                .as_ref()
                .is_some_and(|a| a.config_map_ref.name == name)
                || spec
                    .oidc
                    .as_ref()
                    .and_then(|o| o.ca_config_map_ref.as_ref())
                    .is_some_and(|c| c.name == name)
        })
        .map(|s| ObjectRef::from_obj(s.as_ref()))
        .collect()
}

/// The FastMock controlling a generated object, so that edits to it are reverted at once.
pub fn controlling_fastmock(meta: &ObjectMeta) -> Option<ObjectRef<FastMock>> {
    let r = meta
        .owner_references
        .as_ref()?
        .iter()
        .find(|r| r.controller == Some(true))?;
    (r.kind == "FastMock" && r.api_version.starts_with("fastmock.franshub.io/"))
        .then(|| ObjectRef::new(&r.name).within(meta.namespace.as_deref().unwrap_or_default()))
}

/// The MockApis of the FastMock whose Deployment changed. Pod restarts and rollouts show up there, so an
/// in-memory server gets its stubs back within seconds instead of at the resync.
pub fn apis_using(apis: &[Arc<MockApi>], ns: &str, server: &str) -> Vec<ObjectRef<MockApi>> {
    apis.iter()
        .filter(|a| a.namespace().as_deref() == Some(ns) && a.spec.server_ref.name == server)
        .map(|a| ObjectRef::from_obj(a.as_ref()))
        .collect()
}

fn api_in<K>(client: &Client, namespace: &Option<String>) -> Api<K>
where
    K: Resource<Scope = k8s_openapi::NamespaceResourceScope>,
    <K as Resource>::DynamicType: Default,
{
    match namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    }
}

/// Few resources at a time, so their documents fit the memory together.
fn controller_config() -> controller::Config {
    controller::Config::default().concurrency(8)
}

pub async fn run(ctx: Arc<Ctx>, namespace: Option<String>) {
    let client = ctx.client.clone();
    let servers: Api<FastMock> = api_in(&client, &namespace);
    let apis: Api<MockApi> = api_in(&client, &namespace);
    let deps: Api<Deployment> = api_in(&client, &namespace);
    let managed =
        watcher::Config::default().labels("app.kubernetes.io/managed-by=fastmock-operator");
    let server_deployments = watcher(
        api_in::<PartialObjectMeta<Deployment>>(&client, &namespace),
        managed.clone(),
    )
    .default_backoff()
    .touched_objects();
    let generated_config_maps = watcher(
        api_in::<PartialObjectMeta<ConfigMap>>(&client, &namespace),
        managed.clone(),
    )
    .default_backoff()
    .touched_objects();
    let mounted = watcher::Config::default().labels(&format!("{ALLOW_MOUNT_LABEL}=true"));
    let config_maps = watcher(
        api_in::<PartialObjectMeta<ConfigMap>>(&client, &namespace),
        mounted,
    )
    .default_backoff()
    .touched_objects();
    let wc = watcher::Config::default();
    let (server_reader, server_writer) = reflector::store();
    let server_events = watcher(servers, wc.clone())
        .default_backoff()
        .reflect(server_writer)
        .applied_objects()
        .predicate_filter(trigger_hash::<FastMock>, Default::default());
    let cm_refs = server_reader.clone();
    let server_ctrl = Controller::for_stream(server_events, server_reader)
        .owns(deps, managed)
        .watches_stream(generated_config_maps, |cm: PartialObjectMeta<ConfigMap>| {
            controlling_fastmock(&cm.metadata)
        })
        .watches_stream(config_maps, move |cm: PartialObjectMeta<ConfigMap>| {
            servers_using(
                &cm_refs.state(),
                &cm.namespace().unwrap_or_default(),
                &cm.name_any(),
            )
        })
        .shutdown_on_signal()
        .with_config(controller_config())
        .run(reconcile_server, error_policy, ctx.clone())
        .for_each(|r| async move {
            if let Err(e) = r {
                tracing::debug!(error = %e, "FastMock controller event");
            }
        });
    let (api_reader, api_writer) = reflector::store();
    let api_events = watcher(apis, wc)
        .default_backoff()
        .reflect(api_writer)
        .applied_objects()
        .predicate_filter(trigger_hash::<MockApi>, Default::default());
    let api_refs = api_reader.clone();
    let api_ctrl = Controller::for_stream(api_events, api_reader)
        .watches_stream(
            server_deployments,
            move |d: PartialObjectMeta<Deployment>| {
                apis_using(
                    &api_refs.state(),
                    &d.namespace().unwrap_or_default(),
                    &d.name_any(),
                )
            },
        )
        .shutdown_on_signal()
        .with_config(controller_config())
        .run(reconcile_api, error_policy, ctx.clone())
        .for_each(|r| async move {
            if let Err(e) = r {
                tracing::debug!(error = %e, "MockApi controller event");
            }
        });
    tokio::join!(server_ctrl, api_ctrl);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::MockApiSpec;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_delay(0), Duration::from_secs(5));
        assert_eq!(backoff_delay(1), Duration::from_secs(5));
        assert_eq!(backoff_delay(2), Duration::from_secs(10));
        assert_eq!(backoff_delay(4), Duration::from_secs(40));
        assert_eq!(backoff_delay(7), Duration::from_secs(300));
        assert_eq!(backoff_delay(u32::MAX), Duration::from_secs(300));
    }

    #[test]
    fn hash_is_stable_and_order_independent() {
        let mut a = serde_json::Map::new();
        a.insert("request".into(), json!({"method": "GET", "urlPath": "/x"}));
        a.insert("response".into(), json!({"status": 200, "body": "ok"}));
        let mut b = serde_json::Map::new();
        b.insert("response".into(), json!({"body": "ok", "status": 200}));
        b.insert("request".into(), json!({"urlPath": "/x", "method": "GET"}));
        let inputs = ApiInputs {
            openapi: Some(OpenApiInput {
                doc: "openapi: 3.0.0".into(),
                path_prefix: "/p".into(),
                validate_requests: true,
            }),
            wiremock: None,
            space: None,
        };
        let h1 = inputs_hash(&[Value::Object(a)], "t", "uid", &inputs);
        let h2 = inputs_hash(&[Value::Object(b)], "t", "uid", &inputs);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
        let stubs = [json!({"request": {"method": "GET"}})];
        let base = inputs_hash(&stubs, "t", "uid", &inputs);
        assert_eq!(base, inputs_hash(&stubs, "t", "uid", &inputs));
        assert_ne!(base, inputs_hash(&stubs, "t2", "uid", &inputs));
        assert_ne!(base, inputs_hash(&stubs, "t", "uid2", &inputs));
        let flipped = ApiInputs {
            openapi: Some(OpenApiInput {
                validate_requests: false,
                ..OpenApiInput {
                    doc: "openapi: 3.0.0".into(),
                    path_prefix: "/p".into(),
                    validate_requests: true,
                }
            }),
            wiremock: None,
            space: None,
        };
        assert_ne!(base, inputs_hash(&stubs, "t", "uid", &flipped));
        let wm = ApiInputs {
            wiremock: Some(json!({"mappings": []})),
            ..Default::default()
        };
        assert_ne!(
            inputs_hash(&stubs, "t", "uid", &ApiInputs::default()),
            inputs_hash(&stubs, "t", "uid", &wm)
        );
    }

    #[test]
    fn space_comes_from_the_spec_or_the_namespace() {
        assert_eq!(effective_space(false, "team-a", None).unwrap(), None);
        assert_eq!(
            effective_space(false, "team-a", Some("payments")).unwrap(),
            Some("payments".into())
        );
        assert_eq!(
            effective_space(true, "team-a", None).unwrap(),
            Some("team-a".into())
        );
        assert_eq!(
            effective_space(true, "team-a", Some("team-a")).unwrap(),
            Some("team-a".into())
        );
        assert!(matches!(
            effective_space(true, "team-a", Some("payments")),
            Err(Error::Spec(_))
        ));
        let stubs = [json!({"request": {"method": "GET"}})];
        let global = inputs_hash(&stubs, "t", "uid", &ApiInputs::default());
        let spaced = ApiInputs {
            space: Some("team-a".into()),
            ..Default::default()
        };
        assert_ne!(global, inputs_hash(&stubs, "t", "uid", &spaced));
        assert_eq!(space_param(Some("team-a")), "space=team-a");
        assert_eq!(space_param(None), "");
    }

    #[test]
    fn counts_stubs_with_any_api_tag() {
        let listing = json!({"total": 4, "stubs": [
            {"id": "1", "tags": ["ns.a"]},
            {"id": "2", "tags": ["x", "ns.a:openapi"]},
            {"id": "3", "tags": ["ns.b"]},
            {"id": "4"}
        ]});
        assert_eq!(count_tagged(&listing, &api_tags("ns.a")), 2);
        assert_eq!(count_tagged(&Value::Null, &api_tags("ns.a")), 0);
    }

    #[test]
    fn trigger_ignores_status_but_sees_finalizers_and_deletion() {
        let mut api = MockApi::new("a", MockApiSpec::default());
        api.metadata.generation = Some(1);
        let h0 = trigger_hash(&api);
        api.status = Some(MockApiStatus {
            imported_stubs: 5,
            ..Default::default()
        });
        api.metadata.resource_version = Some("2".into());
        assert_eq!(trigger_hash(&api), h0);
        api.metadata.finalizers = Some(vec![FINALIZER.into()]);
        let h1 = trigger_hash(&api);
        assert_ne!(h1, h0);
        api.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
        assert_ne!(trigger_hash(&api), h1);
        let h2 = trigger_hash(&api);
        api.metadata.generation = Some(2);
        assert_ne!(trigger_hash(&api), h2);
    }

    #[test]
    fn mail_rules() {
        let spec =
            |m: Value| -> FastMockSpec { serde_json::from_value(json!({"mail": m})).unwrap() };
        assert_eq!(mail_problem(&spec(json!({"enabled": true}))), None);
        assert_eq!(
            mail_problem(&spec(json!({"enabled": false, "ports": {"smtp": 8080}}))),
            None
        );
        for (m, want) in [
            (
                json!({"ports": {"imap": 8080}}),
                "mail.ports.imap (8080) uses the same port as the data plane",
            ),
            (
                json!({"ports": {"pop3": 2525}}),
                "mail.ports.pop3 (2525) uses the same port as smtp",
            ),
            (
                json!({"ports": {"imaps": 1993}}),
                "mail.ports.imaps needs a certificate: set mail.tlsSecretRef",
            ),
            (
                json!({"ports": {"pop3": -1}}),
                "mail.ports.pop3 must be 0 (off) or a port from 1 to 65535",
            ),
            (
                json!({"hostname": "a b"}),
                "mail.hostname must be a host name",
            ),
            (
                json!({"limits": {"maxMessages": 0}}),
                "mail.limits.maxMessages must be greater than zero",
            ),
            (
                json!({"limits": {"maxMailboxes": 0}}),
                "mail.limits.maxMailboxes must be greater than zero",
            ),
            (
                json!({"limits": {"loginFailureLimit": -1}}),
                "mail.limits.loginFailureLimit must not be negative",
            ),
            (
                json!({"limits": {"maxBytes": 1000}}),
                "mail.limits.maxBytes must be at least mail.limits.maxMessageBytes",
            ),
            (
                json!({"limits": {"maxMessageBytes": 600000000}}),
                "mail.limits.maxMessageBytes must be at most 536870912",
            ),
            (
                json!({"limits": {"maxConnectionsPerIp": 300}}),
                "mail.limits.maxConnectionsPerIp must not exceed mail.limits.maxConnections",
            ),
            (
                json!({"limits": {"maxAge": "0s"}}),
                "mail.limits.maxAge must be a positive duration such as 30s, 10m, 2h or 7d",
            ),
            (
                json!({"limits": {"idleTimeout": "5 minutes"}}),
                "mail.limits.idleTimeout must be a positive duration such as 30s, 10m, 2h or 7d",
            ),
        ] {
            let mut m = m;
            m["enabled"] = json!(true);
            assert_eq!(mail_problem(&spec(m.clone())).as_deref(), Some(want), "{m}");
        }
        assert_eq!(
            mail_problem(&spec(json!({
                "enabled": true,
                "ports": {"smtps": 4650, "imaps": 1993, "pop3s": 1995},
                "tlsSecretRef": {"name": "tls"},
                "limits": {"maxAge": "7d", "idleTimeout": "500ms", "maxConnections": 10, "maxConnectionsPerIp": 10}
            }))),
            None
        );
    }

    #[test]
    fn wiremock_documents_are_bounded() {
        assert!(wiremock_document("{\"mappings\": []}").unwrap()["mappings"].is_array());
        assert!(wiremock_document("mappings:\n  - id: a\n").unwrap()["mappings"].is_array());
        let n = 2000;
        let doc = format!(
            "a: &a [{}]\nb: [{}]\n",
            vec!["0"; n].join(","),
            vec!["*a"; n].join(",")
        );
        assert!(
            matches!(wiremock_document(&doc), Err(Error::Spec(m)) if m.contains("too many values"))
        );
        let doc = format!("[{}]", vec!["0"; 300_000].join(","));
        assert!(matches!(wiremock_document(&doc), Err(Error::Spec(_))));
    }

    #[test]
    fn mail_secret_keys_are_checked() {
        use k8s_openapi::ByteString;
        let secret = |k: &str, v: &str| Secret {
            data: Some(std::collections::BTreeMap::from([(
                k.to_string(),
                ByteString(v.as_bytes().to_vec()),
            )])),
            ..Default::default()
        };
        let f = "mail.usersSecretRef";
        assert_eq!(
            mail_secret_value(f, "u", "users", None).unwrap_err().0,
            "SecretNotFound"
        );
        assert_eq!(
            mail_secret_value(f, "u", "users", Some(&secret("other", "x"))).unwrap_err(),
            (
                "SecretKeyNotFound",
                "Secret u has no key users (mail.usersSecretRef)".to_string()
            )
        );
        assert_eq!(
            mail_secret_value(f, "u", "users", Some(&secret("users", " ")))
                .unwrap_err()
                .0,
            "SecretKeyNotFound"
        );
        let a = mail_secret_value(f, "u", "users", Some(&secret("users", "a:1"))).unwrap();
        let b = mail_secret_value(f, "u", "users", Some(&secret("users", "a:2"))).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn storage_rules() {
        let mut spec = FastMockSpec {
            replicas: 1,
            storage: crate::crd::StorageSpec {
                mode: "memory".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(storage_problem(&spec).is_none());
        spec.replicas = 2;
        assert!(storage_problem(&spec).is_some());
        spec.storage.mode = "postgres".into();
        assert!(storage_problem(&spec).is_some());
    }

    type Responder = Arc<dyn Fn(&str, &Value) -> (u16, Value) + Send + Sync>;
    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    const NS: &str = "team";
    const SERVER: &str = "srv";

    async fn mock(respond: Responder) -> (String, Calls) {
        let calls: Calls = Arc::new(Mutex::new(vec![]));
        let log = calls.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let respond = respond.clone();
            let log = log.clone();
            async move {
                let call = format!(
                    "{} {}",
                    req.method(),
                    req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("")
                );
                let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let (status, v) = respond(&call, &body);
                log.lock().unwrap().push((call, body));
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    axum::Json(v),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), calls)
    }

    fn test_ctx(base: &str) -> Ctx {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = Client::try_from(kube::Config::new(base.parse().unwrap())).unwrap();
        Ctx {
            client,
            http: reqwest::Client::new(),
            admin_url_template: base.to_string(),
            images: ImagePolicy::new("fastmock:1", ""),
            space_from_namespace: false,
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn not_found() -> (u16, Value) {
        (
            404,
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "message": "not found", "reason": "NotFound", "code": 404}),
        )
    }

    fn server_json() -> Value {
        json!({"apiVersion": "fastmock.franshub.io/v1alpha1", "kind": "FastMock",
            "metadata": {"name": SERVER, "namespace": NS, "uid": "srv-uid"},
            "spec": {}, "status": {"readyReplicas": 1}})
    }

    fn mockapi_json() -> Value {
        json!({"apiVersion": "fastmock.franshub.io/v1alpha1", "kind": "MockApi",
            "metadata": {"name": "a", "namespace": NS}, "spec": {"serverRef": {"name": SERVER}}})
    }

    fn owned_by(uid: &str) -> Value {
        json!([{"apiVersion": "fastmock.franshub.io/v1alpha1", "kind": "FastMock", "name": SERVER,
            "uid": uid, "controller": true, "blockOwnerDeletion": true}])
    }

    fn deployment_json(replicas: i32, updated: i32, ready: i32) -> Value {
        json!({"apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": SERVER, "namespace": NS, "generation": 2, "ownerReferences": owned_by("srv-uid")},
            "spec": {"replicas": 1, "selector": {"matchLabels": {"app": SERVER}}, "template": {}},
            "status": {"observedGeneration": 2, "replicas": replicas, "updatedReplicas": updated,
                "readyReplicas": ready, "availableReplicas": ready}})
    }

    fn kube_objects(call: &str) -> Option<(u16, Value)> {
        let fm = format!("/apis/fastmock.franshub.io/v1alpha1/namespaces/{NS}");
        if call == format!("GET /apis/apps/v1/namespaces/{NS}/deployments/{SERVER}") {
            Some((200, deployment_json(1, 1, 1)))
        } else if call == format!("GET {fm}/fastmocks/{SERVER}") {
            Some((200, server_json()))
        } else if call == format!("GET /api/v1/namespaces/{NS}/secrets/{SERVER}-operator-token") {
            Some((
                200,
                json!({"apiVersion": "v1", "kind": "Secret",
                    "metadata": {"name": format!("{SERVER}-operator-token"), "namespace": NS,
                        "ownerReferences": owned_by("srv-uid")},
                    "data": {"token": "dG9r"}}),
            ))
        } else if call.starts_with(&format!("PATCH {fm}/mockapis/a/status")) {
            Some((200, mockapi_json()))
        } else if call.starts_with(&format!("PATCH {fm}/fastmocks/{SERVER}/status")) {
            Some((200, server_json()))
        } else {
            None
        }
    }

    fn mockapi(space: Option<&str>, status: MockApiStatus) -> MockApi {
        let mut api = MockApi::new(
            "a",
            MockApiSpec {
                server_ref: crate::crd::ServerRef {
                    name: SERVER.into(),
                },
                stubs: vec![
                    json!({"request": {"method": "GET", "urlPath": "/x"}, "response": {"status": 200}}),
                ],
                space: space.map(String::from),
                ..Default::default()
            },
        );
        api.metadata.namespace = Some(NS.into());
        api.metadata.generation = Some(1);
        api.status = Some(status);
        api
    }

    fn synced_status(hash: &str, space: Option<&str>) -> MockApiStatus {
        MockApiStatus {
            imported_stubs: 1,
            observed_generation: 1,
            last_sync_time: "2026-01-01T00:00:00Z".into(),
            applied_hash: hash.into(),
            space: space.map(String::from),
            conditions: vec![condition("Synced", true, "Synced", "1 stubs applied")],
            ..Default::default()
        }
    }

    fn admin_calls(calls: &Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(c, _)| c.clone())
            .filter(|c| c.contains("/__admin/"))
            .collect()
    }

    fn written_status(calls: &Calls, kind: &str) -> Value {
        calls
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(c, _)| {
                c.starts_with("PATCH") && c.contains(&format!("/{kind}/")) && c.contains("/status")
            })
            .map(|(_, b)| b["status"].clone())
            .unwrap_or(Value::Null)
    }

    fn condition_of(status: &Value, type_: &str) -> Value {
        status["conditions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["type"] == type_)
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn cleanup_releases_a_mockapi_whose_space_is_gone() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| {
                if call.starts_with("DELETE /__admin/stubs") && call.contains("space=") {
                    (404, json!({"error": "space gone not found"}))
                } else if call.starts_with("DELETE /__admin/stubs") {
                    (200, json!({"deleted": 1}))
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let api = mockapi(Some("gone"), synced_status("h", Some("gone")));
        cleanup_api(Arc::new(api), &ctx).await.unwrap();
        let deletes = admin_calls(&calls);
        assert_eq!(deletes.len(), 3, "{deletes:?}");
        assert!(
            deletes
                .iter()
                .all(|c| c.starts_with("DELETE") && !c.contains("space=")),
            "{deletes:?}"
        );
    }

    #[tokio::test]
    async fn cleanup_treats_404_from_the_admin_api_as_done() {
        let (base, _) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| (404, json!({"error": "not found"})))
        }))
        .await;
        let ctx = test_ctx(&base);
        let api = mockapi(None, synced_status("h", None));
        cleanup_api(Arc::new(api), &ctx).await.unwrap();
    }

    #[tokio::test]
    async fn space_change_to_a_missing_space_keeps_the_old_stubs() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| {
                if call == "GET /__admin/spaces" {
                    (200, json!({"spaces": [{"name": "a"}]}))
                } else if call.contains("space=b") {
                    (404, json!({"error": "space b not found"}))
                } else if call.starts_with("DELETE /__admin/stubs") {
                    (200, json!({"deleted": 1}))
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let api = mockapi(Some("b"), synced_status("old", Some("a")));
        sync_api(Arc::new(api), &ctx).await.unwrap();
        let admin = admin_calls(&calls);
        assert!(
            admin
                .iter()
                .all(|c| !c.starts_with("DELETE") && !c.starts_with("POST")),
            "{admin:?}"
        );
        let st = written_status(&calls, "mockapis");
        let synced = condition_of(&st, "Synced");
        assert_eq!(synced["status"], "False", "{st}");
        assert_eq!(synced["reason"], "SpaceNotFound", "{st}");
        assert!(
            synced["message"].as_str().unwrap().contains("space b"),
            "{st}"
        );
        assert_eq!(st["appliedHash"], "old", "{st}");
        assert_eq!(st["space"], "a", "{st}");
    }

    #[tokio::test]
    async fn space_change_deletes_old_stubs_even_when_the_old_space_is_gone() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| {
                if call == "GET /__admin/spaces" {
                    (200, json!({"spaces": [{"name": "b"}]}))
                } else if call.contains("space=a") {
                    (404, json!({"error": "space a not found"}))
                } else if call.starts_with("DELETE /__admin/stubs") {
                    (200, json!({"deleted": 1}))
                } else if call.starts_with("POST /__admin/stubs/import?space=b") {
                    (200, json!({"imported": 1}))
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let api = mockapi(Some("b"), synced_status("old", Some("a")));
        sync_api(Arc::new(api), &ctx).await.unwrap();
        let admin = admin_calls(&calls);
        let deletes: Vec<&String> = admin.iter().filter(|c| c.starts_with("DELETE")).collect();
        assert!(deletes.len() >= 3, "{admin:?}");
        assert!(deletes.iter().all(|c| !c.contains("space=")), "{admin:?}");
        let import = admin
            .iter()
            .position(|c| c.starts_with("POST /__admin/stubs/import?space=b"))
            .expect("import into the new space");
        let first_delete = admin.iter().position(|c| c.starts_with("DELETE")).unwrap();
        assert!(first_delete < import, "{admin:?}");
        let st = written_status(&calls, "mockapis");
        assert_eq!(condition_of(&st, "Synced")["status"], "True", "{st}");
        assert_eq!(st["space"], "b", "{st}");
    }

    #[tokio::test]
    async fn removed_space_is_not_left_synced() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| {
                if call == "GET /__admin/spaces" {
                    (200, json!({"spaces": []}))
                } else if call.contains("space=a") {
                    (404, json!({"error": "space a not found"}))
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let spec_api = mockapi(Some("a"), MockApiStatus::default());
        let inputs = ApiInputs {
            space: Some("a".into()),
            ..Default::default()
        };
        let hash = inputs_hash(&spec_api.spec.stubs, &tag_of(&spec_api), "srv-uid", &inputs);
        let api = mockapi(Some("a"), synced_status(&hash, Some("a")));
        sync_api(Arc::new(api), &ctx).await.unwrap();
        let st = written_status(&calls, "mockapis");
        let synced = condition_of(&st, "Synced");
        assert_eq!(synced["status"], "False", "{st}");
        assert_eq!(synced["reason"], "SpaceNotFound", "{st}");
        assert!(
            admin_calls(&calls)
                .iter()
                .all(|c| !c.starts_with("DELETE") && !c.starts_with("POST"))
        );
    }

    fn unchanged_hash() -> String {
        let api = mockapi(None, MockApiStatus::default());
        inputs_hash(
            &api.spec.stubs,
            &tag_of(&api),
            "srv-uid",
            &ApiInputs::default(),
        )
    }

    fn listing_with_the_stub() -> (u16, Value) {
        (200, json!({"stubs": [{"id": "s1", "tags": ["team.a"]}]}))
    }

    #[test]
    fn deployment_changes_map_to_the_mockapis_of_their_server() {
        let mine = Arc::new(mockapi(None, MockApiStatus::default()));
        let mut other_server = mockapi(None, MockApiStatus::default());
        other_server.metadata.name = Some("b".into());
        other_server.spec.server_ref.name = "other".into();
        let mut other_ns = mockapi(None, MockApiStatus::default());
        other_ns.metadata.name = Some("c".into());
        other_ns.metadata.namespace = Some("elsewhere".into());
        let apis = vec![mine.clone(), Arc::new(other_server), Arc::new(other_ns)];
        assert_eq!(
            apis_using(&apis, NS, SERVER),
            vec![ObjectRef::from_obj(mine.as_ref())]
        );
        assert!(apis_using(&apis, NS, "nobody").is_empty());
    }

    #[test]
    fn a_rollout_settles_when_only_ready_current_pods_are_left() {
        let d = |v: Value| serde_json::from_value::<Deployment>(v).unwrap();
        assert!(deployment_settled(&d(deployment_json(1, 1, 1))));
        assert!(
            !deployment_settled(&d(deployment_json(2, 1, 2))),
            "old pod left"
        );
        assert!(
            !deployment_settled(&d(deployment_json(1, 0, 1))),
            "old template"
        );
        assert!(
            !deployment_settled(&d(deployment_json(1, 1, 0))),
            "not ready"
        );
        let mut stale = deployment_json(1, 1, 1);
        stale["status"]["observedGeneration"] = json!(1);
        assert!(!deployment_settled(&d(stale)), "new spec not observed yet");
        let mut none = deployment_json(1, 1, 1);
        none["status"] = Value::Null;
        assert!(!deployment_settled(&d(none)));
    }

    #[tokio::test]
    async fn in_memory_server_mid_rollout_is_not_reported_synced() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            if call == format!("GET /apis/apps/v1/namespaces/{NS}/deployments/{SERVER}") {
                return (200, deployment_json(2, 1, 2));
            }
            kube_objects(call).unwrap_or_else(|| {
                if call == "GET /__admin/stubs" {
                    listing_with_the_stub()
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let hash = unchanged_hash();
        let mut status = synced_status(&hash, None);
        status.server_instance = "old".into();
        let action = sync_api(Arc::new(mockapi(None, status)), &ctx)
            .await
            .unwrap();
        assert_eq!(action, Action::requeue(Duration::from_secs(60)));
        let st = written_status(&calls, "mockapis");
        let synced = condition_of(&st, "Synced");
        assert_eq!(synced["status"], "False", "{st}");
        assert_eq!(synced["reason"], "ServerRestarting", "{st}");
        assert_eq!(st["appliedHash"], json!(hash), "{st}");
        assert_eq!(st["replacedInstance"], "old", "{st}");
        assert!(
            admin_calls(&calls)
                .iter()
                .all(|c| !c.starts_with("POST") && !c.starts_with("DELETE")),
            "nothing is imported while two pods answer"
        );
    }

    #[tokio::test]
    async fn restarted_in_memory_server_gets_its_stubs_again() {
        for (reported, reimport) in [("new", true), ("same", false)] {
            let (base, calls) = mock(Arc::new(move |call: &str, _: &Value| {
                kube_objects(call).unwrap_or_else(|| match call {
                    "GET /__admin/info" => (200, json!({"instanceId": reported})),
                    "GET /__admin/stubs" => listing_with_the_stub(),
                    c if c.starts_with("POST /__admin/stubs/import") => {
                        (200, json!({"imported": 1}))
                    }
                    c if c.starts_with("DELETE /__admin/stubs") => (200, json!({"deleted": 0})),
                    _ => not_found(),
                })
            }))
            .await;
            let ctx = test_ctx(&base);
            let mut status = synced_status(&unchanged_hash(), None);
            status.server_instance = "same".into();
            let action = sync_api(Arc::new(mockapi(None, status)), &ctx)
                .await
                .unwrap();
            let imported = admin_calls(&calls)
                .iter()
                .any(|c| c.starts_with("POST /__admin/stubs/import"));
            assert_eq!(imported, reimport, "{reported}");
            if reimport {
                assert_eq!(action, Action::requeue(VERIFY_AFTER_IMPORT));
                let st = written_status(&calls, "mockapis");
                let synced = condition_of(&st, "Synced");
                assert_eq!(synced["status"], "False", "{st}");
                assert_eq!(synced["reason"], "ServerRestarting", "{st}");
                assert_eq!(st["serverInstance"], "new", "{st}");
                assert_eq!(st["replacedInstance"], "same", "{st}");
            } else {
                assert_eq!(action, Action::requeue(RESYNC));
            }
        }
    }

    #[tokio::test]
    async fn missing_stubs_on_the_same_instance_are_imported_without_a_fast_retry() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            kube_objects(call).unwrap_or_else(|| match call {
                "GET /__admin/info" => (200, json!({"instanceId": "same"})),
                "GET /__admin/stubs" => (200, json!({"stubs": []})),
                c if c.starts_with("POST /__admin/stubs/import") => (200, json!({"imported": 1})),
                c if c.starts_with("DELETE /__admin/stubs") => (200, json!({"deleted": 0})),
                _ => not_found(),
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let mut status = synced_status(&unchanged_hash(), None);
        status.server_instance = "same".into();
        let action = sync_api(Arc::new(mockapi(None, status)), &ctx)
            .await
            .unwrap();
        assert!(
            admin_calls(&calls)
                .iter()
                .any(|c| c.starts_with("POST /__admin/stubs/import"))
        );
        assert_eq!(action, Action::requeue(RESYNC));
    }

    #[derive(Clone)]
    struct ServerWorld {
        deployment: Value,
        answering: &'static str,
        has_stub: bool,
    }

    async fn world_server(world: Arc<Mutex<ServerWorld>>) -> (String, Calls) {
        mock(Arc::new(move |call: &str, _: &Value| {
            let w = world.lock().unwrap().clone();
            if call == format!("GET /apis/apps/v1/namespaces/{NS}/deployments/{SERVER}") {
                return (200, w.deployment);
            }
            kube_objects(call).unwrap_or_else(|| match call {
                "GET /__admin/info" => (200, json!({"instanceId": w.answering})),
                "GET /__admin/stubs" if w.has_stub => listing_with_the_stub(),
                "GET /__admin/stubs" => (200, json!({"stubs": []})),
                c if c.starts_with("POST /__admin/stubs/import") => (200, json!({"imported": 1})),
                c if c.starts_with("DELETE /__admin/stubs") => (200, json!({"deleted": 0})),
                _ => not_found(),
            })
        }))
        .await
    }

    /// One reconcile: the action, the status the MockApi has afterwards and whether stubs were imported.
    async fn reconcile_once(
        ctx: &Ctx,
        calls: &Calls,
        status: MockApiStatus,
    ) -> (Action, MockApiStatus, bool) {
        calls.lock().unwrap().clear();
        let action = sync_api(Arc::new(mockapi(None, status.clone())), ctx)
            .await
            .unwrap();
        let imported = admin_calls(calls)
            .iter()
            .any(|c| c.starts_with("POST /__admin/stubs/import"));
        let written = written_status(calls, "mockapis");
        let next = if written.is_null() {
            status
        } else {
            serde_json::from_value(written).unwrap()
        };
        (action, next, imported)
    }

    fn synced_state(st: &MockApiStatus) -> (String, String) {
        let c = st.conditions.iter().find(|c| c.type_ == "Synced").unwrap();
        (c.status.clone(), c.reason.clone())
    }

    fn restarting() -> (String, String) {
        ("False".into(), "ServerRestarting".into())
    }

    #[tokio::test]
    async fn a_rollout_stays_unsynced_until_the_new_instance_has_the_stubs() {
        let world = Arc::new(Mutex::new(ServerWorld {
            deployment: deployment_json(2, 1, 1),
            answering: "old",
            has_stub: true,
        }));
        let (base, calls) = world_server(world.clone()).await;
        let ctx = test_ctx(&base);
        let mut status = synced_status(&unchanged_hash(), None);
        status.server_instance = "old".into();

        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert_eq!(synced_state(&status), restarting(), "new pod starting");
        assert!(!imported);

        world.lock().unwrap().deployment = deployment_json(1, 1, 1);
        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert_eq!(
            synced_state(&status),
            restarting(),
            "rollout finished, the old pod still answers: {status:?}"
        );
        assert!(!imported, "nothing is imported into the old pod");
        assert_eq!(status.server_instance, "old");

        {
            let mut w = world.lock().unwrap();
            w.answering = "new";
            w.has_stub = false;
        }
        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(imported, "the new instance gets the stubs");
        assert_eq!(status.server_instance, "new");
        assert_eq!(
            synced_state(&status),
            restarting(),
            "not confirmed yet: {status:?}"
        );

        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(imported, "the import went to the old pod: imported again");
        assert_eq!(synced_state(&status), restarting(), "{status:?}");

        world.lock().unwrap().has_stub = true;
        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(!imported);
        assert_eq!(
            synced_state(&status),
            ("True".into(), "Synced".into()),
            "{status:?}"
        );
        assert_eq!(status.server_instance, "new");
    }

    #[tokio::test]
    async fn a_pod_that_was_only_unready_is_synced_again_without_an_import() {
        let world = Arc::new(Mutex::new(ServerWorld {
            deployment: deployment_json(1, 1, 0),
            answering: "same",
            has_stub: true,
        }));
        let (base, calls) = world_server(world.clone()).await;
        let ctx = test_ctx(&base);
        let mut status = synced_status(&unchanged_hash(), None);
        status.server_instance = "same".into();
        let (_, status, _) = reconcile_once(&ctx, &calls, status).await;
        assert_eq!(synced_state(&status), restarting());
        assert_eq!(status.replaced_instance, None, "no pod is being replaced");
        world.lock().unwrap().deployment = deployment_json(1, 1, 1);
        let (action, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(!imported, "the same process still has the stubs");
        assert_eq!(synced_state(&status), ("True".into(), "Synced".into()));
        assert_eq!(action, Action::requeue(VERIFY_AFTER_IMPORT));
        let (action, _, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(!imported);
        assert_eq!(action, Action::requeue(RESYNC));
    }

    #[tokio::test]
    async fn a_crashed_server_is_unsynced_until_its_new_instance_has_the_stubs() {
        let world = Arc::new(Mutex::new(ServerWorld {
            deployment: deployment_json(1, 1, 1),
            answering: "second",
            has_stub: false,
        }));
        let (base, calls) = world_server(world.clone()).await;
        let ctx = test_ctx(&base);
        let mut status = synced_status(&unchanged_hash(), None);
        status.server_instance = "first".into();
        let (action, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(imported);
        assert_eq!(action, Action::requeue(VERIFY_AFTER_IMPORT));
        assert_eq!(synced_state(&status), restarting(), "{status:?}");
        assert_eq!(status.server_instance, "second");
        assert_eq!(status.replaced_instance.as_deref(), Some("first"));
        world.lock().unwrap().has_stub = true;
        let (_, status, imported) = reconcile_once(&ctx, &calls, status).await;
        assert!(!imported);
        assert_eq!(synced_state(&status), ("True".into(), "Synced".into()));
        assert_eq!(status.replaced_instance, None);
    }

    #[test]
    fn rollout_states() {
        let d = |v: Value| serde_json::from_value::<Deployment>(v).unwrap();
        assert_eq!(rollout_of(None), Rollout::NotReady);
        assert_eq!(
            rollout_of(Some(&d(deployment_json(1, 1, 1)))),
            Rollout::Settled
        );
        assert_eq!(
            rollout_of(Some(&d(deployment_json(2, 1, 2)))),
            Rollout::Replacing,
            "surge pod"
        );
        assert_eq!(
            rollout_of(Some(&d(deployment_json(1, 0, 1)))),
            Rollout::Replacing,
            "old template"
        );
        assert_eq!(
            rollout_of(Some(&d(deployment_json(1, 1, 0)))),
            Rollout::NotReady,
            "unready pod"
        );
        let mut stale = deployment_json(1, 1, 1);
        stale["status"]["observedGeneration"] = json!(1);
        assert_eq!(
            rollout_of(Some(&d(stale))),
            Rollout::Replacing,
            "new spec not observed yet"
        );
    }

    #[test]
    fn restart_state_transitions() {
        use RestartStep::*;
        use Rollout::*;
        let st = |current: &str, replaced: Option<&str>, reason: &str| MockApiStatus {
            server_instance: current.into(),
            replaced_instance: replaced.map(String::from),
            conditions: vec![condition("Synced", reason == "Synced", reason, "")],
            ..Default::default()
        };
        let some = |s: &str| Some(s.to_string());
        let synced = st("a", None, "Synced");
        assert_eq!(
            restart_step(&synced, Replacing, None),
            Wait {
                replaced: some("a")
            }
        );
        assert_eq!(
            restart_step(&synced, NotReady, None),
            Wait { replaced: None }
        );
        assert_eq!(
            restart_step(&synced, Settled, Some("a")),
            Check { pending: false }
        );
        assert_eq!(
            restart_step(&synced, Settled, Some("b")),
            Reimport {
                replaced: some("a")
            }
        );
        assert_eq!(restart_step(&synced, Settled, None), Plain);
        assert_eq!(
            restart_step(&st("", None, "Synced"), Settled, Some("a")),
            Plain,
            "first import"
        );

        let rolling = st("a", Some("a"), "ServerRestarting");
        assert_eq!(
            restart_step(&rolling, Replacing, None),
            Wait {
                replaced: some("a")
            }
        );
        assert_eq!(restart_step(&rolling, Settled, Some("a")), ReplacedAnswers);
        assert_eq!(
            restart_step(&rolling, Settled, Some("b")),
            Reimport {
                replaced: some("a")
            }
        );

        let imported = st("b", Some("a"), "ServerRestarting");
        assert_eq!(restart_step(&imported, Settled, Some("a")), ReplacedAnswers);
        assert_eq!(
            restart_step(&imported, Settled, Some("b")),
            Check { pending: true }
        );
        assert_eq!(
            restart_step(&imported, Settled, Some("c")),
            Reimport {
                replaced: some("a")
            }
        );
        assert_eq!(
            restart_step(&imported, Replacing, None),
            Wait {
                replaced: some("b")
            },
            "another rollout replaces the new instance"
        );

        let unready = st("a", None, "ServerRestarting");
        assert_eq!(
            restart_step(&unready, Settled, Some("a")),
            Check { pending: true }
        );
        assert_eq!(
            restart_step(&unready, Settled, Some("b")),
            Reimport {
                replaced: some("a")
            }
        );
        assert_eq!(
            restart_step(&st("", None, "ServerRestarting"), Settled, Some("a")),
            Reimport { replaced: None },
            "a server restarted before the first import"
        );
        let failed = st("b", Some("a"), "SyncFailed");
        assert_eq!(
            restart_step(&failed, Settled, Some("b")),
            Check { pending: true }
        );
    }

    fn oidc_server(secret_key: &str) -> FastMock {
        let mut fm = FastMock::new(
            SERVER,
            FastMockSpec {
                replicas: 1,
                storage: crate::crd::StorageSpec {
                    mode: "memory".into(),
                    ..Default::default()
                },
                oidc: Some(crate::crd::OidcSpec {
                    issuer: "https://sso.example.com/realms/mocks".into(),
                    client_id: "fastmock".into(),
                    client_secret_ref: crate::crd::OidcSecretRef {
                        name: "sso".into(),
                        key: secret_key.into(),
                    },
                    redirect_url: "https://mock-admin.example.com/__admin/auth/callback".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        fm.metadata.namespace = Some(NS.into());
        fm.metadata.uid = Some("srv-uid".into());
        fm.metadata.generation = Some(1);
        fm
    }

    fn sso_secret(data: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "sso", "namespace": NS, "labels": {ALLOW_MOUNT_LABEL: "true"}},
            "data": data})
    }

    fn echo_kube(call: &str, body: &Value, sso: &Value) -> (u16, Value) {
        if call == format!("GET /api/v1/namespaces/{NS}/secrets/sso") {
            return (200, sso.clone());
        }
        if let Some(r) = kube_objects(call) {
            return r;
        }
        if call.starts_with("PATCH") {
            (200, body.clone())
        } else {
            not_found()
        }
    }

    #[tokio::test]
    async fn oidc_secret_without_the_key_is_refused_with_a_clear_status() {
        let sso = sso_secret(json!({"other": "eA=="}));
        let (base, calls) = mock(Arc::new(move |call: &str, body: &Value| {
            echo_kube(call, body, &sso)
        }))
        .await;
        let ctx = test_ctx(&base);
        reconcile_server_inner(&oidc_server("client-secret"), &ctx)
            .await
            .unwrap();
        let st = written_status(&calls, "fastmocks");
        let ready = condition_of(&st, "Ready");
        assert_eq!(ready["status"], "False", "{st}");
        assert_eq!(ready["reason"], "SecretKeyNotFound", "{st}");
        assert!(
            ready["message"].as_str().unwrap().contains("client-secret"),
            "{st}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|(c, _)| !c.contains("/deployments/")),
            "no Deployment may be applied"
        );
    }

    #[tokio::test]
    async fn blank_api_audience_is_refused_with_a_status_reason() {
        let sso = sso_secret(json!({"client-secret": "b25l"}));
        let (base, calls) = mock(Arc::new(move |call: &str, body: &Value| {
            echo_kube(call, body, &sso)
        }))
        .await;
        let ctx = test_ctx(&base);
        let mut fm = oidc_server("client-secret");
        if let Some(o) = fm.spec.oidc.as_mut() {
            o.api_audience = Some(String::new());
        }
        reconcile_server_inner(&fm, &ctx).await.unwrap();
        let st = written_status(&calls, "fastmocks");
        let ready = condition_of(&st, "Ready");
        assert_eq!(ready["status"], "False", "{st}");
        assert_eq!(ready["reason"], "InvalidSpec", "{st}");
        assert!(
            ready["message"]
                .as_str()
                .unwrap()
                .contains("oidc.apiAudience must not be empty"),
            "{st}"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|(c, _)| !c.contains("/deployments/")),
            "no Deployment may be applied"
        );
    }

    async fn applied_checksum(secret_value_b64: &str) -> String {
        let sso = sso_secret(json!({"client-secret": secret_value_b64}));
        let (base, calls) = mock(Arc::new(move |call: &str, body: &Value| {
            echo_kube(call, body, &sso)
        }))
        .await;
        let ctx = test_ctx(&base);
        reconcile_server_inner(&oidc_server("client-secret"), &ctx)
            .await
            .unwrap();
        let calls = calls.lock().unwrap();
        let (_, d) = calls
            .iter()
            .find(|(c, _)| c.starts_with("PATCH") && c.contains("/deployments/"))
            .expect("Deployment applied");
        d["spec"]["template"]["metadata"]["annotations"]["fastmock.franshub.io/config-checksum"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn rotating_the_oidc_client_secret_rolls_the_pods() {
        let a = applied_checksum("b25l").await;
        let b = applied_checksum("dHdv").await;
        assert_eq!(a, applied_checksum("b25l").await);
        assert_ne!(a, b);
    }

    fn plain_server() -> FastMock {
        let mut fm = FastMock::new(
            SERVER,
            FastMockSpec {
                replicas: 1,
                storage: crate::crd::StorageSpec {
                    mode: "memory".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        fm.metadata.namespace = Some(NS.into());
        fm.metadata.uid = Some("srv-uid".into());
        fm.metadata.generation = Some(1);
        fm
    }

    fn object_patches(calls: &Calls) -> Vec<String> {
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(c, _)| c.clone())
            .filter(|c| c.starts_with("PATCH") && !c.contains("/status"))
            .collect()
    }

    async fn reconcile_with(extra: Value, path: String) -> (Value, Vec<String>) {
        let (base, calls) = mock(Arc::new(move |call: &str, body: &Value| {
            if call == format!("GET {path}") {
                return (200, extra.clone());
            }
            echo_kube(call, body, &Value::Null)
        }))
        .await;
        let ctx = test_ctx(&base);
        reconcile_server_inner(&plain_server(), &ctx).await.unwrap();
        (written_status(&calls, "fastmocks"), object_patches(&calls))
    }

    #[tokio::test]
    async fn an_existing_object_of_someone_else_is_not_taken_over() {
        let svc = json!({"apiVersion": "v1", "kind": "Service",
            "metadata": {"name": format!("{SERVER}-admin"), "namespace": NS, "uid": "svc-uid"},
            "spec": {"selector": {"app": "billing"}}});
        let (st, patches) = reconcile_with(
            svc,
            format!("/api/v1/namespaces/{NS}/services/{SERVER}-admin"),
        )
        .await;
        let ready = condition_of(&st, "Ready");
        assert_eq!(ready["status"], "False", "{st}");
        assert_eq!(ready["reason"], "ResourceConflict", "{st}");
        assert!(
            ready["message"]
                .as_str()
                .unwrap()
                .contains(&format!("Service {SERVER}-admin")),
            "{st}"
        );
        assert!(patches.is_empty(), "nothing may be applied: {patches:?}");
    }

    #[tokio::test]
    async fn an_object_controlled_by_another_fastmock_is_a_conflict() {
        let cm = json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": format!("{SERVER}-config"), "namespace": NS, "ownerReferences": owned_by("other-uid")},
            "data": {"FASTMOCK_AUTH_DISABLED": "true"}});
        let (st, patches) = reconcile_with(
            cm,
            format!("/api/v1/namespaces/{NS}/configmaps/{SERVER}-config"),
        )
        .await;
        let ready = condition_of(&st, "Ready");
        assert_eq!(ready["reason"], "ResourceConflict", "{st}");
        assert!(
            ready["message"]
                .as_str()
                .unwrap()
                .contains(&format!("ConfigMap {SERVER}-config")),
            "{st}"
        );
        assert!(patches.is_empty(), "nothing may be applied: {patches:?}");
    }

    #[tokio::test]
    async fn objects_controlled_by_the_fastmock_are_updated() {
        let svc = json!({"apiVersion": "v1", "kind": "Service",
            "metadata": {"name": format!("{SERVER}-admin"), "namespace": NS, "ownerReferences": owned_by("srv-uid")}});
        let (st, patches) = reconcile_with(
            svc,
            format!("/api/v1/namespaces/{NS}/services/{SERVER}-admin"),
        )
        .await;
        let ready = condition_of(&st, "Ready");
        assert_ne!(ready["reason"], "ResourceConflict", "{st}");
        assert!(
            patches.iter().any(|c| c.contains("/deployments/")),
            "{patches:?}"
        );
        assert!(
            patches
                .iter()
                .any(|c| c.contains(&format!("/services/{SERVER}-admin"))),
            "{patches:?}"
        );
        assert!(
            !patches
                .iter()
                .any(|c| c.contains(&format!("/secrets/{SERVER}-operator-token"))),
            "the operator token of the server is reused: {patches:?}"
        );
    }

    #[tokio::test]
    async fn a_foreign_operator_token_is_not_used() {
        let (base, calls) = mock(Arc::new(|call: &str, _: &Value| {
            if call == format!("GET /api/v1/namespaces/{NS}/secrets/{SERVER}-operator-token") {
                return (
                    200,
                    json!({"apiVersion": "v1", "kind": "Secret",
                        "metadata": {"name": format!("{SERVER}-operator-token"), "namespace": NS},
                        "data": {"token": "dG9r"}}),
                );
            }
            kube_objects(call).unwrap_or_else(not_found)
        }))
        .await;
        let ctx = test_ctx(&base);
        sync_api(Arc::new(mockapi(None, MockApiStatus::default())), &ctx)
            .await
            .unwrap();
        assert!(admin_calls(&calls).is_empty(), "{:?}", admin_calls(&calls));
        let st = written_status(&calls, "mockapis");
        assert_eq!(
            condition_of(&st, "Synced")["reason"],
            "ServerNotReady",
            "{st}"
        );
    }

    async fn sync_with_document_config_map(labels: Value) -> (Value, Vec<String>) {
        let (base, calls) = mock(Arc::new(move |call: &str, _: &Value| {
            if call == format!("GET /api/v1/namespaces/{NS}/configmaps/wm") {
                return (
                    200,
                    json!({"apiVersion": "v1", "kind": "ConfigMap",
                        "metadata": {"name": "wm", "namespace": NS, "labels": labels},
                        "data": {"mappings.json": "{\"mappings\": []}"}}),
                );
            }
            kube_objects(call).unwrap_or_else(|| {
                if call.starts_with("POST /__admin/") || call.starts_with("DELETE /__admin/") {
                    (200, json!({"imported": 0}))
                } else if call == "GET /__admin/stubs" {
                    (200, json!({"stubs": []}))
                } else {
                    not_found()
                }
            })
        }))
        .await;
        let ctx = test_ctx(&base);
        let mut api = mockapi(None, MockApiStatus::default());
        api.spec.wiremock = Some(DocumentSource {
            inline: None,
            config_map_ref: Some(crate::crd::ConfigMapKeyRef {
                name: "wm".into(),
                key: "mappings.json".into(),
            }),
        });
        sync_api(Arc::new(api), &ctx).await.unwrap();
        (written_status(&calls, "mockapis"), admin_calls(&calls))
    }

    #[tokio::test]
    async fn document_config_maps_need_the_mount_label() {
        let (st, admin) = sync_with_document_config_map(json!({})).await;
        let synced = condition_of(&st, "Synced");
        assert_eq!(synced["status"], "False", "{st}");
        assert_eq!(synced["reason"], "ConfigMapNotAllowed", "{st}");
        assert!(
            admin.iter().all(|c| !c.starts_with("POST")),
            "nothing may be imported: {admin:?}"
        );
        let (st, admin) = sync_with_document_config_map(json!({ALLOW_MOUNT_LABEL: "true"})).await;
        assert_eq!(condition_of(&st, "Synced")["status"], "True", "{st}");
        assert!(
            admin
                .iter()
                .any(|c| c.starts_with("POST /__admin/import/wiremock")),
            "{admin:?}"
        );
    }

    #[test]
    fn admin_errors_are_short_and_do_not_echo_the_body() {
        let body =
            json!({"error": "x".repeat(5000), "stub": {"response": {"body": "secret-looking"}}});
        let t = admin_error_text(reqwest::StatusCode::BAD_REQUEST, &body);
        assert!(t.starts_with("400 Bad Request: "), "{t}");
        assert!(t.len() <= ADMIN_ERROR_MAX + 20, "{}", t.len());
        assert!(!t.contains("secret-looking"));
        assert_eq!(
            admin_error_text(reqwest::StatusCode::BAD_GATEWAY, &json!({"other": 1})),
            "502 Bad Gateway"
        );
    }

    #[test]
    fn names_leave_room_for_derived_objects() {
        assert!(name_problem("payments").is_none());
        assert!(name_problem(&format!("a{}", "b".repeat(MAX_NAME_LEN - 1))).is_none());
        for bad in [
            "",
            "1payments",
            "-payments",
            "payments-",
            "Payments",
            "pay.ments",
            &"a".repeat(MAX_NAME_LEN + 1),
        ] {
            assert!(name_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn generated_config_maps_map_to_their_fastmock() {
        let meta: ObjectMeta =
            serde_json::from_value(json!({"name": "srv-config", "namespace": NS,
            "ownerReferences": owned_by("srv-uid")}))
            .unwrap();
        assert_eq!(
            controlling_fastmock(&meta),
            Some(ObjectRef::new(SERVER).within(NS))
        );
        let other: ObjectMeta = serde_json::from_value(json!({"name": "x", "namespace": NS,
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment", "name": "d", "uid": "u", "controller": true}]}))
        .unwrap();
        assert_eq!(controlling_fastmock(&other), None);
    }

    #[test]
    fn mounted_config_maps_map_to_their_servers() {
        let mut with_access = oidc_server("client-secret");
        with_access.spec.access = Some(crate::crd::AccessSpec {
            config_map_ref: crate::crd::AccessConfigMapRef {
                name: "team-access".into(),
                key: "access.yaml".into(),
            },
        });
        let mut other_ns = with_access.clone();
        other_ns.metadata.namespace = Some("elsewhere".into());
        let mut plain = FastMock::new("plain", FastMockSpec::default());
        plain.metadata.namespace = Some(NS.into());
        let all = [Arc::new(with_access), Arc::new(other_ns), Arc::new(plain)];
        let names = |name: &str| -> Vec<(String, Option<String>)> {
            servers_using(&all, NS, name)
                .into_iter()
                .map(|r| (r.name, r.namespace))
                .collect()
        };
        let srv = vec![(SERVER.to_string(), Some(NS.to_string()))];
        assert_eq!(names("team-access"), srv);
        assert!(names("sso").is_empty());
        assert!(names("unrelated").is_empty());
    }

    #[test]
    fn empty_oidc_client_secret_is_refused() {
        let r = crate::crd::OidcSecretRef {
            name: "sso".into(),
            key: "client-secret".into(),
        };
        let secret: Secret =
            serde_json::from_value(sso_secret(json!({"client-secret": "IA=="}))).unwrap();
        assert_eq!(
            oidc_secret_digest(&r, Some(&secret)).unwrap_err().0,
            "SecretKeyNotFound"
        );
        assert_eq!(
            oidc_secret_digest(&r, None).unwrap_err().0,
            "SecretNotFound"
        );
    }

    #[test]
    fn oidc_rules() {
        let ok = crate::crd::OidcSpec {
            issuer: "https://sso.example.com/realms/mocks".into(),
            client_id: "fastmock".into(),
            redirect_url: "https://mock-admin.example.com/__admin/auth/callback".into(),
            ..Default::default()
        };
        let with = |o: crate::crd::OidcSpec| FastMockSpec {
            oidc: Some(o),
            ..Default::default()
        };
        assert!(oidc_problem(&FastMockSpec::default()).is_none());
        assert!(oidc_problem(&with(ok.clone())).is_none());
        for bad in [
            crate::crd::OidcSpec {
                issuer: "http://sso.example.com".into(),
                ..ok.clone()
            },
            crate::crd::OidcSpec {
                client_id: " ".into(),
                ..ok.clone()
            },
            crate::crd::OidcSpec {
                redirect_url: "https://mock-admin.example.com/".into(),
                ..ok.clone()
            },
        ] {
            assert!(oidc_problem(&with(bad)).is_some());
        }
    }

    #[test]
    fn blank_api_audience_is_refused() {
        let ok = crate::crd::OidcSpec {
            issuer: "https://sso.example.com/realms/mocks".into(),
            client_id: "fastmock".into(),
            redirect_url: "https://mock-admin.example.com/__admin/auth/callback".into(),
            ..Default::default()
        };
        let with = |aud: &str| FastMockSpec {
            oidc: Some(crate::crd::OidcSpec {
                api_audience: Some(aud.into()),
                ..ok.clone()
            }),
            ..Default::default()
        };
        for blank in ["", "  "] {
            assert_eq!(
                oidc_problem(&with(blank)),
                Some("oidc.apiAudience must not be empty: remove it to turn bearer JWTs off")
            );
        }
        assert_eq!(
            oidc_problem(&with("fastmock")),
            Some("oidc.apiAudience must differ from oidc.clientId")
        );
        assert!(oidc_problem(&with("fastmock-api")).is_none());
    }
}
