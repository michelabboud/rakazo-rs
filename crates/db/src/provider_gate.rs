//! The provider-transaction gate (CON-10 G1-G3): at most
//! one piece of work per key and at most `slots` overall
//! in this process, waiting in arrival order skipping busy
//! keys. A transaction holds its pooled connection for the
//! whole provider call, so waiters queue here without one.
//! TS `packages/db/src/billing/provider-transactions.ts`.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, oneshot};

/// Waiting longer than the caller's budget (TS
/// `ProviderTransactionBusyError`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderBusy;

impl std::fmt::Display for ProviderBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Try again in a moment.")
    }
}

impl std::error::Error for ProviderBusy {}

struct GateState {
    running: HashSet<String>,
    waiters: VecDeque<(String, oneshot::Sender<()>)>,
}

/// The in-process gate (TS `createProviderTransactionGate`).
#[derive(Clone)]
pub struct ProviderGate {
    state: Arc<Mutex<GateState>>,
    slots: usize,
}

impl ProviderGate {
    pub fn new(slots: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(GateState {
                running: HashSet::new(),
                waiters: VecDeque::new(),
            })),
            slots: slots.max(1),
        }
    }

    /// The gate for a pool of `max_connections` (TS
    /// `max(1, pool_max / 2)` slots).
    pub fn for_pool_max(max_connections: u32) -> Self {
        Self::new(((max_connections / 2) as usize).max(1))
    }

    /// Admit waiters in arrival order while their key is
    /// free and a slot stands open. Caller holds the lock.
    fn admit(&self, state: &mut GateState) {
        loop {
            if state.running.len() >= self.slots {
                return;
            }
            let Some(position) = state
                .waiters
                .iter()
                .position(|(key, _)| !state.running.contains(key))
            else {
                return;
            };
            let Some((key, wake)) = state.waiters.remove(position) else {
                return;
            };
            state.running.insert(key.clone());
            if wake.send(()).is_err() {
                state.running.remove(&key);
            }
        }
    }

    /// Run `work` once the key is free and a slot stands
    /// open, or fail `ProviderBusy` after `wait`. A slot is
    /// free again when the work ends, fails, or is dropped.
    pub async fn run<F, Fut, T>(&self, key: &str, wait: Duration, work: F) -> Result<T, ProviderBusy>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let (admitted, receiver) = {
            let mut state = self.state.lock().await;
            if !state.running.contains(key)
                && state.running.len() < self.slots
                && state.waiters.is_empty()
            {
                state.running.insert(key.to_string());
                (true, None)
            } else {
                let (sender, receiver) = oneshot::channel();
                state.waiters.push_back((key.to_string(), sender));
                self.admit(&mut state);
                (false, Some(receiver))
            }
        };
        if !admitted {
            let receiver = receiver.expect("waiter receiver");
            let recv = async move {
                let receiver = receiver;
                receiver.await
            };
            match tokio::time::timeout(wait, recv).await {
                Ok(Ok(())) => {}
                _ => {
                    let mut state = self.state.lock().await;
                    if state.running.remove(key) {
                        self.admit(&mut state);
                    }
                    return Err(ProviderBusy);
                }
            }
        }
        let release = GateGuard {
            gate: self.clone(),
            key: key.to_string(),
        };
        let output = work().await;
        drop(release);
        Ok(output)
    }
}

struct GateGuard {
    gate: ProviderGate,
    key: String,
}

impl Drop for GateGuard {
    fn drop(&mut self) {
        let gate = self.gate.clone();
        let key = self.key.clone();
        // Admit the next waiters now that this key is free.
        match gate.state.try_lock() {
            Ok(mut state) => {
                state.running.remove(&key);
                gate.admit(&mut state);
            }
            Err(_) => {
                let gate = self.gate.clone();
                tokio::spawn(async move {
                    let mut state = gate.state.lock().await;
                    state.running.remove(&key);
                    gate.admit(&mut state);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn same_key_serializes_and_other_keys_skip() {
        let gate = ProviderGate::new(4);
        let gate2 = gate.clone();
        let (started, mut started_rx) = tokio::sync::mpsc::channel::<()>(4);
        let holder = tokio::spawn(async move {
            gate2
                .run("a", Duration::from_secs(5), || async move {
                    started.send(()).await.ok();
                    tokio::time::sleep(Duration::from_millis(120)).await;
                })
                .await
        });
        started_rx.recv().await.expect("holder started");
        // A different key runs beside it.
        let other = gate
            .run("b", Duration::from_secs(5), || async { 7 })
            .await
            .expect("other key runs");
        assert_eq!(other, 7);
        // The same key waits out the holder.
        let waited = gate
            .run("a", Duration::from_secs(5), || async { 9 })
            .await
            .expect("same key eventually runs");
        assert_eq!(waited, 9);
        holder.await.expect("holder joins").expect("holder ran");
    }

    #[tokio::test]
    async fn global_slots_bound_concurrency() {
        let gate = ProviderGate::new(1);
        let gate2 = gate.clone();
        let holder = tokio::spawn(async move {
            gate2
                .run("x", Duration::from_secs(5), || async {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        gate.run("y", Duration::from_secs(5), || async {})
            .await
            .expect("second key after slot frees");
        assert!(started.elapsed() >= Duration::from_millis(80));
        holder.await.expect("holder joins").expect("holder ran");
    }

    #[tokio::test]
    async fn waiting_past_the_budget_is_busy() {
        let gate = ProviderGate::new(1);
        let gate2 = gate.clone();
        let holder = tokio::spawn(async move {
            gate2
                .run("x", Duration::from_secs(5), || async {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                })
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let busy = gate
            .run("x", Duration::from_millis(30), || async { 1 })
            .await;
        assert_eq!(busy, Err(ProviderBusy));
        holder.await.expect("holder joins").expect("holder ran");
    }
}
