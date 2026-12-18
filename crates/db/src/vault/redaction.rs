//! Redaction forms for a value's secret parts (TS
//! `vault-redaction.ts`): every form a run must hide.
//! A value whose vault key cannot load fails the run
//! (`VaultKeyUnavailable`) rather than run unredacted.

use std::sync::Arc;

use rakazo_auth::content_crypto::ciphertext_key_id;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_secrets::{
    BotSecretAuth, BotSecretDestination, LoginField, ONE_TIME_CODE_MIN_LENGTH, authenticator_key,
    decode_card_secret, decode_login_secret,
};

use sqlx::PgPool;

use crate::secrets::store::{SecretError, SecretStore};

use super::access::{VaultRow, auth_type, vault_rows};
use super::save::{b64_encode, credential_header, percent_encoded};
use super::values::open_vault_value;
use super::BotSecretScope;

pub const MIN_REDACTED_VISIBLE_VALUE: usize = 6;
pub const MIN_REDACTED_HIDDEN_VALUE_EVERY_RUN: usize = MIN_REDACTED_VISIBLE_VALUE;

/// A vault key could not be loaded (TS
/// `VaultKeyUnavailableError`).
#[derive(Clone, Debug)]
pub struct VaultKeyUnavailable;

impl std::fmt::Display for VaultKeyUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("A vault key could not be loaded from the key manager")
    }
}

impl std::error::Error for VaultKeyUnavailable {}

pub type RedactionResult<T> = std::result::Result<T, VaultKeyUnavailable>;

fn dedup(forms: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for form in forms {
        if !form.is_empty() && !out.contains(&form) {
            out.push(form);
        }
    }
    out
}

/// The forms of a command variable's value.
pub fn command_redaction_forms(value: &str) -> Vec<String> {
    let mut forms = vec![value.to_string(), b64_encode(value.as_bytes())];
    if let Some(encoded) = percent_encoded(value) {
        forms.push(encoded);
    }
    forms
}

fn form_urlencoded(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The forms of a password: itself, its encodings, and
/// the form-encoded shape.
pub fn password_redaction_forms(password: &str) -> Vec<String> {
    let mut forms = command_redaction_forms(password);
    forms.push(form_urlencoded(password));
    dedup(forms)
}

/// An authenticator key as a page or file may show it.
pub fn authenticator_key_redaction_forms(otp: &str) -> Vec<String> {
    let secret = authenticator_key(otp).map(|key| key.secret).unwrap_or_default();
    let link_secret = otp
        .split_once('?')
        .and_then(|(_, query)| {
            query.split('&').find_map(|pair| {
                let (name, value) = pair.split_once('=')?;
                if name.eq_ignore_ascii_case("secret") {
                    Some(percent_decode(value))
                } else {
                    None
                }
            })
        })
        .unwrap_or_default();
    let groups: Vec<String> = secret
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect();
    let mut forms = Vec::new();
    for form in [
        otp.to_string(),
        link_secret.clone(),
        secret.clone(),
        groups.join(" "),
        groups.join("-"),
    ] {
        forms.push(form.clone());
        forms.push(form.to_lowercase());
    }
    forms
        .into_iter()
        .filter(|form| form.len() >= MIN_REDACTED_HIDDEN_VALUE_EVERY_RUN)
        .flat_map(|form| password_redaction_forms(&form))
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The forms of an API key: itself, its header value,
/// and its encodings.
pub fn api_key_redaction_forms(
    destination: &BotSecretDestination,
    plaintext: &str,
) -> Vec<String> {
    let header_value = credential_header(destination, plaintext)
        .map(|(_, value)| value)
        .unwrap_or_default();
    let mut forms = vec![
        plaintext.to_string(),
        header_value.clone(),
        b64_encode(plaintext.as_bytes()),
        percent_encoded(plaintext).unwrap_or_default(),
        header_value.strip_prefix("Basic ").unwrap_or(&header_value).to_string(),
    ];
    forms.retain(|form| !form.is_empty());
    dedup(forms)
}

/// A card number as pages show it (TS `cardRedactionForms`).
pub fn card_redaction_forms(number: &str) -> Vec<String> {
    let digits: String = number.chars().filter(|ch| ch.is_ascii_digit()).collect();
    let grouped_spaced = group_every_four(&digits, ' ');
    let grouped_dashed = group_every_four(&digits, '-');
    let mut forms = vec![
        number.to_string(),
        digits.clone(),
        grouped_spaced,
        grouped_dashed,
    ];
    let digit_bytes: Vec<char> = digits.chars().collect();
    if digit_bytes.len() == 14 || digit_bytes.len() == 15 {
        // Amex 4-6-5, Diners Club 4-6-4.
        let (a, b, c) = (
            &digit_bytes[..4],
            &digit_bytes[4..10],
            &digit_bytes[10..],
        );
        let a: String = a.iter().collect();
        let b: String = b.iter().collect();
        let c: String = c.iter().collect();
        forms.push(format!("{a} {b} {c}"));
        forms.push(format!("{a}-{b}-{c}"));
    }
    dedup(forms)
}

fn group_every_four(digits: &str, sep: char) -> String {
    // A separator after every four digits that more follow.
    let chars: Vec<char> = digits.chars().collect();
    let mut out = String::new();
    for (index, ch) in chars.iter().enumerate() {
        out.push(*ch);
        if (index + 1) % 4 == 0 && index + 1 < chars.len() {
            out.push(sep);
        }
    }
    out
}

/// Open a value for redaction (TS `openForRedaction`).
/// A damaged value yields no forms; a keyed value whose
/// key cannot load fails the run.
pub async fn open_for_redaction(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    row: &VaultRow,
) -> RedactionResult<Option<String>> {
    if ciphertext_key_id(&row.ciphertext).is_some() {
        let Some(ring) = ring else {
            return Err(VaultKeyUnavailable);
        };
        let key_id = ciphertext_key_id(&row.ciphertext).expect("keyed value");
        let space_id = super::values::vault_key_space(scope, row.space_id.as_deref());
        if super::values::load_vault_key(pool, ring, &space_id, key_id)
            .await
            .is_none()
        {
            return Err(VaultKeyUnavailable);
        }
    }
    match open_vault_value(pool, store, ring, scope, row).await {
        Ok(Some(text)) => Ok(Some(text.into_string())),
        Ok(None) => Ok(None),
        Err(_) => Err(VaultKeyUnavailable),
    }
}

/// Every form of a code the model could be handed (TS
/// `oneTimeCodeRedactions`).
pub fn one_time_code_redactions(code: &str) -> Vec<String> {
    const JOINS: [&str; 6] = ["\n", "\r\n", " ", "\t", "-", " - "];
    let digits: String = code.chars().filter(|ch| *ch != '-').collect();
    let bare = digits.chars().count() >= 6 || digits.chars().any(|ch| ch.is_ascii_alphabetic());
    let mut forms: Vec<String> = Vec::new();
    let mut written_forms: Vec<String> = Vec::new();
    for written in [code.to_string(), code.to_uppercase(), code.to_lowercase()] {
        if !written_forms.contains(&written) {
            written_forms.push(written);
        }
    }
    let push = |form: &str, forms: &mut Vec<String>| {
        if !forms.iter().any(|seen| seen == form) {
            forms.push(form.to_string());
        }
    };
    for written in &written_forms {
        let mut bases: Vec<String> = vec![written.clone()];
        let stripped: String = written.chars().filter(|ch| *ch != '-').collect();
        if !bases.contains(&stripped) {
            bases.push(stripped);
        }
        for base in bases {
            if bare {
                push(&base, &mut forms);
                push(&percent_encoded(&base).unwrap_or_default(), &mut forms);
            }
            for join in JOINS {
                push(&base.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(join), &mut forms);
            }
            let chars: Vec<char> = base.chars().collect();
            let half = chars.len().div_ceil(2);
            let head: String = chars[..half].iter().collect();
            let tail: String = chars[half.min(chars.len())..].iter().collect();
            for join in JOINS {
                push(&format!("{head}{join}{tail}"), &mut forms);
            }
        }
    }
    forms
        .into_iter()
        .filter(|form| form.chars().count() >= ONE_TIME_CODE_MIN_LENGTH)
        .collect()
}

/// The redactions of one fill (TS `loginFillRedactions`).
pub fn login_fill_redactions(fields: &[LoginField]) -> Vec<String> {
    let mut forms = Vec::new();
    for field in fields {
        if field.hidden || field.value.chars().count() >= MIN_REDACTED_VISIBLE_VALUE {
            forms.push(field.value.clone());
            if let Some(encoded) = percent_encoded(&field.value) {
                forms.push(encoded);
            }
        }
    }
    dedup(forms)
}

/// Every hidden login field, card, and API key form in
/// the vault the run uses (TS `loadLoginPasswordRedactions`).
pub async fn load_login_password_redactions(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
) -> RedactionResult<Vec<String>> {
    let mut conn = pool.acquire().await.map_err(|_| VaultKeyUnavailable)?;
    let rows = vault_rows(&mut conn, scope)
        .await
        .map_err(|_| VaultKeyUnavailable)?;
    let mut forms: Vec<String> = Vec::new();
    for row in &rows {
        let Some(auth) = auth_type(&row.auth) else {
            continue;
        };
        match auth {
            BotSecretAuth::Card => {
                match open_for_redaction(pool, store, ring, scope, row).await {
                    Ok(Some(plaintext)) => match decode_card_secret(&plaintext) {
                        Ok(card) => forms.extend(card_redaction_forms(&card.number)),
                        Err(_) => {
                            tracing::warn!(card_id = %row.id, "saved card could not be loaded for redaction")
                        }
                    },
                    Ok(None) => {
                        tracing::warn!(card_id = %row.id, "saved card could not be loaded for redaction")
                    }
                    Err(error) => return Err(error),
                }
            }
            BotSecretAuth::Bearer | BotSecretAuth::Header { .. } | BotSecretAuth::Basic { .. } => {
                match open_for_redaction(pool, store, ring, scope, row).await {
                    Ok(Some(plaintext)) => {
                        if plaintext.chars().count() < MIN_REDACTED_HIDDEN_VALUE_EVERY_RUN {
                            continue;
                        }
                        let destination = BotSecretDestination {
                            name: row.name.clone(),
                            origin: row.origin.clone(),
                            auth: auth.clone(),
                        };
                        forms.extend(api_key_redaction_forms(&destination, &plaintext));
                    }
                    Ok(None) => {
                        tracing::warn!(key_id = %row.id, "saved API key could not be loaded for redaction")
                    }
                    Err(error) => return Err(error),
                }
            }
            BotSecretAuth::Login => {
                match open_for_redaction(pool, store, ring, scope, row).await {
                    Ok(Some(plaintext)) => match decode_login_secret(&plaintext) {
                        Ok(login) => {
                            if let Some(otp) = &login.otp
                                && !otp.is_empty()
                            {
                                forms.extend(authenticator_key_redaction_forms(otp));
                            }
                            for field in &login.fields {
                                if field.hidden
                                    && field.value.chars().count()
                                        >= MIN_REDACTED_HIDDEN_VALUE_EVERY_RUN
                                {
                                    forms.extend(password_redaction_forms(&field.value));
                                }
                            }
                        }
                        Err(_) => {
                            tracing::warn!(login_id = %row.id, "saved login could not be loaded for redaction")
                        }
                    },
                    Ok(None) => {
                        tracing::warn!(login_id = %row.id, "saved login could not be loaded for redaction")
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => {}
        }
    }
    Ok(dedup(forms))
}

pub fn load_key_available(
    _pool: &PgPool,
    _ring: Option<&Arc<ContentKeyRing>>,
) -> RedactionResult<()> {
    Ok(())
}

/// The login a stored value decodes to, when it is one.
pub fn login_of(plaintext: &str) -> Option<rakazo_contracts::bots_secrets::LoginSecretValue> {
    decode_login_secret(plaintext).ok()
}

pub fn secret_error_is_unreadable(error: &SecretError) -> bool {
    matches!(error, SecretError::Unreadable)
}
