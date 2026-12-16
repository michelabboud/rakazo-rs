//! Who may receive a person's data (ACC-7): the recipient identity
//! a disclosure names and consent keys on.
//! TS source: packages/adapters/src/models/ai-consent.ts
//! (`aiRecipient`), packages/adapters/src/runtime/pi/models/
//! pi-local-provider.ts (`localBaseUrl`), apps/api/src/account/
//! ai-consent.ts (`consentScope`).
//!
//! This crate does not know `rakazo-contracts`: the use travels as
//! `&str` and the result is this crate's own [`Recipient`].

use sha2::{Digest, Sha256};

use crate::voice_providers::voice_provider_definition;

const PRIVACY_URLS: &[(&str, &str)] = &[
    ("cursor", "https://cursor.com/privacy"),
    ("openrouter", "https://openrouter.ai/privacy"),
    ("openai", "https://openai.com/policies/privacy-policy/"),
    (
        "openai-codex",
        "https://openai.com/policies/privacy-policy/",
    ),
    ("anthropic", "https://www.anthropic.com/legal/privacy"),
    ("google", "https://policies.google.com/privacy"),
    (
        "vercel-ai-gateway",
        "https://vercel.com/legal/privacy-policy",
    ),
    ("elevenlabs", "https://elevenlabs.io/privacy-policy"),
    ("cartesia", "https://cartesia.ai/legal/privacy"),
    ("fish-audio", "https://fish.audio/privacy/"),
    ("xai", "https://x.ai/legal/privacy-policy"),
    ("supermemory", "https://supermemory.ai/privacy"),
    ("honcho", "https://app.honcho.dev/privacy"),
    ("hindsight", "https://vectorize.io/privacy"),
    (
        "mnemoverse",
        "https://mnemoverse.com/docs/legal/privacy-policy",
    ),
];

/// One disclosure recipient before consent state is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub key: String,
    pub name: String,
    pub data_use: String,
    pub detail: String,
    pub privacy_url: Option<String>,
}

fn recipient_name(provider: &str, use_: &str) -> String {
    match use_ {
        "voice" => voice_provider_definition(provider)
            .map(|definition| definition.catalog.name)
            .unwrap_or_else(|| provider.to_owned()),
        "memory" => match provider {
            "supermemory" => "Supermemory".to_owned(),
            "honcho" => "Honcho".to_owned(),
            "hindsight" => "Hindsight".to_owned(),
            "mnemoverse" => "Mnemoverse".to_owned(),
            other => other.to_owned(),
        },
        _ => match provider {
            "cursor" => "Cursor".to_owned(),
            "t3code" => "T3 Code".to_owned(),
            "openai-compatible" => "Custom AI server".to_owned(),
            // The Pi catalog's provider names are not carried in this
            // crate yet; the provider id stands in, as TS falls back.
            other => other.to_owned(),
        },
    }
}

/// The local runtime's base address (TS `localBaseUrl`): the
/// operator's `RAKAZO_LOCAL_MODELS_URL` trimmed, else the default;
/// trailing slashes go and a path not ending in `/v1` gains it. An
/// unreadable value yields no endpoint here, where TS throws —
/// callers disclose the provider without an address instead.
fn local_base_url() -> Option<String> {
    let value = std::env::var("RAKAZO_LOCAL_MODELS_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:11434/v1".to_owned());
    let url = reqwest::Url::parse(&value).ok()?;
    if url.host().is_none() || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let trimmed = value.trim_end_matches('/');
    Some(if trimmed.ends_with("/v1") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1")
    })
}

fn origin_of(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    // TS `URL.origin`: the serialization for special schemes (the
    // url crate drops default ports), the string "null" otherwise.
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss" | "ftp") {
        return Some("null".to_owned());
    }
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// TS `aiRecipient`: keyed by SHA-256 of the JSON array
/// `[use, provider, endpoint]` over the full configured address;
/// the shown name carries only its origin. `scripted` is no
/// recipient; `local` without an address uses the local runtime's.
pub fn ai_recipient(provider: &str, use_: &str, base_url: Option<&str>) -> Option<Recipient> {
    if provider == "scripted" {
        return None;
    }
    let endpoint = base_url
        .map(str::to_owned)
        .or_else(|| (provider == "local").then(local_base_url).flatten());
    let material = serde_json::to_string(&vec![
        use_.to_owned(),
        provider.to_owned(),
        endpoint.clone().unwrap_or_default(),
    ])
    .expect("string vec serializes");
    let name = recipient_name(provider, use_);
    let name = match endpoint.as_deref().and_then(origin_of) {
        Some(origin) => format!("{name} ({origin})"),
        None => name,
    };
    Some(Recipient {
        key: sha256_hex(material.as_bytes()),
        name,
        data_use: use_.to_owned(),
        detail: if matches!(provider, "openrouter" | "vercel-ai-gateway") {
            "Forwards to model providers".to_owned()
        } else {
            String::new()
        },
        privacy_url: PRIVACY_URLS
            .iter()
            .find(|(id, _)| *id == provider)
            .map(|(_, url)| (*url).to_owned()),
    })
}

/// TS `consentScope`: SHA-256 of `[userId, spaceId]` or with the
/// page id appended, as JSON.
pub fn consent_scope(user_id: &str, space_id: &str, page_id: Option<&str>) -> String {
    let mut parts = vec![user_id.to_owned(), space_id.to_owned()];
    if let Some(page_id) = page_id {
        parts.push(page_id.to_owned());
    }
    let material = serde_json::to_string(&parts).expect("string vec serializes");
    sha256_hex(material.as_bytes())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hex values computed with the TS function shape: SHA-256 of the
    // compact JSON array, non-ASCII and `/` unescaped.
    #[test]
    fn keys_match_ts_vectors() {
        assert_eq!(
            ai_recipient("anthropic", "model", None).unwrap().key,
            "6a0bb0a9d3555680728e239ebd8075b36248f57bd0d30f50f8a1c7ebec85370c"
        );
        assert_eq!(
            ai_recipient("elevenlabs", "voice", None).unwrap().key,
            "396ff872f5254e97397284603e03d8d2317e7e1b34826593b640ec2945e732ad"
        );
        assert_eq!(
            ai_recipient(
                "openai-compatible",
                "model",
                Some("https://user:pass@Example.COM:8443/v1/chat?token=x#frag")
            )
            .unwrap()
            .key,
            "9da7efbf937926a48d1f6101d7b41852d3277d9ccbe431a4f90c39137ca52d4c"
        );
        assert_eq!(
            ai_recipient("supermemory", "memory", Some("https://api.supermemory.ai"))
                .unwrap()
                .key,
            "7c13f0f172ac918568be5aa766308a523c383b67688c4034c3150aae24f884bb"
        );
    }

    #[test]
    fn name_shows_origin_only() {
        let recipient = ai_recipient(
            "openai-compatible",
            "model",
            Some("https://user:pass@Example.COM:8443/v1/chat?token=x#frag"),
        )
        .unwrap();
        assert_eq!(
            recipient.name,
            "Custom AI server (https://example.com:8443)"
        );
        let plain = ai_recipient("anthropic", "model", None).unwrap();
        assert_eq!(plain.name, "anthropic");
        assert_eq!(
            plain.privacy_url.as_deref(),
            Some("https://www.anthropic.com/legal/privacy")
        );
        let forwarding = ai_recipient("openrouter", "model", None).unwrap();
        assert_eq!(forwarding.detail, "Forwards to model providers");
    }

    #[test]
    fn scripted_is_no_recipient_and_scopes_match() {
        assert!(ai_recipient("scripted", "model", None).is_none());
        assert_eq!(
            consent_scope("user_1", "space_1", None),
            "9b0d5950c4614ce0fa6305df2610ee2a0370826e4468905148a9609f853ce2b6"
        );
        assert_eq!(
            consent_scope("user_1", "space_1", Some("page_9")),
            "34c67791581d23d43a967af7751073091b8dbc1820afd16c41fb5b1d97ddd9f3"
        );
    }
}
