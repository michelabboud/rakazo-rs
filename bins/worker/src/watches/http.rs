//! The `http` watch kind (MEM-20 H1–H4): a structured public GET
//! through the safe fetch, port 443 only, fingerprint only stored
//! — endpoint data never becomes trusted instructions, and the
//! address never reaches a message, an error or a log. TS source:
//! `readHttp` in `routine-watch.ts`; the transport seam mirrors
//! TS's injectable `fetch`/`resolveHostname` deps.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, Method};
use serde_json::Value;

use rakazo_adapters::safe_http::{
    SafeHttpError, SafeHttpOptions, SafeHttpRequest, SafeHttpResponse, SystemResolver,
    fetch_safe_http_request,
};
use rakazo_contracts::routines::StoredRoutineWatchState;
use rakazo_core::routines::watch::{
    compare_reading, read_json_items, sha256, stable_stringify,
};

use super::{WatchError, WatchKind, WatchOutcome, WatchTarget};

/// The HTTP transport behind the kind (tests inject a fake).
#[async_trait]
pub trait WatchHttpFetch: Send + Sync {
    async fn get(&self, url: &str) -> Result<SafeHttpResponse, SafeHttpError>;
}

/// The production transport: the safe fetch at TS's limits.
pub struct SafeHttpFetch;

#[async_trait]
impl WatchHttpFetch for SafeHttpFetch {
    async fn get(&self, url: &str) -> Result<SafeHttpResponse, SafeHttpError> {
        fetch_safe_http_request(
            url,
            SafeHttpRequest {
                method: Method::GET,
                headers: HeaderMap::new(),
                body: None,
            },
            SafeHttpOptions {
                allowed_ports: &[443],
                timeout: Duration::from_secs(15),
                max_response_bytes: 1_000_000,
            },
            &SystemResolver,
        )
        .await
    }
}

pub struct HttpWatchKind {
    fetch: Arc<dyn WatchHttpFetch>,
}

impl HttpWatchKind {
    pub fn new(fetch: Arc<dyn WatchHttpFetch>) -> Self {
        Self { fetch }
    }
}

/// Only fixed categories leave this boundary in logs: error texts
/// may contain secrets (TS `httpFailureKind`).
fn http_failure_tag(error: &SafeHttpError) -> &'static str {
    match error {
        SafeHttpError::InvalidDestination | SafeHttpError::RefusedAddress => {
            "destination_refused"
        }
        SafeHttpError::DeadlineElapsed => "timeout",
        SafeHttpError::LookupFailed => "dns",
        SafeHttpError::ClientBuildFailed
        | SafeHttpError::RequestFailed
        | SafeHttpError::ResponseFailed => "transport",
    }
}

const DEPTH_LIMIT: usize = 64;

fn too_deeply_nested(value: &Value) -> bool {
    // TS bounds recursion in the shared comparators before handing
    // them external data: an object deeper than 64 fails the check.
    let mut pending: Vec<(&Value, usize)> = vec![(value, 0)];
    while let Some((value, depth)) = pending.pop() {
        match value {
            Value::Array(items) => {
                if depth > DEPTH_LIMIT {
                    return true;
                }
                for child in items {
                    if child.is_array() || child.is_object() {
                        pending.push((child, depth + 1));
                    }
                }
            }
            Value::Object(record) => {
                if depth > DEPTH_LIMIT {
                    return true;
                }
                for child in record.values() {
                    if child.is_array() || child.is_object() {
                        pending.push((child, depth + 1));
                    }
                }
            }
            _ => {}
        }
    }
    false
}

#[async_trait]
impl WatchKind for HttpWatchKind {
    async fn check(
        &self,
        target: &WatchTarget,
        now_iso: &str,
    ) -> Result<WatchOutcome, WatchError> {
        let url = target.watch.url.clone().unwrap_or_default();
        let response = match self.fetch.get(&url).await {
            Ok(response) => response,
            Err(error) => {
                let refused = error.is_refused();
                tracing::warn!(
                    routine_id = %target.id,
                    failure_kind = http_failure_tag(&error),
                    "routine.http_check_failed"
                );
                // Keep destination refusals permanent even when the
                // transport wraps one in its cause; never expose a
                // transport error's URL (it can carry a token).
                return Err(if refused {
                    WatchError::Permanent("Could not check the HTTPS endpoint.".to_owned())
                } else {
                    WatchError::Retry(Some("Could not check the HTTPS endpoint.".to_owned()))
                });
            }
        };
        let code = response.status.as_u16();
        if code == 408 || code == 429 || code >= 500 {
            return Err(WatchError::Retry(Some(format!(
                "HTTPS check returned status {code}."
            ))));
        }
        if !(200..300).contains(&code) {
            return Err(WatchError::Permanent(format!(
                "HTTPS check returned status {code}."
            )));
        }
        if response.truncated {
            return Err(WatchError::Permanent(
                "HTTPS check response is too large.".to_owned(),
            ));
        }
        let text = String::from_utf8_lossy(&response.body).into_owned();
        let reading = match serde_json::from_str::<Value>(&text) {
            Err(_) => {
                if target.watch.track.is_some() {
                    return Err(WatchError::Permanent(
                        "Tracked HTTP fields require a JSON response.".to_owned(),
                    ));
                }
                rakazo_core::routines::watch::Reading {
                    fingerprint: sha256(&text),
                    entries: None,
                    detail: None,
                    secrets: Vec::new(),
                    items: None,
                }
            }
            Ok(data) => {
                if too_deeply_nested(&data) {
                    return Err(WatchError::Permanent(
                        "HTTPS check JSON is too deeply nested.".to_owned(),
                    ));
                }
                // Store only a fingerprint: endpoint data must not
                // become trusted instructions or internal tool output.
                let fingerprint = match &target.watch.track {
                    Some(track) => read_json_items(&data, track, &[]).fingerprint,
                    None => sha256(&stable_stringify(&data)),
                };
                rakazo_core::routines::watch::Reading {
                    fingerprint,
                    entries: None,
                    detail: None,
                    secrets: Vec::new(),
                    items: None,
                }
            }
        };
        // Tracked HTTP readings carry no entries, so a condition
        // against one follows compareReading's plain path here; the
        // items form is the tool/command kinds' (MEM-26).
        let (changed, state) = compare_reading(
            target.watch_state.as_ref(),
            reading,
            now_iso,
            target.event_filter.as_ref(),
        )
        .map_err(WatchError::Permanent)?;
        Ok(WatchOutcome {
            changed,
            state: StoredRoutineWatchState {
                base: state,
                mcp: None,
            },
            batch: None,
            delay_ms: 0,
        })
    }
}
