//! MSG-11: direct-message files and ordering, the pure
//! parts (TS `messaging/intake/limits.ts`,
//! `download-budget.ts`, `settle-job.ts`, adapters
//! `messaging/intake/settle-inbound.ts`, `runs/wakeups/
//! named-queue-order.ts`, core `messages/attachments.ts`).
//! The database and network halves live in `rakazo_db`
//! (`queue_order`) and the API intake; this module owns
//! the numbers, the names, and the in-memory order rules
//! the SQL twins mirror.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rakazo_contracts::threads_attachments::{
    ARTIFACT_NAME_MAX_LENGTH, infer_attachment_mime_type, is_allowed_attachment_mime_type,
};

use crate::bot_messages::sanitize_messaging_label;

/// Time one try at downloading a chat-app file may take.
pub const DIRECT_ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Tries at downloading one chat-app file, with a pause
/// between them (1 s, then 5 s; the last repeats).
pub const DIRECT_ATTACHMENT_ATTEMPTS: usize = 3;
/// Pauses after the first and second failed tries.
pub const DOWNLOAD_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];
/// Time all files of one direct message may take,
/// counted from when the message arrived.
pub const DIRECT_MESSAGE_SETTLE_BUDGET: Duration = Duration::from_secs(30 * 60);
/// Past the settle budget, so the backup job never races
/// a direct path still in its time.
pub const SETTLE_JOB_MARGIN: Duration = Duration::from_secs(60);
/// Files of the largest allowed size this process holds
/// in memory at once: the download budget is this many
/// times the upload limit.
pub const DOWNLOAD_BUDGET_FILES: usize = 4;
/// Time all voice-note transcripts of one message share.
pub const VOICE_TRANSCRIBE_BUDGET: Duration = Duration::from_secs(20);
/// A shutdown gives running downloads this long to finish
/// before their messages go to their backup jobs.
pub const SHUTDOWN_DOWNLOAD_GRACE: Duration = Duration::from_secs(5);
/// Past the grace, when a shutdown makes those jobs due at
/// the latest.
pub const SHUTDOWN_HANDOFF_MARGIN: Duration = Duration::from_secs(2);
/// Tries of one direct message's backup settle.
pub const SETTLE_MAX_ATTEMPTS: i32 = 5;
/// Files one settle payload names (past it, never fetched).
pub const SETTLE_MAX_ATTACHMENTS: usize = 20;
/// How long a job for a paused Space waits before it is
/// looked at again, without using an attempt.
pub const PAUSED_SPACE_RECHECK: Duration = Duration::from_secs(10 * 60);

/// The user message one inbound chat-app message becomes
/// (TS `messagingMessageClientNonce`).
pub fn messaging_message_nonce(provider: &str, handle: &str) -> String {
    format!("messaging:{provider}:{handle}")
}

/// The stored artifact of one file of an inbound message,
/// by its place in the message (TS
/// `messagingAttachmentClientNonce`).
pub fn messaging_attachment_nonce(provider: &str, handle: &str, index: usize) -> String {
    format!("messaging-attachment:{provider}:{handle}:{index}")
}

/// The backup settle job's replace key (TS
/// `messagingInboundSettleJobKey`): JSON text, no spaces.
pub fn settle_job_key(provider: &str, handle: &str) -> String {
    format!(
        "messaging.inbound_settle:{}",
        serde_json::to_string(&[provider, handle]).unwrap_or_default()
    )
}

/// The queue one sender's settles share, so their jobs
/// run one at a time (TS `messagingInboundSettleQueue`).
pub fn settle_queue(identity_id: &str) -> String {
    format!("messaging.inbound:{identity_id}")
}

/// When a message's backup job is due: once its settle
/// budget from `receivedAt` (database-clock ms) is spent.
pub fn settle_due_at_ms(received_at_ms: i64) -> i64 {
    received_at_ms + (DIRECT_MESSAGE_SETTLE_BUDGET + SETTLE_JOB_MARGIN).as_millis() as i64
}

/// The one reply a sender gets when files of their message
/// did not reach the bot (TS `filesNotReceivedReply`).
pub fn files_not_received_key(provider: &str, handle: &str) -> String {
    format!("files-not-received:{provider}:{handle}")
}

/// The reply body (TS `filesNotReceivedReply`).
pub const FILES_NOT_RECEIVED_BODY: &str = "Some files couldn't be received.";

/// The line that stands in a message for a file the bot
/// never got, saying why when the path knows (TS
/// `unavailableFileLine`). The sender chose the name, so
/// it is sanitized before it can reach a prompt.
pub fn unavailable_file_line(name: &str, reason: Option<&str>) -> String {
    let cleaned = sanitize_messaging_label(name);
    match reason {
        Some(reason) => format!("[file: {cleaned} (unavailable: {reason})]"),
        None => format!("[file: {cleaned} (unavailable)]"),
    }
}

/// The type an inbound file is kept as: the type its chat
/// app reported, without parameters (a voice note's
/// `audio/ogg; codecs=opus`), or the one its name implies
/// (TS `inboundAttachmentMimeType`).
pub fn inbound_attachment_mime_type(name: &str, reported_type: &str) -> String {
    let base = reported_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let base = if base.is_empty() {
        reported_type
    } else {
        &base
    };
    infer_attachment_mime_type(name, Some(base))
        .unwrap_or(base)
        .to_owned()
}

/// Why an inbound file is refused before it is downloaded:
/// a type the bot cannot take, or a reported size over the
/// upload limit (TS `inboundAttachmentRefusal`).
pub fn inbound_attachment_refusal(
    name: &str,
    mime_type: &str,
    size: Option<i64>,
    max_bytes: usize,
) -> Option<&'static str> {
    let truncated: String = name.chars().take(ARTIFACT_NAME_MAX_LENGTH).collect();
    if !is_allowed_attachment_mime_type(&inbound_attachment_mime_type(&truncated, mime_type)) {
        return Some("unsupported type");
    }
    if size.unwrap_or(0) > max_bytes as i64 {
        return Some("too large");
    }
    None
}

/// Untrusted transcript text is bounded before it reaches
/// a prompt (TS `normalizeVoiceTranscript`): tabs and new
/// lines stay; C0, DEL and C1 controls go; then trimmed
/// and cut at 4,000 characters.
pub fn normalize_voice_transcript(value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if value.is_empty() {
        return String::new();
    }
    let printable: String = value
        .chars()
        .filter(|ch| {
            let code = *ch as u32;
            code == 9 || code == 10 || (code >= 32 && !(0x7f..=0x9f).contains(&code))
        })
        .collect();
    printable.trim().chars().take(4_000).collect()
}

/// Speech-to-text for one inbound voice note. No provider
/// is configured in this build, so the intake passes
/// `None`; a failed or slow call leaves the artifact
/// unchanged. The caller bounds the call by its deadline.
pub trait VoiceTranscriber: Send + Sync {
    fn transcribe<'a>(
        &'a self,
        space_id: &'a str,
        user_id: &'a str,
        audio: &'a [u8],
        mime_type: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
}

/// One named-queue job as the in-memory queue sees it
/// (TS `OrderedJob` in `named-queue-order.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderedJob {
    pub key: Option<String>,
    /// When it was first queued; replacing it keeps its place.
    pub place: i64,
    pub due_at_ms: i64,
    pub running: bool,
    pub follower: bool,
}

/// `PENDING_UNTIL_SQL` over jobs held in memory: when the
/// last job queued ahead of the one keyed `except_key` is
/// due (all of them while that one is not queued), and
/// whether that one is recorded at all.
pub fn queued_ahead(jobs: &[OrderedJob], except_key: Option<&str>) -> (Option<i64>, bool) {
    let own = except_key.and_then(|key| jobs.iter().find(|job| job.key.as_deref() == Some(key)));
    let until = jobs
        .iter()
        .filter(|job| {
            except_key.is_none_or(|key| job.key.as_deref() != Some(key))
                && own.is_none_or(|own| job.place < own.place)
        })
        .map(|job| job.due_at_ms)
        .max();
    (until, own.is_some())
}

/// `RELEASE_FOLLOWERS_SQL` over jobs held in memory: the
/// followers at the head, in their order, up to the first
/// job that is not one or is running; the job keyed
/// `except_key` is left out.
pub fn head_followers(jobs: &[OrderedJob], except_key: Option<&str>) -> Vec<OrderedJob> {
    let mut queued: Vec<&OrderedJob> = jobs
        .iter()
        .filter(|job| except_key.is_none_or(|key| job.key.as_deref() != Some(key)))
        .collect();
    queued.sort_by(|a, b| a.due_at_ms.cmp(&b.due_at_ms).then(a.place.cmp(&b.place)));
    let leader_due = queued
        .iter()
        .find(|job| job.running || !job.follower)
        .map(|job| job.due_at_ms);
    queued
        .into_iter()
        .filter(|job| {
            job.follower && !job.running && leader_due.is_none_or(|due| job.due_at_ms < due)
        })
        .cloned()
        .collect()
}

struct BudgetState {
    free: usize,
    waiting: VecDeque<BudgetEntry>,
}

struct BudgetEntry {
    id: u64,
    bytes: usize,
    grant: tokio::sync::oneshot::Sender<()>,
    granted: Arc<std::sync::atomic::AtomicBool>,
}

/// Bytes this process holds in memory for chat-app files
/// being downloaded (TS `createDownloadBudget`): each
/// download reserves what it may take before it starts
/// and gives it back once it has settled. Reservations
/// are granted in arrival order, and one larger than the
/// whole budget is clamped and runs alone.
pub struct DownloadBudget {
    total: usize,
    state: tokio::sync::Mutex<BudgetState>,
    next_id: std::sync::atomic::AtomicU64,
}

/// A held download reservation; dropping it frees the
/// bytes and wakes the next waiter that fits.
pub struct DownloadGuard {
    budget: Arc<DownloadBudget>,
    bytes: usize,
    released: bool,
}

impl DownloadBudget {
    pub fn new(total_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            total: total_bytes,
            state: tokio::sync::Mutex::new(BudgetState {
                free: total_bytes,
                waiting: VecDeque::new(),
            }),
            next_id: std::sync::atomic::AtomicU64::new(1),
        })
    }

    async fn drain(state: &mut BudgetState) {
        while let Some(front) = state.waiting.front() {
            if front.bytes > state.free {
                break;
            }
            let entry = state.waiting.pop_front().expect("front checked");
            state.free -= entry.bytes;
            entry
                .granted
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = entry.grant.send(());
        }
    }

    /// Waits until `bytes` fit in what is left. None means
    /// the deadline passed first and nothing is held.
    pub async fn acquire(
        self: &Arc<Self>,
        bytes: usize,
        deadline: Option<Instant>,
    ) -> Option<DownloadGuard> {
        let need = bytes.min(self.total);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let was_granted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let my_id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        {
            let mut state = self.state.lock().await;
            state.waiting.push_back(BudgetEntry {
                id: my_id,
                bytes: need,
                grant: tx,
                granted: Arc::clone(&was_granted),
            });
            Self::drain(&mut state).await;
        }
        let granted = match deadline {
            None => rx.await.is_ok(),
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                matches!(tokio::time::timeout(remaining, rx).await, Ok(Ok(())))
            }
        };
        if granted || was_granted.load(std::sync::atomic::Ordering::SeqCst) {
            // Granted (possibly just as the deadline passed):
            // the reservation was taken, so hand it over.
        } else {
            // Timed out unseen: drop our own place so what
            // queued behind us may now fit.
            let mut state = self.state.lock().await;
            state.waiting.retain(|entry| entry.id != my_id);
            Self::drain(&mut state).await;
            return None;
        }
        Some(DownloadGuard {
            budget: Arc::clone(self),
            bytes: need,
            released: false,
        })
    }

    async fn release(&self, need: usize) {
        let mut state = self.state.lock().await;
        state.free = (state.free + need).min(self.total);
        Self::drain(&mut state).await;
    }
}

impl DownloadGuard {
    /// Gives the reservation back now (dropping does the
    /// same, from the next await point).
    pub async fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.budget.release(self.bytes).await;
    }
}

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let budget = Arc::clone(&self.budget);
        let need = self.bytes;
        // The guard may drop outside a runtime (a task
        // aborted at shutdown); freeing is best-effort.
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(async move { budget.release(need).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(key: &str, place: i64, due: i64, running: bool, follower: bool) -> OrderedJob {
        OrderedJob {
            key: Some(key.into()),
            place,
            due_at_ms: due,
            running,
            follower,
        }
    }

    #[test]
    fn keys_and_due_match_ts_shapes() {
        assert_eq!(
            settle_job_key("telegram", "42"),
            "messaging.inbound_settle:[\"telegram\",\"42\"]"
        );
        assert_eq!(settle_queue("id1"), "messaging.inbound:id1");
        assert_eq!(
            messaging_message_nonce("slack", "1.2"),
            "messaging:slack:1.2"
        );
        assert_eq!(
            messaging_attachment_nonce("slack", "1.2", 3),
            "messaging-attachment:slack:1.2:3"
        );
        assert_eq!(
            files_not_received_key("slack", "1.2"),
            "files-not-received:slack:1.2"
        );
        assert_eq!(settle_due_at_ms(0), (30 * 60 + 60) * 1000);
    }

    #[test]
    fn mime_and_refusal_rules() {
        assert_eq!(
            inbound_attachment_mime_type("voice.ogg", "audio/ogg; codecs=opus"),
            "audio/ogg"
        );
        assert_eq!(inbound_attachment_mime_type("photo.jpg", ""), "image/jpeg");
        assert_eq!(
            inbound_attachment_refusal("x.bin", "application/octet-stream", None, 10),
            Some("unsupported type")
        );
        assert_eq!(
            inbound_attachment_refusal("x.pdf", "application/pdf", Some(11), 10),
            Some("too large")
        );
        // Type is judged before size.
        assert_eq!(
            inbound_attachment_refusal("x.bin", "application/octet-stream", Some(11), 10),
            Some("unsupported type")
        );
        assert_eq!(
            inbound_attachment_refusal("x.pdf", "application/pdf", Some(10), 10),
            None
        );
        assert_eq!(
            unavailable_file_line("a/b: c.pdf", Some("too large")),
            "[file: a/b: c.pdf (unavailable: too large)]"
        );
    }

    #[test]
    fn transcript_normalization() {
        assert_eq!(normalize_voice_transcript(None), "");
        assert_eq!(
            normalize_voice_transcript(Some("  hi\tthere\n")),
            "hi\tthere"
        );
        assert_eq!(
            normalize_voice_transcript(Some("a\u{0}b\u{7f}c\u{85}d\u{1}e")),
            "abcde"
        );
        let long = "x".repeat(4_500);
        assert_eq!(
            normalize_voice_transcript(Some(&long)).chars().count(),
            4_000
        );
    }

    #[test]
    fn queued_ahead_and_head_followers() {
        let jobs = vec![
            job("a", 1, 100, false, false),
            job("b", 2, 300, false, true),
            job("c", 3, 200, false, true),
        ];
        assert_eq!(queued_ahead(&jobs, Some("b")), (Some(100), true));
        assert_eq!(queued_ahead(&jobs, Some("a")), (None, true));
        assert_eq!(queued_ahead(&jobs, Some("zz")), (Some(300), false));
        assert_eq!(queued_ahead(&jobs, None), (Some(300), false));
        // Head followers: followers due before the first
        // non-follower (or running job) in due order.
        let jobs = vec![
            job("leader", 1, 500, false, false),
            job("f1", 2, 100, false, true),
            job("f2", 3, 200, false, true),
        ];
        let heads = head_followers(&jobs, None);
        assert_eq!(
            heads.iter().map(|j| j.key.as_deref()).collect::<Vec<_>>(),
            vec![Some("f1"), Some("f2")]
        );
        // A running job at the head ends the release.
        let mut jobs2 = jobs.clone();
        jobs2[1].running = true;
        assert!(head_followers(&jobs2, None).is_empty());
        // The excepted job is left out.
        let heads = head_followers(&jobs, Some("f1"));
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].key.as_deref(), Some("f2"));
    }

    #[tokio::test]
    async fn budget_grants_in_order_and_clamps_oversize() {
        let budget = DownloadBudget::new(40);
        let mut first = budget.acquire(40, None).await.unwrap();
        let second = budget.clone();
        let waiter = tokio::spawn(async move { second.acquire(10, None).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        first.release().await;
        let guard = waiter.await.unwrap().unwrap();
        drop(guard);
        // Larger than the whole budget: clamped, runs alone.
        let big = budget.acquire(1_000, None).await.unwrap();
        let other = budget.clone();
        let waiter = tokio::spawn(async move {
            other
                .acquire(1, Some(Instant::now() + Duration::from_millis(40)))
                .await
        });
        let timed_out = waiter.await.unwrap();
        assert!(timed_out.is_none());
        drop(big);
    }

    #[tokio::test]
    async fn budget_timeout_lets_next_fit() {
        let budget = DownloadBudget::new(30);
        let held = budget.acquire(20, None).await.unwrap();
        let impatient = {
            let b = budget.clone();
            tokio::spawn(async move {
                b.acquire(25, Some(Instant::now() + Duration::from_millis(40)))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let patient = {
            let b = budget.clone();
            tokio::spawn(async move { b.acquire(10, None).await })
        };
        assert!(impatient.await.unwrap().is_none());
        // The timed-out head no longer blocks the smaller one.
        let guard = tokio::time::timeout(Duration::from_secs(2), patient)
            .await
            .expect("fits")
            .unwrap()
            .unwrap();
        drop(guard);
        drop(held);
    }
}
