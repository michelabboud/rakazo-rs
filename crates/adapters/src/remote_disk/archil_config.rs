//! Archil provider settings (TOOL-42; TS
//! `archilRemoteDiskConfigFromEnv`): the `REMOTE_DISK_*`
//! environment, validated end to end before any call. Split
//! out of `archil.rs` for the file-size ratchet.

use std::sync::Arc;

use crate::computers::SandboxError;
use crate::object_storage::EnvMap;

pub(crate) const DEFAULT_ARCHIL_REGION: &str = "aws-us-east-1";
pub(crate) const DEFAULT_DISK_PREFIX: &str = "rakazo-";

use super::RemoteDiskProvider;
use super::archil::ArchilRemoteDiskProvider;

pub(crate) fn valid_disk_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn valid_disk_suffix(suffix: &str) -> bool {
    suffix.len() == 16
        && suffix
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

pub(crate) fn valid_region(region: &str) -> bool {
    !region.is_empty()
        && region
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The region map (disk 1.19.0 `REGION_URLS`).
fn region_base_url(region: &str) -> Result<&'static str, SandboxError> {
    match region {
        "aws-us-east-1" => Ok("https://control.green.us-east-1.aws.prod.archil.com"),
        "aws-us-west-2" => Ok("https://control.green.us-west-2.aws.prod.archil.com"),
        "aws-eu-west-1" => Ok("https://control.green.eu-west-1.aws.prod.archil.com"),
        "gcp-us-central1" => Ok("https://control.blue.us-central1.gcp.prod.archil.com"),
        other => Err(SandboxError::Other(format!(
            "Unknown region \"{other}\". Valid regions: \
             aws-us-east-1, aws-us-west-2, aws-eu-west-1, gcp-us-central1"
        ))),
    }
}

/// `control.` becomes `s3.` (the package's derivation).
fn derive_s3_base_url(control_base: &str) -> String {
    match control_base.split_once("://") {
        Some((scheme, rest)) => {
            let rest = rest.strip_prefix("control.").unwrap_or(rest);
            format!("{scheme}://s3.{rest}")
        }
        None => control_base.to_owned(),
    }
    .trim_end_matches('/')
    .to_owned()
}

fn normalize_disk_prefix(value: Option<&String>) -> Result<String, SandboxError> {
    let trimmed = value.map(|v| v.trim()).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(DEFAULT_DISK_PREFIX.to_owned());
    }
    if !valid_disk_name(trimmed) {
        return Err(SandboxError::Other(
            "REMOTE_DISK_PREFIX may use only letters, digits, dashes and underscores".to_owned(),
        ));
    }
    Ok(if trimmed.ends_with('-') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}-")
    })
}

fn parse_endpoint_url(value: Option<&String>, name: &str) -> Result<Option<String>, SandboxError> {
    let trimmed = value.map(|v| v.trim()).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = match trimmed.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => return Err(SandboxError::Other(format!("{name} must be an HTTPS URL"))),
    };
    let hostport = parsed.1.split(['/', '?', '#']).next().unwrap_or("");
    let host = hostport
        .strip_prefix('[')
        .map(|h| h.split(']').next().unwrap_or(h))
        .unwrap_or_else(|| hostport.rsplit('@').next().unwrap_or(hostport))
        .to_ascii_lowercase();
    let host = host.split(':').next().unwrap_or("").to_owned();
    let is_loopback = host == "localhost" || host == "127.0.0.1" || host == "::1";
    let scheme_ok = parsed.0 == "https" || (parsed.0 == "http" && is_loopback);
    if !scheme_ok {
        return Err(SandboxError::Other(format!(
            "{name} must use https:// (http:// is allowed only for loopback addresses)"
        )));
    }
    if hostport.contains('@') || trimmed.contains('#') {
        return Err(SandboxError::Other(format!(
            "{name} must not include credentials or a fragment"
        )));
    }
    Ok(Some(trimmed.trim_end_matches('/').to_owned()))
}

pub(crate) fn assert_safe_disk_name(name: &str) -> Result<String, SandboxError> {
    let trimmed = name.trim();
    if !valid_disk_name(trimmed) {
        return Err(SandboxError::Other(format!(
            "Unexpected Archil disk name: {}",
            serde_json::to_string(name).unwrap_or_default()
        )));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn assert_safe_region(region: &str) -> Result<String, SandboxError> {
    let trimmed = region.trim();
    if !valid_region(trimmed) {
        return Err(SandboxError::Other(format!(
            "Unexpected Archil region: {}",
            serde_json::to_string(region).unwrap_or_default()
        )));
    }
    Ok(trimmed.to_owned())
}

/// The provider's settings (TS `ArchilRemoteDiskConfig`).
#[derive(Clone)]
pub struct ArchilConfig {
    pub api_key: String,
    pub region: String,
    pub prefix: String,
    pub control_base: String,
    pub s3_base: String,
}

impl ArchilConfig {
    /// Reads `REMOTE_DISK_*` settings (T42-1).
    pub fn from_env(env: &EnvMap) -> Result<Self, SandboxError> {
        let api_key = env
            .get("REMOTE_DISK_API_KEY")
            .map(|v| v.trim().to_owned())
            .unwrap_or_default();
        if api_key.is_empty() {
            return Err(SandboxError::Other(
                "REMOTE_DISK_API_KEY is required when REMOTE_DISK_PROVIDER=archil".to_owned(),
            ));
        }
        let region = env
            .get("REMOTE_DISK_REGION")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_ARCHIL_REGION.to_owned());
        if !valid_region(&region) {
            return Err(SandboxError::Other(
                "REMOTE_DISK_REGION may use only lower-case letters, digits and dashes".to_owned(),
            ));
        }
        let prefix = normalize_disk_prefix(env.get("REMOTE_DISK_PREFIX"))?;
        let control_base =
            parse_endpoint_url(env.get("REMOTE_DISK_ENDPOINT"), "REMOTE_DISK_ENDPOINT")?
                .unwrap_or_else(|| {
                    region_base_url(&region)
                        .map(str::to_owned)
                        .unwrap_or_default()
                });
        if control_base.is_empty() {
            // Surface the package's unknown-region error.
            return Err(region_base_url(&region).err().unwrap());
        }
        let s3_base = parse_endpoint_url(
            env.get("REMOTE_DISK_OBJECT_ENDPOINT"),
            "REMOTE_DISK_OBJECT_ENDPOINT",
        )?
        .unwrap_or_else(|| derive_s3_base_url(&control_base));
        Ok(Self {
            api_key,
            region,
            prefix,
            control_base,
            s3_base,
        })
    }
}

/// The deployment's remote-disk provider from the environment
/// (TS `createRemoteDiskProvider`): `none` or unset is no
/// provider, `archil` builds the Archil client.
pub fn remote_disk_provider_from_env(
    env: &EnvMap,
) -> Result<Option<Arc<dyn RemoteDiskProvider>>, SandboxError> {
    let provider = env
        .get("REMOTE_DISK_PROVIDER")
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    match provider.as_str() {
        "none" => Ok(None),
        "archil" => Ok(Some(Arc::new(ArchilRemoteDiskProvider::new(
            ArchilConfig::from_env(env)?,
        )))),
        _ => Err(SandboxError::Other(
            "REMOTE_DISK_PROVIDER must be \"none\" or \"archil\"".to_owned(),
        )),
    }
}
