//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/in-memory-job-queue.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//!
//! In-memory twin of the Postgres lease queue (`WAKEUP_DRIVER=memory`).
//! Same semantics: replace-by-key, `available_at` gating, attempts counted at
//! claim with default cap 25, owner-fenced ack, lease expiry reclaiming jobs
//! a dead worker claimed. No timers: claim is driven by the caller's clock,
//! which keeps tests deterministic.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};

use crate::queue::{ClaimedJob, DEFAULT_MAX_ATTEMPTS, Job, LEASE_SECS};

#[derive(Debug)]
struct Row {
    id: i64,
    job: Job,
    attempts: i32,
    locked_by: Option<String>,
    locked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Default)]
struct State {
    rows: Vec<Row>,
    keyed: HashMap<String, i64>,
    next_id: i64,
}

/// In-memory lease queue. Clone-cheap via `Arc` semantics of the inner mutex
/// is unnecessary; share one instance behind `Arc<Mutex<..>>` if needed.
pub struct MemoryJobQueue {
    state: Mutex<State>,
    lease_secs: i64,
}

impl MemoryJobQueue {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            lease_secs: LEASE_SECS,
        }
    }
    pub fn with_lease_secs(secs: i64) -> Self {
        Self {
            state: Mutex::new(State::default()),
            lease_secs: secs,
        }
    }

    /// Enqueue; a replace key swaps the existing row (place kept), as in TS.
    /// A row under a live claim is never reset: the wake coalesces into the
    /// claimed row (Postgres twin: `ENQUEUE_JOB_SQL`'s locked_by guard).
    pub fn enqueue(&self, job: Job) -> i64 {
        self.enqueue_inner(job, None)
    }

    /// Enqueue a successor when the current key belongs to a live claim.
    pub fn enqueue_after_claim(&self, job: Job, now: DateTime<Utc>) -> i64 {
        self.enqueue_inner(job, Some(now - Duration::seconds(self.lease_secs)))
    }

    fn enqueue_inner(&self, job: Job, live_since: Option<DateTime<Utc>>) -> i64 {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(key) = &job.replace_key
            && let Some(id) = st.keyed.get(key).copied()
            && let Some(row) = st.rows.iter_mut().find(|r| r.id == id)
        {
            if live_since.is_none() && row.locked_by.is_some() {
                return id;
            }
            if live_since.is_some_and(|cutoff| row.locked_at.is_some_and(|t| t > cutoff)) {
                // Reserve retries for the successor while preserving the current lease.
                row.job.replace_key = None;
                row.attempts = row.job.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS);
            } else {
                row.job = job;
                row.attempts = 0;
                row.locked_by = None;
                row.locked_at = None;
                return id;
            }
        }
        st.next_id += 1;
        let id = st.next_id;
        if let Some(key) = &job.replace_key {
            st.keyed.insert(key.clone(), id);
        }
        st.rows.push(Row {
            id,
            job,
            attempts: 0,
            locked_by: None,
            locked_at: None,
        });
        id
    }

    /// Claim the next due job for `worker` (optionally queue-scoped).
    /// Reclaims leases expired at `now`. Attempts increment on claim.
    pub fn claim(
        &self,
        worker: &str,
        queue: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<ClaimedJob> {
        self.claim_supported(worker, queue, None, now)
    }

    /// Claim the next due job whose task this worker supports (`H11`):
    /// unsupported rows stay queued for a capable worker. `None` claims
    /// any task; an empty supported list claims nothing.
    pub fn claim_supported(
        &self,
        worker: &str,
        queue: Option<&str>,
        tasks: Option<&[String]>,
        now: DateTime<Utc>,
    ) -> Option<ClaimedJob> {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        let live_since = now - Duration::seconds(self.lease_secs);
        let active_queues: HashSet<&str> = st
            .rows
            .iter()
            .filter(|r| r.locked_at.is_some_and(|t| t > live_since))
            .filter_map(|r| r.job.queue_name.as_deref())
            .collect();
        let idx = st.rows.iter().position(|r| {
            let due = r.job.available_at.is_none_or(|t| t <= now);
            let max = r.job.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS);
            let free = r.locked_at.is_none_or(|t| t <= live_since);
            due && r.attempts < max
                && free
                && r.job
                    .queue_name
                    .as_deref()
                    .is_none_or(|q| !active_queues.contains(q))
                && queue.is_none_or(|q| r.job.queue_name.as_deref() == Some(q))
                && tasks.is_none_or(|ts| ts.iter().any(|t| t == &r.job.name))
        })?;
        let row = &mut st.rows[idx];
        row.attempts += 1;
        row.locked_by = Some(worker.to_string());
        row.locked_at = Some(now);
        Some(ClaimedJob {
            id: row.id,
            name: row.job.name.clone(),
            payload: row.job.payload.clone(),
            queue_name: row.job.queue_name.clone(),
            attempts: row.attempts,
            max_attempts: row.job.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS),
            replace_key: row.job.replace_key.clone(),
            locked_by: worker.to_string(),
        })
    }

    /// Delete when this claimant still owns the lease. False otherwise.
    pub fn ack(&self, claimed: &ClaimedJob) -> bool {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(pos) = st.rows.iter().position(|r| {
            r.id == claimed.id && r.locked_by.as_deref() == Some(claimed.locked_by.as_str())
        }) {
            let row = st.rows.remove(pos);
            if let Some(key) = &row.job.replace_key {
                st.keyed.remove(key);
            }
            true
        } else {
            false
        }
    }

    /// Unlock and delay until `now + delay_secs`, giving the
    /// claim's attempt back (TOOL-13 hold: a paused space waits
    /// without using an attempt).
    pub fn hold(&self, claimed: &ClaimedJob, delay_secs: i64, now: DateTime<Utc>) -> bool {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(row) = st.rows.iter_mut().find(|r| {
            r.id == claimed.id && r.locked_by.as_deref() == Some(claimed.locked_by.as_str())
        }) {
            row.locked_by = None;
            row.locked_at = None;
            row.attempts = row.attempts.saturating_sub(1);
            row.job.available_at = Some(now + Duration::seconds(delay_secs));
            true
        } else {
            false
        }
    }

    /// Enqueue unless the key already has a queued row with
    /// attempts left (PAG-17 Q11 keep-existing): a scheduled poll
    /// is left alone; a missing, exhausted, or abandoned-locked
    /// row is replaced.
    pub fn enqueue_keep_existing(
        &self,
        job: Job,
        replace_locked_before: Option<DateTime<Utc>>,
    ) -> i64 {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(key) = &job.replace_key
            && let Some(id) = st.keyed.get(key).copied()
            && let Some(row) = st.rows.iter_mut().find(|r| r.id == id)
        {
            let max = row.job.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS);
            let abandoned = replace_locked_before
                .is_some_and(|cutoff| row.locked_at.is_some_and(|t| t < cutoff));
            let exhausted = row.locked_by.is_none() && row.attempts >= max;
            if abandoned || exhausted {
                row.job = job;
                row.attempts = 0;
                row.locked_by = None;
                row.locked_at = None;
            }
            return id;
        }
        st.next_id += 1;
        let id = st.next_id;
        if let Some(key) = &job.replace_key {
            st.keyed.insert(key.clone(), id);
        }
        st.rows.push(Row {
            id,
            job,
            attempts: 0,
            locked_by: None,
            locked_at: None,
        });
        id
    }

    /// Unlock and delay until `now + delay_secs`.
    pub fn nack(&self, claimed: &ClaimedJob, delay_secs: i64, now: DateTime<Utc>) -> bool {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(row) = st.rows.iter_mut().find(|r| {
            r.id == claimed.id && r.locked_by.as_deref() == Some(claimed.locked_by.as_str())
        }) {
            row.locked_by = None;
            row.locked_at = None;
            row.job.available_at = Some(now + Duration::seconds(delay_secs));
            true
        } else {
            false
        }
    }

    /// Renew a still-live, still-owned lease. False once the lease expired
    /// or was taken over — the caller must stop and not settle the job.
    pub fn renew(&self, claimed: &ClaimedJob, now: DateTime<Utc>) -> bool {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        let cutoff = now - Duration::seconds(self.lease_secs);
        let Some(idx) = st.rows.iter().position(|r| {
            r.id == claimed.id && r.locked_by.as_deref() == Some(claimed.locked_by.as_str())
        }) else {
            return false;
        };
        let row = &st.rows[idx];
        if row.locked_at.is_none_or(|t| t <= cutoff) {
            return false;
        }
        // The caller may have sampled its clock before another worker claimed the queue.
        if let Some(queue_name) = &row.job.queue_name
            && st.rows.iter().any(|other| {
                other.id != row.id
                    && other.job.queue_name.as_ref() == Some(queue_name)
                    && other.locked_at.is_some_and(|t| t > cutoff)
            })
        {
            return false;
        }
        st.rows[idx].locked_at = Some(now);
        true
    }

    /// Free leases expired at `now`; returns how many were freed.
    pub fn expire_leases(&self, now: DateTime<Utc>) -> usize {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        let cutoff = now - Duration::seconds(self.lease_secs);
        let mut freed = 0;
        for row in &mut st.rows {
            if row.locked_at.is_some_and(|t| t <= cutoff) {
                row.locked_at = None;
                row.locked_by = None;
                freed += 1;
            }
        }
        freed
    }

    pub fn cancel(&self, replace_key: &str) -> bool {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(id) = st.keyed.remove(replace_key) {
            st.rows.retain(|r| r.id != id);
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.state.lock().expect("queue mutex poisoned").rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for MemoryJobQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job(name: &str) -> Job {
        Job {
            name: name.into(),
            payload: serde_json::json!({"runId": "r1"}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: None,
        }
    }
    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn claim_ack_roundtrip_owner_fenced() {
        let q = MemoryJobQueue::new();
        q.enqueue(job("run.continue"));
        let c = q.claim("w1", None, t0()).unwrap();
        assert_eq!(c.attempts, 1);
        let mut thief = c.clone();
        thief.locked_by = "w2".into();
        assert!(!q.ack(&thief));
        assert!(q.ack(&c));
        assert!(q.is_empty());
        assert!(q.claim("w1", None, t0()).is_none());
    }
    #[test]
    fn claim_supported_skips_unknown_tasks_and_retains_them() {
        let q = MemoryJobQueue::new();
        q.enqueue(job("future.task"));
        q.enqueue(job("run.continue"));
        let supported = vec!["run.continue".to_string()];
        // The unknown row is first in queue order but never claimed.
        let c = q
            .claim_supported("w1", None, Some(&supported), t0())
            .expect("supported job behind unknown one is claimed");
        assert_eq!(c.name, "run.continue");
        assert!(q.ack(&c));
        assert_eq!(q.len(), 1, "unknown job retained, not dropped");
        assert!(
            q.claim_supported("w1", None, Some(&supported), t0())
                .is_none()
        );
        assert!(q.claim_supported("w1", None, Some(&[]), t0()).is_none());
        // A capable worker later claims it.
        let capable = vec!["future.task".to_string()];
        let c2 = q
            .claim_supported("w2", None, Some(&capable), t0())
            .expect("retained job claimable later");
        assert_eq!(c2.name, "future.task");
    }
    #[test]
    fn lease_expiry_reclaims_after_5m() {
        let q = MemoryJobQueue::new();
        q.enqueue(job("run.continue"));
        let c1 = q.claim("dead", None, t0()).unwrap();
        assert!(q.claim("w2", None, t0() + Duration::seconds(299)).is_none());
        let c2 = q
            .claim("w2", None, t0() + Duration::seconds(301))
            .expect("expired lease reclaimed");
        assert_eq!(c2.id, c1.id);
        assert_eq!(c2.attempts, 2);
    }
    #[test]
    fn replace_key_swaps_and_resets() {
        let q = MemoryJobQueue::new();
        let mut j = job("a");
        j.replace_key = Some("k".into());
        let id1 = q.enqueue(j.clone());
        let c = q.claim("w", None, t0()).unwrap();
        assert_eq!(c.attempts, 1);
        // An identical wake while claimed coalesces: the live lease and its
        // attempt count survive (H4: never clear a live claim).
        let id2 = q.enqueue(j.clone());
        assert_eq!(id1, id2);
        assert_eq!(q.len(), 1);
        assert!(q.claim("w2", None, t0()).is_none());
        assert!(q.ack(&c));
        // Unclaimed, the same key replaces and resets as before.
        let id3 = q.enqueue(j);
        assert_ne!(id3, id1);
        let c2 = q.claim("w", None, t0()).unwrap();
        assert_eq!(c2.attempts, 1);
    }
    #[test]
    fn renew_extends_only_a_live_owned_lease() {
        let q = MemoryJobQueue::new();
        q.enqueue(job("run.continue"));
        let c = q.claim("w1", None, t0()).unwrap();
        // Owner renews at +240s; the lease now runs to +540s.
        assert!(q.renew(&c, t0() + Duration::seconds(240)));
        assert!(q.claim("w2", None, t0() + Duration::seconds(400)).is_none());
        // A stale claimant cannot renew, and after expiry nobody can.
        let mut stale = c.clone();
        stale.locked_by = "w2".into();
        assert!(!q.renew(&stale, t0() + Duration::seconds(250)));
        assert!(!q.renew(&c, t0() + Duration::seconds(541)));
    }
    #[test]
    fn nack_delays_and_attempts_cap() {
        let q = MemoryJobQueue::new();
        let mut j = job("a");
        j.max_attempts = Some(1);
        q.enqueue(j);
        let c = q.claim("w", None, t0()).unwrap();
        assert!(q.nack(&c, 60, t0()));
        assert!(q.claim("w", None, t0() + Duration::seconds(59)).is_none());
        assert!(
            q.claim("w", None, t0() + Duration::seconds(61)).is_none(),
            "attempts cap reached"
        );
        assert_eq!(q.expire_leases(t0() + Duration::seconds(61)), 0);
    }
    #[test]
    fn queue_name_scoping_and_cancel() {
        let q = MemoryJobQueue::new();
        let mut j = job("a");
        j.queue_name = Some("interactive".into());
        j.replace_key = Some("k".into());
        q.enqueue(j);
        assert!(q.claim("w", Some("background"), t0()).is_none());
        assert!(q.claim("w", Some("interactive"), t0()).is_some());
        assert!(q.cancel("k"));
        assert!(q.is_empty());
    }

    #[test]
    fn named_claim_blocks_only_its_queue_even_for_other_supported_tasks() {
        let q = MemoryJobQueue::new();
        let mut first = job("first");
        first.queue_name = Some("serial".into());
        first.max_attempts = Some(1);
        let first_id = q.enqueue(first);
        let mut second = job("second");
        second.queue_name = Some("serial".into());
        let second_id = q.enqueue(second.clone());
        second.queue_name = Some("independent".into());
        let independent_id = q.enqueue(second);

        let first_claim = q.claim("w1", None, t0()).unwrap();
        assert_eq!(first_claim.id, first_id);
        let supported = [String::from("second")];
        let next = q
            .claim_supported("w2", None, Some(&supported), t0())
            .unwrap();
        assert_eq!(next.id, independent_id);
        assert!(q.claim("w2", Some("serial"), t0()).is_none());

        let after_expiry = t0() + Duration::seconds(LEASE_SECS);
        assert_eq!(
            q.claim("w2", Some("serial"), after_expiry).unwrap().id,
            second_id
        );
        assert!(!q.renew(&first_claim, t0() + Duration::seconds(LEASE_SECS - 1)));
    }

    #[test]
    fn concurrent_enqueue_after_claim_preserves_one_successor_after_ack() {
        let q = MemoryJobQueue::new();
        let mut current = job("callback");
        current.replace_key = Some("recheck".into());
        current.queue_name = Some("serial".into());
        q.enqueue(current.clone());
        let claimed = q.claim("handler", None, t0()).unwrap();

        let next_id = std::thread::scope(|scope| {
            let first = scope.spawn(|| q.enqueue_after_claim(current.clone(), t0()));
            let second = scope.spawn(|| q.enqueue_after_claim(current.clone(), t0()));
            let next_id = first.join().unwrap();
            assert_eq!(next_id, second.join().unwrap());
            next_id
        });
        assert_ne!(next_id, claimed.id);
        assert_eq!(q.len(), 2);
        assert!(q.claim("other", None, t0()).is_none());
        assert!(q.ack(&claimed));

        let successor = q.claim("other", None, t0()).unwrap();
        assert_eq!(successor.id, next_id);
        assert_eq!(successor.replace_key, current.replace_key);
        assert!(q.ack(&successor));
        assert!(q.is_empty());
    }

    #[test]
    fn detached_job_cannot_retry_after_nack() {
        for max_attempts in [None, Some(DEFAULT_MAX_ATTEMPTS + 1)] {
            let q = MemoryJobQueue::new();
            let mut current = job("callback");
            current.replace_key = Some("recheck".into());
            current.queue_name = Some("serial".into());
            current.max_attempts = max_attempts;
            q.enqueue(current.clone());
            let claimed = q.claim("handler", None, t0()).unwrap();

            current.max_attempts = Some(2);
            let successor_id = q.enqueue_after_claim(current, t0());
            assert_ne!(successor_id, claimed.id);
            assert!(q.renew(&claimed, t0()));
            assert!(q.nack(&claimed, 0, t0()));

            let successor = q.claim("other", None, t0()).unwrap();
            assert_eq!(successor.id, successor_id);
            assert!(q.ack(&successor));
            assert!(q.claim("other", None, t0()).is_none());
        }
    }

    #[test]
    fn enqueue_after_claim_replaces_an_expired_job_in_place() {
        let q = MemoryJobQueue::new();
        let mut current = job("original");
        current.replace_key = Some("recheck".into());
        q.enqueue(current.clone());
        let claimed = q.claim("handler", None, t0()).unwrap();

        let after_expiry = t0() + Duration::seconds(LEASE_SECS);
        current.name = "updated".into();
        assert_eq!(q.enqueue_after_claim(current, after_expiry), claimed.id);
        assert!(!q.ack(&claimed));
        let updated = q.claim("other", None, after_expiry).unwrap();
        assert_eq!(updated.name, "updated");
        assert_eq!(updated.attempts, 1);
        assert_eq!(q.len(), 1);
    }
}
