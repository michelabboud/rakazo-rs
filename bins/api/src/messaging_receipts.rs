//! MSG-10: inbound receipts (TS
//! `messaging-receipts.ts`, D12): a typing-capable platform
//! is told at once; a reaction-capable one only after 60 s,
//! and only when the run still has not answered. Each send
//! is bounded by a 2 s timeout and failures are logged,
//! never propagated. Timers end with the process.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rakazo_adapters::messaging_rest::{Receipt, descriptor};
use rakazo_adapters::object_storage::BoxFuture;

/// How long a reaction-capable platform waits before the
/// receipt goes on a still-unanswered message (TS
/// `RECEIPT_DELAY_MS.reaction`).
const REACTION_DELAY: Duration = Duration::from_secs(60);
/// One receipt send's bound (TS `RECEIPT_TIMEOUT_MS`).
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Sends one platform receipt (TS surface `acknowledge`:
/// typing starts a typing indicator, reaction adds the
/// `eyes` reaction).
pub trait ReceiptSender: Send + Sync {
    fn acknowledge<'a>(
        &'a self,
        thread_id: &'a str,
        handle: &'a str,
        receipt: Receipt,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// Answers whether the run behind a message has answered
/// yet (TS `handled`): failure only delays the receipt.
pub type HandledCheck = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// The receipt scheduler (TS `createMessagingReceipts`).
pub struct MessagingReceipts {
    sender: Arc<dyn ReceiptSender>,
    stopped: Arc<AtomicBool>,
    reaction_delay: Duration,
}

impl MessagingReceipts {
    pub fn new(sender: Arc<dyn ReceiptSender>) -> Self {
        Self::with_reaction_delay(sender, REACTION_DELAY)
    }

    /// Test seam: a shorter reaction delay (TS uses fake
    /// timers for the same assertion).
    pub fn with_reaction_delay(sender: Arc<dyn ReceiptSender>, reaction_delay: Duration) -> Self {
        Self {
            sender,
            stopped: Arc::new(AtomicBool::new(false)),
            reaction_delay,
        }
    }

    /// Schedules the receipt for one inbound message when
    /// its platform has one (TS `acknowledge`).
    pub fn acknowledge(&self, thread_id: &str, handle: &str, handled: HandledCheck) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(receipt) = receipt_capability(thread_id) else {
            return;
        };
        let sender = self.sender.clone();
        let reaction_delay = self.reaction_delay;
        let stopped = self.stopped.clone();
        let thread_id = thread_id.to_owned();
        let handle = handle.to_owned();
        tokio::spawn(async move {
            if receipt == Receipt::Reaction {
                tokio::time::sleep(reaction_delay).await;
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                if handled().await || stopped.load(Ordering::SeqCst) {
                    return;
                }
            }
            let send = sender.acknowledge(&thread_id, &handle, receipt);
            match tokio::time::timeout(RECEIPT_TIMEOUT, send).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::error!(%error, "messaging receipt error");
                }
                Err(_) => {
                    tracing::error!("messaging receipt error: timed out");
                }
            }
        });
    }

    /// Ends every pending timer (TS `stop`).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

/// The receipt a thread's platform supports, if any (TS
/// `providerOfThreadId` then the platform capability):
/// named Telegram bots read as the telegram descriptor.
fn receipt_capability(thread_id: &str) -> Option<Receipt> {
    let provider = thread_id.split(':').next().unwrap_or_default();
    if let Some(found) = descriptor(provider) {
        return found.capabilities.receipt;
    }
    if provider.starts_with("telegram") {
        return descriptor("telegram").and_then(|found| found.capabilities.receipt);
    }
    None
}

/// The REST sender (TS chat-sdk adapters): Slack adds an
/// `eyes` reaction with the static bot token; Telegram
/// starts a typing action with its bot token. Workspace
/// installation tokens are not reachable from here (the
/// thread carries no installation), so workspace receipts
/// are skipped when no static token is configured.
pub struct RestReceiptSender {
    slack_token: Option<String>,
    telegram_tokens: HashMap<String, String>,
    client: reqwest::Client,
}

impl RestReceiptSender {
    pub fn new(slack_token: Option<String>, telegram_tokens: HashMap<String, String>) -> Self {
        Self {
            slack_token,
            telegram_tokens,
            client: reqwest::Client::new(),
        }
    }
}

impl ReceiptSender for RestReceiptSender {
    fn acknowledge<'a>(
        &'a self,
        thread_id: &'a str,
        handle: &'a str,
        receipt: Receipt,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (provider, target) = thread_id.split_once(':').unwrap_or((thread_id, ""));
            match receipt {
                Receipt::Reaction => {
                    let Some(token) = &self.slack_token else {
                        return Ok(());
                    };
                    let response = self
                        .client
                        .post("https://slack.com/api/reactions.add")
                        .bearer_auth(token)
                        .json(&serde_json::json!({
                            "channel": target,
                            "timestamp": handle,
                            "name": "eyes",
                        }))
                        .send()
                        .await
                        .map_err(|error| error.to_string())?;
                    if response.status().is_success() {
                        Ok(())
                    } else {
                        Err(format!("slack receipt failed: {}", response.status()))
                    }
                }
                Receipt::Typing => {
                    let Some(token) = self
                        .telegram_tokens
                        .get(provider)
                        .or_else(|| self.telegram_tokens.get("telegram"))
                    else {
                        return Ok(());
                    };
                    let chat_id: serde_json::Value = target
                        .parse::<i64>()
                        .map_or_else(|_| serde_json::json!(target), |id| serde_json::json!(id));
                    let url = format!("https://api.telegram.org/bot{token}/sendChatAction");
                    let response = self
                        .client
                        .post(&url)
                        .json(&serde_json::json!({
                            "chat_id": chat_id,
                            "action": "typing",
                        }))
                        .send()
                        .await
                        .map_err(|error| error.to_string())?;
                    if response.status().is_success() {
                        Ok(())
                    } else {
                        Err(format!("telegram receipt failed: {}", response.status()))
                    }
                }
            }
        })
    }
}
