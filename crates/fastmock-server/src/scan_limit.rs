//! Turns for reading and matching many stored entries: a total, and a share of it for each space and each
//! caller, so that searches of one of them do not hold up the others.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use fastmock_core::SpaceFilter;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::admin::{ApiError, ApiResult};
use crate::auth::Principal;

/// How long a scan waits for its turn.
const QUEUE_WAIT: Duration = Duration::from_secs(5);
const MAX_KEYS: usize = 1024;

/// A bound of concurrent scans of a replica, and the share one space or caller may take.
pub struct ScanLimiter {
    total: Arc<Semaphore>,
    share: usize,
    keys: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// Held while a scan reads and matches stored entries.
pub struct ScanPermit {
    _own: Vec<OwnedSemaphorePermit>,
    _total: OwnedSemaphorePermit,
}

/// Who a scan counts against: the caller, and the space when it reads only one. In this order, so that
/// scans waiting for both never wait for each other.
fn keys(p: &Principal, spaces: &SpaceFilter) -> Vec<String> {
    let caller = match p.token_id {
        Some(id) => format!("caller:{id}"),
        None => format!("caller:{}:{}", p.kind.as_str(), p.name),
    };
    match spaces {
        SpaceFilter::In(l) if l.len() == 1 => vec![caller, format!("space:{}", l[0])],
        _ => vec![caller],
    }
}

impl ScanLimiter {
    pub fn new(total: usize, share: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(total.max(1))),
            share: share.max(1),
            keys: Mutex::default(),
        }
    }

    /// A limiter in which nobody holds more than half of the total.
    pub fn shared(total: usize) -> Self {
        Self::new(total, total / 2)
    }

    /// Waits for a turn of a caller that reads `spaces`; 503 with `what` when none came in time.
    pub async fn turn(
        &self,
        p: &Principal,
        spaces: &SpaceFilter,
        what: &str,
    ) -> ApiResult<ScanPermit> {
        self.acquire(keys(p, spaces), QUEUE_WAIT)
            .await
            .ok_or_else(|| {
                ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("too many {what}; retry in a moment"),
                )
            })
    }

    fn own(&self, key: String) -> Arc<Semaphore> {
        let mut m = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= MAX_KEYS {
            m.retain(|_, s| Arc::strong_count(s) > 1);
        }
        m.entry(key)
            .or_insert_with(|| Arc::new(Semaphore::new(self.share)))
            .clone()
    }

    async fn acquire(&self, keys: Vec<String>, wait: Duration) -> Option<ScanPermit> {
        let own: Vec<_> = keys.into_iter().map(|k| self.own(k)).collect();
        tokio::time::timeout(wait, async {
            // The own ones first: who waits for them is not in the line for the others.
            let mut held = Vec::with_capacity(own.len());
            for s in own {
                held.push(s.acquire_owned().await.ok()?);
            }
            Some(ScanPermit {
                _own: held,
                _total: self.total.clone().acquire_owned().await.ok()?,
            })
        })
        .await
        .ok()?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(caller: &str, space: Option<&str>) -> Vec<String> {
        let mut v = vec![format!("caller:{caller}")];
        v.extend(space.map(|s| format!("space:{s}")));
        v
    }

    #[tokio::test]
    async fn a_space_and_a_caller_get_a_share_of_the_turns() {
        let l = ScanLimiter::shared(4);
        let wait = Duration::from_millis(50);
        let a1 = l.acquire(by("x", Some("a")), wait).await.unwrap();
        let _a2 = l.acquire(by("y", Some("a")), wait).await.unwrap();
        assert!(l.acquire(by("z", Some("a")), wait).await.is_none(), "space");
        let _x2 = l.acquire(by("x", Some("b")), wait).await.unwrap();
        assert!(l.acquire(by("x", None), wait).await.is_none(), "caller");
        let _c = l.acquire(by("c", Some("c")), wait).await.unwrap();
        assert!(l.acquire(by("d", None), wait).await.is_none(), "total");
        drop(a1);
        assert!(l.acquire(by("d", None), wait).await.is_some());
    }

    #[tokio::test]
    async fn one_turn_is_always_given() {
        let l = ScanLimiter::shared(1);
        assert!(l.acquire(by("x", None), Duration::ZERO).await.is_some());
    }
}
