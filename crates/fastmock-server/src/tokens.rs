use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SubsecRound, Utc};
use fastmock_core::{ApiToken, ApiTokenStatus, TokenCreated, TokenLimit, TokenLimits, TokenStore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::access::{ALL_SPACES, Binding, BindingScope, PermSet, Permission, PrincipalKind};
use crate::admin::{ApiError, ApiResult, ErrorBody, audit_event_in, bad, not_found, require};
use crate::auth::{Authenticator, Principal, hash_token};
use crate::state::AppState;

const MAX_NAME: usize = 128;
const MAX_DESCRIPTION: usize = 1024;
/// Revoked and expired tokens are kept this long for inspection, then deleted.
pub const KEEP_INACTIVE_DAYS: i64 = 90;
/// Of them, only the newest.
const KEEP_INACTIVE: u32 = 5_000;
/// Prefix of managed token values.
pub const TOKEN_PREFIX: &str = "fm_";

/// A lookup of a presented value: the platform's, holding the platform's view of the token
/// (`scopes` are the token's spaces).
pub use franshub_auth::Lookup;

static FORMAT: std::sync::LazyLock<franshub_auth::TokenFormat> = std::sync::LazyLock::new(|| {
    franshub_auth::TokenFormat::new(TOKEN_PREFIX).expect("the managed token prefix is valid")
});

/// The managed token format: `fm_` and 64 lowercase hex digits. Other values never reach the store.
pub fn looks_managed(value: &str) -> bool {
    FORMAT.matches(value)
}

/// A new managed token value (`fm_` and 256 random bits as hex).
pub fn generate_token() -> String {
    FORMAT.generate().expose().to_string()
}

/// Managed tokens: FastMock's store (`fm_api_tokens` in PostgreSQL, or memory) behind the
/// platform's cached lookup service. Cache entries live at most `ttl`, so a revocation on another
/// replica takes effect within it; expiry is checked on every use; the last use is written at
/// most once a minute per token and replica.
pub struct TokenService {
    store: Arc<dyn TokenStore>,
    lookups: franshub_auth::TokenService,
    limits: TokenLimits,
}

impl TokenService {
    pub fn new(store: Arc<dyn TokenStore>, ttl: Duration) -> Self {
        let platform: Arc<dyn franshub_auth::TokenStore> = Arc::new(PlatformTokens(store.clone()));
        Self {
            store,
            lookups: franshub_auth::TokenService::new(platform, FORMAT.clone(), ttl),
            limits: TokenLimits::default(),
        }
    }

    /// This service with other limits than the default ones.
    pub fn with_limits(mut self, limits: TokenLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn store(&self) -> &Arc<dyn TokenStore> {
        &self.store
    }

    /// Records that the store now holds a token.
    pub fn note_created(&self) {
        self.lookups.note_created();
    }

    pub fn forget(&self, hash: &str) {
        self.lookups.forget(hash);
    }

    pub async fn lookup(&self, value: &str) -> anyhow::Result<Lookup> {
        self.lookups.lookup(value).await
    }

    /// Records the use of a token in the background, at most once per minute per token and replica.
    pub fn touch(&self, id: Uuid) {
        self.lookups.touch(id);
    }
}

/// FastMock's token store seen through the platform's `TokenStore` trait: the same records, with
/// `spaces` named `scopes`.
struct PlatformTokens(Arc<dyn TokenStore>);

fn to_platform(t: ApiToken) -> franshub_auth::ApiToken {
    franshub_auth::ApiToken {
        id: t.id,
        name: t.name,
        sha256: t.sha256,
        role: t.role,
        scopes: t.spaces,
        global: t.global,
        description: t.description,
        created_by: t.created_by,
        created_at: t.created_at,
        expires_at: t.expires_at,
        last_used_at: t.last_used_at,
        revoked_at: t.revoked_at,
        revoked: t.revoked,
        parent_id: t.parent_id,
    }
}

fn from_platform(t: &franshub_auth::ApiToken) -> ApiToken {
    ApiToken {
        id: t.id,
        name: t.name.clone(),
        sha256: t.sha256.clone(),
        role: t.role.clone(),
        spaces: t.scopes.clone(),
        global: t.global,
        description: t.description.clone(),
        created_by: t.created_by.clone(),
        created_at: t.created_at,
        expires_at: t.expires_at,
        last_used_at: t.last_used_at,
        revoked_at: t.revoked_at,
        revoked: t.revoked,
        parent_id: t.parent_id,
    }
}

#[async_trait::async_trait]
impl franshub_auth::TokenStore for PlatformTokens {
    async fn create(
        &self,
        t: &franshub_auth::ApiToken,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        self.0.create(&from_platform(t), now).await
    }
    async fn get(&self, id: Uuid) -> anyhow::Result<Option<franshub_auth::ApiToken>> {
        Ok(self.0.get(id).await?.map(to_platform))
    }
    async fn by_hash(&self, sha256: &str) -> anyhow::Result<Option<franshub_auth::ApiToken>> {
        Ok(self.0.by_hash(sha256).await?.map(to_platform))
    }
    async fn list(&self) -> anyhow::Result<Vec<franshub_auth::ApiToken>> {
        Ok(self.0.list().await?.into_iter().map(to_platform).collect())
    }
    async fn revoke(&self, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<bool> {
        self.0.revoke(id, at).await
    }
    async fn has_any(&self) -> anyhow::Result<bool> {
        self.0.has_any().await
    }
    async fn touch(&self, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<()> {
        let r = self.0.touch(id, at).await;
        if r.is_err() {
            metrics::counter!("fastmock_store_errors_total", "store" => "tokens").increment(1);
        }
        r
    }
    async fn count_active(&self, now: DateTime<Utc>) -> anyhow::Result<i64> {
        self.0.count_active(now).await
    }
    async fn purge_inactive_before(&self, at: DateTime<Utc>) -> anyhow::Result<u64> {
        self.0.purge_inactive_before(at).await
    }
}

/// The principal of a managed token, or `None` when its role no longer exists.
pub fn principal_of(auth: &Authenticator, t: &franshub_auth::ApiToken) -> Option<Principal> {
    let perms = auth.access().role(&t.role)?;
    let scope = match t.binding_scopes() {
        franshub_access::Scopes::Global => BindingScope::Global,
        franshub_access::Scopes::All => BindingScope::AllSpaces,
        franshub_access::Scopes::List(spaces) => BindingScope::Spaces(spaces),
    };
    let binding = Binding {
        role: t.role.clone(),
        permissions: perms,
        scope,
    };
    let mut p =
        Principal::from_bindings(&t.name, PrincipalKind::ApiToken, &[binding], auth.access());
    p.token_id = Some(t.id);
    Some(p)
}

pub async fn refresh_gauge(app: &AppState) {
    match app.tokens.store().count_active(Utc::now()).await {
        Ok(n) => metrics::gauge!("fastmock_api_tokens_active").set(n as f64),
        Err(e) => {
            metrics::counter!("fastmock_store_errors_total", "store" => "tokens").increment(1);
            tracing::warn!(error = %e, "counting active tokens failed");
        }
    }
}

pub async fn maintain(app: &AppState) {
    let cutoff = Utc::now() - chrono::Duration::days(KEEP_INACTIVE_DAYS);
    match app.tokens.store().purge_inactive_before(cutoff).await {
        Ok(n) if n > 0 => tracing::info!(deleted = n, "old revoked and expired tokens deleted"),
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "token retention failed"),
    }
    let store = app.tokens.store();
    match store.purge_inactive_over(KEEP_INACTIVE, Utc::now()).await {
        Ok(n) if n > 0 => {
            tracing::info!(deleted = n, "the oldest revoked and expired tokens deleted");
        }
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "token retention failed"),
    }
    refresh_gauge(app).await;
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateToken {
    /// `[A-Za-z0-9._@-]`, at most 128 characters; unique among active tokens and distinct from the static token names.
    #[schema(example = "ci-billing")]
    pub name: String,
    /// Built-in role (`viewer`, `editor`, `admin`) or a custom role of the access file.
    #[schema(example = "editor")]
    pub role: String,
    /// Spaces the role is granted in, or `["*"]` (the only entry) for every space of the access file, including spaces added later. Set either `spaces` or `global: true`.
    #[serde(default)]
    #[schema(example = json!(["billing"]))]
    pub spaces: Option<Vec<String>>,
    /// Grant the role everywhere.
    #[serde(default)]
    pub global: Option<bool>,
    /// Lifetime in days: 1 to `FASTMOCK_TOKENS_MAX_DAYS` (default 365); when omitted, 90 or `FASTMOCK_TOKENS_MAX_DAYS` when that is lower.
    #[serde(default)]
    #[schema(minimum = 1, example = 30)]
    pub expires_in_days: Option<u32>,
    #[serde(default)]
    #[schema(example = "CI pipeline of the billing team")]
    pub description: Option<String>,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TokenStatus {
    Active,
    Expired,
    Revoked,
}

impl From<ApiTokenStatus> for TokenStatus {
    fn from(s: ApiTokenStatus) -> Self {
        match s {
            ApiTokenStatus::Active => TokenStatus::Active,
            ApiTokenStatus::Expired => TokenStatus::Expired,
            ApiTokenStatus::Revoked => TokenStatus::Revoked,
        }
    }
}

/// Metadata of a managed token; the value is never shown again after creation.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenInfo {
    pub id: Uuid,
    #[schema(example = "ci-billing")]
    pub name: String,
    #[schema(example = "editor")]
    pub role: String,
    /// Spaces of the token: `["*"]` for every space; empty for a global token.
    pub spaces: Vec<String>,
    pub global: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Name of the principal that created the token.
    #[schema(example = "ops")]
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Last use, recorded at most once per minute.
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub status: TokenStatus,
    /// The managed token that created this one; it expires no later than that token and is revoked
    /// with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
}

/// Token times as PostgreSQL stores them (microseconds). Times are taken at this precision and
/// serialised at it, so a create response, later reads and every backend show the same values.
fn stored_precision(t: DateTime<Utc>) -> DateTime<Utc> {
    t.trunc_subsecs(6)
}

impl TokenInfo {
    fn of(t: &ApiToken) -> Self {
        TokenInfo {
            id: t.id,
            name: t.name.clone(),
            role: t.role.clone(),
            spaces: t.spaces.clone(),
            global: t.global,
            description: t.description.clone(),
            created_by: t.created_by.clone(),
            created_at: stored_precision(t.created_at),
            expires_at: stored_precision(t.expires_at),
            last_used_at: t.last_used_at.map(stored_precision),
            revoked_at: t
                .revoked_at
                .filter(|_| t.status(Utc::now()) == ApiTokenStatus::Revoked)
                .map(stored_precision),
            status: t.status(Utc::now()).into(),
            parent_id: t.parent_id,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct CreatedToken {
    /// The token value (`fm_` and 64 hex digits). Returned only in this response: store it now.
    #[schema(example = "fm_3f9c0d5e8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a3b2c1d0")]
    pub token: String,
    #[serde(flatten)]
    pub info: TokenInfo,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct TokenList {
    pub tokens: Vec<TokenInfo>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TokensQuery {
    /// Only tokens granted in this space; tokens with `spaces: ["*"]` belong to every space.
    pub space: Option<String>,
    /// `active`, `expired` or `revoked`.
    pub status: Option<String>,
    /// Only tokens created by the principal with this name (`createdBy` of the token).
    #[serde(rename = "createdBy")]
    pub created_by: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RevokeQuery {
    /// Name of the principal that created the tokens (`createdBy` of a token).
    #[serde(rename = "createdBy")]
    pub created_by: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct RevokedTokens {
    /// Ids of the tokens that were revoked, with the tokens they created.
    pub revoked: Vec<Uuid>,
    /// Active tokens of this creator that the caller may not revoke.
    pub skipped: usize,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

/// A token granted in every space (`spaces: ["*"]`).
fn all_spaces(t: &ApiToken) -> bool {
    !t.global && t.spaces.len() == 1 && t.spaces[0] == ALL_SPACES
}

fn scopes_of(t: &ApiToken) -> Vec<Option<&str>> {
    if t.global {
        vec![None]
    } else {
        t.spaces.iter().map(|s| Some(s.as_str())).collect()
    }
}

/// True when the caller holds `perm` in every scope of the token; for a `*` token, globally or
/// through its own `*` grant.
fn holds_everywhere(p: &Principal, perm: Permission, t: &ApiToken) -> bool {
    if all_spaces(t) {
        return p.permissions.allowed_in_all_spaces(perm);
    }
    let scopes = scopes_of(t);
    !scopes.is_empty() && scopes.into_iter().all(|s| p.allowed(perm, s))
}

fn place(space: Option<&str>) -> String {
    match space {
        Some(s) => format!(" in space {s}"),
        None => " globally".into(),
    }
}

/// Managed tokens need authentication: with `FASTMOCK_AUTH_DISABLED=true` every caller is an anonymous
/// admin, and tokens minted then would stay valid once authentication is enabled again.
fn auth_enabled(app: &AppState, what: &str) -> ApiResult<()> {
    if app.auth.disabled() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!(
                "managed tokens cannot be {what} while authentication is disabled (FASTMOCK_AUTH_DISABLED=true)"
            ),
        ));
    }
    Ok(())
}

fn deny(p: &Principal, msg: String) -> ApiError {
    p.count_denial();
    tracing::warn!(target: "audit", principal = %p.name, kind = p.kind.as_str(), reason = %msg, "admin request rejected: token escalation");
    ApiError(StatusCode::FORBIDDEN, msg)
}

/// The first permission of a role (with `perms`) that the caller does not hold in `scope`.
fn missing_for_role(p: &Principal, perms: PermSet, scope: Option<&str>) -> Option<Permission> {
    let (needed, held) = match scope {
        None => (perms, p.permissions.global()),
        Some(space) => (perms.space_scoped(), p.permissions.in_space(space)),
    };
    needed.iter().find(|x| !held.contains(*x))
}

/// The first permission of a role (with `perms`) that the caller holds neither globally nor through
/// its own `*` grant: what a `*` token needs, since it also covers spaces added later.
fn missing_in_all_spaces(p: &Principal, perms: PermSet) -> Option<Permission> {
    std::iter::once(Permission::TokensWrite)
        .chain(perms.space_scoped().iter())
        .find(|x| !p.permissions.allowed_in_all_spaces(*x))
}

fn require_all_spaces(p: &Principal, perm: Permission) -> ApiResult<()> {
    if p.permissions.allowed_in_all_spaces(perm) {
        return Ok(());
    }
    Err(deny(
        p,
        format!("requires permission {perm} in all spaces (globally or through spaces: [\"*\"])"),
    ))
}

/// The escalation rule for a `*` token: `tokens:write` and every permission of the role, each held
/// globally or through the caller's own `*` grant. Being bound to every current space one by one is
/// not enough.
fn check_all_spaces_grant(p: &Principal, role: &str, perms: PermSet) -> ApiResult<()> {
    match missing_in_all_spaces(p, perms) {
        None => Ok(()),
        Some(Permission::TokensWrite) => require_all_spaces(p, Permission::TokensWrite),
        Some(missing) => Err(deny(
            p,
            format!(
                "requires permission {missing} in all spaces (globally or through spaces: [\"*\"]) to grant role {role} there"
            ),
        )),
    }
}

/// The escalation rule: in each requested scope the caller needs `tokens:write` and every permission the
/// role grants there.
fn check_grant(
    p: &Principal,
    role: &str,
    perms: PermSet,
    scopes: &[Option<&str>],
) -> ApiResult<()> {
    for s in scopes {
        require(p, Permission::TokensWrite, *s)?;
        if let Some(missing) = missing_for_role(p, perms, *s) {
            return Err(deny(
                p,
                format!(
                    "requires permission {missing}{} to grant role {role} there",
                    place(*s)
                ),
            ));
        }
    }
    Ok(())
}

fn audit_detail(t: &ApiToken) -> serde_json::Value {
    json!({
        "id": t.id,
        "name": t.name,
        "kind": PrincipalKind::ApiToken.as_str(),
        "role": t.role,
        "global": t.global,
        "spaces": t.spaces,
        "expiresAt": stored_precision(t.expires_at),
    })
}

fn audit_space(t: &ApiToken) -> Option<&str> {
    match t.spaces.as_slice() {
        [one] if !t.global && one != ALL_SPACES => Some(one.as_str()),
        _ => None,
    }
}

fn caller_inactive() -> ApiError {
    ApiError(
        StatusCode::UNAUTHORIZED,
        "the calling token is no longer active".into(),
    )
}

fn limit_reached(l: &TokenLimit, max: &TokenLimits) -> ApiError {
    let revoke = "revoke tokens that are not used any more";
    let (status, text) = match l {
        TokenLimit::Active => (
            StatusCode::CONFLICT,
            format!(
                "{} managed tokens are active (FASTMOCK_TOKENS_MAX_ACTIVE); {revoke}",
                max.active
            ),
        ),
        TokenLimit::Creator(name) => (
            StatusCode::CONFLICT,
            format!(
                "{name} has {} active managed tokens (FASTMOCK_TOKENS_MAX_PER_CREATOR); {revoke}",
                max.per_creator
            ),
        ),
        TokenLimit::Space(space) => (
            StatusCode::CONFLICT,
            format!(
                "space {space} has {} active managed tokens (FASTMOCK_TOKENS_MAX_PER_SPACE); {revoke}",
                max.per_space
            ),
        ),
        TokenLimit::Hour(name) => (
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "{name} created {} managed tokens in the last hour (FASTMOCK_TOKENS_MAX_PER_HOUR); retry later",
                max.per_hour
            ),
        ),
    };
    ApiError(status, text)
}

#[utoipa::path(
    post, path = "/__admin/tokens", tag = "tokens", operation_id = "createToken",
    summary = "Create a managed token",
    description = "Returns the token value once. The caller needs `tokens:write` and every permission of the role in each requested scope (globally for `global: true`), so a token never holds more than its creator; a caller bound only to spaces cannot create global tokens. `spaces: [\"*\"]` grants the role in every space, including spaces added to the access file later: it needs `tokens:write` and every permission of the role globally or through the caller's own `*` grant (being bound to every current space one by one is not enough). Expiry is mandatory; a token created by a managed token expires no later than that token and is revoked with it.",
    request_body = CreateToken,
    responses(
        (status = 201, description = "Created; `token` is shown only here", body = CreatedToken),
        (status = 400, description = "Invalid name, role, scope or lifetime", body = ErrorBody),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "The caller cannot grant this role in these scopes", body = ErrorBody),
        (status = 404, description = "Unknown space", body = ErrorBody),
        (status = 409, description = "An active token or a static token has this name, there are as many active tokens as `FASTMOCK_TOKENS_MAX_ACTIVE`, `FASTMOCK_TOKENS_MAX_PER_CREATOR` or `FASTMOCK_TOKENS_MAX_PER_SPACE` allow, or authentication is disabled (`FASTMOCK_AUTH_DISABLED=true`)", body = ErrorBody),
        (status = 429, description = "The creator created `FASTMOCK_TOKENS_MAX_PER_HOUR` tokens in the last hour", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn create_token(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
    Json(body): Json<CreateToken>,
) -> ApiResult<(StatusCode, Json<CreatedToken>)> {
    auth_enabled(&app, "created")?;
    let name = body.name.trim().to_string();
    if !valid_name(&name) {
        return Err(bad(format!(
            "name must be 1..{MAX_NAME} characters of [A-Za-z0-9._@-]"
        )));
    }
    let perms = app
        .auth
        .access()
        .role(&body.role)
        .ok_or_else(|| bad(format!("unknown role `{}`", body.role)))?;
    let spaces = match (body.global.unwrap_or(false), body.spaces) {
        (true, None) => vec![],
        (true, Some(l)) if l.is_empty() => vec![],
        (false, Some(list)) if list.iter().any(|s| s == ALL_SPACES) => {
            if list.len() != 1 {
                return Err(bad("\"*\" must be the only entry in spaces"));
            }
            if !app.auth.access().has_spaces() {
                return Err(bad(
                    "spaces: [\"*\"] needs at least one space in the access file",
                ));
            }
            list
        }
        (false, Some(list)) if !list.is_empty() => {
            let mut seen = BTreeSet::new();
            for s in &list {
                crate::spaces::known(&app, &p, s)?;
                if !seen.insert(s.clone()) {
                    return Err(bad(format!("space `{s}` listed twice")));
                }
            }
            list
        }
        (true, Some(_)) => return Err(bad("set either spaces or global: true, not both")),
        _ => return Err(bad("set spaces (a non-empty list) or global: true")),
    };
    let global = spaces.is_empty();
    if spaces.len() == 1 && spaces[0] == ALL_SPACES {
        check_all_spaces_grant(&p, &body.role, perms)?;
    } else {
        let scopes: Vec<Option<&str>> = if global {
            vec![None]
        } else {
            spaces.iter().map(|s| Some(s.as_str())).collect()
        };
        check_grant(&p, &body.role, perms, &scopes)?;
    }
    let max = app.cfg.tokens_max_days;
    let days = body
        .expires_in_days
        .unwrap_or(crate::config::DEFAULT_TOKEN_DAYS.min(max));
    if days == 0 || days > max {
        return Err(bad(format!(
            "expiresInDays must be between 1 and {max} (FASTMOCK_TOKENS_MAX_DAYS)"
        )));
    }
    let description = body
        .description
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    if description
        .as_ref()
        .is_some_and(|d| d.len() > MAX_DESCRIPTION || d.chars().any(char::is_control))
    {
        return Err(bad(format!(
            "description is limited to {MAX_DESCRIPTION} bytes without control characters"
        )));
    }
    if app.auth.is_static_name(&name) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("name {name} belongs to a static token"),
        ));
    }
    let value = generate_token();
    let now = stored_precision(Utc::now());
    let mut expires_at = now + chrono::Duration::days(i64::from(days));
    if let Some(parent) = p.token_id {
        let pt = app
            .tokens
            .store()
            .get(parent)
            .await?
            .filter(|t| t.status(now) == ApiTokenStatus::Active)
            .ok_or_else(caller_inactive)?;
        expires_at = expires_at.min(pt.expires_at);
    }
    let t = ApiToken {
        id: Uuid::now_v7(),
        name,
        sha256: hash_token(&value),
        role: body.role,
        spaces,
        global,
        description,
        created_by: p.name.clone(),
        created_at: now,
        expires_at,
        last_used_at: None,
        revoked_at: None,
        revoked: false,
        parent_id: p.token_id,
    };
    let store = app.tokens.store();
    let limits = &app.tokens.limits;
    match store.create_within(&t, now, limits).await? {
        TokenCreated::Created => {}
        TokenCreated::NameTaken => {
            return Err(ApiError(
                StatusCode::CONFLICT,
                format!("an active token named {} exists", t.name),
            ));
        }
        TokenCreated::ParentInactive => return Err(caller_inactive()),
        TokenCreated::Full(l) => return Err(limit_reached(&l, limits)),
    }
    app.tokens.forget(&t.sha256);
    app.tokens.note_created();
    audit_event_in(&app, &p, audit_space(&t), "token.create", audit_detail(&t)).await;
    refresh_gauge(&app).await;
    Ok((
        StatusCode::CREATED,
        Json(CreatedToken {
            token: value,
            info: TokenInfo::of(&t),
        }),
    ))
}

#[utoipa::path(
    get, path = "/__admin/tokens", tag = "tokens", operation_id = "listTokens",
    summary = "List managed tokens",
    description = "Metadata only, newest first, including revoked and expired tokens (kept for 90 days, at most the newest 5000). Lists the tokens for which the caller holds `tokens:read` in every scope; global tokens need it globally, `*` tokens globally or through a `*` grant.",
    params(TokensQuery),
    responses(
        (status = 200, description = "Tokens", body = TokenList),
        (status = 400, description = "Invalid status", body = ErrorBody),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "Requires tokens:read", body = ErrorBody),
        (status = 404, description = "Unknown space", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn list_tokens(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
    Query(q): Query<TokensQuery>,
) -> ApiResult<Json<TokenList>> {
    let status = match q.status.as_deref() {
        None => None,
        Some("active") => Some(ApiTokenStatus::Active),
        Some("expired") => Some(ApiTokenStatus::Expired),
        Some("revoked") => Some(ApiTokenStatus::Revoked),
        Some(_) => return Err(bad("status must be active, expired or revoked")),
    };
    if let Some(s) = &q.space {
        crate::spaces::known(&app, &p, s)?;
        require(&p, Permission::TokensRead, Some(s))?;
    }
    let now = Utc::now();
    let tokens = app
        .tokens
        .store()
        .list()
        .await?
        .iter()
        .filter(|t| holds_everywhere(&p, Permission::TokensRead, t))
        .filter(|t| status.is_none_or(|s| t.status(now) == s))
        .filter(|t| q.created_by.as_ref().is_none_or(|c| *c == t.created_by))
        .filter(|t| {
            q.space
                .as_ref()
                .is_none_or(|s| !t.global && (all_spaces(t) || t.spaces.contains(s)))
        })
        .map(TokenInfo::of)
        .collect();
    Ok(Json(TokenList { tokens }))
}

#[utoipa::path(
    get, path = "/__admin/tokens/self", tag = "tokens", operation_id = "getOwnToken",
    summary = "The caller's own managed token",
    description = "Any managed token may read its own metadata. Other principals get 404.",
    responses(
        (status = 200, description = "Token", body = TokenInfo),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 404, description = "The caller is not a managed token", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn own_token(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
) -> ApiResult<Json<TokenInfo>> {
    let id = p.token_id.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "the caller is not a managed token".into(),
        )
    })?;
    let t = app
        .tokens
        .store()
        .get(id)
        .await?
        .ok_or_else(|| not_found("token"))?;
    Ok(Json(TokenInfo::of(&t)))
}

#[utoipa::path(
    get, path = "/__admin/tokens/{id}", tag = "tokens", operation_id = "getToken",
    summary = "One managed token",
    description = "Needs `tokens:read` in every scope of the token; tokens outside the caller's scopes answer 404.",
    params(("id" = Uuid, Path, description = "Token id")),
    responses(
        (status = 200, description = "Token", body = TokenInfo),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "Requires tokens:read", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn get_token(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<TokenInfo>> {
    let t = app
        .tokens
        .store()
        .get(id)
        .await?
        .filter(|t| p.token_id == Some(t.id) || holds_everywhere(&p, Permission::TokensRead, t))
        .ok_or_else(|| not_found("token"))?;
    Ok(Json(TokenInfo::of(&t)))
}

#[utoipa::path(
    delete, path = "/__admin/tokens/{id}", tag = "tokens", operation_id = "revokeToken",
    summary = "Revoke a managed token",
    description = "Needs `tokens:write` in every scope of the token (for a `*` token, globally or through a `*` grant); a managed token may always revoke itself. Every replica rejects the token within 10 seconds. Tokens created by this token, directly or not, are revoked with it. Revoking a token that is no longer active (revoked or expired) changes nothing and records no audit event.",
    params(("id" = Uuid, Path, description = "Token id")),
    responses(
        (status = 200, description = "The token after revocation", body = TokenInfo),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "Requires tokens:write in every scope of the token", body = ErrorBody),
        (status = 404, description = "Not found", body = ErrorBody),
        (status = 409, description = "Authentication is disabled (`FASTMOCK_AUTH_DISABLED=true`)", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn revoke_token(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<TokenInfo>> {
    auth_enabled(&app, "revoked")?;
    let own = p.token_id == Some(id);
    if !own && !p.permissions.anywhere(Permission::TokensWrite) {
        require(&p, Permission::TokensWrite, None)?;
    }
    let store = app.tokens.store();
    let t = store.get(id).await?.ok_or_else(|| not_found("token"))?;
    if !own {
        if !holds_everywhere(&p, Permission::TokensRead, &t)
            && !holds_everywhere(&p, Permission::TokensWrite, &t)
        {
            return Err(not_found("token"));
        }
        if all_spaces(&t) {
            require_all_spaces(&p, Permission::TokensWrite)?;
        } else {
            for s in scopes_of(&t) {
                require(&p, Permission::TokensWrite, s)?;
            }
        }
    }
    let now = stored_precision(Utc::now());
    let revoked = store.revoke(id, now).await?;
    app.tokens.forget(&t.sha256);
    let t = store.get(id).await?.ok_or_else(|| not_found("token"))?;
    if revoked {
        let children = revoke_descendants(&app, id, now).await?;
        let mut detail = audit_detail(&t);
        detail["self"] = json!(own);
        if !children.is_empty() {
            detail["revokedChildren"] = json!(children);
        }
        audit_event_in(&app, &p, audit_space(&t), "token.revoke", detail).await;
        refresh_gauge(&app).await;
    }
    Ok(Json(TokenInfo::of(&t)))
}

/// Revokes every active token created, directly or not, by the token `root`.
async fn revoke_descendants(app: &AppState, root: Uuid, at: DateTime<Utc>) -> ApiResult<Vec<Uuid>> {
    let store = app.tokens.store();
    let mut parents = vec![root];
    let mut seen = BTreeSet::from([root]);
    let mut revoked: Vec<Uuid> = Vec::new();
    while !parents.is_empty() {
        let children = store.children_of(&parents).await?;
        parents.clear();
        for t in children {
            if !seen.insert(t.id) {
                continue;
            }
            if store.revoke(t.id, at).await? {
                app.tokens.forget(&t.sha256);
                revoked.push(t.id);
            }
            parents.push(t.id);
        }
    }
    Ok(revoked)
}

#[utoipa::path(
    delete, path = "/__admin/tokens", tag = "tokens", operation_id = "revokeTokensOfCreator",
    summary = "Revoke the managed tokens of a creator",
    description = "Revokes every active token whose `createdBy` is the given name, with the tokens they created. Use it after a static token was replaced or a person left: managed tokens do not end with the static token or the user that created them. Revokes the tokens for which the caller holds `tokens:write` in every scope and counts the others in `skipped`.",
    params(RevokeQuery),
    responses(
        (status = 200, description = "The revoked tokens", body = RevokedTokens),
        (status = 400, description = "`createdBy` is missing", body = ErrorBody),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "Requires tokens:write", body = ErrorBody),
        (status = 409, description = "Authentication is disabled (`FASTMOCK_AUTH_DISABLED=true`)", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn revoke_tokens_of(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
    Query(q): Query<RevokeQuery>,
) -> ApiResult<Json<RevokedTokens>> {
    auth_enabled(&app, "revoked")?;
    let store = app.tokens.store();
    let now = stored_precision(Utc::now());
    let mut revoked = Vec::new();
    let mut skipped = 0;
    for t in store.list().await? {
        if t.created_by != q.created_by || t.status(now) != ApiTokenStatus::Active {
            continue;
        }
        if !holds_everywhere(&p, Permission::TokensWrite, &t) {
            skipped += usize::from(holds_everywhere(&p, Permission::TokensRead, &t));
            continue;
        }
        if store.revoke(t.id, now).await? {
            app.tokens.forget(&t.sha256);
            let children = revoke_descendants(&app, t.id, now).await?;
            let mut detail = audit_detail(&t);
            detail["self"] = json!(p.token_id == Some(t.id));
            if !children.is_empty() {
                detail["revokedChildren"] = json!(children);
            }
            audit_event_in(&app, &p, audit_space(&t), "token.revoke", detail).await;
            revoked.push(t.id);
            revoked.extend(children);
        }
    }
    refresh_gauge(&app).await;
    Ok(Json(RevokedTokens { revoked, skipped }))
}

/// A role and the scopes in which the caller may grant it.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantableRole {
    #[schema(example = "editor")]
    pub name: String,
    /// `viewer`, `editor` or `admin`; false for custom roles of the access file.
    pub builtin: bool,
    #[schema(example = json!(["stubs:read", "stubs:write"]))]
    pub permissions: Vec<String>,
    /// The caller may create global tokens with this role.
    pub global: bool,
    /// Spaces in which the caller may create tokens with this role.
    #[schema(example = json!(["payments"]))]
    pub spaces: Vec<String>,
    /// The caller may create tokens with this role and `spaces: ["*"]` (every space, including spaces added later): it holds `tokens:write` and every permission of the role globally or through its own `*` grant, and the access file defines at least one space.
    pub all_spaces: bool,
}

/// What the caller may choose when creating a token.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TokenOptions {
    /// Longest lifetime in days (`FASTMOCK_TOKENS_MAX_DAYS`).
    #[schema(example = 365)]
    pub max_days: u32,
    /// Lifetime used when `expiresInDays` is omitted.
    #[schema(example = 90)]
    pub default_days: u32,
    /// Every role, built-in first, with the scopes where the caller may grant it (the escalation rule
    /// applied to the caller).
    pub roles: Vec<GrantableRole>,
}

#[utoipa::path(
    get, path = "/__admin/tokens/options", tag = "tokens", operation_id = "getTokenOptions",
    summary = "Choices for creating a token",
    description = "The roles the caller may grant and where, and the lifetime limits. Needs `tokens:write` somewhere. A role is grantable in a scope when the caller holds `tokens:write` and every permission of the role there.",
    responses(
        (status = 200, description = "Options", body = TokenOptions),
        (status = 401, description = "Missing or invalid token", body = ErrorBody),
        (status = 403, description = "Requires tokens:write", body = ErrorBody),
    ),
    security(("bearer" = []))
)]
pub async fn token_options(
    State(app): State<AppState>,
    Extension(p): Extension<Principal>,
) -> Json<TokenOptions> {
    let access = app.auth.access();
    let space_names: Vec<&str> = access.spaces().map(|s| s.name.as_str()).collect();
    let roles = access
        .roles()
        .into_iter()
        .map(|(name, perms, builtin)| {
            let grantable = |s: Option<&str>| {
                p.allowed(Permission::TokensWrite, s) && missing_for_role(&p, perms, s).is_none()
            };
            GrantableRole {
                name: name.to_string(),
                builtin,
                permissions: perms.names().into_iter().map(String::from).collect(),
                global: grantable(None),
                spaces: space_names
                    .iter()
                    .filter(|s| grantable(Some(s)))
                    .map(|s| s.to_string())
                    .collect(),
                all_spaces: !space_names.is_empty() && missing_in_all_spaces(&p, perms).is_none(),
            }
        })
        .collect();
    let max_days = app.cfg.tokens_max_days;
    Json(TokenOptions {
        max_days,
        default_days: crate::config::DEFAULT_TOKEN_DAYS.min(max_days),
        roles,
    })
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/tokens",
            get(list_tokens).post(create_token).delete(revoke_tokens_of),
        )
        .route("/tokens/options", get(token_options))
        .route("/tokens/self", get(own_token))
        .route("/tokens/{id}", get(get_token).delete(revoke_token))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    tags((name = "tokens", description = "Managed admin tokens with expiry and revocation")),
    paths(create_token, list_tokens, token_options, own_token, get_token, revoke_token, revoke_tokens_of),
    components(schemas(TokenStatus))
)]
pub struct TokensApi;

#[cfg(test)]
mod tests {
    use super::*;
    use fastmock_core::memory::MemoryTokens;

    fn token(name: &str, value: &str, expires_in: chrono::Duration) -> ApiToken {
        let now = Utc::now();
        ApiToken {
            id: Uuid::now_v7(),
            name: name.into(),
            sha256: hash_token(value),
            role: "viewer".into(),
            spaces: vec![],
            global: true,
            description: None,
            created_by: "ops".into(),
            created_at: now,
            expires_at: now + expires_in,
            last_used_at: None,
            revoked_at: None,
            revoked: false,
            parent_id: None,
        }
    }

    #[test]
    fn managed_format() {
        assert!(looks_managed(&generate_token()));
        assert!(!looks_managed("fm_admin_token_for_access_tests_0123456789"));
        assert!(!looks_managed(&generate_token().to_uppercase()));
        assert!(!looks_managed(&format!("{}0", generate_token())));
    }

    #[tokio::test]
    async fn limits_count_a_chain_of_tokens_for_its_first_creator() {
        let store = MemoryTokens::default();
        let limits = TokenLimits {
            active: 6,
            per_creator: 3,
            per_space: 2,
            per_hour: 4,
        };
        let add = async |name: &str, by: &str, parent: Option<&ApiToken>, spaces: &[&str]| {
            let mut t = token(name, name, chrono::Duration::days(1));
            t.created_by = by.into();
            t.parent_id = parent.map(|p| p.id);
            t.spaces = spaces.iter().map(|s| s.to_string()).collect();
            let r = store.create_within(&t, Utc::now(), &limits).await.unwrap();
            (t, r)
        };
        let (a, r) = add("a", "ops", None, &[]).await;
        assert_eq!(r, TokenCreated::Created);
        let (b, _) = add("b", "a", Some(&a), &["pay"]).await;
        let (c, _) = add("c", "b", Some(&b), &["pay"]).await;
        let of_ops = TokenCreated::Full(TokenLimit::Creator("ops".into()));
        assert_eq!(add("d", "c", Some(&c), &[]).await.1, of_ops);
        assert_eq!(add("d", "ops", None, &[]).await.1, of_ops);
        assert_eq!(
            add("d", "dev", None, &["bill", "pay"]).await.1,
            TokenCreated::Full(TokenLimit::Space("pay".into()))
        );
        assert!(store.revoke(c.id, Utc::now()).await.unwrap());
        assert_eq!(
            add("d", "c", Some(&c), &[]).await.1,
            TokenCreated::ParentInactive
        );
        assert_eq!(add("d", "ops", None, &["*"]).await.1, TokenCreated::Created);
        assert!(store.revoke(b.id, Utc::now()).await.unwrap());
        assert_eq!(
            add("e", "ops", None, &[]).await.1,
            TokenCreated::Full(TokenLimit::Hour("ops".into()))
        );
        assert_eq!(add("a", "dev", None, &[]).await.1, TokenCreated::NameTaken);
        for n in ["f", "g", "h"] {
            assert_eq!(add(n, "dev", None, &[]).await.1, TokenCreated::Created);
        }
        add("i", "qa", None, &[]).await;
        assert_eq!(
            add("j", "qa", None, &[]).await.1,
            TokenCreated::Full(TokenLimit::Active)
        );
        assert_eq!(store.purge_inactive_over(1, Utc::now()).await.unwrap(), 1);
        assert!(
            store.get(c.id).await.unwrap().is_none(),
            "the older one goes"
        );
        assert!(store.get(b.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn cache_honours_ttl_and_bounds_negatives() {
        let store = Arc::new(MemoryTokens::default());
        let svc = TokenService::new(store.clone(), Duration::from_millis(200));
        let v = generate_token();
        let t = token("a", &v, chrono::Duration::days(1));
        store.create(&t, Utc::now()).await.unwrap();
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Valid(_)));
        store.revoke(t.id, Utc::now()).await.unwrap();
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Valid(_)));
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Revoked(_)));
        for _ in 0..4_106 {
            assert!(matches!(
                svc.lookup(&generate_token()).await.unwrap(),
                Lookup::Unknown
            ));
        }
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Revoked(_)));
    }

    #[derive(Default)]
    struct Probe {
        inner: MemoryTokens,
        lookups: std::sync::atomic::AtomicUsize,
        down: std::sync::atomic::AtomicBool,
    }

    impl Probe {
        fn check(&self) -> anyhow::Result<()> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("store down");
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl TokenStore for Probe {
        async fn create_within(
            &self,
            t: &ApiToken,
            now: DateTime<Utc>,
            limits: &TokenLimits,
        ) -> anyhow::Result<TokenCreated> {
            self.inner.create_within(t, now, limits).await
        }
        async fn children_of(&self, parents: &[Uuid]) -> anyhow::Result<Vec<ApiToken>> {
            self.inner.children_of(parents).await
        }
        async fn purge_inactive_over(&self, n: u32, at: DateTime<Utc>) -> anyhow::Result<u64> {
            self.inner.purge_inactive_over(n, at).await
        }
        async fn get(&self, id: Uuid) -> anyhow::Result<Option<ApiToken>> {
            self.inner.get(id).await
        }
        async fn by_hash(&self, h: &str) -> anyhow::Result<Option<ApiToken>> {
            self.lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.check()?;
            self.inner.by_hash(h).await
        }
        async fn list(&self) -> anyhow::Result<Vec<ApiToken>> {
            self.inner.list().await
        }
        async fn revoke(&self, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<bool> {
            self.inner.revoke(id, at).await
        }
        async fn touch(&self, id: Uuid, at: DateTime<Utc>) -> anyhow::Result<()> {
            self.inner.touch(id, at).await
        }
        async fn count_active(&self, now: DateTime<Utc>) -> anyhow::Result<i64> {
            self.inner.count_active(now).await
        }
        async fn purge_inactive_before(&self, at: DateTime<Utc>) -> anyhow::Result<u64> {
            self.inner.purge_inactive_before(at).await
        }
        async fn has_any(&self) -> anyhow::Result<bool> {
            self.check()?;
            self.inner.has_any().await
        }
    }

    #[tokio::test]
    async fn unknown_values_skip_the_store_while_it_holds_no_tokens() {
        use std::sync::atomic::Ordering::SeqCst;
        let probe = Arc::new(Probe::default());
        let svc = TokenService::new(probe.clone(), Duration::from_millis(100));
        for _ in 0..5 {
            assert!(matches!(
                svc.lookup(&generate_token()).await.unwrap(),
                Lookup::Unknown
            ));
        }
        assert_eq!(probe.lookups.load(SeqCst), 0);
        probe.down.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            matches!(
                svc.lookup(&generate_token()).await.unwrap(),
                Lookup::Unknown
            ),
            "the store held no tokens, so a failed check still rejects"
        );
        probe.down.store(false, SeqCst);
        let v = generate_token();
        probe
            .create(&token("c", &v, chrono::Duration::days(1)), Utc::now())
            .await
            .unwrap();
        svc.note_created();
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Valid(_)));
        assert_eq!(probe.lookups.load(SeqCst), 1);
        probe.down.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            svc.lookup(&generate_token()).await.is_err(),
            "with tokens in the store, an outage is reported"
        );
    }

    #[tokio::test]
    async fn expiry_is_checked_on_every_use() {
        let store = Arc::new(MemoryTokens::default());
        let svc = TokenService::new(store.clone(), Duration::from_secs(10));
        let v = generate_token();
        let t = token("b", &v, chrono::Duration::milliseconds(300));
        store.create(&t, Utc::now()).await.unwrap();
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Valid(_)));
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(matches!(svc.lookup(&v).await.unwrap(), Lookup::Expired(_)));
        let again = token("b", &generate_token(), chrono::Duration::days(1));
        assert!(store.create(&again, Utc::now()).await.unwrap());
        assert_eq!(
            store.get(t.id).await.unwrap().unwrap().status(Utc::now()),
            ApiTokenStatus::Expired
        );
    }
}
