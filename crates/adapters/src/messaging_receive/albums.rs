//! Telegram media albums (W20): messages sharing a chat,
//! topic and `media_group_id` are one message. Parts are
//! collected until a second has passed since the newest,
//! keeping at most the ten newest by id; every webhook
//! answer of the group waits for that one result and
//! shares it. Free of HTTP types so polling (MSG-13)
//! reuses it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::messaging_twa::{Departures, MessagingInboundAttachment};

/// How long after the newest part an album settles.
const ALBUM_SETTLE_MS: u64 = 1_000;
/// At most this many newest parts the combined message keeps.
const ALBUM_MAX_PARTS: usize = 10;

/// One message of a Telegram album, parsed (links not yet
/// rendered; combining chooses the text).
#[derive(Clone, Debug)]
pub struct AlbumPart {
    pub message_id: i64,
    /// Adapter-native thread id (before provider rewrite).
    pub thread_id: String,
    pub is_direct: bool,
    pub from: String,
    pub from_label: Option<String>,
    pub sent_at_secs: Option<i64>,
    /// Raw text or caption.
    pub text: String,
    /// The message's entities (offsets into `text`).
    pub entities: Vec<serde_json::Value>,
    pub files: Vec<MessagingInboundAttachment>,
    pub media_url: Option<String>,
    pub mentions_bot: bool,
    pub channel_name: Option<String>,
    pub departures: Option<Departures>,
    pub sender_is_bot: Option<bool>,
}

/// Albums are per adapter, chat, topic and media group.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AlbumKey {
    pub adapter_name: String,
    pub chat_id: i64,
    pub topic: Option<i64>,
    pub media_group_id: String,
}

struct AlbumState {
    parts: Vec<AlbumPart>,
    generation: u64,
    newest_at: Instant,
    result: Option<Vec<AlbumPart>>,
}

struct AlbumEntry {
    state: Mutex<AlbumState>,
    done: Notify,
}

/// A submitted part's claim on the shared result.
pub struct AlbumTicket {
    entry: Arc<AlbumEntry>,
}

/// Collects in-flight albums process-wide.
pub struct AlbumCollector {
    map: Arc<Mutex<HashMap<AlbumKey, Arc<AlbumEntry>>>>,
}

impl Default for AlbumCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl AlbumCollector {
    pub fn new() -> Self {
        Self {
            map: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Adds one part to its album (starting the settle
    /// timer for a new group) and answers the ticket
    /// every part waits on.
    pub fn submit(&self, key: AlbumKey, part: AlbumPart) -> AlbumTicket {
        let entry = {
            let mut map = self.map.lock().expect("album map poisoned");
            match map.get(&key) {
                Some(entry) => entry.clone(),
                None => {
                    let entry = Arc::new(AlbumEntry {
                        state: Mutex::new(AlbumState {
                            parts: Vec::new(),
                            generation: 0,
                            newest_at: Instant::now(),
                            result: None,
                        }),
                        done: Notify::new(),
                    });
                    map.insert(key.clone(), entry.clone());
                    self.spawn_finalizer(key, entry.clone());
                    entry
                }
            }
        };
        {
            let mut state = entry.state.lock().expect("album state poisoned");
            state.parts.push(part);
            state.generation += 1;
            state.newest_at = Instant::now();
        }
        AlbumTicket { entry }
    }

    /// Waits until the album settles and answers the parts
    /// in message-id order (at most the ten newest).
    pub async fn finish(&self, ticket: &AlbumTicket) -> Vec<AlbumPart> {
        let notified = ticket.entry.done.notified();
        tokio::pin!(notified);
        // Register interest before checking, so a settle
        // between check and wait is not missed.
        notified.as_mut().enable();
        loop {
            {
                let state = ticket.entry.state.lock().expect("album state poisoned");
                if let Some(result) = &state.result {
                    return result.clone();
                }
            }
            notified.as_mut().await;
        }
    }

    fn spawn_finalizer(&self, key: AlbumKey, entry: Arc<AlbumEntry>) {
        let map = self.map.clone();
        tokio::spawn(async move {
            loop {
                let generation = { entry.state.lock().expect("album state poisoned").generation };
                tokio::time::sleep(Duration::from_millis(ALBUM_SETTLE_MS)).await;
                let mut state = entry.state.lock().expect("album state poisoned");
                if state.result.is_some() {
                    return;
                }
                if state.generation != generation {
                    continue;
                }
                if state.newest_at.elapsed() < Duration::from_millis(ALBUM_SETTLE_MS) {
                    continue;
                }
                let mut parts = std::mem::take(&mut state.parts);
                parts.sort_by_key(|part| part.message_id);
                if parts.len() > ALBUM_MAX_PARTS {
                    parts.drain(..parts.len() - ALBUM_MAX_PARTS);
                }
                state.result = Some(parts);
                drop(state);
                entry.done.notify_waiters();
                map.lock().expect("album map poisoned").remove(&key);
                return;
            }
        });
    }
}
