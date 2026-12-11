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
    if !t.is_empty() && t.chars().count() <= 64 {
        Ok(())
    } else {
        Err(ValidationError::new("provider_field_label"))
    }
}

/// A field of a provider item: its label, and whether it is typed only into a password field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ProviderField {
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
        if !seen.insert(f.label.to_lowercase()) {
            return Err(ValidationError::new("Field labels must differ"));
        }
    }
    Ok(())
}

/// validator schema fn for `ExternalLoginReference` (`v` literal 1).
pub fn validate_external_login_reference_schema(
    r: &ExternalLoginReference,
) -> Result<(), ValidationError> {
    if r.v == 1 {
        Ok(())
    } else {
        Err(ValidationError::new("external_login_version"))
    }
}

/// What a vault login holds instead of values: which provider item to fetch, and how to type it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<bool>,
    /// Made from the provider's item list, which removes it with its item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    #[validate(length(max = 200))]
    pub title: String,
    #[validate(length(max = 20))]
    pub urls: Vec<String>,
    #[validate(custom(function = "validate_provider_fields"), nested)]
    pub fields: Vec<ProviderField>,
    pub revision: i64,
    /// The provider makes authenticator codes for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<bool>,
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
        let authority = rest.split('/').next().unwrap_or("");
        let hostport = authority.rsplit('@').next().unwrap_or("");
        if hostport.is_empty() {
            continue;
        }
        let origin = format!("https://{hostport}");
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
    #[validate(length(max = 2048))]
    pub site: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 120))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub note: Option<String>,
}

/// TS `credentialProvidersContract.connect` input (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ConnectCredentialProviderInput {
    #[validate(length(min = 1, max = 64))]
    pub label: String,
    #[validate(length(max = 2048))]
    pub origin: String,
}

/// TS `credentialProvidersContract` connection input (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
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
}
