use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::model::{
    AuditEvent, CallbackFilter, CallbackJob, CallbackStatus, JournalEntry, JournalFilter,
    SpaceFilter, Stub,
};
use crate::storage::*;

#[derive(Default)]
pub struct MemoryStubs {
    stubs: Mutex<Vec<Stub>>,
    revision: AtomicI64,
}

#[async_trait]
impl StubStore for MemoryStubs {
    async fn list(&self) -> StoreResult<Vec<Stub>> {
        let mut v = self.stubs.lock().await.clone();
        v.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(v)
    }

    async fn get(&self, id: Uuid) -> StoreResult<Option<Stub>> {
        Ok(self.stubs.lock().await.iter().find(|s| s.id == id).cloned())
    }

    async fn upsert(&self, stub: &Stub) -> StoreResult<()> {
        let mut s = stub.clone();
        s.updated_at = Some(Utc::now());
        let mut stubs = self.stubs.lock().await;
        stubs.retain(|x| x.id != s.id);
        stubs.push(s);
        self.revision.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn insert(&self, stub: &Stub) -> StoreResult<bool> {
        let mut stubs = self.stubs.lock().await;
        if stubs.iter().any(|x| x.id == stub.id) {
            return Ok(false);
        }
        let mut s = stub.clone();
        s.updated_at = Some(Utc::now());
        stubs.push(s);
        self.revision.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    async fn delete(&self, id: Uuid) -> StoreResult<bool> {
        let mut stubs = self.stubs.lock().await;
        let before = stubs.len();
        stubs.retain(|x| x.id != id);
        let removed = stubs.len() != before;
        if removed {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(removed)
    }

    async fn delete_by_tag(&self, tag: &str, spaces: &SpaceFilter) -> StoreResult<u64> {
        let mut stubs = self.stubs.lock().await;
        let before = stubs.len();
        stubs.retain(|x| !(x.tags.iter().any(|t| t == tag) && spaces.matches(x.space.as_deref())));
        let n = (before - stubs.len()) as u64;
        if n > 0 {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(n)
    }

    async fn replace_tag(
        &self,
        tag: Option<&str>,
        spaces: &SpaceFilter,
        new: &[Stub],
    ) -> StoreResult<u64> {
        let mut stubs = self.stubs.lock().await;
        let before = stubs.len();
        if let Some(t) = tag {
            stubs
                .retain(|x| !(x.tags.iter().any(|y| y == t) && spaces.matches(x.space.as_deref())));
        }
        let removed = (before - stubs.len()) as u64;
        let now = Utc::now();
        for (i, s) in new.iter().enumerate() {
            let mut s = s.clone();
            s.updated_at = Some(now + chrono::Duration::nanoseconds(i as i64));
            stubs.retain(|x| x.id != s.id);
            stubs.push(s);
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        Ok(removed)
    }

    async fn clear(&self, spaces: &SpaceFilter) -> StoreResult<u64> {
        let mut stubs = self.stubs.lock().await;
        let before = stubs.len();
        stubs.retain(|x| !spaces.matches(x.space.as_deref()));
        self.revision.fetch_add(1, Ordering::SeqCst);
        Ok((before - stubs.len()) as u64)
    }

    async fn revision(&self) -> StoreResult<i64> {
        Ok(self.revision.load(Ordering::SeqCst))
    }
}

#[derive(Default)]
struct JournalRing {
    entries: std::collections::VecDeque<JournalEntry>,
    by_trace: std::collections::HashMap<String, std::collections::VecDeque<i64>>,
}

impl JournalRing {
    fn index(&mut self, e: &JournalEntry) {
        if let Some(t) = &e.trace_id {
            self.by_trace.entry(t.clone()).or_default().push_back(e.id);
        }
    }

    fn unindex_oldest(&mut self, e: &JournalEntry) {
        if let Some(t) = &e.trace_id
            && let Some(ids) = self.by_trace.get_mut(t)
        {
            if ids.front() == Some(&e.id) {
                ids.pop_front();
            } else {
                ids.retain(|i| *i != e.id);
            }
            if ids.is_empty() {
                self.by_trace.remove(t);
            }
        }
    }

    fn reindex(&mut self) {
        self.by_trace.clear();
        let entries = std::mem::take(&mut self.entries);
        for e in &entries {
            self.index(e);
        }
        self.entries = entries;
    }

    fn at(&self, id: i64) -> Option<&JournalEntry> {
        let i = self.entries.partition_point(|e| e.id < id);
        self.entries.get(i).filter(|e| e.id == id)
    }

    /// Entries accepted by the filter, newest first. A trace filter reads only the entries of that
    /// trace instead of the whole ring.
    fn matching<'a>(
        &'a self,
        filter: &'a JournalFilter,
    ) -> Box<dyn Iterator<Item = &'a JournalEntry> + 'a> {
        match filter.trace_id.as_deref() {
            Some(t) => {
                let ids = crate::model::normalize_trace_id(t).and_then(|t| self.by_trace.get(&t));
                Box::new(
                    ids.into_iter()
                        .flat_map(|ids| ids.iter().rev())
                        .filter_map(|id| self.at(*id))
                        .filter(|e| filter.accepts(e)),
                )
            }
            None => Box::new(self.entries.iter().rev().filter(|e| filter.accepts(e))),
        }
    }
}

pub struct MemoryJournal {
    ring: Mutex<JournalRing>,
    next: AtomicI64,
    capacity: usize,
}

impl MemoryJournal {
    pub fn new(capacity: usize) -> Self {
        Self {
            ring: Mutex::new(JournalRing::default()),
            next: AtomicI64::new(1),
            capacity: capacity.max(1),
        }
    }
}

#[async_trait]
impl JournalStore for MemoryJournal {
    async fn append(&self, entry: &JournalEntry) -> StoreResult<i64> {
        let mut ring = self.ring.lock().await;
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut e = entry.clone();
        e.id = id;
        ring.index(&e);
        ring.entries.push_back(e);
        while ring.entries.len() > self.capacity {
            if let Some(old) = ring.entries.pop_front() {
                ring.unindex_oldest(&old);
            }
        }
        Ok(id)
    }

    async fn query(&self, filter: &JournalFilter) -> StoreResult<Vec<JournalEntry>> {
        let ring = self.ring.lock().await;
        let limit = filter.limit.unwrap_or(100).clamp(1, 10_000) as usize;
        Ok(ring.matching(filter).take(limit).cloned().collect())
    }

    async fn count(&self, filter: &JournalFilter) -> StoreResult<i64> {
        Ok(self.ring.lock().await.matching(filter).count() as i64)
    }

    async fn clear(&self, spaces: &SpaceFilter) -> StoreResult<u64> {
        let mut ring = self.ring.lock().await;
        let before = ring.entries.len();
        ring.entries.retain(|e| !spaces.matches(e.space.as_deref()));
        let removed = (before - ring.entries.len()) as u64;
        if removed > 0 {
            ring.reindex();
        }
        Ok(removed)
    }

    async fn purge_older_than(&self, at: DateTime<Utc>) -> StoreResult<u64> {
        let mut ring = self.ring.lock().await;
        let before = ring.entries.len();
        ring.entries.retain(|e| e.at >= at);
        let removed = (before - ring.entries.len()) as u64;
        if removed > 0 {
            ring.reindex();
        }
        Ok(removed)
    }

    async fn get(&self, id: i64) -> StoreResult<Option<JournalEntry>> {
        Ok(self.ring.lock().await.at(id).cloned())
    }

    async fn query_page(
        &self,
        filter: &JournalFilter,
        offset: i64,
    ) -> StoreResult<Vec<JournalEntry>> {
        let ring = self.ring.lock().await;
        let limit = filter.limit.unwrap_or(100).clamp(1, 10_000) as usize;
        Ok(ring
            .matching(filter)
            .skip(offset.max(0) as usize)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn delete_ids(&self, ids: &[i64]) -> StoreResult<u64> {
        let set: std::collections::HashSet<i64> = ids.iter().copied().collect();
        let mut ring = self.ring.lock().await;
        let before = ring.entries.len();
        ring.entries.retain(|e| !set.contains(&e.id));
        let removed = (before - ring.entries.len()) as u64;
        if removed > 0 {
            ring.reindex();
        }
        Ok(removed)
    }

    async fn stub_hits(&self, since: Option<DateTime<Utc>>) -> StoreResult<Vec<Uuid>> {
        let ring = self.ring.lock().await;
        let set: std::collections::BTreeSet<Uuid> = ring
            .entries
            .iter()
            .filter(|e| since.is_none_or(|s| e.at >= s))
            .filter_map(|e| e.stub_id)
            .collect();
        Ok(set.into_iter().collect())
    }
}

#[derive(Default)]
pub struct MemoryOutbox {
    jobs: Mutex<Vec<(CallbackJob, Option<DateTime<Utc>>)>>,
}

impl MemoryOutbox {
    /// Jobs kept at most; finished ones are dropped first when it is reached, then new jobs are refused.
    pub const MAX_JOBS: usize = 100_000;
}

#[async_trait]
impl OutboxStore for MemoryOutbox {
    async fn enqueue(&self, job: &CallbackJob) -> StoreResult<()> {
        let mut jobs = self.jobs.lock().await;
        if jobs.len() >= Self::MAX_JOBS {
            jobs.retain(|(j, _)| j.status == CallbackStatus::Pending);
        }
        if jobs.len() >= Self::MAX_JOBS {
            anyhow::bail!(
                "the callback outbox holds {} pending jobs; try again later",
                Self::MAX_JOBS
            );
        }
        jobs.push((job.clone(), None));
        Ok(())
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: i64,
        lease: Duration,
    ) -> StoreResult<Vec<CallbackJob>> {
        let mut jobs = self.jobs.lock().await;
        let lease_until = now + chrono::Duration::from_std(lease).unwrap_or_default();
        for (j, l) in jobs.iter_mut() {
            if j.status == CallbackStatus::Pending
                && j.attempts >= j.max_attempts
                && l.is_some_and(|x| x <= now)
            {
                j.status = CallbackStatus::Failed;
                j.last_error = Some("lease expired after the last attempt".into());
                *l = None;
            }
        }
        let mut due: Vec<usize> = jobs
            .iter()
            .enumerate()
            .filter(|(_, (j, l))| {
                j.status == CallbackStatus::Pending
                    && j.attempts < j.max_attempts
                    && j.due_at <= now
                    && l.is_none_or(|l| l <= now)
            })
            .map(|(i, _)| i)
            .collect();
        due.sort_by_key(|i| jobs[*i].0.due_at);
        due.truncate(limit.max(0) as usize);
        let mut out = Vec::new();
        for i in due {
            jobs[i].1 = Some(lease_until);
            jobs[i].0.attempts += 1;
            out.push(jobs[i].0.clone());
        }
        Ok(out)
    }

    async fn mark_sent(&self, id: Uuid, attempt: u32, status: u16) -> StoreResult<bool> {
        let mut jobs = self.jobs.lock().await;
        if let Some((j, l)) = jobs.iter_mut().find(|(j, _)| {
            j.id == id && j.status == CallbackStatus::Pending && j.attempts == attempt
        }) {
            j.status = CallbackStatus::Sent;
            j.last_status = Some(status);
            j.last_error = None;
            j.sent_at = Some(Utc::now());
            *l = None;
            return Ok(true);
        }
        Ok(false)
    }

    async fn mark_attempt_failed(
        &self,
        id: Uuid,
        attempt: u32,
        error: &str,
        status: Option<u16>,
        retry_at: Option<DateTime<Utc>>,
    ) -> StoreResult<bool> {
        let mut jobs = self.jobs.lock().await;
        if let Some((j, l)) = jobs.iter_mut().find(|(j, _)| {
            j.id == id && j.status == CallbackStatus::Pending && j.attempts == attempt
        }) {
            j.last_error = Some(error.to_string());
            j.last_status = status;
            *l = None;
            match retry_at {
                Some(at) => j.due_at = at,
                None => j.status = CallbackStatus::Failed,
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn list(&self, filter: &CallbackFilter) -> StoreResult<Vec<CallbackJob>> {
        let jobs = self.jobs.lock().await;
        let limit = filter.limit.unwrap_or(100).clamp(1, 10_000) as usize;
        Ok(jobs
            .iter()
            .rev()
            .map(|(j, _)| j)
            .filter(|j| filter.accepts(j))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn pending_count(&self) -> StoreResult<i64> {
        Ok(self
            .jobs
            .lock()
            .await
            .iter()
            .filter(|(j, _)| j.status == CallbackStatus::Pending)
            .count() as i64)
    }

    async fn clear(&self, spaces: &SpaceFilter) -> StoreResult<u64> {
        let mut jobs = self.jobs.lock().await;
        let before = jobs.len();
        jobs.retain(|(j, _)| !spaces.matches(j.space.as_deref()));
        Ok((before - jobs.len()) as u64)
    }

    async fn purge_finished_older_than(&self, at: DateTime<Utc>) -> StoreResult<u64> {
        let mut jobs = self.jobs.lock().await;
        let before = jobs.len();
        jobs.retain(|(j, _)| j.status == CallbackStatus::Pending || j.created_at >= at);
        Ok((before - jobs.len()) as u64)
    }
}

#[derive(Default)]
pub struct MemoryHot {
    data: Mutex<HashMap<String, (String, Option<Instant>)>>,
    zsets: Mutex<HashMap<String, Vec<(f64, String)>>>,
    writes: std::sync::atomic::AtomicU64,
}

/// Expired entries are dropped every this many writes, so keys with a TTL do not pile up.
const SWEEP_EVERY: u64 = 1024;

impl MemoryHot {
    fn live(entry: &(String, Option<Instant>)) -> bool {
        entry.1.is_none_or(|t| t > Instant::now())
    }

    fn sweep_due(&self) -> bool {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(SWEEP_EVERY)
    }
}

#[async_trait]
impl HotStore for MemoryHot {
    async fn get(&self, key: &str) -> StoreResult<Option<String>> {
        let data = self.data.lock().await;
        Ok(data.get(key).filter(|e| Self::live(e)).map(|e| e.0.clone()))
    }

    async fn set(&self, key: &str, value: &str, ttl: Option<Duration>) -> StoreResult<()> {
        let mut data = self.data.lock().await;
        if self.sweep_due() {
            data.retain(|_, e| Self::live(e));
        }
        data.insert(
            key.to_string(),
            (value.to_string(), ttl.map(|t| Instant::now() + t)),
        );
        Ok(())
    }

    async fn delete(&self, key: &str) -> StoreResult<bool> {
        Ok(self
            .data
            .lock()
            .await
            .remove(key)
            .is_some_and(|e| Self::live(&e)))
    }

    async fn incr(&self, key: &str, ttl: Option<Duration>) -> StoreResult<i64> {
        self.incr_by(key, 1, ttl).await
    }

    async fn incr_by(&self, key: &str, delta: i64, ttl: Option<Duration>) -> StoreResult<i64> {
        let mut data = self.data.lock().await;
        let current = data
            .get(key)
            .filter(|e| Self::live(e))
            .and_then(|e| e.0.parse::<i64>().ok());
        let next = current.unwrap_or(0).saturating_add(delta);
        let expiry = match (current, data.get(key)) {
            (Some(_), Some(e)) => e.1,
            _ => ttl.map(|t| Instant::now() + t),
        };
        data.insert(key.to_string(), (next.to_string(), expiry));
        Ok(next)
    }

    async fn compare_and_set(
        &self,
        key: &str,
        expected: Option<&str>,
        value: &str,
        ttl: Option<Duration>,
    ) -> StoreResult<bool> {
        let mut data = self.data.lock().await;
        let current = data
            .get(key)
            .filter(|e| Self::live(e))
            .map(|e| e.0.as_str());
        if current != expected {
            return Ok(false);
        }
        data.insert(
            key.to_string(),
            (value.to_string(), ttl.map(|t| Instant::now() + t)),
        );
        Ok(true)
    }

    async fn scan(&self, prefix: &str, limit: usize) -> StoreResult<Vec<(String, String)>> {
        let data = self.data.lock().await;
        let mut v: Vec<(String, String)> = data
            .iter()
            .filter(|(k, e)| k.starts_with(prefix) && Self::live(e))
            .map(|(k, e)| (k.clone(), e.0.clone()))
            .collect();
        v.sort();
        v.truncate(limit);
        Ok(v)
    }

    async fn delete_prefix(&self, prefix: &str) -> StoreResult<u64> {
        let mut data = self.data.lock().await;
        let before = data.len();
        data.retain(|k, _| !k.starts_with(prefix));
        let removed = (before - data.len()) as u64;
        let mut z = self.zsets.lock().await;
        let zb = z.len();
        z.retain(|k, _| !k.starts_with(prefix));
        Ok(removed + (zb - z.len()) as u64)
    }

    async fn zadd(&self, key: &str, score: f64, member: &str) -> StoreResult<()> {
        let mut z = self.zsets.lock().await;
        let set = z.entry(key.to_string()).or_default();
        set.retain(|(_, m)| m != member);
        set.push((score, member.to_string()));
        set.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        Ok(())
    }

    async fn zpop_until(
        &self,
        key: &str,
        max_score: f64,
        limit: usize,
    ) -> StoreResult<Vec<String>> {
        let mut z = self.zsets.lock().await;
        let Some(set) = z.get_mut(key) else {
            return Ok(vec![]);
        };
        let n = set
            .iter()
            .take_while(|(s, _)| *s <= max_score)
            .count()
            .min(limit);
        Ok(set.drain(0..n).map(|(_, m)| m).collect())
    }

    async fn ping(&self) -> StoreResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct MemoryData {
    data: Mutex<BTreeMap<(String, String), Value>>,
}

#[async_trait]
impl DataStore for MemoryData {
    async fn get(&self, namespace: &str, key: &str) -> StoreResult<Option<Value>> {
        Ok(self
            .data
            .lock()
            .await
            .get(&(namespace.to_string(), key.to_string()))
            .cloned())
    }

    async fn put(&self, namespace: &str, key: &str, value: &Value) -> StoreResult<()> {
        self.data
            .lock()
            .await
            .insert((namespace.to_string(), key.to_string()), value.clone());
        Ok(())
    }

    async fn delete(&self, namespace: &str, key: &str) -> StoreResult<bool> {
        Ok(self
            .data
            .lock()
            .await
            .remove(&(namespace.to_string(), key.to_string()))
            .is_some())
    }

    async fn list(&self, namespace: &str, limit: i64) -> StoreResult<Vec<(String, Value)>> {
        Ok(self
            .data
            .lock()
            .await
            .iter()
            .filter(|((ns, _), _)| ns == namespace)
            .take(limit.max(0) as usize)
            .map(|((_, k), v)| (k.clone(), v.clone()))
            .collect())
    }

    async fn clear(&self, namespace: &str) -> StoreResult<u64> {
        let mut data = self.data.lock().await;
        let before = data.len();
        data.retain(|(ns, _), _| ns != namespace);
        Ok((before - data.len()) as u64)
    }

    async fn ping(&self) -> StoreResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct MemoryAudit {
    events: Mutex<Vec<AuditEvent>>,
}

#[async_trait]
impl AuditStore for MemoryAudit {
    async fn record(&self, event: &AuditEvent) -> StoreResult<()> {
        let mut e = self.events.lock().await;
        let mut ev = event.clone();
        ev.id = e.len() as i64 + 1;
        e.push(ev);
        Ok(())
    }

    async fn list(&self, limit: i64) -> StoreResult<Vec<AuditEvent>> {
        Ok(self
            .events
            .lock()
            .await
            .iter()
            .rev()
            .take(limit.clamp(1, 10_000) as usize)
            .cloned()
            .collect())
    }

    async fn purge_older_than(&self, at: DateTime<Utc>) -> StoreResult<u64> {
        let mut e = self.events.lock().await;
        let before = e.len();
        e.retain(|x| x.at >= at);
        Ok((before - e.len()) as u64)
    }
}

/// Managed tokens of memory mode; they are lost on restart.
#[derive(Default)]
pub struct MemoryTokens {
    tokens: Mutex<Vec<ApiToken>>,
}

#[async_trait]
impl TokenStore for MemoryTokens {
    async fn create_within(
        &self,
        token: &ApiToken,
        now: DateTime<Utc>,
        limits: &TokenLimits,
    ) -> StoreResult<TokenCreated> {
        let mut v = self.tokens.lock().await;
        for t in v.iter_mut() {
            if t.name == token.name && t.revoked_at.is_none() && t.expires_at <= now {
                t.revoked_at = Some(t.expires_at);
            }
        }
        if v.iter()
            .any(|t| t.name == token.name && t.revoked_at.is_none())
        {
            return Ok(TokenCreated::NameTaken);
        }
        if let Some(parent) = token.parent_id
            && !v
                .iter()
                .any(|t| t.id == parent && t.status(now) == ApiTokenStatus::Active)
        {
            return Ok(TokenCreated::ParentInactive);
        }
        if v.iter()
            .any(|t| t.id == token.id || t.sha256 == token.sha256)
        {
            anyhow::bail!("duplicate token id or hash");
        }
        let stored: Vec<TokenUse> = v
            .iter()
            .map(|t| TokenUse::of(t, now))
            .filter(|t| t.active || t.recent)
            .collect();
        if let Some(l) = limits.exceeded(&stored, token) {
            return Ok(TokenCreated::Full(l));
        }
        v.push(token.clone());
        Ok(TokenCreated::Created)
    }

    async fn get(&self, id: Uuid) -> StoreResult<Option<ApiToken>> {
        Ok(self
            .tokens
            .lock()
            .await
            .iter()
            .find(|t| t.id == id)
            .cloned())
    }

    async fn by_hash(&self, sha256: &str) -> StoreResult<Option<ApiToken>> {
        Ok(self
            .tokens
            .lock()
            .await
            .iter()
            .find(|t| t.sha256 == sha256)
            .cloned())
    }

    async fn list(&self) -> StoreResult<Vec<ApiToken>> {
        let mut v = self.tokens.lock().await.clone();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        Ok(v)
    }

    async fn revoke(&self, id: Uuid, at: DateTime<Utc>) -> StoreResult<bool> {
        let mut v = self.tokens.lock().await;
        match v
            .iter_mut()
            .find(|t| t.id == id && t.revoked_at.is_none() && t.expires_at > at)
        {
            Some(t) => {
                t.revoked_at = Some(at);
                t.revoked = true;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn has_any(&self) -> StoreResult<bool> {
        Ok(!self.tokens.lock().await.is_empty())
    }

    async fn touch(&self, id: Uuid, at: DateTime<Utc>) -> StoreResult<()> {
        let mut v = self.tokens.lock().await;
        if let Some(t) = v.iter_mut().find(|t| t.id == id)
            && t.last_used_at
                .is_none_or(|l| l <= at - chrono::Duration::minutes(1))
        {
            t.last_used_at = Some(at);
        }
        Ok(())
    }

    async fn count_active(&self, now: DateTime<Utc>) -> StoreResult<i64> {
        Ok(self
            .tokens
            .lock()
            .await
            .iter()
            .filter(|t| t.status(now) == ApiTokenStatus::Active)
            .count() as i64)
    }

    async fn purge_inactive_before(&self, at: DateTime<Utc>) -> StoreResult<u64> {
        let mut v = self.tokens.lock().await;
        let before = v.len();
        v.retain(|t| t.revoked_at.is_none_or(|r| r >= at) && t.expires_at >= at);
        Ok((before - v.len()) as u64)
    }

    async fn children_of(&self, parents: &[Uuid]) -> StoreResult<Vec<ApiToken>> {
        Ok(self
            .tokens
            .lock()
            .await
            .iter()
            .filter(|t| t.parent_id.is_some_and(|p| parents.contains(&p)))
            .cloned()
            .collect())
    }

    async fn purge_inactive_over(&self, keep: u32, now: DateTime<Utc>) -> StoreResult<u64> {
        let mut v = self.tokens.lock().await;
        let mut ended: Vec<(DateTime<Utc>, Uuid)> = v
            .iter()
            .filter(|t| t.status(now) != ApiTokenStatus::Active)
            .map(|t| (t.revoked_at.unwrap_or(t.expires_at), t.id))
            .collect();
        ended.sort_unstable();
        ended.truncate(ended.len().saturating_sub(keep as usize));
        let gone: std::collections::HashSet<Uuid> = ended.into_iter().map(|(_, id)| id).collect();
        v.retain(|t| !gone.contains(&t.id));
        Ok(gone.len() as u64)
    }
}

pub fn memory_stores(journal_capacity: usize) -> Stores {
    Stores {
        stubs: Arc::new(MemoryStubs::default()),
        journal: Arc::new(MemoryJournal::new(journal_capacity)),
        outbox: Arc::new(MemoryOutbox::default()),
        hot: Arc::new(MemoryHot::default()),
        data: Arc::new(MemoryData::default()),
        audit: Arc::new(MemoryAudit::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn traced(trace: Option<&str>) -> JournalEntry {
        serde_json::from_value(serde_json::json!({
            "at": Utc::now(), "source": "stubs", "method": "GET", "path": "/x", "query": "",
            "headers": {}, "body": "", "status": 200, "responseBody": "", "matched": true,
            "durationMs": 1, "traceId": trace
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn the_memory_journal_filters_by_trace_through_its_index() {
        let j = MemoryJournal::new(5);
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        let by = |t: &str| JournalFilter {
            trace_id: Some(t.into()),
            ..Default::default()
        };
        let mut ids = Vec::new();
        for t in [&a, &b, &a, &a] {
            ids.push(j.append(&traced(Some(t))).await.unwrap());
        }
        j.append(&traced(None)).await.unwrap();
        let got = j.query(&by(&a)).await.unwrap();
        assert_eq!(
            got.iter().map(|e| e.id).collect::<Vec<_>>(),
            [ids[3], ids[2], ids[0]]
        );
        assert_eq!(j.count(&by(&a.to_uppercase())).await.unwrap(), 3);
        assert_eq!(j.count(&by("bogus")).await.unwrap(), 0);
        let page = JournalFilter {
            limit: Some(1),
            ..by(&a)
        };
        assert_eq!(j.query_page(&page, 2).await.unwrap()[0].id, ids[0]);
        j.append(&traced(Some(&b))).await.unwrap();
        assert_eq!(
            j.count(&by(&a)).await.unwrap(),
            2,
            "the oldest entry fell out of the ring"
        );
        j.delete_ids(&[ids[2]]).await.unwrap();
        assert_eq!(j.count(&by(&a)).await.unwrap(), 1);
        assert_eq!(j.get(ids[3]).await.unwrap().unwrap().id, ids[3]);
        j.purge_older_than(Utc::now() + chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(j.count(&by(&a)).await.unwrap(), 0);
        assert!(j.ring.lock().await.by_trace.is_empty());
    }

    #[tokio::test]
    async fn the_memory_outbox_is_bounded() {
        let o = MemoryOutbox::default();
        let job = CallbackJob::new(
            "mail",
            "https://hooks.example.com/".into(),
            "POST".into(),
            Default::default(),
            String::new(),
            Utc::now() + chrono::Duration::days(1),
            1,
        );
        {
            let mut jobs = o.jobs.lock().await;
            jobs.resize(MemoryOutbox::MAX_JOBS - 1, (job.clone(), None));
        }
        o.enqueue(&job).await.unwrap();
        assert!(o.enqueue(&job).await.is_err());
        o.jobs.lock().await[0].0.status = CallbackStatus::Sent;
        o.enqueue(&job).await.unwrap();
        assert_eq!(o.jobs.lock().await.len(), MemoryOutbox::MAX_JOBS);
    }

    #[tokio::test]
    async fn expired_hot_entries_are_swept() {
        let hot = MemoryHot::default();
        for i in 0..SWEEP_EVERY {
            hot.set(&format!("k{i}"), "v", Some(Duration::from_millis(1)))
                .await
                .unwrap();
        }
        hot.set("keep", "v", None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        for i in 0..SWEEP_EVERY {
            hot.set(&format!("n{i}"), "v", Some(Duration::from_secs(60)))
                .await
                .unwrap();
        }
        let n = hot.data.lock().await.len() as u64;
        assert!(n <= SWEEP_EVERY + 1, "{n} entries");
        assert_eq!(hot.get("keep").await.unwrap().as_deref(), Some("v"));
    }
}
