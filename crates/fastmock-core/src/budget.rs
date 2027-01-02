//! The byte budget of the whole process for data that clients make it hold while requests, calls and
//! sessions are open: HTTP bodies and headers, gRPC and WebSocket messages, mail while it arrives or is
//! sent, and answers rendered for one client.
//!
//! Every reservation counts against the client address, its [`Lane`] and the process, so one address or
//! one protocol uses up only its own share. [`Client::hold`] waits a limited time for room,
//! [`Client::try_hold`] does not wait. Without contention a reservation is a few atomic operations.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

/// Reservations that may wait for room at the same time; further ones are refused at once.
const MAX_WAITING: usize = 64;
/// Longest pause between two tries of a waiting reservation.
const RETRY: Duration = Duration::from_millis(100);

/// The protocols that share the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    /// HTTP, gRPC and WebSocket.
    Http,
    /// SMTP, IMAP and POP3.
    Mail,
}

/// How much is held and how it is shared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetLimits {
    /// Bytes of the whole process.
    pub total: usize,
    /// Bytes of one client address.
    pub per_address: usize,
    /// Bytes of one lane.
    pub per_lane: usize,
    /// Longest wait for room.
    pub wait: Duration,
}

impl BudgetLimits {
    /// Half of `total` for an address and three quarters for a lane, and always enough for one
    /// reservation of `largest` bytes.
    pub fn new(total: usize, largest: usize) -> Self {
        let total = total.max(1);
        Self {
            total,
            per_address: (total / 2).max(largest.min(total)),
            per_lane: (total / 4 * 3).max(largest.min(total)),
            wait: Duration::from_secs(10),
        }
    }

    /// One lane only: it may use the whole budget.
    pub fn single_lane(mut self) -> Self {
        self.per_lane = self.total;
        self
    }
}

/// No room in the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("server busy: too much data in flight")]
pub struct Busy;

/// The key an address is counted under: IPv4-mapped addresses as IPv4, other IPv6 addresses by /64.
pub fn address_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// A client that holds no more than this may use the reserve.
const SMALL_CLIENT: usize = 64 * 1024;

#[derive(Debug)]
struct Counter {
    used: AtomicUsize,
    max: usize,
}

impl Counter {
    fn new(max: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            max,
        }
    }

    /// Adds `n` when the sum stays below the maximum less `reserve`.
    fn take(&self, n: usize, reserve: usize) -> bool {
        self.used
            .try_update(SeqCst, SeqCst, |used| {
                used.checked_add(n).filter(|sum| *sum <= self.max - reserve)
            })
            .is_ok()
    }

    fn give(&self, n: usize) {
        self.used.fetch_sub(n, SeqCst);
    }
}

#[derive(Debug)]
struct Inner {
    limits: BudgetLimits,
    /// Room that only clients holding little may use, so that they go on while others fill the rest.
    reserve: usize,
    total: Counter,
    lanes: [Counter; 2],
    waiting: AtomicUsize,
    freed: Notify,
}

impl Inner {
    fn wake(&self) {
        if self.waiting.load(SeqCst) > 0 {
            self.freed.notify_waiters();
        }
    }
}

#[derive(Debug)]
struct Share {
    budget: Arc<Inner>,
    lane: Lane,
    used: Counter,
}

/// Who a reservation is counted for.
#[derive(Clone, Debug)]
pub struct Client(Arc<Share>);

#[derive(Debug, Default)]
struct Shares {
    map: HashMap<(Lane, IpAddr), Weak<Share>>,
    sweep_at: usize,
}

/// The budget of a process; clones share it.
#[derive(Clone, Debug)]
pub struct Budget(Arc<Parts>);

#[derive(Debug)]
struct Parts {
    inner: Arc<Inner>,
    shares: Mutex<Shares>,
    unnamed: [Client; 2],
}

impl Budget {
    pub fn new(limits: BudgetLimits) -> Self {
        let inner = Arc::new(Inner {
            total: Counter::new(limits.total),
            lanes: [Counter::new(limits.per_lane), Counter::new(limits.per_lane)],
            waiting: AtomicUsize::new(0),
            freed: Notify::new(),
            // A client may still get all that it is allowed.
            reserve: (limits.total / 16)
                .min(limits.per_lane - limits.per_address.min(limits.per_lane)),
            limits,
        });
        let unnamed = [Lane::Http, Lane::Mail].map(|lane| {
            Client(Arc::new(Share {
                budget: inner.clone(),
                lane,
                used: Counter::new(inner.limits.per_lane),
            }))
        });
        Self(Arc::new(Parts {
            inner,
            shares: Mutex::default(),
            unnamed,
        }))
    }

    pub fn limits(&self) -> &BudgetLimits {
        &self.0.inner.limits
    }

    /// Bytes held now.
    pub fn held(&self) -> usize {
        self.0.inner.total.used.load(SeqCst)
    }

    /// Reservations counted only against the lane and the process.
    pub fn unnamed(&self, lane: Lane) -> &Client {
        &self.0.unnamed[lane as usize]
    }

    /// The share of a client address. It lives as long as somebody keeps it or holds a part of it.
    pub fn client(&self, lane: Lane, ip: IpAddr) -> Client {
        let key = (lane, address_key(ip));
        let mut s = self.0.shares.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = s.map.get(&key).and_then(Weak::upgrade) {
            return Client(c);
        }
        if s.map.len() >= s.sweep_at {
            s.map.retain(|_, w| w.strong_count() > 0);
            s.sweep_at = 64 + 2 * s.map.len();
        }
        let share = Arc::new(Share {
            budget: self.0.inner.clone(),
            lane,
            used: Counter::new(self.0.inner.limits.per_address),
        });
        s.map.insert(key, Arc::downgrade(&share));
        Client(share)
    }
}

impl Client {
    /// The most this client may hold.
    pub fn most(&self) -> usize {
        self.0.used.max.min(self.0.budget.limits.per_lane)
    }

    fn take(&self, n: usize) -> bool {
        let s = &*self.0;
        if !s.used.take(n, 0) {
            return false;
        }
        let reserve = if s.used.used.load(SeqCst) > SMALL_CLIENT {
            s.budget.reserve
        } else {
            0
        };
        let lane = &s.budget.lanes[s.lane as usize];
        if !lane.take(n, reserve) {
            s.used.give(n);
            return false;
        }
        if !s.budget.total.take(n, reserve) {
            lane.give(n);
            s.used.give(n);
            return false;
        }
        true
    }

    fn give(&self, n: usize) {
        if n == 0 {
            return;
        }
        let s = &*self.0;
        s.used.give(n);
        s.budget.lanes[s.lane as usize].give(n);
        s.budget.total.give(n);
        s.budget.wake();
    }

    async fn wait_for(&self, n: usize) -> Result<(), Busy> {
        if self.take(n) {
            return Ok(());
        }
        if n > self.most() {
            return Err(Busy);
        }
        struct Turn<'a>(&'a AtomicUsize);
        impl Drop for Turn<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, SeqCst);
            }
        }
        let b = &*self.0.budget;
        let before = b.waiting.fetch_add(1, SeqCst);
        let _turn = Turn(&b.waiting);
        if before >= MAX_WAITING {
            return Err(Busy);
        }
        let deadline = Instant::now() + b.limits.wait;
        loop {
            let freed = b.freed.notified();
            tokio::pin!(freed);
            // Registered before the next try, so that room made in between is not missed.
            freed.as_mut().enable();
            if self.take(n) {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Busy);
            }
            // A try can also fail for the moment another one takes its share back.
            let _ = tokio::time::timeout_at(deadline.min(now + RETRY), freed).await;
        }
    }

    /// Reserves `bytes` at once or not at all.
    pub fn try_hold(&self, bytes: usize) -> Result<Hold, Busy> {
        self.take(bytes)
            .then(|| Hold {
                client: self.clone(),
                bytes,
            })
            .ok_or(Busy)
    }

    /// Reserves `bytes`, waiting at most [`BudgetLimits::wait`] for room.
    pub async fn hold(&self, bytes: usize) -> Result<Hold, Busy> {
        self.wait_for(bytes).await?;
        Ok(Hold {
            client: self.clone(),
            bytes,
        })
    }

    /// An empty reservation that can grow.
    pub fn nothing(&self) -> Hold {
        Hold {
            client: self.clone(),
            bytes: 0,
        }
    }
}

/// Reserved bytes; dropping it gives them back.
#[derive(Debug)]
pub struct Hold {
    client: Client,
    bytes: usize,
}

impl Hold {
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Makes the reservation exactly `bytes`; growing does not wait. On failure nothing changes.
    pub fn try_set(&mut self, bytes: usize) -> Result<(), Busy> {
        if bytes > self.bytes {
            if !self.client.take(bytes - self.bytes) {
                return Err(Busy);
            }
        } else {
            self.client.give(self.bytes - bytes);
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Makes the reservation exactly `bytes`, waiting as [`Hold::grow`] does.
    pub async fn set(&mut self, bytes: usize) -> Result<(), Busy> {
        if bytes > self.bytes {
            self.grow(bytes).await
        } else {
            self.try_set(bytes)
        }
    }

    /// Makes the reservation at least `bytes`, waiting at most [`BudgetLimits::wait`] for room.
    pub async fn grow(&mut self, bytes: usize) -> Result<(), Busy> {
        if bytes > self.bytes {
            self.client.wait_for(bytes - self.bytes).await?;
            self.bytes = bytes;
        }
        Ok(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.client.give(self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 7));
    const TWO: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 8));

    fn budget(wait_ms: u64) -> Budget {
        Budget::new(BudgetLimits {
            wait: Duration::from_millis(wait_ms),
            ..BudgetLimits::new(1000, 100)
        })
    }

    #[test]
    fn shares_always_fit_the_largest_reservation() {
        let l = BudgetLimits::new(1000, 100);
        assert_eq!((l.per_address, l.per_lane), (500, 750));
        let l = BudgetLimits::new(1000, 900);
        assert_eq!((l.per_address, l.per_lane), (900, 900));
        assert_eq!(BudgetLimits::new(1000, 5000).per_address, 1000);
    }

    #[tokio::test]
    async fn an_address_or_a_lane_uses_up_only_its_share() {
        let b = budget(20);
        let (one, two) = (b.client(Lane::Http, ONE), b.client(Lane::Http, TWO));
        let held = one.try_hold(500).unwrap();
        assert_eq!(one.hold(1).await.unwrap_err(), Busy);
        assert_eq!(b.client(Lane::Http, ONE).try_hold(1).unwrap_err(), Busy);
        let held2 = two.hold(250).await.unwrap();
        assert_eq!(two.try_hold(1).unwrap_err(), Busy, "the lane is full");
        let mail = b.client(Lane::Mail, ONE).try_hold(250).unwrap();
        assert_eq!(b.held(), 1000);
        drop((held, held2, mail));
        assert_eq!(b.held(), 0);
        assert!(one.try_hold(500).is_ok());
    }

    #[tokio::test]
    async fn clients_that_hold_little_keep_some_room() {
        const KIB: usize = 1024;
        let b = Budget::new(BudgetLimits {
            wait: Duration::from_millis(20),
            ..BudgetLimits::new(16 * 1024 * KIB, 1024 * KIB)
        });
        let big: Vec<Hold> = [1, 2, 3, 4]
            .iter()
            .filter_map(|n| {
                let ip = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, *n));
                let c = b.client(Lane::Http, ip);
                let mut h = c.nothing();
                while h.try_set(h.bytes() + 128 * KIB).is_ok() {}
                (h.bytes() > 0).then_some(h)
            })
            .collect();
        assert_eq!(big.iter().map(Hold::bytes).sum::<usize>(), 11 * 1024 * KIB);
        let small = b.client(Lane::Http, ONE);
        assert!(small.try_hold(32 * KIB).is_ok());
        assert!(small.try_hold(128 * KIB).is_err());
    }

    #[tokio::test]
    async fn a_waiter_gets_what_is_given_back() {
        let b = budget(5000);
        let c = b.client(Lane::Http, ONE);
        let mut held = c.hold(500).await.unwrap();
        let waiting = tokio::spawn({
            let c = c.clone();
            async move { c.hold(300).await.map(|h| h.bytes()) }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        held.try_set(400).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        drop(held);
        assert_eq!(waiting.await.unwrap(), Ok(300));
        assert_eq!(b.held(), 0);
    }

    #[tokio::test]
    async fn waiters_are_limited() {
        let b = budget(300);
        let c = b.client(Lane::Http, ONE);
        let _held = c.hold(500).await.unwrap();
        let waiting: Vec<_> = (0..MAX_WAITING)
            .map(|_| {
                let c = c.clone();
                tokio::spawn(async move { c.hold(1).await.is_err() })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let at = std::time::Instant::now();
        assert_eq!(c.hold(1).await.unwrap_err(), Busy);
        assert!(at.elapsed() < Duration::from_millis(100));
        for w in waiting {
            assert!(w.await.unwrap());
        }
    }

    #[test]
    fn shares_of_gone_clients_are_dropped() {
        let b = budget(1);
        for i in 0..1000u32 {
            b.client(Lane::Http, IpAddr::from(i.to_be_bytes()))
                .try_hold(5)
                .unwrap();
        }
        assert!(b.0.shares.lock().unwrap().map.len() <= 66);
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        assert_eq!(address_key(a), address_key(same));
        assert_eq!(address_key("::ffff:198.51.100.7".parse().unwrap()), ONE);
    }
}
