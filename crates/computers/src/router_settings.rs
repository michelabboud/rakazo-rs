//! Saved provider settings: parsing, verified options, and the
//! reads (TS `configured-sandbox.ts` settings half). A connection
//! is read only when it decrypts and verifies completely; an
//! unreadable deployment connection is an error the router
//! surfaces, never a silent fall back to the server's key.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use rakazo_adapters::computer_providers::{
    SandboxProviderOptions, assign, descriptor, parse_binding,
};
use rakazo_adapters::computers::SandboxError;
use rakazo_db::secrets::SecretStore;

/// The deployment settings secret's record id (TS
/// `DEPLOYMENT_COMPUTER_PROVIDER_RECORD`).
pub const DEPLOYMENT_COMPUTER_PROVIDER_RECORD: &str = "deployment-computer-provider";
/// The secret kind holding an account's saved connection.
pub const COMPUTER_PROVIDER_SECRET_KIND: &str = "computer-provider";

/// A signed-in connection's grant (TS `ComputerGrant`): the
/// access token stands in for the sign-in credential while the
/// sign-in machinery (TOOL-59) rotates the rest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerGrant {
    #[serde(rename = "accessToken")]
    pub access_token: String,
    #[serde(
        rename = "refreshToken",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub refresh_token: Option<String>,
    #[serde(rename = "expiresAt", skip_serializing_if = "Option::is_none", default)]
    pub expires_at: Option<f64>,
}

/// A saved connection, sealed: its provider, the verified values
/// keyed by option name, retained connections for other kinds,
/// and the ciphertext it came from (the cache key).
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSettings {
    pub provider: String,
    pub values: BTreeMap<String, String>,
    pub connections: BTreeMap<String, BTreeMap<String, String>>,
    pub grant: Option<ComputerGrant>,
    pub ciphertext: Option<String>,
    pub secret_id: Option<String>,
}

impl StoredSettings {
    /// This provider's settings, or a retained connection for
    /// `kind` left by an earlier selection.
    pub fn settings_for_provider(&self, kind: &str) -> Option<StoredSettings> {
        if self.provider == kind {
            return Some(self.clone());
        }
        let values = self.connections.get(kind)?.clone();
        descriptor(kind).map(|_| StoredSettings {
            provider: kind.to_owned(),
            values,
            connections: self.connections.clone(),
            grant: None,
            ciphertext: self.ciphertext.clone(),
            secret_id: self.secret_id.clone(),
        })
    }
}

/// What the deployment settings row selects (TS
/// `ComputerProviderSelection`).
#[derive(Clone, Debug, PartialEq)]
pub struct ComputerProviderSelection {
    /// The selected kind, or `"default"` (the server's own kind).
    pub provider: String,
    pub settings: Option<StoredSettings>,
}

fn object_of<'a>(
    value: &'a serde_json::Value,
    key: &str,
) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
    value.get(key)?.as_object()
}

fn string_record(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Option<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (key, value) in map {
        out.insert(key.clone(), value.as_str()?.to_owned());
    }
    Some(out)
}

fn parse_grant(value: &serde_json::Value) -> Option<ComputerGrant> {
    let access_token = value.get("accessToken")?.as_str()?.to_owned();
    if access_token.trim().is_empty() {
        return None;
    }
    let refresh_token = value
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let expires_at = value.get("expiresAt").and_then(|v| v.as_f64());
    Some(ComputerGrant {
        access_token,
        refresh_token,
        expires_at,
    })
}

/// TS `parseStoredComputerSettings`: complete settings only —
/// a kind with a descriptor, a grant or full provider values,
/// `options_from_values` accepts the result.
pub fn parse_stored_settings(plaintext: &str) -> Option<StoredSettings> {
    let parsed: serde_json::Value = serde_json::from_str(plaintext).ok()?;
    let provider = parsed.get("provider")?.as_str()?.to_owned();
    if provider.trim().is_empty() || descriptor(&provider).is_none() {
        return None;
    }
    let values = match object_of(&parsed, "values") {
        Some(map) => string_record(map)?,
        None => BTreeMap::new(),
    };
    let grant = match parsed.get("grant") {
        Some(value) if !value.is_null() => Some(parse_grant(value)?),
        _ => None,
    };
    if grant.is_none() && options_from_values(&provider, &values).is_err() {
        return None;
    }
    let mut connections = BTreeMap::new();
    if let Some(map) = object_of(&parsed, "connections") {
        for (kind, entry) in map {
            let Some(entry_values) = entry.as_object().and_then(string_record) else {
                continue;
            };
            if descriptor(kind).is_some() && options_from_values(kind, &entry_values).is_ok() {
                connections.insert(kind.clone(), entry_values);
            }
        }
    }
    Some(StoredSettings {
        provider,
        values,
        connections,
        grant,
        ciphertext: None,
        secret_id: None,
    })
}

/// TS `descriptor.verify(values)`: the options a complete set of
/// values yields; every required setting must be present and
/// every present one must parse.
pub fn options_from_values(
    kind: &str,
    values: &BTreeMap<String, String>,
) -> Result<SandboxProviderOptions, SandboxError> {
    let definition = descriptor(kind)
        .ok_or_else(|| SandboxError::Other(format!("unknown computer provider kind: {kind}")))?;
    let mut options = SandboxProviderOptions::default();
    for binding in &definition.env {
        // Settings values key by the settings field name; the
        // binding names the option it fills (TS `verify`).
        let key = definition
            .settings
            .as_ref()
            .and_then(|block| {
                block
                    .fields
                    .iter()
                    .find(|field| field.option == binding.option)
                    .map(|field| field.key)
            })
            .unwrap_or(binding.option);
        match values.get(key) {
            Some(value) => {
                let mut source: HashMap<String, String> = HashMap::new();
                source.insert(binding.name.to_owned(), value.clone());
                let parsed = parse_binding(binding, &source)
                    .map_err(|error| SandboxError::Other(error.to_string()))?;
                let unset = match &parsed {
                    rakazo_adapters::computer_providers::ParsedValue::Text(value) => {
                        value.is_none()
                    }
                    rakazo_adapters::computer_providers::ParsedValue::Map(value) => value.is_none(),
                    rakazo_adapters::computer_providers::ParsedValue::Int(value) => value.is_none(),
                };
                if binding.required && unset {
                    return Err(SandboxError::Other(format!(
                        "{kind} settings are missing {}",
                        binding.option
                    )));
                }
                assign(&mut options, binding.option, parsed);
            }
            None if binding.required => {
                return Err(SandboxError::Other(format!(
                    "{kind} settings are missing {}",
                    binding.option
                )));
            }
            None => {}
        }
    }
    Ok(options)
}

/// SHA-256 hex of one credential (TS `credentialDigest`).
pub fn credential_digest(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn decrypt_settings(
    secrets: &SecretStore,
    ciphertext: &str,
    record_id: Option<&str>,
) -> Result<StoredSettings, SandboxError> {
    let plaintext = secrets
        .load(ciphertext, record_id.unwrap_or(""))
        .await
        .map_err(|error| SandboxError::Other(error.to_string()))?;
    let mut settings = parse_stored_settings(plaintext.as_str())
        .ok_or_else(|| SandboxError::Other("saved computer settings are incomplete".to_owned()))?;
    settings.ciphertext = Some(ciphertext.to_owned());
    Ok(settings)
}

/// The deployment's selected provider and connection. Unreadable
/// settings fall back to the server's own kind unless `strict`.
pub async fn load_provider_selection(
    pool: &PgPool,
    secrets: &SecretStore,
    strict: bool,
) -> Result<ComputerProviderSelection, SandboxError> {
    let row = sqlx::query(
        r#"SELECT "computerProvider", "computerProviderCipher"
           FROM deployment_settings WHERE id = 'default'"#,
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| SandboxError::Other(error.to_string()))?;
    let Some(row) = row else {
        return Ok(ComputerProviderSelection {
            provider: "default".to_owned(),
            settings: None,
        });
    };
    let provider: Option<String> = row.try_get("computerProvider").unwrap_or_default();
    let cipher: Option<String> = row.try_get("computerProviderCipher").unwrap_or_default();
    let (provider, cipher) = match (provider, cipher) {
        (Some(provider), Some(cipher)) if !provider.trim().is_empty() && !cipher.is_empty() => {
            (provider, cipher)
        }
        _ => {
            return Ok(ComputerProviderSelection {
                provider: "default".to_owned(),
                settings: None,
            });
        }
    };
    match decrypt_settings(secrets, &cipher, Some(DEPLOYMENT_COMPUTER_PROVIDER_RECORD)).await {
        Ok(mut settings) => {
            settings.provider = provider.clone();
            Ok(ComputerProviderSelection {
                provider,
                settings: Some(settings),
            })
        }
        Err(error) => {
            if strict {
                Err(error)
            } else {
                Ok(ComputerProviderSelection {
                    provider: "default".to_owned(),
                    settings: None,
                })
            }
        }
    }
}

/// The newest saved connection of one account (TS
/// `loadAccountComputerSettings`).
pub async fn load_account_settings(
    pool: &PgPool,
    secrets: &SecretStore,
    user_id: &str,
    strict: bool,
) -> Result<Option<StoredSettings>, SandboxError> {
    let row = sqlx::query(
        r#"SELECT id, ciphertext FROM secrets
           WHERE "userId" = $1 AND "spaceId" IS NULL AND kind = $2
           ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .bind(COMPUTER_PROVIDER_SECRET_KIND)
    .fetch_optional(pool)
    .await
    .map_err(|error| SandboxError::Other(error.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: String = row.try_get("id").map_err(sql_error)?;
    let ciphertext: String = row.try_get("ciphertext").map_err(sql_error)?;
    match decrypt_settings(secrets, &ciphertext, Some(&id)).await {
        Ok(mut settings) => {
            settings.secret_id = Some(id);
            Ok(Some(settings))
        }
        Err(error) => {
            if strict {
                Err(error)
            } else {
                Ok(None)
            }
        }
    }
}

/// The settings of a Team Computer's account (TS
/// `loadComputerOwnerSettings`): dedicated computers have no
/// owner connection of their own.
pub async fn load_owner_settings(
    pool: &PgPool,
    secrets: &SecretStore,
    home_key: &str,
    strict: bool,
) -> Result<Option<StoredSettings>, SandboxError> {
    let row = sqlx::query(r#"SELECT "userId", scope FROM computers WHERE "homeKey" = $1"#)
        .bind(home_key)
        .fetch_optional(pool)
        .await
        .map_err(|error| SandboxError::Other(error.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let user_id: String = row.try_get("userId").map_err(sql_error)?;
    let scope: String = row.try_get("scope").map_err(sql_error)?;
    if scope != "team" {
        return Ok(None);
    }
    load_account_settings(pool, secrets, &user_id, strict).await
}

/// Whether the newest start of this machine ran on its owner's
/// connection (TS `computerCreatedOnOwnConnection`).
pub async fn created_on_own_connection(
    pool: &PgPool,
    provider_ref: &str,
) -> Result<Option<bool>, SandboxError> {
    let row = sqlx::query(
        r#"SELECT "ownConnection" FROM computer_runs
           WHERE "providerRef" = $1
           ORDER BY "startedAt" DESC LIMIT 1"#,
    )
    .bind(provider_ref)
    .fetch_optional(pool)
    .await
    .map_err(|error| SandboxError::Other(error.to_string()))?;
    match row {
        Some(row) => Ok(row
            .try_get::<Option<bool>, _>("ownConnection")
            .map_err(sql_error)?),
        None => Ok(None),
    }
}

fn sql_error(error: sqlx::Error) -> SandboxError {
    SandboxError::Other(error.to_string())
}

use sqlx::Row;
