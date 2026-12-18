//! TS source: ~/projects/rakazo/packages/contracts/src/bots/external-credentials.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.

use crate::bots_secrets::{SettingsScopeInput, validate_bot_secret_name};
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// The code a sync answers with when the provider could not be read.
pub const PROVIDER_UNREACHABLE: &str = "PROVIDER_UNREACHABLE";
/// Connections a person may keep at once.
pub const CREDENTIAL_PROVIDER_LIMIT: usize = 2;

/// validator custom fn: provider item id `^[A-Za-z0-9_-]{1,128}$`.
pub fn validate_provider_item_id(value: &str) -> Result<(), ValidationError> {
    let ok = !value.is_empty()
        && value.chars().count() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("provider_item_id"))
    }
}

/// validator custom fn: provider connection id `^[A-Za-z0-9_-]{1,64}$`.
pub fn validate_provider_connection_id(value: &str) -> Result<(), ValidationError> {
    let ok = !value.is_empty()
        && value.chars().count() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("provider_connection_id"))
    }
}

/// validator custom fn: provider field label (trimmed, 1..64).
pub fn validate_provider_field_label(value: &str) -> Result<(), ValidationError> {
    let t = value.trim();
    if !t.is_empty() && t.encode_utf16().count() <= 64 {
        Ok(())
    } else {
        Err(ValidationError::new("provider_field_label"))
    }
}

/// Lengths count UTF-16 units, as TS strings do.
pub fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// validator custom fn: at most 200 UTF-16 units (a catalog item title).
pub fn validate_catalog_title_len(value: &str) -> Result<(), ValidationError> {
    if utf16_len(value) <= 200 {
        Ok(())
    } else {
        Err(ValidationError::new("catalog_title_length"))
    }
}

/// validator custom fn: at most 20 urls, each at most 2,048 UTF-16 units.
pub fn validate_provider_urls(urls: &[String]) -> Result<(), ValidationError> {
    if urls.len() <= 20 && urls.iter().all(|url| utf16_len(url) <= 2048) {
        Ok(())
    } else {
        Err(ValidationError::new("provider_urls"))
    }
}

/// Deserialize a label trimmed, as the TS `.trim()` transform keeps it.
pub fn de_trimmed<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    Ok(value.trim().to_string())
}

/// Deserialize an optional `true`-only flag (`code`, `auto`): `false` is refused.
pub fn de_true_only<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<bool>::deserialize(deserializer)?;
    match value {
        Some(true) | None => Ok(value),
        Some(false) => Err(serde::de::Error::custom("only true or absent is allowed")),
    }
}

/// A field of a provider item: its label, and whether it is typed only into a password field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderField {
    #[serde(deserialize_with = "de_trimmed")]
    #[validate(custom(function = "validate_provider_field_label"))]
    pub label: String,
    pub hidden: bool,
}

/// TS `ProviderFields`: 1..8 fields with case-insensitively distinct labels.
pub fn validate_provider_fields(fields: &[ProviderField]) -> Result<(), ValidationError> {
    if fields.is_empty() || fields.len() > 8 {
        return Err(ValidationError::new("provider_fields_length"));
    }
    let mut seen = std::collections::HashSet::new();
    for f in fields {
        if !seen.insert(f.label.trim().to_lowercase()) {
            return Err(ValidationError::new("Field labels must differ"));
        }
    }
    Ok(())
}

/// validator schema fn for `ExternalLoginReference` (`v` literal 1).
pub fn validate_external_login_reference_schema(
    r: &ExternalLoginReference,
) -> Result<(), ValidationError> {
    if r.v == 1 && r.code != Some(false) && r.auto != Some(false) {
        Ok(())
    } else {
        Err(ValidationError::new("external_login_version"))
    }
}

/// What a vault login holds instead of values: which provider item to fetch, and how to type it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[validate(schema(function = "validate_external_login_reference_schema"))]
pub struct ExternalLoginReference {
    pub v: i64,
    #[validate(custom(function = "validate_provider_connection_id"))]
    pub connection: String,
    #[validate(custom(function = "validate_provider_item_id"))]
    pub item: String,
    #[validate(custom(function = "validate_provider_fields"))]
    pub fields: Vec<ProviderField>,
    /// The provider makes this login's authenticator codes; its key never leaves the provider.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_true_only")]
    pub code: Option<bool>,
    /// Made from the provider's item list, which removes it with its item.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_true_only")]
    pub auto: Option<bool>,
}

/// Whether a decoded login value is a provider reference (any object with an `external` key).
pub fn is_external_login_value(value: &serde_json::Value) -> bool {
    value
        .as_object()
        .map(|o| o.contains_key("external"))
        .unwrap_or(false)
}

/// The reference a stored login value holds, or None for any other value.
pub fn parse_external_login_reference(plaintext: &str) -> Option<ExternalLoginReference> {
    let parsed: serde_json::Value = serde_json::from_str(plaintext).ok()?;
    if !is_external_login_value(&parsed) {
        return None;
    }
    let reference: ExternalLoginReference =
        serde_json::from_value(parsed.get("external")?.clone()).ok()?;
    reference.validate().ok()?;
    Some(reference)
}

/// TS `encodeExternalLoginReference` (assumes a valid reference).
pub fn encode_external_login_reference(reference: &ExternalLoginReference) -> String {
    serde_json::json!({ "external": reference }).to_string()
}

/// One login the provider offers: never a value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCatalogItem {
    #[validate(custom(function = "validate_provider_item_id"))]
    pub id: String,
    #[validate(custom(function = "validate_catalog_title_len"))]
    pub title: String,
    #[validate(custom(function = "validate_provider_urls"))]
    pub urls: Vec<String>,
    #[validate(custom(function = "validate_provider_fields"), nested)]
    pub fields: Vec<ProviderField>,
    #[validate(range(min = 0))]
    pub revision: i64,
    /// The provider makes authenticator codes for it.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_true_only")]
    pub code: Option<bool>,
}

/// Whether a catalog item passes the contract (used where the
/// validator crate is not a dependency).
pub fn provider_catalog_item_ok(item: &ProviderCatalogItem) -> bool {
    item.validate().is_ok()
}

/// A provider item's HTTPS sites, as origins, each once, in the item's order.
pub fn item_https_sites(urls: &[String]) -> Vec<String> {
    let mut sites: Vec<String> = Vec::new();
    for url in urls {
        let Some((scheme, rest)) = url.split_once("://") else {
            continue;
        };
        if !scheme.eq_ignore_ascii_case("https") {
            continue;
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let hostport = authority.rsplit('@').next().unwrap_or("");
        if hostport.is_empty()
            || hostport.bytes().any(|b| b <= b' ' || b == 0x7f)
        {
            continue;
        }
        let (host, port) = match hostport.split_once(':') {
            Some((host, port)) => {
                let Ok(port) = port.parse::<u32>() else {
                    continue;
                };
                (host, Some(port))
            }
            None => (hostport, None),
        };
        if host.is_empty() {
            continue;
        }
        let origin = if port == Some(443) {
            format!("https://{}", host.to_lowercase())
        } else {
            format!("https://{}", hostport.to_lowercase())
        };
        if !sites.contains(&origin) {
            sites.push(origin);
        }
    }
    sites
}

/// TS `CredentialProviderConnection`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProviderConnection {
    #[serde(rename = "id")]
    pub id: String,
    pub label: String,
    pub origin: String,
    /// A pairing string was made; the provider may still not have it.
    pub paired: bool,
    /// The deployment still names this provider for this person; fills fail closed otherwise.
    pub allowed: bool,
    pub created_at: String,
    pub synced_at: Option<String>,
    pub items: Vec<ProviderCatalogItem>,
}

/// Whether a sync failed because a paired provider that was never read did not answer.
pub fn never_answered(
    connection: &CredentialProviderConnection,
    error: &serde_json::Value,
) -> bool {
    connection.paired
        && connection.synced_at.is_none()
        && error.get("code").and_then(|c| c.as_str()) == Some(PROVIDER_UNREACHABLE)
}

/// TS `CredentialProvidersStatus`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProvidersStatus {
    /// The deployment names a provider for this person; otherwise the feature is hidden.
    pub available: bool,
    /// Provider addresses this person may connect.
    pub origins: Vec<String>,
    pub connections: Vec<CredentialProviderConnection>,
}

/// A vault login that fills from a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderLogin {
    pub name: String,
    pub title: String,
    pub note: String,
    pub site: String,
    pub connection_id: String,
    pub item_id: String,
    pub fields: Vec<ProviderField>,
    pub updated_at: String,
}

/// Deserialize an optional string trimmed, as TS `.trim()` keeps it.
pub fn de_trimmed_opt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.map(|value| value.trim().to_string()))
}

/// validator custom fn: at most 120 UTF-16 units after trimming.
pub fn validate_title_len(value: &str) -> Result<(), ValidationError> {
    if utf16_len(value.trim()) <= 120 {
        Ok(())
    } else {
        Err(ValidationError::new("title_length"))
    }
}

/// validator custom fn: at most 200 UTF-16 units after trimming.
pub fn validate_note_len(value: &str) -> Result<(), ValidationError> {
    if utf16_len(value.trim()) <= 200 {
        Ok(())
    } else {
        Err(ValidationError::new("note_length"))
    }
}

/// TS `ProviderLoginInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ProviderLoginInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    /// Present for a change to an existing login; absent for a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_provider_connection_id"))]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_provider_item_id"))]
    pub item_id: Option<String>,
    /// One of the item's HTTPS sites.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_origin_len"))]
    pub site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_trimmed_opt")]
    #[validate(custom(function = "validate_title_len"))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "de_trimmed_opt")]
    #[validate(custom(function = "validate_note_len"))]
    pub note: Option<String>,
}

/// validator custom fn: a trimmed label of 1 to 64 UTF-16 units.
pub fn validate_connect_label(value: &str) -> Result<(), ValidationError> {
    let len = utf16_len(value.trim());
    if (1..=64).contains(&len) {
        Ok(())
    } else {
        Err(ValidationError::new("connect_label_length"))
    }
}

/// TS `credentialProvidersContract.connect` input (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectCredentialProviderInput {
    #[serde(deserialize_with = "de_trimmed")]
    #[validate(custom(function = "validate_connect_label"))]
    pub label: String,
    #[validate(custom(function = "validate_origin_len"))]
    pub origin: String,
}

/// validator custom fn: at most 2,048 UTF-16 units.
pub fn validate_origin_len(value: &str) -> Result<(), ValidationError> {
    if utf16_len(value) <= 2048 {
        Ok(())
    } else {
        Err(ValidationError::new("origin_length"))
    }
}

/// TS `credentialProvidersContract` connection input (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialProviderConnectionInput {
    #[validate(custom(function = "validate_provider_connection_id"))]
    pub connection_id: String,
}

/// TS `credentialProvidersContract.createPairing` output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePairingOutput {
    /// Returned once, for the provider's pair command.
    pub pairing: String,
}

/// TS `{ ok: true }` outputs in the credential-providers contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkTrueOutput {
    pub ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn external_reference_roundtrip_and_sites() {
        let reference = ExternalLoginReference {
            v: 1,
            connection: "conn-1".into(),
            item: "item_1".into(),
            fields: vec![ProviderField {
                label: "Username".into(),
                hidden: false,
            }],
            code: None,
            auto: None,
        };
        assert!(reference.validate().is_ok());
        let encoded = encode_external_login_reference(&reference);
        assert_eq!(parse_external_login_reference(&encoded), Some(reference));
        assert!(parse_external_login_reference("{\"fields\":[]}").is_none());
        let sites = item_https_sites(&[
            "https://Example.com/login".into(),
            "http://example.com".into(),
            "https://Example.com/other".into(),
        ]);
        assert_eq!(sites.len(), 1);
    }

    #[test]
    fn c1_strict_keys_true_only_and_trimmed_labels() {
        // Unknown keys refused on the reference and its fields.
        let unknown_ref = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"Username","hidden":false}],"bogus":1}}"#;
        assert!(parse_external_login_reference(unknown_ref).is_none(), "unknown ref key");
        let unknown_field = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"Username","hidden":false,"bogus":1}]}}"#;
        assert!(parse_external_login_reference(unknown_field).is_none(), "unknown field key");
        // false code/auto refused; true/absent kept.
        let false_code = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"Username","hidden":false}],"code":false}}"#;
        assert!(parse_external_login_reference(false_code).is_none());
        let false_auto = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"Username","hidden":false}],"auto":false}}"#;
        assert!(parse_external_login_reference(false_auto).is_none());
        let true_code = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"Username","hidden":false}],"code":true}}"#;
        assert_eq!(parse_external_login_reference(true_code).map(|r| r.code), Some(Some(true)));
        // Labels are kept trimmed.
        let padded = r#"{"external":{"v":1,"connection":"c1","item":"i1","fields":[{"label":"  Username  ","hidden":false}]}}"#;
        assert_eq!(
            parse_external_login_reference(padded).map(|r| r.fields[0].label.clone()),
            Some("Username".to_string())
        );
        // An object with an `external` key is a provider value even when invalid (C5).
        assert!(is_external_login_value(&serde_json::json!({"external": 42})));
    }

    #[test]
    fn c2_lengths_utf16_and_revision() {
        let mut item = ProviderCatalogItem {
            id: "i1".into(),
            title: "t".repeat(200),
            urls: vec!["https://a.example.com".into()],
            fields: vec![ProviderField { label: "Username".into(), hidden: false }],
            revision: 0,
            code: None,
        };
        assert!(item.validate().is_ok(), "200 units ok");
        // An astral character counts as two UTF-16 units.
        item.title = format!("{}🔑", "t".repeat(199));
        assert!(item.validate().is_err(), "201 units refused");
        item.title = "ok".into();
        item.urls = vec!["u".repeat(2049)];
        assert!(item.validate().is_err(), "url over 2048 refused");
        item.urls = vec!["https://a.example.com".into(); 21];
        assert!(item.validate().is_err(), "21 urls refused");
        item.urls = vec!["https://a.example.com".into()];
        item.revision = -1;
        assert!(item.validate().is_err(), "negative revision refused");
    }

    #[test]
    fn c3_https_sites_canonical() {
        let sites = item_https_sites(&[
            "HTTPS://User:Pass@EXAMPLE.com:443/login?x=1".into(),
            "https://example.com:8443/a".into(),
            "not a url".into(),
            "http://example.com".into(),
            "https://example.com:8443/b".into(),
        ]);
        assert_eq!(
            sites,
            vec![
                "https://example.com".to_string(),
                "https://example.com:8443".to_string()
            ]
        );
    }

    #[test]
    fn c4_connect_and_login_input_trimming_and_strict() {
        let ok: ConnectCredentialProviderInput =
            serde_json::from_value(serde_json::json!({"label": "  Pad  ", "origin": "https://p.example.com"})).expect("connect parses");
        assert_eq!(ok.label, "Pad");
        assert!(ok.validate().is_ok());
        let extra: Result<ConnectCredentialProviderInput, _> =
            serde_json::from_value(serde_json::json!({"label": "x", "origin": "o", "bogus": 1}));
        assert!(extra.is_err(), "strict connect input");
        let blank: ConnectCredentialProviderInput =
            serde_json::from_value(serde_json::json!({"label": "   ", "origin": "o"})).expect("parses");
        assert!(blank.validate().is_err(), "blank label refused");
        let login: ProviderLoginInput = serde_json::from_value(serde_json::json!({
            "title": "  Hello  ", "note": "  n  "
        }))
        .expect("login input parses");
        assert_eq!(login.title.as_deref(), Some("Hello"));
        assert_eq!(login.note.as_deref(), Some("n"));
        let conn_extra: Result<CredentialProviderConnectionInput, _> =
            serde_json::from_value(serde_json::json!({"connectionId": "c1", "bogus": 1}));
        assert!(conn_extra.is_err(), "strict connection input");
    }
}
