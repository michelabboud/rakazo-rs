//! Azure Storage Shared Key signing (T48-1 build step 1):
//! `Authorization: SharedKey <account>:<base64 HMAC-SHA256>` over
//! the canonical string the service recomputes. TS builds this
//! inside `@azure/storage-blob`'s `StorageSharedKeyCredential`.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::ConfigError;

/// The service version every request carries (a constant, as in
/// the SDK).
pub const SERVICE_VERSION: &str = "2023-11-03";

pub struct SharedKeyCredential {
    account: String,
    key: Vec<u8>,
}

impl SharedKeyCredential {
    /// Decode the base64 account key. A key that is not base64 is
    /// refused at settings time rather than on the first upload.
    pub fn new(account: &str, account_key_base64: &str) -> Result<Self, ConfigError> {
        let key = B64.decode(account_key_base64.trim()).map_err(|_| {
            ConfigError("OBJECT_STORAGE_SECRET_ACCESS_KEY must be a base64 account key".to_owned())
        })?;
        Ok(Self {
            account: account.to_owned(),
            key,
        })
    }

    /// The `Authorization` value. `canonical_resource` is
    /// `/<account>/<container>/<blob>` plus any `comp=…` terms;
    /// `x_ms_headers` are the request's `x-ms-*` headers (values
    /// trimmed by canonicalization).
    pub fn authorization(
        &self,
        method: &str,
        content_length: Option<usize>,
        content_type: Option<&str>,
        canonical_resource: &str,
        x_ms_headers: &[(String, String)],
    ) -> String {
        let mut sorted: Vec<(String, String)> = x_ms_headers
            .iter()
            .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()))
            .collect();
        sorted.sort();
        let canonicalized_headers = sorted
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect::<String>();
        let content_length = content_length.map_or(String::new(), |n| n.to_string());
        let string_to_sign = format!(
            "{method}\n\n\n{content_length}\n\n{}\n\n\n\n\n\n{canonicalized_headers}{canonical_resource}",
            content_type.unwrap_or("")
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("hmac accepts any key");
        mac.update(string_to_sign.as_bytes());
        let signature = B64.encode(mac.finalize().into_bytes());
        format!("SharedKey {}:{signature}", self.account)
    }
}
