//! Signing keys (CON-29 S1–S5, S7): the `jwks` rows, key selection
//! and creation, opening the sealed private key, compact signing,
//! and the client-JWKS acceptance check.

use base64::{Engine, engine::general_purpose::URL_SAFE, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_auth::oauth_tokens::{open_ts_oauth_token, seal_ts_oauth_token};
use rakazo_db::mcp_oauth_clients::{JwkRow, NewJwk};
use ring::rand::SecureRandom;
use ring::signature::KeyPair as _;

use super::error::OAuthFailure;

/// JWKS grace period after expiry (library default, seconds).
const GRACE_PERIOD_SECONDS: i64 = 2_592_000;

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut padded = text.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    URL_SAFE.decode(padded).ok()
}

fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The algorithm a stored row signs with: its `alg` column, else the
/// row's own curve, else the EdDSA default (library `getKeyAlg`).
pub fn effective_alg(row: &JwkRow) -> String {
    if let Some(alg) = &row.alg {
        return alg.clone();
    }
    let crv = serde_json::from_str::<Value>(&row.public_key)
        .ok()
        .and_then(|public| public.get("crv").and_then(Value::as_str).map(str::to_owned));
    match crv.as_deref() {
        Some("Ed25519") => "EdDSA".to_string(),
        Some("P-256") => "ES256".to_string(),
        Some("P-521") => "ES512".to_string(),
        _ => "EdDSA".to_string(),
    }
}

fn is_live(row: &JwkRow, now: DateTime<Utc>) -> bool {
    row.expires_at.is_none_or(|expires| expires > now)
}

fn server_error() -> OAuthFailure {
    OAuthFailure::new(500, "server_error", None)
}

/// A resolved Ed25519 signing key: row id (the `kid`) and seed.
pub struct SigningKey {
    pub kid: String,
    pub seed: [u8; 32],
}

fn create_keypair() -> Result<([u8; 32], [u8; 32]), OAuthFailure> {
    let rng = ring::rand::SystemRandom::new();
    let mut seed = [0u8; 32];
    rng.fill(&mut seed).map_err(|_| server_error())?;
    let key_pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| server_error())?;
    let mut public = [0u8; 32];
    public.copy_from_slice(key_pair.public_key().as_ref());
    Ok((seed, public))
}

fn public_jwk(public: &[u8; 32]) -> Value {
    serde_json::json!({
        "kty": "OKP",
        "crv": "Ed25519",
        "x": b64url_encode(public),
    })
}

async fn create_jwk_row(pool: &PgPool, secret: &str) -> Result<JwkRow, OAuthFailure> {
    let (seed, public) = create_keypair()?;
    let public_value = public_jwk(&public);
    let private_value = serde_json::json!({
        "kty": "OKP",
        "crv": "Ed25519",
        "x": b64url_encode(&public),
        "d": b64url_encode(&seed),
    });
    let sealed = seal_ts_oauth_token(secret, &private_value.to_string());
    let row = rakazo_db::mcp_oauth_clients::insert_jwk(
        pool,
        &NewJwk {
            public_key: public_value.to_string(),
            private_key: serde_json::to_string(&sealed).map_err(|_| server_error())?,
            created_at: Utc::now(),
            expires_at: None,
            alg: Some("EdDSA".to_string()),
            crv: Some("Ed25519".to_string()),
        },
    )
    .await
    .map_err(OAuthFailure::from)?;
    Ok(row)
}

fn open_signing_key(row: &JwkRow, secret: &str) -> Result<SigningKey, OAuthFailure> {
    let fail = |row: &JwkRow| {
        tracing::error!(kid = %row.id, "MCP OAuth signing key does not open");
        server_error()
    };
    let sealed: String = serde_json::from_str(&row.private_key).map_err(|_| fail(row))?;
    let opened = open_ts_oauth_token(&sealed, secret).ok_or_else(|| fail(row))?;
    let private: Value = serde_json::from_str(&opened).map_err(|_| fail(row))?;
    if private.get("kty").and_then(Value::as_str) != Some("OKP")
        || private.get("crv").and_then(Value::as_str) != Some("Ed25519")
    {
        return Err(fail(row));
    }
    let seed_bytes = private
        .get("d")
        .and_then(Value::as_str)
        .and_then(b64url_decode)
        .ok_or_else(|| fail(row))?;
    if seed_bytes.len() != 32 {
        return Err(fail(row));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&seed_bytes);
    // The stored public half must agree with the seed (TS importJWK
    // refuses a mismatched pair).
    let key_pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|_| fail(row))?;
    let derived = b64url_encode(key_pair.public_key().as_ref());
    if private.get("x").and_then(Value::as_str) != Some(derived.as_str()) {
        return Err(fail(row));
    }
    Ok(SigningKey {
        kid: row.id.clone(),
        seed,
    })
}

/// S2: the newest live EdDSA row signs; no such row creates one. Two
/// servers racing both keep their rows; the newest signs.
pub async fn signing_key(pool: &PgPool, secret: &str) -> Result<SigningKey, OAuthFailure> {
    let now = Utc::now();
    let rows = rakazo_db::mcp_oauth_clients::list_jwks_newest_first(pool)
        .await
        .map_err(OAuthFailure::from)?;
    let chosen = rows
        .iter()
        .find(|row| is_live(row, now) && effective_alg(row) == "EdDSA");
    match chosen {
        Some(row) => open_signing_key(row, secret),
        None => {
            let created = create_jwk_row(pool, secret).await?;
            open_signing_key(&created, secret)
        }
    }
}

/// S3: compact `header.payload.signature`, header
/// `{"typ":"at+jwt","alg":"EdDSA","kid":…}`, base64url no padding.
pub fn sign_compact(key: &SigningKey, claims: &Value) -> Result<String, OAuthFailure> {
    let header = serde_json::json!({
        "typ": "at+jwt",
        "alg": "EdDSA",
        "kid": key.kid,
    });
    let signing_input = format!(
        "{}.{}",
        b64url_encode(header.to_string().as_bytes()),
        b64url_encode(claims.to_string().as_bytes())
    );
    let key_pair =
        ring::signature::Ed25519KeyPair::from_seed_unchecked(&key.seed).map_err(|_| server_error())?;
    let signature = key_pair.sign(signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        b64url_encode(signature.as_ref())
    ))
}

/// S5: every row not past expiry-plus-grace, public half only, each
/// with `alg` and `kid`. An empty table mints one row first.
pub async fn own_public_keys(pool: &PgPool, secret: &str) -> Result<Vec<Value>, OAuthFailure> {
    let mut rows = rakazo_db::mcp_oauth_clients::list_jwks(pool)
        .await
        .map_err(OAuthFailure::from)?;
    if rows.is_empty() {
        create_jwk_row(pool, secret).await?;
        rows = rakazo_db::mcp_oauth_clients::list_jwks(pool)
            .await
            .map_err(OAuthFailure::from)?;
    }
    if rows.is_empty() {
        return Err(server_error());
    }
    let now = Utc::now();
    let grace = Duration::seconds(GRACE_PERIOD_SECONDS);
    let mut keys = Vec::new();
    for row in &rows {
        let published = match row.expires_at {
            None => true,
            Some(expires) => expires + grace > now,
        };
        if !published {
            continue;
        }
        let public: Value =
            serde_json::from_str(&row.public_key).map_err(|_| server_error())?;
        let Some(public_object) = public.as_object() else {
            return Err(server_error());
        };
        let mut object = Map::new();
        object.insert("alg".to_string(), Value::String(effective_alg(row)));
        for (name, value) in public_object {
            object.insert(name.clone(), value.clone());
        }
        object.insert("kid".to_string(), Value::String(row.id.clone()));
        keys.push(Value::Object(object));
    }
    Ok(keys)
}

const PRIVATE_JWK_MEMBERS: [&str; 8] = ["d", "p", "q", "dp", "dq", "qi", "oth", "priv"];

const PRIVATE_KEY_JWT_ALGORITHMS: [&str; 10] = [
    "RS256", "RS384", "RS512", "PS256", "PS384", "PS512", "ES256", "ES384", "ES512", "EdDSA",
];

fn has_nonempty_member(key: &Value, name: &str) -> bool {
    key.get(name)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
}

fn is_supported_public_jwk(key: &Value) -> bool {
    match key.get("kty").and_then(Value::as_str) {
        Some("RSA") => has_nonempty_member(key, "n") && has_nonempty_member(key, "e"),
        Some("EC") => {
            matches!(
                key.get("crv").and_then(Value::as_str),
                Some("P-256" | "P-384" | "P-521")
            ) && has_nonempty_member(key, "x")
                && has_nonempty_member(key, "y")
        }
        Some("OKP") => {
            key.get("crv").and_then(Value::as_str) == Some("Ed25519")
                && has_nonempty_member(key, "x")
        }
        _ => false,
    }
}

fn has_supported_private_key_jwt_algorithm(key: &Value) -> bool {
    let Some(alg) = key.get("alg") else {
        return true;
    };
    let Some(alg) = alg.as_str() else {
        return false;
    };
    if !PRIVATE_KEY_JWT_ALGORITHMS.contains(&alg) {
        return false;
    }
    match key.get("kty").and_then(Value::as_str) {
        Some("RSA") => alg.starts_with("RS") || alg.starts_with("PS"),
        Some("EC") => {
            let expected = match key.get("crv").and_then(Value::as_str) {
                Some("P-256") => "ES256",
                Some("P-384") => "ES384",
                Some("P-521") => "ES512",
                _ => return false,
            };
            alg == expected
        }
        Some("OKP") => {
            key.get("crv").and_then(Value::as_str) == Some("Ed25519") && alg == "EdDSA"
        }
        _ => false,
    }
}

/// S7: accept only public asymmetric JWKs the provider can verify
/// with. On success the normalized `{keys}` set (unknown top-level
/// members dropped, as the schema strips them).
pub fn validate_public_jwks(input: &Value) -> Result<Vec<Value>, &'static str> {
    let keys = input
        .as_object()
        .and_then(|object| object.get("keys"))
        .and_then(Value::as_array);
    let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
        return Err("jwks must be an RFC 7517 JWK Set object with a non-empty keys array");
    };
    for key in keys {
        if !key.is_object() {
            return Err("jwks keys must be supported public JWKs with required key parameters");
        }
        let object = key.as_object().expect("checked object");
        if key.get("kty").and_then(Value::as_str) == Some("oct")
            || object.contains_key("k")
            || PRIVATE_JWK_MEMBERS
                .iter()
                .any(|name| object.contains_key(*name))
        {
            return Err("jwks must contain only public asymmetric keys");
        }
        if !is_supported_public_jwk(key) {
            return Err("jwks keys must be supported public JWKs with required key parameters");
        }
        if !has_supported_private_key_jwt_algorithm(key) {
            return Err(
                "jwks key alg must be supported for private_key_jwt and compatible \
                 with its key type and signing curve",
            );
        }
    }
    Ok(keys.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET: &str = "test-secret-for-pg-tests-only-0123456789";

    // A row sealed by the TS algorithm (better-auth symmetricEncrypt
    // under a string secret: SHA-256 key, managed XChaCha20 nonce,
    // bare hex), produced outside Rust for the RFC 8032 test key.
    const TS_PUBLIC_JSON: &str =
        r#"{"kty":"OKP","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#;
    const TS_PRIVATE_COLUMN: &str = "\"5a237dc47c87c79116a8f8008f48169ed2dfb51c7afebae884cd94e919395e5216aa11d7c683263ceabb917a6455f91276c061f8de02d564bce25e97bfbc56175ecf370cc712e36a47a5e9e0a59814410f75c2983145f89104a473e446325e6b3555c42273ff4e595d4db2462d8ed26b422769f43901c49c674f42855f13ad92c2aeecda0740eb20095d78c33386affe84d55a2938b84c334c5ef5ed95c9d79fd3b7c2249b789f3792\"";

    fn ts_row() -> JwkRow {
        JwkRow {
            id: "ts-fixture-key".to_string(),
            public_key: TS_PUBLIC_JSON.to_string(),
            private_key: TS_PRIVATE_COLUMN.to_string(),
            created_at: Utc::now(),
            expires_at: None,
            alg: Some("EdDSA".to_string()),
            crv: Some("Ed25519".to_string()),
        }
    }

    #[test]
    fn opens_ts_sealed_row_and_signs() {
        let key = open_signing_key(&ts_row(), SECRET).expect("TS row opens");
        assert_eq!(key.kid, "ts-fixture-key");
        let claims = json!({"iss": "https://auth.example.test", "sub": "user-1"});
        let token = sign_compact(&key, &claims).expect("sign");
        let (header, payload, signature) = {
            let parts: Vec<&str> = token.split('.').collect();
            assert_eq!(parts.len(), 3);
            (
                parts[0].to_string(),
                parts[1].to_string(),
                parts[2].to_string(),
            )
        };
        let header_value: Value =
            serde_json::from_slice(&b64url_decode(&header).unwrap()).unwrap();
        assert_eq!(header_value["kid"], "ts-fixture-key");
        assert_eq!(header_value["alg"], "EdDSA");
        assert_eq!(header_value["typ"], "at+jwt");
        let public: Value = serde_json::from_str(TS_PUBLIC_JSON).unwrap();
        let signing_input = format!("{header}.{payload}");
        assert_eq!(
            super::super::jws::verify_jws(
                super::super::jws::JwsAlg::EdDsa,
                &public,
                signing_input.as_bytes(),
                &b64url_decode(&signature).unwrap(),
            ),
            Ok(())
        );
    }

    #[test]
    fn wrong_secret_refuses_without_new_key() {
        let failure = open_signing_key(&ts_row(), "some-other-secret")
            .err()
            .expect("refused");
        assert_eq!(failure.status, 500);
    }

    #[test]
    fn s7_texts() {
        let not_set = "jwks must be an RFC 7517 JWK Set object with a non-empty keys array";
        assert_eq!(validate_public_jwks(&json!({})), Err(not_set));
        assert_eq!(validate_public_jwks(&json!({"keys": []})), Err(not_set));
        assert_eq!(validate_public_jwks(&json!("x")), Err(not_set));

        let only_public = "jwks must contain only public asymmetric keys";
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "oct", "k": "AA"}]})),
            Err(only_public)
        );
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "RSA", "n": "AA", "e": "AQAB", "d": "AA"}]})),
            Err(only_public)
        );

        let supported = "jwks keys must be supported public JWKs with required key parameters";
        assert_eq!(validate_public_jwks(&json!({"keys": [42]})), Err(supported));
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "RSA", "n": "AA"}]})),
            Err(supported)
        );
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "OKP", "crv": "X25519", "x": "AA"}]})),
            Err(supported)
        );
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "EC", "crv": "P-256", "x": "AA"}]})),
            Err(supported)
        );

        let alg_text = "jwks key alg must be supported for private_key_jwt and compatible \
                        with its key type and signing curve";
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "EC", "crv": "P-256", "x": "AA", "y": "AA", "alg": "RS256"}]})),
            Err(alg_text)
        );
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "RSA", "n": "AA", "e": "AQAB", "alg": "HS256"}]})),
            Err(alg_text)
        );
        assert_eq!(
            validate_public_jwks(&json!({"keys": [{"kty": "OKP", "crv": "Ed25519", "x": "AA", "alg": "ES256"}]})),
            Err(alg_text)
        );

        let good = json!({"keys": [
            {"kty": "RSA", "n": "AA", "e": "AQAB", "alg": "PS256"},
            {"kty": "EC", "crv": "P-384", "x": "AA", "y": "AA", "alg": "ES384"},
            {"kty": "OKP", "crv": "Ed25519", "x": "AA"},
        ]});
        assert!(validate_public_jwks(&good).is_ok());
    }
}
