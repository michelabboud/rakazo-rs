//! Entra ID sign-in kinds for Azure Blob (TOOL-48 T48-5 to
//! T48-8): the settings each kind needs, the certificate bundle
//! checks at startup, and a token provider that caches until
//! five minutes before expiry with one refresh in flight.
//! TS: `azure-entra-credential.ts`. No secret, token or
//! certificate value reaches a log line or an error text.

use std::{sync::Arc, time::Duration};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, Utc};
use sha1::{Digest, Sha1};
use tokio::sync::Mutex as AsyncMutex;
use x509_parser::prelude::FromDer;

use super::{ConfigError, EnvMap, StorageError};

const KINDS: &str = "\"account-key\", \"client-secret\", \"client-certificate\", \"federated-identity\" or \"managed-identity\"";
const TOKEN_SCOPE: &str = "https://storage.azure.com/.default";
const DEFAULT_TOKEN_BASE: &str = "https://login.microsoftonline.com";
// The platform metadata address is a link-local constant; only
// this exact, configured address is ever requested with a plain
// client (the safe-http egress rules would refuse it).
const DEFAULT_METADATA_BASE: &str = "http://169.254.169.254/metadata";

#[derive(Clone)]
pub enum EntraAuthConfig {
    ClientSecret {
        tenant: String,
        client_id: String,
        client_secret: String,
    },
    ClientCertificate {
        tenant: String,
        client_id: String,
        certificate: Arc<CertificateBundle>,
    },
    FederatedIdentity {
        tenant: String,
        client_id: String,
        token_file: String,
    },
    ManagedIdentity {
        client_id: Option<String>,
    },
}

/// A parsed certificate bundle: the certificate DER (for the
/// `x5t` thumbprint) and the private key DER (for RS256 client
/// assertions), proven to pair at startup. Values never logged.
pub struct CertificateBundle {
    cert_der: Vec<u8>,
    private_key_der: Vec<u8>,
}

fn setting<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key).map(|value| value.trim())
}

fn need(auth: &str, fields: &[(&str, Option<&str>)]) -> Result<(), ConfigError> {
    let missing: Vec<&str> = fields
        .iter()
        .filter(|(_, value)| value.is_none_or(|v| v.is_empty()))
        .map(|(name, _)| *name)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(ConfigError(format!(
            "OBJECT_STORAGE_AUTH={auth} requires {}",
            missing.join(" and ")
        )))
    }
}

/// TS `entraAuthFromEnv`: the kind each `OBJECT_STORAGE_AUTH`
/// selects and the settings it requires. `None` for the
/// account-key default.
pub fn entra_auth_from_env(env: &EnvMap) -> Result<Option<EntraAuthConfig>, ConfigError> {
    let auth = setting(env, "OBJECT_STORAGE_AUTH")
        .map(str::to_lowercase)
        .filter(|value| !value.is_empty());
    let Some(auth) = auth else {
        return Ok(None);
    };
    if auth == "account-key" {
        return Ok(None);
    }
    let tenant = setting(env, "OBJECT_STORAGE_TENANT");
    let client_id = setting(env, "OBJECT_STORAGE_CLIENT_ID");
    let config = match auth.as_str() {
        "client-secret" => {
            let secret = setting(env, "OBJECT_STORAGE_SECRET_ACCESS_KEY");
            need(
                &auth,
                &[
                    ("OBJECT_STORAGE_TENANT", tenant),
                    ("OBJECT_STORAGE_CLIENT_ID", client_id),
                    ("OBJECT_STORAGE_SECRET_ACCESS_KEY", secret),
                ],
            )?;
            EntraAuthConfig::ClientSecret {
                tenant: tenant.unwrap().to_owned(),
                client_id: client_id.unwrap().to_owned(),
                client_secret: secret.unwrap().to_owned(),
            }
        }
        "client-certificate" => {
            let certificate = setting(env, "OBJECT_STORAGE_CERTIFICATE");
            need(
                &auth,
                &[
                    ("OBJECT_STORAGE_TENANT", tenant),
                    ("OBJECT_STORAGE_CLIENT_ID", client_id),
                    ("OBJECT_STORAGE_CERTIFICATE", certificate),
                ],
            )?;
            EntraAuthConfig::ClientCertificate {
                tenant: tenant.unwrap().to_owned(),
                client_id: client_id.unwrap().to_owned(),
                certificate: Arc::new(certificate_bundle(certificate.unwrap())?),
            }
        }
        "federated-identity" => {
            let token_file = setting(env, "OBJECT_STORAGE_FEDERATED_TOKEN_FILE");
            need(
                &auth,
                &[
                    ("OBJECT_STORAGE_TENANT", tenant),
                    ("OBJECT_STORAGE_CLIENT_ID", client_id),
                    ("OBJECT_STORAGE_FEDERATED_TOKEN_FILE", token_file),
                ],
            )?;
            let token_file = token_file.unwrap();
            // Prove the file is readable now; it is re-read for
            // each token request (the workload rotates it).
            std::fs::read_to_string(token_file).map_err(|_| {
                ConfigError(format!(
                    "OBJECT_STORAGE_FEDERATED_TOKEN_FILE could not be read: {token_file}"
                ))
            })?;
            EntraAuthConfig::FederatedIdentity {
                tenant: tenant.unwrap().to_owned(),
                client_id: client_id.unwrap().to_owned(),
                token_file: token_file.to_owned(),
            }
        }
        "managed-identity" => EntraAuthConfig::ManagedIdentity {
            client_id: client_id.map(str::to_owned),
        },
        _ => return Err(ConfigError(format!("OBJECT_STORAGE_AUTH must be {KINDS}"))),
    };
    Ok(Some(config))
}

fn pem_block(pem: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem.find(&begin)? + begin.len();
    let stop = pem[start..].find(&end)? + start;
    let body: String = pem[start..stop]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    B64.decode(body).ok()
}

/// One DER value: `(tag, content, rest)`.
fn read_tlv(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *data.first()?;
    let first_len = *data.get(1)?;
    let (len, header_len) = if first_len < 0x80 {
        (first_len as usize, 2)
    } else {
        let count = (first_len & 0x7f) as usize;
        if count == 0 || count > 4 || data.len() < 2 + count {
            return None;
        }
        let mut len = 0usize;
        for byte in &data[2..2 + count] {
            len = (len << 8) | usize::from(*byte);
        }
        (len, 2 + count)
    };
    let end = header_len.checked_add(len)?;
    if data.len() < end {
        return None;
    }
    Some((tag, &data[header_len..end], &data[end..]))
}

/// The PKCS#1 key for a PKCS#1 or PKCS#8 private key DER.
fn normalize_private_key(der: &[u8]) -> Option<Vec<u8>> {
    if aws_lc_rs::signature::RsaKeyPair::from_der(der).is_ok() {
        return Some(der.to_vec());
    }
    // PrivateKeyInfo ::= SEQUENCE { INTEGER, SEQUENCE, OCTET STRING }
    let (_, body, _) = read_tlv(der)?;
    if *der.first()? != 0x30 {
        return None;
    }
    let (_, _, rest) = read_tlv(body)?; // version
    let (_, _, rest) = read_tlv(rest)?; // algorithm
    let (tag, key, _) = read_tlv(rest)?;
    if tag != 0x04 {
        return None;
    }
    if aws_lc_rs::signature::RsaKeyPair::from_der(key).is_ok() {
        Some(key.to_vec())
    } else {
        None
    }
}

/// Length encoding for the small DER values built here.
fn der_length(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
}

/// SubjectPublicKeyInfo for an RSA key from its BIT STRING
/// contents (the PKCS#1 RSAPublicKey DER).
fn rsa_spki(rsa_public_key_der: &[u8]) -> Vec<u8> {
    // SEQUENCE { SEQUENCE { OID 1.2.840.113549.1.1.1, NULL },
    //            BIT STRING 0x00 || rsa_public_key_der }
    let mut inner = vec![
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let bit_len = rsa_public_key_der.len() + 1;
    inner.push(0x03);
    der_length(&mut inner, bit_len);
    inner.push(0x00);
    inner.extend_from_slice(rsa_public_key_der);
    let mut out = vec![0x30];
    der_length(&mut out, inner.len());
    out.extend_from_slice(&inner);
    out
}

/// TS `certificateBundle`: read (inline PEM or a file path,
/// `\n` escapes decoded), then prove the certificate and the
/// private key parse and pair. Every error names the setting;
/// none echoes the value.
pub fn certificate_bundle(value: &str) -> Result<CertificateBundle, ConfigError> {
    let raw = if value.contains("-----BEGIN") {
        value.to_owned()
    } else {
        std::fs::read_to_string(value).map_err(|_| {
            ConfigError(
                "OBJECT_STORAGE_CERTIFICATE is neither a readable PEM file nor an inline PEM bundle; decode base64 bundles before setting them"
                    .to_owned(),
            )
        })?
    };
    let certificate = raw
        .replace("\\r\\n", "\n")
        .replace("\\n", "\n")
        .trim()
        .to_owned();
    if !certificate.contains("-----BEGIN CERTIFICATE-----")
        || !certificate.contains("PRIVATE KEY-----")
    {
        return Err(ConfigError(
            "OBJECT_STORAGE_CERTIFICATE must hold a PEM bundle with a certificate and its private key"
                .to_owned(),
        ));
    }
    let cert_der = pem_block(&certificate, "CERTIFICATE").ok_or_else(|| {
        ConfigError("OBJECT_STORAGE_CERTIFICATE is not usable: no certificate block".to_owned())
    })?;
    let private_key_der = pem_block(&certificate, "PRIVATE KEY")
        .or_else(|| pem_block(&certificate, "RSA PRIVATE KEY"))
        .ok_or_else(|| {
            ConfigError("OBJECT_STORAGE_CERTIFICATE is not usable: no private key block".to_owned())
        })?;
    // Parse the certificate and take its public key.
    let (_, cert) =
        x509_parser::certificate::X509Certificate::from_der(&cert_der).map_err(|_| {
            ConfigError(
                "OBJECT_STORAGE_CERTIFICATE is not usable: certificate does not parse".to_owned(),
            )
        })?;
    let subject_public_key: &[u8] = cert.public_key().subject_public_key.as_ref();
    let spki_der = rsa_spki(subject_public_key);
    // OpenSSL 3 writes PKCS#8 ("BEGIN PRIVATE KEY"); the signer
    // wants the PKCS#1 key inside it. Normalize once here.
    let private_key_der = normalize_private_key(&private_key_der).ok_or_else(|| {
        ConfigError(
            "OBJECT_STORAGE_CERTIFICATE is not usable: private key does not parse".to_owned(),
        )
    })?;
    // Parse the private key and derive its public key.
    let key_pair = aws_lc_rs::signature::RsaKeyPair::from_der(&private_key_der).map_err(|_| {
        ConfigError(
            "OBJECT_STORAGE_CERTIFICATE is not usable: private key does not parse".to_owned(),
        )
    })?;
    if !sign_and_verify(&key_pair, &spki_der) {
        return Err(ConfigError(
            "OBJECT_STORAGE_CERTIFICATE's certificate and private key do not pair".to_owned(),
        ));
    }
    Ok(CertificateBundle {
        cert_der,
        private_key_der,
    })
}

fn sign_and_verify(key_pair: &aws_lc_rs::signature::RsaKeyPair, spki_der: &[u8]) -> bool {
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public_modulus_len()];
    if key_pair
        .sign(
            &aws_lc_rs::signature::RSA_PKCS1_SHA256,
            &rng,
            b"object-storage-certificate-pair-check",
            &mut signature,
        )
        .is_err()
    {
        return false;
    }
    aws_lc_rs::signature::UnparsedPublicKey::new(
        &aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256,
        spki_der,
    )
    .verify(b"object-storage-certificate-pair-check", &signature)
    .is_ok()
}

/// The `x5t` thumbprint: base64url of the certificate SHA-1.
fn thumbprint(cert_der: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha1::digest(cert_der))
}

fn refused_signin() -> StorageError {
    tracing::warn!("object storage sign-in refused");
    StorageError::Refused("Object storage sign-in was refused".to_owned())
}

struct CachedToken {
    token: String,
    refresh_after: DateTime<Utc>,
}

/// Acquires and caches Entra tokens. One refresh runs at a time;
/// concurrent callers share its result.
pub struct EntraTokenProvider {
    config: EntraAuthConfig,
    token_base: String,
    metadata_base: String,
    client: reqwest::Client,
    cache: AsyncMutex<Option<CachedToken>>,
}

impl EntraTokenProvider {
    pub fn new(config: EntraAuthConfig) -> Self {
        Self::with_bases(
            config,
            DEFAULT_TOKEN_BASE.to_owned(),
            DEFAULT_METADATA_BASE.to_owned(),
        )
    }

    /// Test injection of the token and metadata base addresses.
    pub fn with_bases(config: EntraAuthConfig, token_base: String, metadata_base: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            token_base,
            metadata_base,
            client,
            cache: AsyncMutex::new(None),
        }
    }

    pub async fn token(&self) -> Result<String, StorageError> {
        let mut guard = self.cache.lock().await;
        let now = Utc::now();
        if let Some(cached) = guard.as_ref()
            && now < cached.refresh_after
        {
            return Ok(cached.token.clone());
        }
        let (token, expires_in) = self.fetch().await?;
        let refresh_after =
            now + chrono::Duration::seconds(expires_in) - chrono::Duration::minutes(5);
        *guard = Some(CachedToken {
            token: token.clone(),
            refresh_after,
        });
        Ok(token)
    }

    async fn fetch(&self) -> Result<(String, i64), StorageError> {
        match &self.config {
            EntraAuthConfig::ManagedIdentity { client_id } => {
                self.fetch_managed_identity(client_id.as_deref()).await
            }
            config => {
                let tenant = match config {
                    EntraAuthConfig::ClientSecret { tenant, .. }
                    | EntraAuthConfig::ClientCertificate { tenant, .. }
                    | EntraAuthConfig::FederatedIdentity { tenant, .. } => tenant.clone(),
                    EntraAuthConfig::ManagedIdentity { .. } => unreachable!(),
                };
                let url = format!(
                    "{}/{tenant}/oauth2/v2.0/token",
                    self.token_base.trim_end_matches('/')
                );
                let mut form: Vec<(String, String)> = vec![
                    ("grant_type".to_owned(), "client_credentials".to_owned()),
                    ("scope".to_owned(), TOKEN_SCOPE.to_owned()),
                ];
                match config {
                    EntraAuthConfig::ClientSecret {
                        client_id,
                        client_secret,
                        ..
                    } => {
                        form.push(("client_id".to_owned(), client_id.clone()));
                        form.push(("client_secret".to_owned(), client_secret.clone()));
                    }
                    EntraAuthConfig::ClientCertificate {
                        client_id,
                        certificate,
                        ..
                    } => {
                        form.push(("client_id".to_owned(), client_id.clone()));
                        form.push((
                            "client_assertion_type".to_owned(),
                            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_owned(),
                        ));
                        form.push((
                            "client_assertion".to_owned(),
                            certificate_assertion(certificate, client_id, &url)?,
                        ));
                    }
                    EntraAuthConfig::FederatedIdentity {
                        client_id,
                        token_file,
                        ..
                    } => {
                        let assertion =
                            tokio::fs::read_to_string(token_file).await.map_err(|_| {
                                StorageError::Source(
                                    "Federated token file could not be read".to_owned(),
                                )
                            })?;
                        form.push(("client_id".to_owned(), client_id.clone()));
                        form.push((
                            "client_assertion_type".to_owned(),
                            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_owned(),
                        ));
                        form.push(("client_assertion".to_owned(), assertion.trim().to_owned()));
                    }
                    EntraAuthConfig::ManagedIdentity { .. } => unreachable!(),
                }
                let body = form_encode(&form);
                let resp = self
                    .client
                    .post(url)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body)
                    .send()
                    .await
                    .map_err(|err| {
                        if err.is_timeout() || err.is_connect() {
                            StorageError::Unavailable
                        } else {
                            refused_signin()
                        }
                    })?;
                token_response(resp).await
            }
        }
    }

    async fn fetch_managed_identity(
        &self,
        client_id: Option<&str>,
    ) -> Result<(String, i64), StorageError> {
        let mut url = format!(
            "{}/identity/oauth2/token?api-version=2019-08-01&resource=https://storage.azure.com",
            self.metadata_base.trim_end_matches('/')
        );
        if let Some(client_id) = client_id {
            url.push_str(&format!("&client_id={client_id}"));
        }
        let resp = self
            .client
            .get(url)
            .header("Metadata", "true")
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() || err.is_connect() {
                    StorageError::Unavailable
                } else {
                    refused_signin()
                }
            })?;
        token_response(resp).await
    }
}

async fn token_response(resp: reqwest::Response) -> Result<(String, i64), StorageError> {
    let status = resp.status().as_u16();
    if status != 200 {
        // The answer's body is never surfaced (T48-9).
        if [408, 429, 500, 502, 503, 504].contains(&status) {
            tracing::warn!("object storage sign-in unavailable");
            return Err(StorageError::Unavailable);
        }
        return Err(refused_signin());
    }
    let value: serde_json::Value = resp.json().await.map_err(|_| refused_signin())?;
    let token = value["access_token"].as_str().ok_or_else(refused_signin)?;
    let expires_in = match &value["expires_in"] {
        serde_json::Value::Number(n) => n.as_i64().unwrap_or(3600),
        serde_json::Value::String(s) => s.parse().unwrap_or(3600),
        _ => 3600,
    };
    Ok((token.to_owned(), expires_in))
}

/// The RS256 client assertion for the client-certificate kind.
fn certificate_assertion(
    bundle: &CertificateBundle,
    client_id: &str,
    audience: &str,
) -> Result<String, StorageError> {
    let key_pair = aws_lc_rs::signature::RsaKeyPair::from_der(&bundle.private_key_der)
        .map_err(|_| refused_signin())?;
    let now = Utc::now().timestamp();
    let header = serde_json::json!({
        "alg": "RS256",
        "typ": "JWT",
        "x5t": thumbprint(&bundle.cert_der),
    });
    let claims = serde_json::json!({
        "aud": audience,
        "iss": client_id,
        "sub": client_id,
        "nbf": now,
        "exp": now + 600,
        "jti": uuid_v4(),
    });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("header json")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("claims json"))
    );
    let rng = aws_lc_rs::rand::SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public_modulus_len()];
    key_pair
        .sign(
            &aws_lc_rs::signature::RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| refused_signin())?;
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(&signature)
    ))
}

fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("getrandom");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `application/x-www-form-urlencoded` body encoding.
fn form_encode(pairs: &[(String, String)]) -> String {
    fn encode_component(value: &str, out: &mut String) {
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                    out.push(byte as char)
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (index, (name, value)) in pairs.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        encode_component(name, &mut out);
        out.push('=');
        encode_component(value, &mut out);
    }
    out
}
