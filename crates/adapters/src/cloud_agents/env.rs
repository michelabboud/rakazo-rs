//! Which cloud-agent provider the environment
//! names (TOOL-24 T24-1/T24-2): `emulator`/`fake`,
//! `cursor` only with its key and space, anything
//! else none — never a failure at start. TS source:
//! `cloud-agent-provider-env.ts` and
//! `cloud-agent-factory.ts`.

use std::collections::HashMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::cursor::CursorCloudAgentProvider;
use super::emulator::EmulatorCloudAgentProvider;
use super::CloudAgentConnection;

/// The provider kind the environment resolves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudAgentKind {
    None,
    Emulator,
    Cursor,
}

fn optional<'a>(source: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    source
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Resolve the kind without building anything.
pub fn resolve_cloud_agent_provider(
    source: &HashMap<String, String>,
) -> CloudAgentKind {
    let configured = source.get("CLOUD_AGENT_PROVIDER");
    if let Some(value) = configured
        && value.trim().is_empty()
    {
        return CloudAgentKind::None;
    }
    let requested = configured
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match requested.as_str() {
        "emulator" | "fake" => CloudAgentKind::Emulator,
        "cursor" => {
            if optional(source, "CURSOR_API_KEY").is_some()
                && optional(source, "CLOUD_AGENT_SPACE_ID").is_some()
            {
                CloudAgentKind::Cursor
            } else {
                CloudAgentKind::None
            }
        }
        _ => CloudAgentKind::None,
    }
}

/// Build the deployment connection, if the
/// environment fully names one. The Cursor key is
/// `cursor:` plus the SHA-256 hex of the account
/// key, so after a changed key old agents are not
/// touched (T24-2).
pub fn create_cloud_agent_connection(
    source: &HashMap<String, String>,
) -> Option<CloudAgentConnection> {
    match resolve_cloud_agent_provider(source) {
        CloudAgentKind::None => None,
        CloudAgentKind::Emulator => Some(CloudAgentConnection {
            provider: Arc::new(EmulatorCloudAgentProvider::default()),
            key: "emulator".to_owned(),
            base_url: None,
            space_id: None,
        }),
        CloudAgentKind::Cursor => {
            let api_key = optional(source, "CURSOR_API_KEY")?.to_owned();
            let space_id = optional(source, "CLOUD_AGENT_SPACE_ID")?.to_owned();
            let provider = CursorCloudAgentProvider::new(&api_key).ok()?;
            let digest = Sha256::digest(api_key.as_bytes());
            let key = format!("cursor:{}", hex(&digest));
            Some(CloudAgentConnection {
                provider: Arc::new(provider),
                key,
                base_url: None,
                space_id: Some(space_id),
            })
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn resolves_kinds_like_ts() {
        use CloudAgentKind::*;
        assert_eq!(resolve_cloud_agent_provider(&env(&[])), None);
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[("CLOUD_AGENT_PROVIDER", " ")])),
            None
        );
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[("CLOUD_AGENT_PROVIDER", "Emulator")])),
            Emulator
        );
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[("CLOUD_AGENT_PROVIDER", "fake")])),
            Emulator
        );
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[("CLOUD_AGENT_PROVIDER", "cursor")])),
            None
        );
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[
                ("CLOUD_AGENT_PROVIDER", "cursor"),
                ("CURSOR_API_KEY", " k "),
                ("CLOUD_AGENT_SPACE_ID", "s"),
            ])),
            Cursor
        );
        assert_eq!(
            resolve_cloud_agent_provider(&env(&[("CLOUD_AGENT_PROVIDER", "other")])),
            None
        );
    }

    #[test]
    fn cursor_key_hashes_the_account_key() {
        let connection = create_cloud_agent_connection(&env(&[
            ("CLOUD_AGENT_PROVIDER", "cursor"),
            ("CURSOR_API_KEY", "test-key"),
            ("CLOUD_AGENT_SPACE_ID", "space-1"),
        ]))
        .expect("cursor connection");
        let digest = Sha256::digest(b"test-key");
        assert_eq!(connection.key, format!("cursor:{}", hex(&digest)));
        assert_eq!(connection.space_id.as_deref(), Some("space-1"));
        assert!(connection.enabled_for("space-1"));
        assert!(!connection.enabled_for("space-2"));
    }

    #[test]
    fn emulator_works_in_every_space() {
        let connection =
            create_cloud_agent_connection(&env(&[("CLOUD_AGENT_PROVIDER", "emulator")]))
                .expect("emulator connection");
        assert_eq!(connection.key, "emulator");
        assert!(connection.enabled_for("any-space"));
    }
}
