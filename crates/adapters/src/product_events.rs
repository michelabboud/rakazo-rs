//! Product analytics sender (ACC-9 P1-P8): content-free events to
//! PostHog, batched, with pseudonymous ids. Callers build events from
//! the contract types; this crate receives the event name and its
//! fields and never sees an account id leave the server.
//! TS source: packages/adapters/src/analytics/product-analytics.ts.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const MAX_PENDING: usize = 256;
const BATCH_DELAY: Duration = Duration::from_secs(1);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_HOST: &str = "https://us.i.posthog.com";

/// The identity a capture deduplicates on (TS `identity`): the same
/// id at the same time is the same event, across key rotations.
#[derive(Clone, Debug)]
pub struct EventIdentity {
    pub id: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone)]
enum Sink {
    Off,
    Log,
    Posthog {
        key: String,
        secret: String,
        endpoint: String,
        client: reqwest::Client,
        state: Arc<Mutex<SendState>>,
    },
}

#[derive(Default)]
struct SendState {
    pending: Vec<Value>,
    timer: Option<tokio::task::JoinHandle<()>>,
    sending: Option<tokio::task::JoinHandle<()>>,
}

/// Live senders, for the shutdown flush (P8). Registration is weak:
/// a dropped sender leaves the list on the next sweep.
static SENDERS: Mutex<Vec<Weak<Sink>>> = Mutex::new(Vec::new());

/// The batching analytics sender. Clones share one queue.
#[derive(Clone)]
pub struct ProductEvents {
    sink: Arc<Sink>,
}

impl ProductEvents {
    fn new(sink: Sink) -> Self {
        let arc = Arc::new(sink);
        if let Ok(mut senders) = SENDERS.lock() {
            senders.retain(|weak| weak.upgrade().is_some());
            senders.push(Arc::downgrade(&arc));
        }
        Self { sink: arc }
    }

    /// A sender that never sends (P1's off states).
    pub fn off() -> Self {
        Self::new(Sink::Off)
    }

    /// From deployment env through `get` (P1). A bad configuration
    /// warns once and leaves the sender off; the server still starts.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let provider = get("ANALYTICS_PROVIDER");
        match provider.as_deref() {
            None | Some("") | Some("none") => return Self::off(),
            Some("emulator") => {
                if get("NODE_ENV").as_deref() == Some("production") {
                    return Self::off();
                }
                return Self::new(Sink::Log);
            }
            _ => {}
        }
        let key = get("ANALYTICS_KEY").map(|v| v.trim().to_owned());
        let secret = get("ANALYTICS_PSEUDONYM_SECRET").map(|v| v.trim().to_owned());
        let host_text = get("ANALYTICS_HOST")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_HOST.to_owned());
        let valid = provider.as_deref() == Some("posthog")
            && key.as_deref().is_some_and(|v| !v.is_empty())
            && secret.as_deref().is_some_and(|v| !v.is_empty());
        let endpoint = valid.then(|| batch_endpoint(&host_text)).flatten();
        match (key, secret, endpoint) {
            (Some(key), Some(secret), Some(endpoint)) => {
                Self::from_posthog_config(endpoint, key, secret, default_client())
            }
            _ => {
                tracing::warn!(
                    "Product analytics disabled: check ANALYTICS_PROVIDER, ANALYTICS_KEY, ANALYTICS_HOST and ANALYTICS_PSEUDONYM_SECRET."
                );
                Self::off()
            }
        }
    }

    /// Build a PostHog sender for an already-validated endpoint.
    /// `from_env` uses it after the P1 checks; tests point it at a
    /// local collector.
    pub fn from_posthog_config(
        endpoint: String,
        key: String,
        secret: String,
        client: reqwest::Client,
    ) -> Self {
        Self::new(Sink::Posthog {
            key,
            secret,
            endpoint,
            client,
            state: Arc::new(Mutex::new(SendState::default())),
        })
    }

    /// Whether anything can leave the server (tests, gates).
    pub fn is_enabled(&self) -> bool {
        !matches!(*self.sink, Sink::Off)
    }

    fn distinct_id(&self, secret: &str, user_id: &str) -> String {
        format!("product:{}", hmac_hex(secret, &format!("user:{user_id}")))
    }

    fn enqueue(&self, event: Value) {
        let Sink::Posthog { state, .. } = &*self.sink else {
            return;
        };
        let mut state = state.lock().expect("product events state");
        state.pending.push(event);
        if state.timer.is_none() {
            let sender = self.clone();
            state.timer = Some(tokio::spawn(async move {
                tokio::time::sleep(BATCH_DELAY).await;
                sender.flush().await;
            }));
        }
    }

    /// Queue one event (P3-P6). `fields` are the event's own
    /// properties, built by the caller from the contract type;
    /// `tags` become `$feature/<experiment>` properties.
    pub fn capture(
        &self,
        user_id: &str,
        name: &str,
        fields: Map<String, Value>,
        identity: Option<&EventIdentity>,
        tags: &[(String, String)],
    ) {
        if user_id.is_empty() || name.is_empty() {
            return;
        }
        match &*self.sink {
            Sink::Off => {}
            Sink::Log => {
                let mut event = Map::new();
                event.insert("name".to_owned(), Value::String(name.to_owned()));
                event.extend(fields);
                let event_value = Value::Object(event);
                tracing::info!(
                    analytics_event = %event_value,
                    experiments = ?tags,
                    "analytics event"
                );
            }
            Sink::Posthog { secret, state, .. } => {
                let queued = {
                    let state = state.lock().expect("product events state");
                    state.pending.len()
                };
                if queued >= MAX_PENDING {
                    return;
                }
                let uuid = match identity {
                    Some(identity) => {
                        let hash = hmac_hex(secret, &format!("{name}:{}", identity.id));
                        format!(
                            "{}-{}-4{}-a{}-{}",
                            &hash[0..8],
                            &hash[8..12],
                            &hash[13..16],
                            &hash[17..20],
                            &hash[20..32]
                        )
                    }
                    None => random_uuid(),
                };
                let at = identity.map(|i| i.at).unwrap_or_else(Utc::now);
                let mut properties = fields;
                for (key, variant) in tags {
                    properties.insert(format!("$feature/{key}"), Value::String(variant.clone()));
                }
                properties.insert("source".to_owned(), Value::String("product".to_owned()));
                properties.insert("$geoip_disable".to_owned(), Value::Bool(true));
                properties.insert("$process_person_profile".to_owned(), Value::Bool(false));
                self.enqueue(json!({
                    "event": name,
                    "distinct_id": self.distinct_id(secret, user_id),
                    "uuid": uuid,
                    "timestamp": at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                    "properties": properties,
                }));
            }
        }
    }

    /// Set person properties (P7): the allowlisted fields only, at
    /// least one of them; anything else drops the call whole.
    pub fn set_person_properties(&self, user_id: &str, properties: Map<String, Value>) {
        if user_id.is_empty() || !valid_person_properties(&properties) {
            return;
        }
        match &*self.sink {
            Sink::Off => {}
            Sink::Log => {
                let properties_value = Value::Object(properties);
                tracing::info!(
                    analytics_person = %properties_value,
                    "analytics person properties"
                );
            }
            Sink::Posthog { secret, state, .. } => {
                let queued = {
                    let state = state.lock().expect("product events state");
                    state.pending.len()
                };
                if queued >= MAX_PENDING {
                    return;
                }
                self.enqueue(json!({
                    "event": "$set",
                    "distinct_id": self.distinct_id(secret, user_id),
                    "uuid": random_uuid(),
                    "timestamp": Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                    "properties": {
                        "$set": properties,
                        "source": "product",
                        "$geoip_disable": true,
                    },
                }));
            }
        }
    }

    /// Link an anonymous visitor id to the person (P7, TS
    /// `aliasVisitor`): 8-128 chars of `[A-Za-z0-9._-]` or nothing.
    pub fn alias_visitor(&self, user_id: &str, visitor_id: &str) {
        if user_id.is_empty() || !valid_visitor_id(visitor_id) {
            return;
        }
        match &*self.sink {
            Sink::Off => {}
            Sink::Log => {
                tracing::info!("analytics alias visitor");
            }
            Sink::Posthog { secret, state, .. } => {
                let queued = {
                    let state = state.lock().expect("product events state");
                    state.pending.len()
                };
                if queued >= MAX_PENDING {
                    return;
                }
                self.enqueue(json!({
                    "event": "$identify",
                    "distinct_id": self.distinct_id(secret, user_id),
                    "uuid": random_uuid(),
                    "timestamp": Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                    "properties": {
                        "$anon_distinct_id": visitor_id,
                        "source": "product",
                        "$geoip_disable": true,
                    },
                }));
            }
        }
    }

    /// Send what waits and return when done (P8). One delivery at a
    /// time; a failure warns once and the batch is gone.
    pub async fn flush(&self) {
        let Sink::Posthog {
            key,
            endpoint,
            client,
            state,
            ..
        } = &*self.sink
        else {
            return;
        };
        loop {
            let handle = {
                let mut state = state.lock().expect("product events state");
                if let Some(timer) = state.timer.take() {
                    timer.abort();
                }
                if let Some(sending) = state.sending.take() {
                    sending
                } else if state.pending.is_empty() {
                    return;
                } else {
                    let batch = std::mem::take(&mut state.pending);
                    let task_key = key.clone();
                    let task_endpoint = endpoint.clone();
                    let task_client = client.clone();
                    let task = tokio::spawn(async move {
                        send_batch(&task_client, &task_endpoint, &task_key, batch).await;
                    });
                    state.sending = Some(task);
                    continue;
                }
            };
            let _ = handle.await;
        }
    }
}

async fn send_batch(client: &reqwest::Client, endpoint: &str, key: &str, batch: Vec<Value>) {
    let request = client
        .post(endpoint)
        .timeout(SEND_TIMEOUT)
        .json(&json!({ "api_key": key, "batch": batch }))
        .send();
    match request.await {
        Ok(response) if response.status().is_success() => {}
        _ => {
            // Never log collector responses, bodies, or credentials.
            tracing::warn!("Product analytics delivery failed.");
        }
    }
}

/// Flush every live sender (the mains' shutdown step, P8).
pub async fn flush_all_product_events() {
    let senders: Vec<Arc<Sink>> = {
        let mut senders = SENDERS.lock().expect("product events registry");
        senders.retain(|weak| weak.upgrade().is_some());
        senders.iter().filter_map(Weak::upgrade).collect()
    };
    for sink in senders {
        ProductEvents { sink }.flush().await;
    }
}

fn default_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// `POST <host>/batch/` (P2): the host is validated https, without
/// user, query or fragment.
fn batch_endpoint(host_text: &str) -> Option<String> {
    let mut host = reqwest::Url::parse(host_text).ok()?;
    if host.scheme() != "https"
        || !host.username().is_empty()
        || host.password().is_some()
        || host.query().is_some()
        || host.fragment().is_some()
    {
        return None;
    }
    if !host.path().ends_with('/') {
        host.set_path(&format!("{}/", host.path()));
    }
    host.join("batch/").ok().map(|url| url.to_string())
}

fn hmac_hex(secret: &str, message: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256 as Sha2;
    let mut mac =
        Hmac::<Sha2>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(message.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| {
            use std::io::Read;
            file.read_exact(&mut bytes)
        })
        .is_ok();
    if !filled {
        let mixed = Sha256::digest(
            format!(
                "{}:{}:{:x}",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().unwrap_or_default(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            )
            .as_bytes(),
        );
        bytes.copy_from_slice(&mixed[..16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn valid_person_properties(properties: &Map<String, Value>) -> bool {
    if properties.is_empty() {
        return false;
    }
    properties.iter().all(|(key, value)| {
        let Some(text) = value.as_str() else {
            return false;
        };
        match key.as_str() {
            "billingCustomerId" => {
                !text.is_empty()
                    && text.len() <= 128
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            }
            "signupSurveyReason" => {
                let len = utf16_len(text);
                (1..=2000).contains(&len)
            }
            "signupSurveySource" => {
                let len = utf16_len(text);
                (1..=500).contains(&len)
            }
            _ => false,
        }
    })
}

fn valid_visitor_id(visitor_id: &str) -> bool {
    (8..=128).contains(&visitor_id.len())
        && visitor_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn off_by_default_and_bad_config() {
        for pairs in [
            &[][..],
            &[("ANALYTICS_PROVIDER", "none")],
            &[
                ("ANALYTICS_PROVIDER", "posthog"),
                ("ANALYTICS_HOST", "https://h.test"),
            ],
            &[
                ("ANALYTICS_PROVIDER", "posthog"),
                ("ANALYTICS_KEY", "k"),
                ("ANALYTICS_PSEUDONYM_SECRET", "s"),
                ("ANALYTICS_HOST", "http://h.test"),
            ],
            &[
                ("ANALYTICS_PROVIDER", "posthog"),
                ("ANALYTICS_KEY", "k"),
                ("ANALYTICS_PSEUDONYM_SECRET", "s"),
                ("ANALYTICS_HOST", "https://user:pass@h.test"),
            ],
            &[
                ("ANALYTICS_PROVIDER", "mystery"),
                ("ANALYTICS_KEY", "k"),
                ("ANALYTICS_PSEUDONYM_SECRET", "s"),
            ],
        ] {
            assert!(
                !ProductEvents::from_env(env_of(pairs)).is_enabled(),
                "off for {pairs:?}"
            );
        }
        let on = ProductEvents::from_env(env_of(&[
            ("ANALYTICS_PROVIDER", "posthog"),
            ("ANALYTICS_KEY", "k"),
            ("ANALYTICS_PSEUDONYM_SECRET", "s"),
            ("ANALYTICS_HOST", "https://collector.example.test"),
        ]));
        assert!(on.is_enabled());
        assert!(
            ProductEvents::from_env(env_of(&[("ANALYTICS_PROVIDER", "emulator")])).is_enabled()
        );
        assert!(
            !ProductEvents::from_env(env_of(&[
                ("ANALYTICS_PROVIDER", "emulator"),
                ("NODE_ENV", "production"),
            ]))
            .is_enabled()
        );
    }

    #[test]
    fn batch_endpoint_rules() {
        assert_eq!(
            batch_endpoint("https://collector.example.test").as_deref(),
            Some("https://collector.example.test/batch/")
        );
        assert_eq!(
            batch_endpoint("https://collector.example.test/base").as_deref(),
            Some("https://collector.example.test/base/batch/")
        );
        assert_eq!(batch_endpoint("http://collector.example.test"), None);
        assert_eq!(batch_endpoint("https://u:p@collector.example.test"), None);
        assert_eq!(batch_endpoint("https://collector.example.test/?x=1"), None);
        assert_eq!(batch_endpoint("https://collector.example.test/#f"), None);
        assert_eq!(batch_endpoint("not a url"), None);
    }

    #[test]
    fn person_properties_and_visitor_validation() {
        let props = |pairs: &[(&str, &str)]| -> Map<String, Value> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), Value::String((*v).to_owned())))
                .collect()
        };
        assert!(!valid_person_properties(&props(&[])));
        assert!(valid_person_properties(&props(&[(
            "billingCustomerId",
            "cus_1"
        )])));
        assert!(!valid_person_properties(&props(&[(
            "billingCustomerId",
            "a@b.test"
        )])));
        assert!(!valid_person_properties(&props(&[("email", "a@b.test")])));
        assert!(valid_person_properties(&props(&[(
            "signupSurveyReason",
            "Automate inbox"
        )])));
        assert!(!valid_person_properties(&props(&[(
            "signupSurveyReason",
            ""
        )])));
        assert!(valid_visitor_id("0196e5a2-3b7c-7f1e-9a4b-1234567890ab"));
        assert!(!valid_visitor_id("short"));
        assert!(!valid_visitor_id("person@example.test"));
    }
}
