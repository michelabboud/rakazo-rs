//! Tool-router sessions (S2/S3): one directory session per
//! owner, kept in memory, checked with GET before use and
//! created anew when the check fails. Session creation is
//! never retried.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{Value, json};

use super::client::ComposioClient;
use super::errors::ApiError;
use crate::apps::provider::CancelSignal;

/// The optional parts of a create-session call (S3; the
/// execute session's toolkits and account pins are CON-21).
#[derive(Clone, Default)]
pub struct SessionCreate {
    pub toolkits_enable: Vec<String>,
    pub connected_accounts: Option<Value>,
    pub multi_account: bool,
}

pub struct SessionCache {
    client: ComposioClient,
    sessions: Mutex<HashMap<String, String>>,
}

impl SessionCache {
    pub fn new(client: ComposioClient) -> Self {
        Self {
            client,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// The owner's directory session (S2).
    pub async fn session_for(
        &self,
        owner: &str,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<String, ApiError> {
        let existing = self
            .sessions
            .lock()
            .expect("session cache lock")
            .get(owner)
            .cloned();
        if let Some(session_id) = existing {
            let path = format!("/api/v3.1/tool_router/session/{session_id}");
            match self
                .client
                .request(reqwest::Method::GET, &path, &[], None, true, signal, deadline)
                .await
            {
                Ok(_) => return Ok(session_id),
                Err(_) => {
                    self.sessions
                        .lock()
                        .expect("session cache lock")
                        .remove(owner);
                }
            }
        }
        let created = self
            .create(owner, &SessionCreate::default(), signal, deadline)
            .await?;
        self.sessions
            .lock()
            .expect("session cache lock")
            .insert(owner.to_string(), created.clone());
        Ok(created)
    }

    /// Create a session with the full field set (S3).
    pub async fn create(
        &self,
        owner: &str,
        create: &SessionCreate,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<String, ApiError> {
        let mut body = serde_json::Map::new();
        body.insert("user_id".to_string(), Value::String(owner.to_string()));
        body.insert(
            "manage_connections".to_string(),
            json!({ "enable": false }),
        );
        body.insert("workbench".to_string(), json!({ "enable": false }));
        if !create.toolkits_enable.is_empty() {
            body.insert(
                "toolkits".to_string(),
                json!({ "enable": create.toolkits_enable }),
            );
        }
        if let Some(accounts) = &create.connected_accounts {
            body.insert("connected_accounts".to_string(), accounts.clone());
        }
        if create.multi_account {
            body.insert(
                "multi_account".to_string(),
                json!({
                    "enable": true,
                    "max_accounts_per_toolkit": 10,
                    "require_explicit_selection": true,
                }),
            );
        }
        let answer = self
            .client
            .request(
                reqwest::Method::POST,
                "/api/v3.1/tool_router/session",
                &[],
                Some(&Value::Object(body)),
                false,
                signal,
                deadline,
            )
            .await?;
        answer
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                ApiError::new(
                    None,
                    "session create answer has no session_id",
                )
            })
    }
}
