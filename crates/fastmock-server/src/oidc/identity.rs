//! User names that belong to one person: bindings, sessions and tokens carry the user name, and a provider
//! may give a name that was freed to somebody else. The subject (`sub`) of the first sign-in with a name is
//! remembered, and another subject is refused until an administrator releases the name.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use franshub_oidc::{IdentityStore, MemoryIdentityStore};

use super::session::digest;

/// How long a subject just checked is accepted without asking the store again.
const KNOWN_TTL: Duration = Duration::from_secs(10);
const MAX_KNOWN: usize = 10_000;

/// The identities of user names in PostgreSQL.
pub struct PgIdentities(pub fastmock_store::PgStore);

#[async_trait::async_trait]
impl IdentityStore for PgIdentities {
    async fn claim_name(
        &self,
        issuer: &str,
        audience: &str,
        name: &str,
        subject: &str,
    ) -> anyhow::Result<String> {
        self.0
            .claim_user_name(issuer, audience, name, subject)
            .await
    }

    async fn release_name(&self, name: &str) -> anyhow::Result<u64> {
        self.0.release_user_name(name).await
    }
}

/// The owners of user names, with the answers of the last seconds, so that a bearer token does not cost a
/// store request every time.
pub(super) struct Owners {
    store: Arc<dyn IdentityStore>,
    known: Mutex<HashMap<(String, String), (String, Instant)>>,
}

impl Owners {
    pub fn new(store: Arc<dyn IdentityStore>) -> Self {
        Self {
            store,
            known: Mutex::default(),
        }
    }

    /// Whether `sub` may use `name`; a name without an owner becomes this one's. With `cached`, an answer
    /// a few seconds old is good enough.
    pub async fn owns(
        &self,
        issuer: &str,
        audience: &str,
        name: &str,
        sub: &str,
        cached: bool,
    ) -> anyhow::Result<bool> {
        let key = (audience.to_string(), name.to_string());
        let subject = digest(sub);
        if cached {
            let m = self.known.lock().unwrap_or_else(|e| e.into_inner());
            if m.get(&key)
                .is_some_and(|(s, at)| *s == subject && at.elapsed() < KNOWN_TTL)
            {
                return Ok(true);
            }
        }
        let asked = Instant::now();
        let owner = self
            .store
            .claim_name(issuer, audience, name, &subject)
            .await?;
        if owner != subject || !cached {
            return Ok(owner == subject);
        }
        let mut m = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= MAX_KNOWN {
            m.retain(|_, (_, at)| at.elapsed() < KNOWN_TTL);
        }
        if m.len() < MAX_KNOWN {
            m.insert(key, (subject, asked));
        }
        Ok(true)
    }

    /// Forgets the owner of a name; returns whether there was one.
    pub async fn release(&self, name: &str) -> anyhow::Result<bool> {
        let n = self.store.release_name(name).await?;
        let mut m = self.known.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|(_, n), _| n != name);
        Ok(n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_name_belongs_to_its_first_subject_until_it_is_released() {
        let o = Owners::new(Arc::new(MemoryIdentityStore::default()));
        let iss = "https://idp.example.com";
        assert!(o.owns(iss, "", "alice", "s-1", false).await.unwrap());
        for cached in [false, true] {
            assert!(!o.owns(iss, "", "alice", "s-2", cached).await.unwrap());
            assert!(o.owns(iss, "", "alice", "s-1", cached).await.unwrap());
        }
        assert!(o.owns(iss, "api", "alice", "pairwise", true).await.unwrap());
        assert!(o.owns(iss, "", "bob", "s-2", true).await.unwrap());
        assert!(o.release("alice").await.unwrap());
        assert!(!o.release("alice").await.unwrap());
        assert!(o.owns(iss, "", "alice", "s-2", true).await.unwrap());
        assert!(!o.owns(iss, "", "alice", "s-1", true).await.unwrap());
    }
}
