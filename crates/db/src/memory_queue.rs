//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/in-memory-job-queue.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/wakeup.ts
//!
//! In-memory twin of the Postgres lease queue (`WAKEUP_DRIVER=memory`).
//! Same semantics: replace-by-key, `available_at` gating, attempts counted at
//! claim with default cap 25, owner-fenced ack, lease expiry reclaiming jobs
//! a dead worker claimed. No timers: claim is driven by the caller's clock,
//! which keeps tests deterministic.

use std::collections::HashMap;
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
        let mut st = self.state.lock().expect("queue mutex poisoned");
        if let Some(key) = &job.replace_key
            && let Some(id) = st.keyed.get(key).copied()
            && let Some(row) = st.rows.iter_mut().find(|r| r.id == id)
        {
            if row.locked_by.is_some() {
                return id;
            }
            row.job = job;
            row.attempts = 0;
            row.locked_by = None;
            row.locked_at = None;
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
        let lease = Duration::seconds(self.lease_secs);
        let idx = st.rows.iter().position(|r| {
            let due = r.job.available_at.is_none_or(|t| t <= now);
            let max = r.job.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS);
            let free = r.locked_at.is_none_or(|t| t < now - lease);
            due && r.attempts < max
                && free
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
        let Some(row) = st.rows.iter_mut().find(|r| {
            r.id == claimed.id && r.locked_by.as_deref() == Some(claimed.locked_by.as_str())
        }) else {
            return false;
        };
        if row.locked_at.is_none_or(|t| t <= cutoff) {
            return false;
        }
        row.locked_at = Some(now);
        true
    }

    /// Free leases expired at `now`; returns how many were freed.
    pub fn expire_leases(&self, now: DateTime<Utc>) -> usize {
        let mut st = self.state.lock().expect("queue mutex poisoned");
        let cutoff = now - Duration::seconds(self.lease_secs);
        let mut freed = 0;
        for row in &mut st.rows {
            if row.locked_at.is_some_and(|t| t < cutoff) {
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
        assert!(q.claim_supported("w1", None, Some(&supported), t0()).is_none());
        assert!(q.claim_supported("w1", None, Some(&[]), t0()).is_none());
        // A capable worker later claims it.
        let capable = vec!["future.task".to_string()];
        let c2 = q.claim_supported("w2", None, Some(&capable), t0()).expect("retained job claimable later");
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
}
