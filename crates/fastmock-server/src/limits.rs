//! What the process may hold for its clients: how its memory is divided, and the connection limits of
//! the listeners.
//!
//! The defaults follow the memory limit of the container ([`memory_limit`]), so that the parts together
//! with the process itself stay below it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastmock_core::budget::{Budget, BudgetLimits, address_key};
use ipnet::IpNet;

const MIB: usize = 1024 * 1024;
/// Assumed without a memory limit.
const NO_LIMIT: usize = 1024 * MIB;
/// Copies of a request body while the request is handled.
pub const BODY_COPIES: usize = 3;
/// What a request or call holds besides its headers and body.
pub const REQUEST_BYTES: usize = 4 * 1024;

/// Memory per allowed connection: an idle one holds about a third of it.
const CONNECTION_BYTES: usize = 64 * 1024;

/// Parts of the memory of the process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryPlan {
    /// Data of open requests, calls and sessions (`FASTMOCK_MAX_INFLIGHT_BODY_BYTES`).
    pub inflight: usize,
    /// The journal in memory mode (`FASTMOCK_JOURNAL_MAX_BYTES`).
    pub journal: usize,
    /// Journal entries waiting to be written (`FASTMOCK_JOURNAL_QUEUE_BYTES`).
    pub journal_queue: usize,
    /// Mail of all areas in memory mode (`FASTMOCK_MAIL_MEMORY_BYTES`).
    pub mail: usize,
    /// Captured messages in memory mode (`FASTMOCK_CAPTURE_MAX_BYTES`).
    pub capture: usize,
    /// Response files kept for reuse.
    pub files: usize,
    /// Connections of the mock listener (`FASTMOCK_MAX_CONNECTIONS`).
    pub connections: usize,
}

impl MemoryPlan {
    /// The plan for a memory limit of `bytes`: seven tenths of it in all.
    pub fn new(bytes: usize) -> Self {
        let part = |n: usize, least: usize| (bytes / 32 * n).max(least * MIB);
        Self {
            inflight: part(8, 16).min(1024 * MIB),
            journal: part(4, 8).min(1024 * MIB),
            journal_queue: part(1, 4).min(64 * MIB),
            mail: part(5, 16).min(1024 * MIB),
            capture: part(3, 8).min(1024 * MIB),
            files: part(2, 4).min(64 * MIB),
            connections: (bytes / CONNECTION_BYTES).clamp(1024, 65_536),
        }
    }

    /// The plan for the memory limit of this process, `configured` or that of the container.
    pub fn detect(configured: Option<usize>) -> Self {
        Self::new(configured.or_else(memory_limit).unwrap_or(NO_LIMIT))
    }
}

/// The memory limit of the container (cgroup v2, then v1), if there is one.
pub fn memory_limit() -> Option<usize> {
    [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .iter()
    .find_map(|p| parse_limit(&std::fs::read_to_string(p).ok()?))
}

fn parse_limit(text: &str) -> Option<usize> {
    let n: u64 = text.trim().parse().ok()?;
    // cgroup v1 writes a number close to 2^63 for "no limit".
    (n < 1 << 50).then(|| usize::try_from(n).ok()).flatten()
}

/// Limits of connections and of the data they make the process hold.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// `FASTMOCK_MAX_CONNECTIONS` and `FASTMOCK_MAX_CONNECTIONS_PER_IP`, the mock listener.
    pub connections: usize,
    pub connections_per_ip: usize,
    /// `FASTMOCK_ADMIN_MAX_CONNECTIONS` and `FASTMOCK_ADMIN_MAX_CONNECTIONS_PER_IP`.
    pub admin_connections: usize,
    pub admin_connections_per_ip: usize,
    /// `FASTMOCK_MAX_HEADER_BYTES`: request line and headers of an HTTP/1.1 request.
    pub header_bytes: usize,
    /// `FASTMOCK_PROXY_CIDRS`: proxies and load balancers in front; the limits per client address do
    /// not apply to connections from them.
    pub proxy_cidrs: Vec<IpNet>,
    /// `FASTMOCK_JOURNAL_MAX_BYTES`; `0` is no limit (PostgreSQL only).
    pub journal_bytes: u64,
    /// `FASTMOCK_JOURNAL_QUEUE_BYTES`.
    pub journal_queue_bytes: usize,
    /// `FASTMOCK_MAIL_MEMORY_BYTES`.
    pub mail_memory_bytes: usize,
    /// Response files kept for reuse.
    pub file_cache_bytes: usize,
}

/// Default of `FASTMOCK_JOURNAL_MAX_BYTES` with PostgreSQL.
pub const JOURNAL_DATABASE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

impl Limits {
    pub fn new(plan: &MemoryPlan, memory_mode: bool) -> Self {
        Self {
            connections: plan.connections,
            connections_per_ip: plan.connections / 2,
            admin_connections: 1024,
            admin_connections_per_ip: 256,
            header_bytes: 64 * 1024,
            proxy_cidrs: vec![],
            journal_bytes: if memory_mode {
                plan.journal as u64
            } else {
                JOURNAL_DATABASE_BYTES
            },
            journal_queue_bytes: plan.journal_queue,
            mail_memory_bytes: plan.mail,
            file_cache_bytes: plan.files,
        }
    }

    pub fn validate(&self, memory_mode: bool) -> anyhow::Result<()> {
        for (name, all, one) in [
            (
                "FASTMOCK_MAX_CONNECTIONS",
                self.connections,
                self.connections_per_ip,
            ),
            (
                "FASTMOCK_ADMIN_MAX_CONNECTIONS",
                self.admin_connections,
                self.admin_connections_per_ip,
            ),
        ] {
            anyhow::ensure!(
                all > 0 && one > 0,
                "{name} and {name}_PER_IP must be greater than zero"
            );
        }
        anyhow::ensure!(
            (8192..=1024 * 1024).contains(&self.header_bytes),
            "FASTMOCK_MAX_HEADER_BYTES must be between 8192 and 1048576"
        );
        anyhow::ensure!(
            self.journal_queue_bytes >= MIB,
            "FASTMOCK_JOURNAL_QUEUE_BYTES must be at least 1048576"
        );
        anyhow::ensure!(
            self.journal_bytes >= MIB as u64 || (self.journal_bytes == 0 && !memory_mode),
            "FASTMOCK_JOURNAL_MAX_BYTES must be at least 1048576 (or 0 for no limit, with PostgreSQL)"
        );
        anyhow::ensure!(
            self.mail_memory_bytes >= MIB,
            "FASTMOCK_MAIL_MEMORY_BYTES must be at least 1048576"
        );
        Ok(())
    }

    /// Whether the limits per client address apply to `ip`.
    pub fn per_address(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        !self.proxy_cidrs.iter().any(|n| n.contains(&ip))
    }
}

/// The in-flight budget of a server.
pub fn budget(total: usize, max_body: usize, max_message: Option<usize>) -> Budget {
    let largest = max_body.saturating_mul(BODY_COPIES) + REQUEST_BYTES;
    let largest = largest.max(max_message.unwrap_or(0).saturating_mul(BODY_COPIES));
    let l = BudgetLimits::new(total, largest);
    Budget::new(match max_message {
        Some(_) => l,
        None => l.single_lane(),
    })
}

/// Why a connection was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Global,
    PerIp,
}

/// Open connections (or sessions), in total and per client address.
pub struct ConnectionLimits {
    gauge: &'static str,
    listener: &'static str,
    max: usize,
    max_per_ip: usize,
    exempt: Vec<IpNet>,
    state: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// A held connection slot; dropping it frees the slot.
pub struct ConnectionSlot {
    limits: Arc<ConnectionLimits>,
    key: Option<IpAddr>,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let l = &self.limits;
        let mut s = l.state.lock().unwrap_or_else(|e| e.into_inner());
        s.0 = s.0.saturating_sub(1);
        if let Some(key) = self.key
            && let Some(n) = s.1.get_mut(&key)
        {
            *n -= 1;
            if *n == 0 {
                s.1.remove(&key);
            }
        }
        l.report(s.0);
    }
}

impl ConnectionLimits {
    /// `gauge` shows the open connections; `listener` is its label, or empty for none. Clients in
    /// `exempt` count only in total.
    pub fn new(
        gauge: &'static str,
        listener: &'static str,
        max: usize,
        max_per_ip: usize,
        exempt: Vec<IpNet>,
    ) -> Arc<Self> {
        Arc::new(Self {
            gauge,
            listener,
            max,
            max_per_ip,
            exempt,
            state: Mutex::new((0, HashMap::new())),
        })
    }

    fn report(&self, open: usize) {
        match self.listener {
            "" => metrics::gauge!(self.gauge).set(open as f64),
            l => metrics::gauge!(self.gauge, "listener" => l).set(open as f64),
        }
    }

    pub fn acquire(self: &Arc<Self>, ip: IpAddr) -> Result<ConnectionSlot, Refused> {
        let ip = ip.to_canonical();
        self.acquire_for((!self.exempt.iter().any(|n| n.contains(&ip))).then_some(ip))
    }

    /// A slot for a client address; `None` counts only in total.
    pub fn acquire_for(self: &Arc<Self>, ip: Option<IpAddr>) -> Result<ConnectionSlot, Refused> {
        let key = ip.map(address_key);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.0 >= self.max {
            return Err(Refused::Global);
        }
        if let Some(key) = key {
            let open = s.1.get(&key).copied().unwrap_or(0);
            if open >= self.max_per_ip {
                return Err(Refused::PerIp);
            }
            s.1.insert(key, open + 1);
        }
        s.0 += 1;
        self.report(s.0);
        Ok(ConnectionSlot {
            limits: self.clone(),
            key,
        })
    }

    /// Open connections.
    pub fn open(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Bytes of journal entries waiting to be written.
#[derive(Debug)]
pub struct QueueBytes {
    used: std::sync::atomic::AtomicUsize,
    max: usize,
}

impl QueueBytes {
    pub fn new(max: usize) -> Self {
        Self {
            used: Default::default(),
            max,
        }
    }

    pub fn take(&self, n: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.used
            .try_update(Relaxed, Relaxed, |u| {
                u.checked_add(n).filter(|s| *s <= self.max)
            })
            .is_ok()
    }

    pub fn give(&self, n: usize) {
        self.used.fetch_sub(n, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Longest time a refused connection stays open so that the client can read the refusal.
pub const REFUSAL_LINGER: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plan_fits_the_memory_limit() {
        for mib in [256, 512, 1024, 4096, 65536] {
            let p = MemoryPlan::new(mib * MIB);
            let all = p.inflight + p.journal + p.journal_queue + p.mail + p.capture + p.files;
            assert!(all <= mib * MIB * 3 / 4, "{mib}: {p:?}");
        }
        let p = MemoryPlan::new(512 * MIB);
        assert_eq!((p.inflight, p.journal), (128 * MIB, 64 * MIB));
        assert_eq!(MemoryPlan::new(NO_LIMIT).inflight, 256 * MIB);
    }

    #[test]
    fn memory_limits_are_read() {
        assert_eq!(parse_limit("536870912\n"), Some(512 * MIB));
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("9223372036854771712\n"), None);
    }

    #[test]
    fn one_address_gets_only_its_connections() {
        let l = ConnectionLimits::new("g", "", 4, 2, vec!["203.0.113.0/24".parse().unwrap()]);
        let one: IpAddr = "198.51.100.7".parse().unwrap();
        let held: Vec<_> = (0..2).map(|_| l.acquire(one).ok().unwrap()).collect();
        assert_eq!(l.acquire(one).err(), Some(Refused::PerIp));
        let proxy: IpAddr = "203.0.113.9".parse().unwrap();
        let mut more = vec![
            l.acquire(proxy).ok().unwrap(),
            l.acquire(proxy).ok().unwrap(),
        ];
        assert_eq!(l.acquire(proxy).err(), Some(Refused::Global));
        assert_eq!(l.open(), 4);
        more.pop();
        drop(held);
        assert_eq!(l.open(), 1);
        assert!(l.acquire(one).is_ok());
    }
}
