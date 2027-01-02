//! Login protection shared by SMTP AUTH, IMAP and POP3. Failed logins are counted per user and client
//! address, and with a higher limit per address and per user ([`LoginFailures`]); while one of them is
//! blocked, passwords are refused unchecked. The higher limits do not apply to a user from an address
//! the user has logged in from, so others cannot lock the user out there. Managed tokens are always
//! checked: they cannot be guessed. Password hashing (PBKDF2) runs at most [`MAX_CONCURRENT_HASHES`] at a time per mail
//! service (one per server process).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastmock_core::budget::address_key;
use fastmock_core::mail::{LoginFailures, MemoryLoginFailures, ThrottlePolicy};
use tokio::sync::Semaphore;

/// Password hashes computed at the same time.
pub const MAX_CONCURRENT_HASHES: usize = 2;

/// Failures of a whole address, or of a whole user, are limited this many times higher than those of one
/// user from one address.
const WIDE: u32 = 10;
/// How long, and for how many pairs of address and user, a successful login is remembered.
const KNOWN_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_KNOWN: usize = 10_000;

/// Whether many clients come from this address (a proxy or a load balancer).
pub type SharedAddress = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Failed-login counters with their policy, and the password-hashing limit.
#[derive(Clone)]
pub struct AuthGuard {
    failures: Arc<dyn LoginFailures>,
    policy: ThrottlePolicy,
    hashing: Arc<Semaphore>,
    shared: Option<SharedAddress>,
    /// Users that logged in from an address, and when.
    known: Arc<Mutex<HashMap<(IpAddr, String), Instant>>>,
}

impl AuthGuard {
    /// Counters in this process.
    pub fn memory(policy: ThrottlePolicy) -> Self {
        Self::new(Arc::new(MemoryLoginFailures::new()), policy)
    }

    pub fn new(failures: Arc<dyn LoginFailures>, policy: ThrottlePolicy) -> Self {
        Self {
            failures,
            policy,
            hashing: Arc::new(Semaphore::new(MAX_CONCURRENT_HASHES)),
            shared: None,
            known: Default::default(),
        }
    }

    /// The same hashing limit with other counters.
    pub fn with_failures(&self, failures: Arc<dyn LoginFailures>) -> Self {
        Self {
            failures,
            ..self.clone()
        }
    }

    /// Names the addresses that many clients share.
    pub fn with_shared_addresses(mut self, shared: SharedAddress) -> Self {
        self.shared = Some(shared);
        self
    }

    /// Runs a password hash (or another CPU-heavy credential check) on the blocking pool, at most
    /// [`MAX_CONCURRENT_HASHES`] at a time.
    pub async fn hash<T, F>(&self, f: F) -> Option<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let _permit = self.hashing.acquire().await.ok()?;
        tokio::task::spawn_blocking(f).await.ok()
    }

    pub fn policy(&self) -> &ThrottlePolicy {
        &self.policy
    }

    fn user_key(user: &str) -> String {
        user.trim().to_lowercase().chars().take(320).collect()
    }

    /// Whether many clients share the address.
    pub fn is_shared(&self, ip: IpAddr) -> bool {
        self.shared.as_ref().is_some_and(|f| f(ip))
    }

    fn known(&self, ip: IpAddr, user: &str) -> bool {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        known
            .get(&(ip, user.to_string()))
            .is_some_and(|t| t.elapsed() < KNOWN_FOR)
    }

    /// Whether passwords of this user from this client address are refused now: after
    /// [`ThrottlePolicy::limit`] failures of the pair, or after many failures of the address or the user
    /// in all, unless the user has logged in from this address before.
    pub async fn blocked(&self, ip: IpAddr, user: &str) -> bool {
        if self.policy.limit == 0 {
            return false;
        }
        let shared = self.is_shared(ip);
        let (ip, user) = (address_key(ip), Self::user_key(user));
        let mut blocked = self.failures.blocked(&format!("pair:{ip}|{user}")).await;
        if !blocked && !self.known(ip, &user) {
            blocked = self.failures.blocked(&format!("user:{user}")).await
                || (!shared && self.failures.blocked(&format!("ip:{ip}")).await);
        }
        if blocked {
            metrics::counter!("fastmock_mail_rejected_total", "reason" => "login_throttled")
                .increment(1);
        }
        blocked
    }

    /// Counts a failed login. Not called for logins that were refused unchecked.
    pub async fn failed(&self, ip: IpAddr, user: &str) {
        if self.policy.limit == 0 {
            return;
        }
        let shared = self.is_shared(ip);
        let (ip, user) = (address_key(ip), Self::user_key(user));
        let pair = format!("pair:{ip}|{user}");
        self.failures.failed(&pair, &self.policy).await;
        let wide = ThrottlePolicy {
            limit: self.policy.limit.saturating_mul(WIDE),
            ..self.policy
        };
        self.failures.failed(&format!("user:{user}"), &wide).await;
        if !shared {
            self.failures.failed(&format!("ip:{ip}"), &wide).await;
        }
    }

    /// Remembers a successful login and forgets the failures of this user from this address.
    pub async fn succeeded(&self, ip: IpAddr, user: &str) {
        if self.policy.limit == 0 {
            return;
        }
        let (ip, user) = (address_key(ip), Self::user_key(user));
        self.failures.clear(&format!("pair:{ip}|{user}")).await;
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if known.len() >= MAX_KNOWN {
            known.retain(|_, t| t.elapsed() < KNOWN_FOR);
            if known.len() >= MAX_KNOWN
                && let Some(oldest) = known
                    .iter()
                    .min_by_key(|(_, t)| **t)
                    .map(|(k, _)| k.clone())
            {
                known.remove(&oldest);
            }
        }
        known.insert((ip, user), Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(limit: u32) -> AuthGuard {
        AuthGuard::memory(ThrottlePolicy {
            limit,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_block_covers_one_user_from_one_address() {
        let g = guard(2);
        let ip: IpAddr = "198.51.100.7".parse().unwrap();
        let other: IpAddr = "198.51.100.8".parse().unwrap();
        g.failed(ip, "a@example.test").await;
        assert!(!g.blocked(ip, "a@example.test").await);
        g.failed(ip, "A@Example.test").await;
        assert!(g.blocked(ip, "a@example.test").await);
        assert!(!g.blocked(ip, "b@example.test").await, "another user");
        assert!(!g.blocked(other, "a@example.test").await, "another address");
        g.succeeded(ip, "a@example.test").await;
        assert!(!g.blocked(ip, "a@example.test").await);
    }

    #[tokio::test]
    async fn many_failures_block_an_address_and_a_user_but_not_known_pairs() {
        let g = guard(2);
        let ip: IpAddr = "198.51.100.7".parse().unwrap();
        let home: IpAddr = "203.0.113.5".parse().unwrap();
        g.succeeded(home, "a@example.test").await;
        g.succeeded(ip, "old@example.test").await;
        for i in 0..20 {
            g.failed(ip, &format!("u{i}@example.test")).await;
        }
        assert!(g.blocked(ip, "new@example.test").await);
        assert!(!g.blocked(ip, "old@example.test").await);
        for i in 0..20 {
            let from = IpAddr::from([192, 0, 2, i]);
            g.failed(from, "a@example.test").await;
        }
        let other: IpAddr = "192.0.2.200".parse().unwrap();
        assert!(g.blocked(other, "a@example.test").await);
        assert!(!g.blocked(home, "a@example.test").await);
    }

    #[tokio::test]
    async fn a_shared_address_is_never_blocked_as_a_whole() {
        let proxy: IpAddr = "203.0.113.9".parse().unwrap();
        let g = guard(2).with_shared_addresses(Arc::new(move |ip| ip == proxy));
        for i in 0..50 {
            g.failed(proxy, &format!("u{i}@example.test")).await;
        }
        assert!(!g.blocked(proxy, "new@example.test").await);
    }

    #[tokio::test]
    async fn hashing_is_limited() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let g = AuthGuard::memory(ThrottlePolicy::default());
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = vec![];
        for _ in 0..8 {
            let (r, p) = (running.clone(), peak.clone());
            let g = g.clone();
            tasks.push(tokio::spawn(async move {
                g.hash(move || {
                    let n = r.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    r.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_HASHES);
    }
}
