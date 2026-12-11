//! TS source: ~/projects/rakazo/packages/core/src/threads/
//! Thread subscription state machine (snapshot/replay/live). No IO.

pub mod thread_subscription;

pub use thread_subscription::{
    FrameDecision, IDLE_TIMEOUT_MS, RETRY_BASE_MS, RETRY_MAX_MS, SnapshotRecovery,
    SubscriptionMachine, ThreadHead, advance_retry_ms, head_retry_delay,
};
