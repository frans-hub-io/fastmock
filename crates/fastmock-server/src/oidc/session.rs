//! Server-side sessions and pending logins in the hot store (Valkey, or process memory in memory
//! mode). Keys hold only SHA-256 hashes of the browser-held secrets.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastmock_core::HotStore;
use serde::{Deserialize, Serialize};

const SESSION_PREFIX: &str = "oidc:session:";
const LOGIN_PREFIX: &str = "oidc:login:";
/// When the sessions of a user name were ended: older ones do not count any more.
const ENDED_PREFIX: &str = "oidc:ended:";
pub use franshub_oidc::session::{
    LOGIN_TTL, MAX_GROUPS, MAX_ID_TOKEN_BYTES, MAX_NAME_BYTES, digest, looks_like_secret,
    random_secret,
};

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub name: String,
    pub groups: Vec<String>,
    /// Unix milliseconds.
    pub created: i64,
    pub last_seen: i64,
    /// The ID token of the sign-in, sent back to the provider as `id_token_hint` on logout. It stays in
    /// the hot store: never in the cookie, a response body other than the logout URL, or a log line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
}

impl std::fmt::Debug for SessionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRecord")
            .field("name", &self.name)
            .field("groups", &self.groups)
            .field("created", &self.created)
            .field("last_seen", &self.last_seen)
            .field("id_token", &self.id_token.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Lifetimes {
    pub ttl: Duration,
    pub idle: Duration,
}

impl Lifetimes {
    /// How often `last_seen` is written back: at most once a minute, and often enough that the idle
    /// timeout is not overshot by more than a quarter.
    pub fn touch_every(&self) -> Duration {
        (self.idle / 4).min(Duration::from_secs(60))
    }

    fn remaining(&self, r: &SessionRecord, now: i64) -> Option<Duration> {
        let abs = r.created.saturating_add(self.ttl.as_millis() as i64) - now;
        let idle = r.last_seen.saturating_add(self.idle.as_millis() as i64) - now;
        let left = abs.min(idle);
        (left > 0).then(|| Duration::from_millis(left as u64))
    }
}

pub enum Found {
    Live(SessionRecord),
    Missing,
}

pub struct Sessions<'a> {
    pub hot: &'a dyn HotStore,
    pub life: Lifetimes,
}

impl Sessions<'_> {
    fn key(id: &str) -> String {
        format!("{SESSION_PREFIX}{}", digest(id))
    }

    fn ended_key(name: &str) -> String {
        format!("{ENDED_PREFIX}{}", digest(name))
    }

    /// Ends every session of a user name that started before now.
    pub async fn end_all(&self, name: &str) -> anyhow::Result<()> {
        self.hot
            .set(
                &Self::ended_key(name),
                &now_ms().to_string(),
                Some(self.life.ttl),
            )
            .await
    }

    /// Creates a session and returns its id (the cookie value).
    pub async fn create(
        &self,
        name: &str,
        groups: Vec<String>,
        id_token: Option<String>,
    ) -> anyhow::Result<String> {
        let id = random_secret();
        let now = now_ms();
        let r = SessionRecord {
            name: name.to_string(),
            groups,
            created: now,
            last_seen: now,
            id_token: id_token.filter(|t| t.len() <= MAX_ID_TOKEN_BYTES),
        };
        let ttl = self
            .life
            .remaining(&r, now)
            .unwrap_or(Duration::from_millis(1));
        self.hot
            .set(&Self::key(&id), &serde_json::to_string(&r)?, Some(ttl))
            .await?;
        Ok(id)
    }

    /// The live session of a cookie value. Updates `last_seen` (throttled); expired sessions are
    /// deleted and reported missing.
    pub async fn get(&self, id: &str) -> anyhow::Result<Found> {
        if !looks_like_secret(id) {
            return Ok(Found::Missing);
        }
        let key = Self::key(id);
        let Some(raw) = self.hot.get(&key).await? else {
            return Ok(Found::Missing);
        };
        let Ok(mut r) = serde_json::from_str::<SessionRecord>(&raw) else {
            self.hot.delete(&key).await?;
            return Ok(Found::Missing);
        };
        let now = now_ms();
        let ended = match self.hot.get(&Self::ended_key(&r.name)).await? {
            Some(at) => at.parse().is_ok_and(|at: i64| r.created <= at),
            None => false,
        };
        if ended || self.life.remaining(&r, now).is_none() {
            self.hot.delete(&key).await?;
            return Ok(Found::Missing);
        }
        if now - r.last_seen >= self.life.touch_every().as_millis() as i64 {
            let old = raw;
            r.last_seen = now;
            if let Some(ttl) = self.life.remaining(&r, now) {
                let _ = self
                    .hot
                    .compare_and_set(&key, Some(&old), &serde_json::to_string(&r)?, Some(ttl))
                    .await?;
            }
        }
        Ok(Found::Live(r))
    }

    /// Deletes a session; returns its record when it existed.
    pub async fn delete(&self, id: &str) -> anyhow::Result<Option<SessionRecord>> {
        if !looks_like_secret(id) {
            return Ok(None);
        }
        let key = Self::key(id);
        let raw = self.hot.get(&key).await?;
        self.hot.delete(&key).await?;
        Ok(raw.and_then(|r| serde_json::from_str(&r).ok()))
    }
}

pub use franshub_oidc::session::PendingLogin;

/// A login as releases up to 0.1.2 kept it in the hot store.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredLogin {
    nonce: String,
    verifier: String,
    return_to: String,
    browser: String,
}

/// Used logins that are remembered; the oldest make room.
const MAX_USED: usize = 10_000;

/// Logins that came back to this replica, so that the cookie of one causes one token request however often
/// it is sent. In memory and bounded: anybody can start a login, and must not fill the hot store with them.
#[derive(Default)]
pub struct UsedLogins(Mutex<Used>);

#[derive(Default)]
struct Used {
    states: HashSet<Arc<str>>,
    /// The oldest first.
    order: VecDeque<(Instant, Arc<str>)>,
}

impl UsedLogins {
    fn first(&self, state: &str) -> bool {
        // For longer than the cookie opens, also when the clocks of two replicas differ.
        let keep = LOGIN_TTL + Duration::from_secs(60);
        let state: Arc<str> = digest(state).into();
        let mut used = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Used { states, order } = &mut *used;
        while let Some((at, oldest)) = order.front()
            && (order.len() >= MAX_USED || at.elapsed() > keep)
        {
            states.remove(oldest);
            order.pop_front();
        }
        let first = states.insert(state.clone());
        if first {
            order.push_back((Instant::now(), state));
        }
        first
    }
}

/// The login that the cookie of this browser and `state` belong to. A replica gives it out once.
pub async fn take_pending(
    hot: &dyn HotStore,
    (seal, used): (&franshub_oidc::LoginSeal, &UsedLogins),
    state: &str,
    cookie: &str,
) -> anyhow::Result<Option<PendingLogin>> {
    if !looks_like_secret(state) {
        return Ok(None);
    }
    let key = format!("{LOGIN_PREFIX}{}", digest(state));
    if looks_like_secret(cookie) {
        // Started on a replica of an older release, before or during an update.
        let Some(raw) = hot.get(&key).await? else {
            return Ok(None);
        };
        if !hot.delete(&key).await? {
            return Ok(None);
        }
        let stored = serde_json::from_str::<StoredLogin>(&raw).ok();
        return Ok(stored
            .filter(|p| p.browser == digest(cookie))
            .map(|p| PendingLogin {
                nonce: p.nonce,
                verifier: p.verifier,
                return_to: p.return_to,
                browser: p.browser,
            }));
    }
    let now = chrono::Utc::now().timestamp();
    Ok(seal.open(state, cookie, now).filter(|_| used.first(state)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastmock_core::memory::MemoryHot;

    #[tokio::test]
    async fn idle_and_absolute_expiry() {
        let hot = MemoryHot::default();
        let s = Sessions {
            hot: &hot,
            life: Lifetimes {
                ttl: Duration::from_millis(900),
                idle: Duration::from_millis(400),
            },
        };
        let id = s.create("alice", vec!["g".into()], None).await.unwrap();
        assert!(looks_like_secret(&id));
        assert!(matches!(s.get(&id).await.unwrap(), Found::Live(r) if r.name == "alice"));
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(matches!(s.get(&id).await.unwrap(), Found::Live(_)));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(matches!(s.get(&id).await.unwrap(), Found::Missing));
        let id = s.create("bob", vec![], None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert!(matches!(s.get(&id).await.unwrap(), Found::Missing));
        let id = s.create("carol", vec![], None).await.unwrap();
        assert_eq!(s.delete(&id).await.unwrap().unwrap().name, "carol");
        assert!(matches!(s.get(&id).await.unwrap(), Found::Missing));
        assert!(matches!(s.get("short").await.unwrap(), Found::Missing));
    }

    #[tokio::test]
    async fn sessions_of_a_name_end_together() {
        let hot = MemoryHot::default();
        let s = Sessions {
            hot: &hot,
            life: Lifetimes {
                ttl: Duration::from_secs(60),
                idle: Duration::from_secs(60),
            },
        };
        let old = s.create("alice", vec![], None).await.unwrap();
        let other = s.create("bob", vec![], None).await.unwrap();
        s.end_all("alice").await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let new = s.create("alice", vec![], None).await.unwrap();
        assert!(matches!(s.get(&old).await.unwrap(), Found::Missing));
        assert!(matches!(s.get(&other).await.unwrap(), Found::Live(_)));
        assert!(matches!(s.get(&new).await.unwrap(), Found::Live(_)));
    }

    #[tokio::test]
    async fn pending_logins_are_single_use_and_bound_to_state_and_browser() {
        let hot = MemoryHot::default();
        let seal = franshub_oidc::LoginSeal::new(
            "https://idp.example.com/",
            "fastmock",
            "a-long-random-client-secret",
        );
        let seal = (&seal, &UsedLogins::default());
        let now = chrono::Utc::now().timestamp();
        let start = |at: i64| {
            let (state, p) = (
                random_secret(),
                PendingLogin {
                    nonce: random_secret(),
                    verifier: random_secret(),
                    return_to: "/ui/stubs".into(),
                    browser: String::new(),
                },
            );
            let cookie = seal.0.seal(&state, &p, at).unwrap();
            (state, cookie, p)
        };
        let (state, cookie, p) = start(now);
        let (other_state, other_cookie, _) = start(now);
        for (s, c) in [(&state, &other_cookie), (&other_state, &cookie)] {
            assert!(take_pending(&hot, seal, s, c).await.unwrap().is_none());
        }
        let got = take_pending(&hot, seal, &state, &cookie).await.unwrap();
        let got = got.expect("a failed attempt with another cookie does not use the login up");
        assert_eq!(
            (got.nonce, got.verifier, got.return_to),
            (p.nonce, p.verifier, p.return_to)
        );
        assert!(
            take_pending(&hot, seal, &state, &cookie)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            take_pending(&hot, seal, "x", &cookie)
                .await
                .unwrap()
                .is_none()
        );
        let (old, cookie, _) = start(now - LOGIN_TTL.as_secs() as i64 - 5);
        assert!(
            take_pending(&hot, seal, &old, &cookie)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_login_of_an_older_release_still_ends() {
        let hot = MemoryHot::default();
        let seal = franshub_oidc::LoginSeal::new("https://idp.example.com/", "fastmock", "secret");
        let seal = (&seal, &UsedLogins::default());
        let store = async |state: &str, browser: &str| {
            let old = serde_json::json!({
                "nonce": "n", "verifier": "v", "returnTo": "/ui/", "browser": digest(browser),
            });
            hot.set(
                &format!("{LOGIN_PREFIX}{}", digest(state)),
                &old.to_string(),
                Some(LOGIN_TTL),
            )
            .await
            .unwrap();
        };
        let (state, browser) = (random_secret(), random_secret());
        store(&state, &browser).await;
        let got = take_pending(&hot, seal, &state, &browser).await.unwrap();
        assert_eq!(got.unwrap().verifier, "v");
        let again = take_pending(&hot, seal, &state, &browser).await.unwrap();
        assert!(again.is_none());
        store(&state, &browser).await;
        let other = take_pending(&hot, seal, &state, &random_secret()).await;
        assert!(other.unwrap().is_none());
    }
}
