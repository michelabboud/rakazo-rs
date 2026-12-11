//! TS source: ~/projects/rakazo/packages/contracts/src/bots/bot-secrets.ts
//! TS source: ~/projects/rakazo/packages/contracts/src/settings-scope.ts
//! Ported Zod schemas as serde structs; JSON field names identical to TS.
//! Origin checks parse the URL by hand (no url crate in workspace deps).

use crate::bots::is_agent_secret_name;
use crate::bots_avatar::BotAvatarSet;
use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

/// TS `SettingsScopeSchema` (settings-scope.ts; local copy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsScope {
    Account,
    Space,
}

/// TS `settingsScopeInput` flattened into settings-bearing inputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsScopeInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

/// Manual equivalent of `BotSecretName` pattern `^[a-z][a-z0-9_-]{0,63}$`.
pub fn is_bot_secret_name(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && value.chars().count() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// validator custom fn for `BotSecretName`.
pub fn validate_bot_secret_name(value: &str) -> Result<(), ValidationError> {
    if is_bot_secret_name(value) {
        Ok(())
    } else {
        Err(ValidationError::new("bot_secret_name"))
    }
}

/// TS `StoredBotSecretName` max length (looser than `BotSecretName` on purpose).
pub const STORED_BOT_SECRET_NAME_MAX_LENGTH: usize = 256;

/// validator custom fn for `StoredBotSecretName` (1..256).
pub fn validate_stored_bot_secret_name(value: &str) -> Result<(), ValidationError> {
    if !value.is_empty() && value.chars().count() <= STORED_BOT_SECRET_NAME_MAX_LENGTH {
        Ok(())
    } else {
        Err(ValidationError::new("stored_bot_secret_name"))
    }
}

/// HTTP header name token check (TS `SecretHeaderName`, minus the forbidden list).
fn is_header_token(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 120
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '!' | '#'
                        | '$'
                        | '%'
                        | '&'
                        | '\''
                        | '*'
                        | '+'
                        | '-'
                        | '.'
                        | '^'
                        | '_'
                        | '`'
                        | '|'
                        | '~'
                )
        })
}

/// validator custom fn for TS `SecretHeaderName` incl. the unsupported-name list.
pub fn validate_secret_header_name(value: &str) -> Result<(), ValidationError> {
    if !is_header_token(value) {
        return Err(ValidationError::new("secret_header_name"));
    }
    let lower = value.to_lowercase();
    let forbidden = matches!(
        lower.as_str(),
        "host"
            | "connection"
            | "content-length"
            | "content-type"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "upgrade"
            | "cookie"
            | "origin"
            | "referer"
            | "accept"
    ) || lower.starts_with("proxy-")
        || lower.starts_with("sec-")
        || lower.contains("forwarded");
    if forbidden {
        Err(ValidationError::new("Unsupported credential header"))
    } else {
        Ok(())
    }
}

/// TS `BotSecretAuth` discriminated union on `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum BotSecretAuth {
    Bearer,
    Header {
        #[serde(deserialize_with = "de_header_name")]
        name: String,
    },
    Basic {
        #[serde(deserialize_with = "de_basic_username")]
        username: String,
    },
    /// A website sign-in; fields are typed only into pages on the saved origin.
    Login,
    /// Exported to shell commands as an environment variable; has no site.
    Command,
    /// A payment card, typed only into a checkout the person approves each time.
    Card,
    /// A person's name, address, phone or email; not secret.
    Contact,
}

fn de_header_name<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    validate_secret_header_name(&s).map_err(|e| serde::de::Error::custom(e.to_string()))?;
    Ok(s)
}

fn de_basic_username<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(d)?;
    if s.is_empty() || s.chars().count() > 200 || s.contains(':') || s.contains(['\r', '\n']) {
        return Err(serde::de::Error::custom("invalid basic username"));
    }
    Ok(s)
}

impl BotSecretAuth {
    /// TS `BotSecretAuth["type"]` value.
    pub fn type_str(&self) -> &'static str {
        match self {
            BotSecretAuth::Bearer => "bearer",
            BotSecretAuth::Header { .. } => "header",
            BotSecretAuth::Basic { .. } => "basic",
            BotSecretAuth::Login => "login",
            BotSecretAuth::Command => "command",
            BotSecretAuth::Card => "card",
            BotSecretAuth::Contact => "contact",
        }
    }
}

/// TS `isSitelessAuth`: kinds saved without a site.
pub fn is_siteless_auth(auth: &BotSecretAuth) -> bool {
    matches!(
        auth,
        BotSecretAuth::Command | BotSecretAuth::Card | BotSecretAuth::Contact
    )
}

/// TS `isSitelessAuth` on the type string.
pub fn is_siteless_auth_type(auth_type: &str) -> bool {
    matches!(auth_type, "command" | "card" | "contact")
}

/// Environment variable names a command credential must never override (TS list).
pub const RESERVED_COMMAND_VARIABLE_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "OLDPWD",
    "TERM",
    "IFS",
    "ENV",
    "BASH_ENV",
    "BASHOPTS",
    "SHELLOPTS",
    "CDPATH",
    "GLOBIGNORE",
    "PROMPT_COMMAND",
    "PS4",
    "TMPDIR",
    "DISPLAY",
    "XAUTHORITY",
    "SSH_AUTH_SOCK",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PERL5LIB",
    "PERL5OPT",
    "RUBYOPT",
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "SSLKEYLOGFILE",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "GIT_SSL_CAINFO",
    "GIT_SSL_NO_VERIFY",
    "OPENSSL_CONF",
    "OPENSSL_ENGINES",
    "OPENSSL_MODULES",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "GIT_PROXY_COMMAND",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "GCONV_PATH",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
];

/// Whole reserved families (TS `RESERVED_COMMAND_VARIABLE_PREFIXES`).
pub const RESERVED_COMMAND_VARIABLE_PREFIXES: [&str; 5] =
    ["LD_", "DYLD_", "RAKAZO_", "GIT_CONFIG_", "NPM_CONFIG_"];

/// The environment variable a command credential is exported as: `netbird-setup-key` -> `NETBIRD_SETUP_KEY`.
pub fn command_variable_name(credential_name: &str) -> String {
    credential_name.to_uppercase().replace('-', "_")
}

/// Why a variable name cannot be exported (TS `commandVariableProblem`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandVariableProblem {
    Invalid,
    Reserved,
}

/// TS `commandVariableProblem`.
pub fn command_variable_problem(variable: &str) -> Option<CommandVariableProblem> {
    if !is_agent_secret_name(variable) {
        return Some(CommandVariableProblem::Invalid);
    }
    if RESERVED_COMMAND_VARIABLE_NAMES.contains(&variable)
        || RESERVED_COMMAND_VARIABLE_PREFIXES
            .iter()
            .any(|p| variable.starts_with(p))
    {
        return Some(CommandVariableProblem::Reserved);
    }
    None
}

fn command_variable_name_issue(credential_name: &str) -> Option<String> {
    let variable = command_variable_name(credential_name);
    match command_variable_problem(&variable) {
        Some(CommandVariableProblem::Reserved) => Some(format!(
            "${variable} is reserved and cannot be used as a command variable; choose another name"
        )),
        Some(CommandVariableProblem::Invalid) => Some(format!(
            "${variable} is not a valid environment variable name"
        )),
        None => None,
    }
}

/// Cloud metadata hosts (TS clients/network-host.ts `isCloudMetadataHost`, subset).
pub fn is_cloud_metadata_host(hostname: &str) -> bool {
    let host = hostname.trim_end_matches('.').to_lowercase();
    matches!(host.as_str(), "metadata.google.internal" | "metadata.goog")
        || matches!(
            host.as_str(),
            "169.254.169.254" | "169.254.170.2" | "100.100.100.200"
        )
        || host == "fd00:ec2::254"
}

fn ipv4_octets(host: &str) -> Option<[u8; 4]> {
    let mut parts = host.split('.');
    let mut octets = [0u8; 4];
    for o in octets.iter_mut() {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || (p.len() > 1 && p.starts_with('0')) {
            return None;
        }
        *o = p.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(octets)
}

/// Private/loopback/link-local hosts (TS `isPrivateNetworkHost`, subset).
pub fn is_private_network_host(hostname: &str) -> bool {
    let host = hostname
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    if host == "localhost" || host.ends_with(".local") || host == "::1" {
        return true;
    }
    if let Some(o) = ipv4_octets(&host) {
        return o[0] == 10
            || o[0] == 127
            || (o[0] == 172 && (16..=31).contains(&o[1]))
            || (o[0] == 192 && o[1] == 168)
            || (o[0] == 169 && o[1] == 254)
            || (o[0] == 100 && (64..=127).contains(&o[1]))
            || o[0] == 0;
    }
    host.starts_with("fe8")
        || host.starts_with("fe9")
        || host.starts_with("fea")
        || host.starts_with("feb")
        || host.starts_with("fc")
        || host.starts_with("fd")
}

/// Split an origin into (scheme, host) when it is a bare origin (TS URL checks, subset):
/// no credentials, query or fragment, pathname `/` or empty, host non-empty.
fn parse_bare_origin(value: &str) -> Option<(String, String)> {
    let (scheme, rest) = value.split_once("://")?;
    if rest.contains(['?', '#', '@']) || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let authority = match rest.split_once('/') {
        Some((auth, "")) => auth,
        Some(_) => return None,
        None => rest,
    };
    if authority.is_empty() {
        return None;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next()?.to_string()
    } else {
        authority.split(':').next()?.to_string()
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme.to_lowercase(), host))
}

/// TS `botSecretOriginSchema` predicate.
pub fn bot_secret_origin_ok(value: &str, allow_private_http_origin: bool) -> bool {
    if value.chars().count() > 2048 {
        return false;
    }
    let Some((scheme, host)) = parse_bare_origin(value) else {
        return false;
    };
    if is_cloud_metadata_host(&host) {
        return false;
    }
    if scheme == "https" {
        return true;
    }
    allow_private_http_origin && scheme == "http" && is_private_network_host(&host)
}

pub const BOT_SECRET_ORIGIN_MISSING_MESSAGE: &str =
    "Missing. Add the site's address, such as https://www.example.com";

/// TS `validate` schema fn for `BotSecretDestination` (strict HTTPS origins).
pub fn validate_bot_secret_destination_schema(
    dest: &BotSecretDestination,
) -> Result<(), ValidationError> {
    validate_destination(dest, false).map_err(|_| ValidationError::new("bot_secret_destination"))
}

/// TS `botSecretDestinationSchema` superRefine, with the server's private-HTTP choice.
pub fn validate_destination(
    dest: &BotSecretDestination,
    allow_private_http_origin: bool,
) -> Result<(), String> {
    if is_siteless_auth(&dest.auth) {
        if !dest.origin.is_empty() {
            return Err(format!(
                "A {} has no site; leave origin empty",
                if dest.auth.type_str() == "command" {
                    "command variable"
                } else {
                    dest.auth.type_str()
                }
            ));
        }
        if dest.auth.type_str() == "command"
            && let Some(issue) = command_variable_name_issue(&dest.name) {
                return Err(issue);
            }
        return Ok(());
    }
    if dest.origin.is_empty() {
        return Err(BOT_SECRET_ORIGIN_MISSING_MESSAGE.to_string());
    }
    if !bot_secret_origin_ok(&dest.origin, allow_private_http_origin) {
        return Err(
            "Expected an HTTPS origin without a path, credentials, query, or fragment".to_string(),
        );
    }
    if dest.auth.type_str() == "login" {
        let scheme_ok = dest
            .origin
            .split_once("://")
            .map(|(s, _)| s.eq_ignore_ascii_case("https"))
            .unwrap_or(false);
        if !scheme_ok {
            return Err("Website logins require an HTTPS origin".to_string());
        }
    }
    Ok(())
}

/// TS `BotSecretDestination` (origin defaults to "").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_bot_secret_destination_schema"))]
pub struct BotSecretDestination {
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: String,
    /// Empty for a command variable, card or contact, which have no site.
    #[serde(default)]
    #[validate(length(max = 2048))]
    pub origin: String,
    pub auth: BotSecretAuth,
}

/// validator schema fn for `OneTimeCodeTarget` (HTTPS origin only).
pub fn validate_one_time_code_target_schema(t: &OneTimeCodeTarget) -> Result<(), ValidationError> {
    if bot_secret_origin_ok(&t.origin, false) {
        Ok(())
    } else {
        Err(ValidationError::new("one_time_code_origin"))
    }
}

/// The one page a texted or emailed code may be typed into: HTTPS only, never saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_one_time_code_target_schema"))]
pub struct OneTimeCodeTarget {
    #[validate(length(max = 2048))]
    pub origin: String,
}

pub const ONE_TIME_CODE_MIN_LENGTH: usize = 4;
pub const ONE_TIME_CODE_MAX_LENGTH: usize = 12;

/// TS `normalizeOneTimeCode`: spaces dropped, dash groups of alphanumerics.
pub fn normalize_one_time_code(answer: &str) -> Option<String> {
    let code: String = answer.chars().filter(|c| !c.is_whitespace()).collect();
    let alnum_count = code.chars().filter(|c| *c != '-').count();
    let groups_ok = !code.starts_with('-')
        && !code.ends_with('-')
        && !code.contains("--")
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if code.chars().count() <= ONE_TIME_CODE_MAX_LENGTH
        && alnum_count >= ONE_TIME_CODE_MIN_LENGTH
        && groups_ok
    {
        Some(code)
    } else {
        None
    }
}

pub const LOGIN_FIELD_LIMIT: usize = 8;
pub const BOT_SECRET_VALUE_MAX_LENGTH: usize = 16_384;

/// validator custom fn for `LoginFieldLabel` (trimmed, 1..64).
pub fn validate_login_field_label(value: &str) -> Result<(), ValidationError> {
    let t = value.trim();
    if !t.is_empty() && t.chars().count() <= 64 {
        Ok(())
    } else {
        Err(ValidationError::new("login_field_label"))
    }
}

/// What a login asks for when no field labels are given.
pub const DEFAULT_LOGIN_FIELD_LABELS: [&str; 2] = ["Username", "Password"];

/// TS `LoginFieldInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct LoginFieldInput {
    #[validate(custom(function = "validate_login_field_label"))]
    pub label: String,
    #[validate(length(max = 4096))]
    pub value: String,
    pub hidden: bool,
}

/// TS `LoginField` (transformed input: visible values trimmed, value required).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginField {
    pub label: String,
    pub value: String,
    pub hidden: bool,
}

/// TS `LoginField` transform + refine as a function.
pub fn login_field_from_input(input: &LoginFieldInput) -> Result<LoginField, ValidationError> {
    validate_login_field_label(&input.label)?;
    let value = if input.hidden {
        input.value.clone()
    } else {
        input.value.trim().to_string()
    };
    if value.is_empty() {
        return Err(ValidationError::new("Enter a value"));
    }
    Ok(LoginField {
        label: input.label.clone(),
        value,
        hidden: input.hidden,
    })
}

/// TS `sameLoginFieldLabel`.
pub fn same_login_field_label(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

/// TS `uniqueLabels`.
pub fn unique_labels(labels: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    labels.iter().all(|l| seen.insert(l.trim().to_lowercase()))
}

/// validator custom fn for TS `LoginFieldLabels` (1..8, unique labels).
pub fn validate_login_field_labels(labels: &[String]) -> Result<(), ValidationError> {
    if labels.is_empty() || labels.len() > LOGIN_FIELD_LIMIT {
        return Err(ValidationError::new("login_field_labels_length"));
    }
    for label in labels {
        validate_login_field_label(label)?;
    }
    if unique_labels(labels) {
        Ok(())
    } else {
        Err(ValidationError::new("Give each field a different label"))
    }
}

pub const AUTHENTICATOR_KEY_UNREADABLE: &str = "This authenticator key can't be read.";
const AUTHENTICATOR_KEY_MAX_LENGTH: usize = 1024;

/// TS `AuthenticatorKey.algorithm` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthenticatorAlgorithm {
    Sha1,
    Sha256,
    Sha512,
}

/// An authenticator key as people paste it (TS `AuthenticatorKey` type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorKey {
    pub secret: String,
    pub algorithm: AuthenticatorAlgorithm,
    pub digits: i64,
    pub period: i64,
}

/// TS `authenticatorKey`: base32 secret, or an `otpauth://totp` link.
pub fn authenticator_key(text: &str) -> Option<AuthenticatorKey> {
    if text.trim().chars().count() > AUTHENTICATOR_KEY_MAX_LENGTH {
        return None;
    }
    let trimmed = text.trim();
    let mut secret = text.to_string();
    let mut key = AuthenticatorKey {
        secret: String::new(),
        algorithm: AuthenticatorAlgorithm::Sha1,
        digits: 6,
        period: 30,
    };
    if trimmed.to_lowercase().starts_with("otpauth:") {
        let after = trimmed.split_once("://")?.1;
        let host = after.split(['/', '?']).next()?;
        if !host.eq_ignore_ascii_case("totp") {
            return None;
        }
        let query = after.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params: Vec<(String, String)> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.to_lowercase(), v.to_string()))
            .collect();
        let get = |k: &str| {
            params
                .iter()
                .find(|(pk, _)| pk == k)
                .map(|(_, v)| v.as_str())
        };
        secret = get("secret").unwrap_or("").to_string();
        key.algorithm = match get("algorithm").unwrap_or("SHA1").to_lowercase().as_str() {
            "sha1" => AuthenticatorAlgorithm::Sha1,
            "sha256" => AuthenticatorAlgorithm::Sha256,
            "sha512" => AuthenticatorAlgorithm::Sha512,
            _ => return None,
        };
        key.digits = get("digits").and_then(|d| d.parse().ok()).unwrap_or(6);
        key.period = get("period").and_then(|p| p.parse().ok()).unwrap_or(30);
        if ![6, 8].contains(&key.digits) || ![30, 60].contains(&key.period) {
            return None;
        }
    }
    let cleaned: String = secret
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_uppercase();
    let padding = cleaned.chars().rev().take_while(|c| *c == '=').count();
    let core = &cleaned[..cleaned.len() - padding];
    let remainder = core.len() % 8;
    if [1, 3, 6].contains(&remainder) || (padding > 0 && padding != (8 - remainder) % 8) {
        return None;
    }
    let valid = (16..=256).contains(&core.len())
        && core
            .chars()
            .all(|c| c.is_ascii_uppercase() && c != '0' && c != '1' || ('2'..='7').contains(&c));
    if valid {
        key.secret = core.to_string();
        Some(key)
    } else {
        None
    }
}

/// validator schema fn for TS `LoginSecretValue` refines.
pub fn validate_login_secret_value_schema(login: &LoginSecretValue) -> Result<(), ValidationError> {
    let labels: Vec<String> = login.fields.iter().map(|f| f.label.clone()).collect();
    if !unique_labels(&labels) {
        return Err(ValidationError::new("Give each field a different label"));
    }
    if let Some(otp) = &login.otp {
        let t = otp.trim();
        if t.chars().count() > AUTHENTICATOR_KEY_MAX_LENGTH
            || (!t.is_empty() && authenticator_key(t).is_none())
        {
            return Err(ValidationError::new("Invalid authenticator key"));
        }
    }
    let json = serde_json::to_string(login).map_err(|_| ValidationError::new("login_json"))?;
    if json.len() > BOT_SECRET_VALUE_MAX_LENGTH {
        return Err(ValidationError::new("This login is too long"));
    }
    Ok(())
}

/// TS `LoginSecretValue`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_login_secret_value_schema"))]
#[derive(Default)]
pub struct LoginSecretValue {
    #[validate(length(min = 1, max = 8))]
    pub fields: Vec<LoginField>,
    /// The authenticator key, opt-in; never typed itself, only the code it makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otp: Option<String>,
}


/// TS `encodeLoginSecret` (assumes a valid value, as TS `parse`d it).
pub fn encode_login_secret(value: &LoginSecretValue) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// TS `decodeLoginSecret`: external reference -> empty fields; legacy pair -> fields.
pub fn decode_login_secret(plaintext: &str) -> Result<LoginSecretValue, String> {
    let parsed: serde_json::Value = serde_json::from_str(plaintext).map_err(|e| e.to_string())?;
    if crate::bots_credentials::is_external_login_value(&parsed) {
        return Ok(LoginSecretValue::default());
    }
    if let (Some(u), Some(p)) = (
        parsed.get("username").and_then(|v| v.as_str()),
        parsed.get("password").and_then(|v| v.as_str()),
    )
        && !u.is_empty() && u.chars().count() <= 512 && !p.is_empty() && p.chars().count() <= 4096 {
            return Ok(LoginSecretValue {
                fields: vec![
                    LoginField {
                        label: DEFAULT_LOGIN_FIELD_LABELS[0].into(),
                        value: u.into(),
                        hidden: false,
                    },
                    LoginField {
                        label: DEFAULT_LOGIN_FIELD_LABELS[1].into(),
                        value: p.into(),
                        hidden: true,
                    },
                ],
                otp: None,
            });
        }
    let value: LoginSecretValue = serde_json::from_value(parsed).map_err(|e| e.to_string())?;
    value.validate().map_err(|e| e.to_string())?;
    Ok(value)
}

/// TS `loginCardFields`: the empty fields a login card starts with.
pub fn login_card_fields(requested: Option<&[String]>) -> Vec<LoginFieldInput> {
    match requested {
        None => DEFAULT_LOGIN_FIELD_LABELS
            .iter()
            .enumerate()
            .map(|(i, label)| LoginFieldInput {
                label: label.to_string(),
                value: String::new(),
                hidden: i > 0,
            })
            .collect(),
        Some(labels) => labels
            .iter()
            .map(|label| LoginFieldInput {
                label: label.clone(),
                value: String::new(),
                hidden: !crate::bots_login_labels::is_identifier_label(label),
            })
            .collect(),
    }
}

/// TS `loginAnswerValue`: the login a card's answer saves, fields in order or None.
pub fn login_answer_value(
    requested: Option<&[String]>,
    answer: &str,
    username: Option<&str>,
    fields: Option<&[LoginFieldInput]>,
) -> Option<LoginSecretValue> {
    let defaults: Vec<String> = DEFAULT_LOGIN_FIELD_LABELS
        .iter()
        .map(|s| s.to_string())
        .collect();
    let labels: &[String] = requested.unwrap_or(&defaults);
    let legacy: Vec<LoginFieldInput>;
    let effective: &[LoginFieldInput] = match fields {
        Some(f) => f,
        None => {
            let u = username?;
            legacy = vec![
                LoginFieldInput {
                    label: DEFAULT_LOGIN_FIELD_LABELS[0].into(),
                    value: u.into(),
                    hidden: false,
                },
                LoginFieldInput {
                    label: DEFAULT_LOGIN_FIELD_LABELS[1].into(),
                    value: answer.into(),
                    hidden: true,
                },
            ];
            &legacy
        }
    };
    if fields.is_some() && (!answer.is_empty() || username.is_some()) {
        return None;
    }
    if effective.len() != labels.len()
        || effective
            .iter()
            .zip(labels.iter())
            .any(|(f, l)| f.label.trim() != l.as_str())
    {
        return None;
    }
    let converted: Option<Vec<LoginField>> = effective
        .iter()
        .map(|f| login_field_from_input(f).ok())
        .collect();
    let value = LoginSecretValue {
        fields: converted?,
        otp: None,
    };
    value.validate().ok()?;
    Some(value)
}

pub const GENERATED_SECRET_SYMBOLS: &str = "!@#$%^&*-_=+?";

fn default_len_20() -> i64 {
    20
}
fn default_true() -> bool {
    true
}

/// validator custom fn: printable ASCII punctuation only, 1..32 (TS `allowedSymbols`).
pub fn validate_allowed_symbols(value: &str) -> Result<(), ValidationError> {
    let ok = !value.is_empty()
        && value.chars().count() <= 32
        && value.chars().all(|c| c.is_ascii_punctuation());
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("Use only punctuation characters"))
    }
}

/// validator schema fn for `GeneratedSecretRules` (at least one character kind).
pub fn validate_generated_secret_rules_schema(
    r: &GeneratedSecretRules,
) -> Result<(), ValidationError> {
    if r.lowercase || r.uppercase || r.digits || r.symbols {
        Ok(())
    } else {
        Err(ValidationError::new("Allow at least one kind of character"))
    }
}

/// TS `GeneratedSecretRules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_generated_secret_rules_schema"))]
pub struct GeneratedSecretRules {
    #[serde(default = "default_len_20")]
    #[validate(range(min = 8, max = 128))]
    pub length: i64,
    #[serde(default = "default_true")]
    pub lowercase: bool,
    #[serde(default = "default_true")]
    pub uppercase: bool,
    #[serde(default = "default_true")]
    pub digits: bool,
    #[serde(default = "default_true")]
    pub symbols: bool,
    /// Printable ASCII punctuation only, for sites that accept just a few symbols.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_allowed_symbols"))]
    pub allowed_symbols: Option<String>,
}

impl Default for GeneratedSecretRules {
    fn default() -> Self {
        GeneratedSecretRules {
            length: 20,
            lowercase: true,
            uppercase: true,
            digits: true,
            symbols: true,
            allowed_symbols: None,
        }
    }
}

/// TS `GenerateSecretInput.type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerateSecretType {
    Login,
    Command,
}

/// The command variable a generated login's password is also saved as.
pub fn login_command_name(login_name: &str) -> String {
    format!("{login_name}-password")
}

/// validator schema fn for TS `GenerateSecretInput` superRefine.
pub fn validate_generate_secret_input_schema(
    input: &GenerateSecretInput,
) -> Result<(), ValidationError> {
    let err = |code: &'static str| ValidationError::new(code);
    match input.type_ {
        GenerateSecretType::Command => {
            if input.command.is_some() {
                return Err(err("command_only_login"));
            }
            if input.origin.is_some() || input.username.is_some() {
                return Err(err("command_has_no_site_or_username"));
            }
            Ok(())
        }
        GenerateSecretType::Login => {
            if input.origin.is_none() {
                return Err(err("login_needs_site"));
            }
            if input.username.is_none() {
                return Err(err("login_needs_username"));
            }
            if input.command == Some(true) && !is_bot_secret_name(&login_command_name(&input.name))
            {
                return Err(err("login_command_name_too_long"));
            }
            Ok(())
        }
    }
}

/// TS `GenerateSecretInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_generate_secret_input_schema"))]
pub struct GenerateSecretInput {
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: String,
    #[serde(rename = "type")]
    pub type_: GenerateSecretType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 2048))]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 512))]
    pub username: Option<String>,
    /// A login's password also saved as the command variable `<name>-password`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<GeneratedSecretRules>,
}

/// TS `requireSite` for destination inputs (structural; server enforces origin rules).
pub fn destination_requires_site(auth: &BotSecretAuth, origin: &str) -> bool {
    !is_siteless_auth(auth) && origin.is_empty()
}

/// validator schema fn: `BotSecretDestinationInput` requires a site unless siteless.
pub fn validate_destination_input_schema(
    d: &BotSecretDestinationInput,
) -> Result<(), ValidationError> {
    if destination_requires_site(&d.auth, &d.origin) {
        Err(ValidationError::new("A site is required"))
    } else {
        Ok(())
    }
}

/// TS `BotSecretDestinationInput` (owner-facing, structural only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_destination_input_schema"))]
pub struct BotSecretDestinationInput {
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: String,
    /// Omitted or empty for a command variable, card or contact, which have no site.
    #[serde(default)]
    #[validate(length(max = 2048))]
    pub origin: String,
    pub auth: BotSecretAuth,
}

/// validator schema fn: `VaultPutInput.destination` requires a site unless siteless.
pub fn validate_vault_destination_input_schema(
    d: &VaultDestinationInput,
) -> Result<(), ValidationError> {
    if destination_requires_site(&d.auth, &d.origin) {
        Err(ValidationError::new("A site is required"))
    } else {
        Ok(())
    }
}

/// TS `VaultPutInput.destination` (name optional: new items are named from their title).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_vault_destination_input_schema"))]
pub struct VaultDestinationInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: Option<String>,
    #[serde(default)]
    #[validate(length(max = 2048))]
    pub origin: String,
    pub auth: BotSecretAuth,
}

/// TS `BotSecretPutInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotSecretPutInput {
    pub bot_id: String,
    pub destination: BotSecretDestinationInput,
    #[validate(length(min = 1, max = 16384))]
    pub value: String,
}

/// validator custom fn for optional vault title (trimmed max 80; TS `VaultItemTitle`).
pub fn validate_vault_title(value: &str) -> Result<(), ValidationError> {
    if value.trim().chars().count() <= 80 {
        Ok(())
    } else {
        Err(ValidationError::new("vault_title"))
    }
}

/// validator custom fn for optional vault note (trimmed max 200; TS `VaultItemNote`).
pub fn validate_vault_note(value: &str) -> Result<(), ValidationError> {
    if value.trim().chars().count() <= 200 {
        Ok(())
    } else {
        Err(ValidationError::new("vault_note"))
    }
}

pub const VAULT_ALSO_ON_LIMIT: usize = 10;
/// The most items one vault holds.
pub const VAULT_ITEM_LIMIT: usize = 1_000;
pub const VAULT_ITEM_TITLE_MAX_LENGTH: usize = 80;
pub const VAULT_ITEM_NOTE_MAX_LENGTH: usize = 200;
pub const VAULT_BOT_IDS_MAX: usize = 1000;

/// TS `VaultPolicy` ("ask" is for a website login: each signing-in call asks first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum VaultPolicy {
    #[default]
    Allow,
    Off,
    Ask,
}


/// TS `VaultPutInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct VaultPutInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    pub destination: VaultDestinationInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(min = 1, max = 16384))]
    pub value: Option<String>,
    /// What people call a vault item, such as "Home" or "Work card".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_vault_title"))]
    pub title: Option<String>,
    /// When the bot should use an item, such as "For travel".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(custom(function = "validate_vault_note"))]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<VaultPolicy>,
    /// `botIds` limits the item to those bots; `allBots` true lets every bot use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_bots: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 1000))]
    pub bot_ids: Option<Vec<String>>,
    /// For an account item: the bots are chosen across every Space using the account vault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_space: Option<bool>,
    /// A login's other sites; left as they are when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 10))]
    pub also_on: Option<Vec<String>>,
}

/// TS `VaultRevealInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct VaultRevealInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    #[validate(custom(function = "validate_stored_bot_secret_name"))]
    pub name: String,
}

/// TS `VaultListInput`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultListInput {
    #[serde(flatten)]
    pub scope: SettingsScopeInput,
    /// Account items' bots as every Space that uses the account vault sees them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_space: Option<bool>,
}

/// A bot an account item can be limited to, in one of the Spaces using the account vault.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultBot {
    pub id: String,
    pub name: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_set: Option<BotAvatarSet>,
    pub space_id: String,
    pub space_name: String,
    pub archived: bool,
}

/// validator schema fn for `ContactSecretValue` (at least one field filled).
pub fn validate_contact_secret_schema(c: &ContactFields) -> Result<(), ValidationError> {
    if contact_has_any_value(c) {
        Ok(())
    } else {
        Err(ValidationError::new("Fill in at least one field"))
    }
}

/// TS `ContactFields`. Empty-after-trim values count as absent (TS transform).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct ContactFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub line1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub line2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 20))]
    pub postal_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100))]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 40))]
    pub phone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 254))]
    pub email: Option<String>,
}

/// TS `CONTACT_FIELDS` field names in order.
pub const CONTACT_FIELDS: [&str; 9] = [
    "name",
    "line1",
    "line2",
    "city",
    "region",
    "postalCode",
    "country",
    "phone",
    "email",
];

/// Whether a contact holds at least one non-empty field (TS `ContactSecretValue`).
pub fn contact_has_any_value(c: &ContactFields) -> bool {
    [
        &c.name,
        &c.line1,
        &c.line2,
        &c.city,
        &c.region,
        &c.postal_code,
        &c.country,
        &c.phone,
        &c.email,
    ]
    .iter()
    .any(|o| matches!(o, Some(s) if !s.trim().is_empty()))
}

/// TS `ContactSecretValue` (strict fields plus the at-least-one refine).
pub type ContactSecretValue = ContactFields;

/// TS `luhnValid`.
pub fn luhn_valid(digits: &str) -> bool {
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let mut sum: i64 = 0;
    for (i, ch) in digits.chars().rev().enumerate() {
        let mut d = ch.to_digit(10).unwrap() as i64;
        if i % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    sum % 10 == 0
}

/// Card numbers as people type them, kept as digits only (None when invalid).
pub fn normalize_card_number(value: &str) -> Option<String> {
    let digits: String = value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if (12..=19).contains(&digits.len()) && luhn_valid(&digits) {
        Some(digits)
    } else {
        None
    }
}

/// validator schema fn for `CardSecretValue` (number Luhn, cvc shape, billing name).
pub fn validate_card_secret_schema(c: &CardSecretValue) -> Result<(), ValidationError> {
    let err = |s: &'static str| ValidationError::new(s);
    if normalize_card_number(&c.number).is_none() {
        return Err(err("Check the card number"));
    }
    if let Some(cvc) = &c.cvc {
        let t = cvc.trim();
        if !t.is_empty()
            && !(t.len() == 3 || t.len() == 4)
            && !t.chars().all(|ch| ch.is_ascii_digit())
        {
            return Err(err("Check the security code"));
        }
        if !t.is_empty() && !t.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(err("Check the security code"));
        }
    }
    if let Some(billing) = &c.billing {
        validate_bot_secret_name(billing)?;
    }
    Ok(())
}

/// TS `CardSecretValue` (strict object; `number` is stored digits-only by `encode_card_secret`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_card_secret_schema"))]
pub struct CardSecretValue {
    pub number: String,
    #[validate(range(min = 1, max = 12))]
    pub exp_month: i64,
    #[validate(range(min = 2000, max = 2100))]
    pub exp_year: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cvc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 200))]
    pub name: Option<String>,
    /// The name of a saved contact whose address bills this card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
}

const CARD_BRANDS: [(&str, &str); 7] = [
    ("4", "Visa"),
    (
        "51|52|53|54|55|2221|2222|2223|2224|2225|2226|2227|2228|2229|223|224|225|226|227|228|229|23|24|25|26|270|271|2720",
        "Mastercard",
    ),
    ("34|37", "Amex"),
    ("6011|65|644|645|646|647|648|649|622", "Discover"),
    ("300|301|302|303|304|305|36|38", "Diners Club"),
    ("352|353|354|355|356|357|358|359|35", "JCB"),
    ("62", "UnionPay"),
];

/// The card network a number belongs to, by its first digits; "Card" when unknown.
pub fn card_brand(number: &str) -> String {
    let digits: String = number.chars().filter(|c| c.is_ascii_digit()).collect();
    for (prefixes, brand) in CARD_BRANDS {
        if prefixes.split('|').any(|p| digits.starts_with(p)) {
            return brand.to_string();
        }
    }
    "Card".to_string()
}

/// What anyone who may see the item sees of a card: never the number or security code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardSummary {
    pub brand: String,
    pub last4: String,
    pub exp_month: i64,
    pub exp_year: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The saved contact whose address bills this card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
}

/// TS `cardSummary`.
pub fn card_summary(card: &CardSecretValue) -> CardSummary {
    let digits: String = card.number.chars().filter(|c| c.is_ascii_digit()).collect();
    CardSummary {
        brand: card_brand(&digits),
        last4: digits
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect(),
        exp_month: card.exp_month,
        exp_year: card.exp_year,
        name: card.name.clone(),
        billing: card.billing.clone(),
    }
}

/// Whether a card is past its expiry: good through the last day of its month (UTC).
pub fn card_expired(exp_month: i64, exp_year: i64, now_year: i64, now_month: i64) -> bool {
    exp_year < now_year || (exp_year == now_year && exp_month < now_month)
}

/// MM/YY, as checkouts and card faces show an expiry.
pub fn card_expiry(exp_month: i64, exp_year: i64) -> String {
    format!("{exp_month:02}/{:02}", exp_year.rem_euclid(100))
}

/// "Visa ·· 4242", what a card is called when its owner gave it no title.
pub fn card_title(brand: &str, last4: &str) -> String {
    format!("{brand} ·· {last4}")
}

/// TS `encodeCardSecret` (number normalized to digits).
pub fn encode_card_secret(value: &CardSecretValue) -> String {
    let mut v = value.clone();
    if let Some(d) = normalize_card_number(&v.number) {
        v.number = d;
    }
    v.cvc = v.cvc.clone().and_then(|c| {
        let t = c.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    });
    serde_json::to_string(&v).unwrap_or_default()
}

/// TS `decodeCardSecret`.
pub fn decode_card_secret(plaintext: &str) -> Result<CardSecretValue, String> {
    let v: CardSecretValue = serde_json::from_str(plaintext).map_err(|e| e.to_string())?;
    v.validate().map_err(|e| e.to_string())?;
    Ok(v)
}

/// TS `encodeContactSecret`.
pub fn encode_contact_secret(value: &ContactFields) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// TS `decodeContactSecret`.
pub fn decode_contact_secret(plaintext: &str) -> Result<ContactFields, String> {
    let v: ContactFields = serde_json::from_str(plaintext).map_err(|e| e.to_string())?;
    v.validate().map_err(|e| e.to_string())?;
    validate_contact_secret_schema(&v).map_err(|e| e.to_string())?;
    Ok(v)
}

/// TS `parseCardExpiry`: "08/28", "8/2028", "0828" -> (month, four-digit year).
pub fn parse_card_expiry(text: &str) -> Option<(i64, i64)> {
    let t = text.trim();
    let bytes: Vec<char> = t.chars().collect();
    let mut i = 0;
    let read_digits = |bytes: &[char], i: &mut usize, max: usize| -> Option<String> {
        let start = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() && *i - start < max {
            *i += 1;
        }
        if *i > start {
            Some(bytes[start..*i].iter().collect())
        } else {
            None
        }
    };
    let month_s = read_digits(&bytes, &mut i, 2)?;
    while i < bytes.len() && (bytes[i].is_whitespace() || matches!(bytes[i], '/' | '-' | '.')) {
        i += 1;
    }
    let year_s = read_digits(&bytes, &mut i, 4)?;
    if i != bytes.len() || !(year_s.len() == 2 || year_s.len() == 4) {
        return None;
    }
    let exp_month: i64 = month_s.parse().ok()?;
    let raw_year: i64 = year_s.parse().ok()?;
    if !(1..=12).contains(&exp_month) {
        return None;
    }
    Some((
        exp_month,
        if raw_year < 100 {
            2000 + raw_year
        } else {
            raw_year
        },
    ))
}

/// TS `VaultRevealed` union (login fields, a card, or the raw value).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VaultRevealed {
    Fields {
        fields: Vec<LoginFieldInput>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        otp: Option<String>,
    },
    Card {
        card: CardSecretValue,
    },
    Value {
        value: String,
    },
}

pub const VAULT_ACTIVITY_LIMIT: usize = 20;

/// `VaultUse.chat` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultUseChat {
    pub title: String,
}

/// TS `VaultUse` (strict object).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct VaultUse {
    pub at: String,
    #[validate(length(max = 200))]
    pub bot_name: String,
    #[serde(default)]
    #[validate(length(max = 2048))]
    pub site: Option<String>,
    pub chat: Option<VaultUseChat>,
}

/// What the owner can see about a saved credential (never the protected value).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultPreview {
    /// A login's first visible field, usually the username or email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// A login with an authenticator key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otp: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<CardSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<ContactFields>,
}

fn default_empty() -> String {
    String::new()
}

/// TS `BotSecretMetadata` (`auth` nullable so one unreadable stored row cannot
/// fail the whole list call; `title`/`note` default to "").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct BotSecretMetadata {
    #[validate(custom(function = "validate_stored_bot_secret_name"))]
    pub name: String,
    pub origin: String,
    pub auth: Option<BotSecretAuth>,
    #[serde(default = "default_empty")]
    pub title: String,
    #[serde(default = "default_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<VaultPreview>,
    /// Missing from an older server, which means "allow".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<VaultPolicy>,
    /// Both missing from an older server, which lets every bot use every item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_bots: Option<bool>,
    /// The bots chosen in this Space while `allBots` is false; none otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_ids: Option<Vec<String>>,
    /// Missing from an older server, which fills a login only on its own site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also_on: Option<Vec<String>>,
    pub created_at: String,
    pub updated_at: String,
}

/// Fixed text so apps can show it translated (TS `BLOCKED_ITEM_ANSWER`).
pub const BLOCKED_ITEM_ANSWER: &str =
    "This item is blocked for bots. Allow it in the Vault, or dismiss the request.";
/// As `BLOCKED_ITEM_ANSWER`, for an item limited to other bots.
pub const UNCHOSEN_ITEM_ANSWER: &str =
    "This bot can't use this item. Change it in the Vault, or dismiss the request.";
/// For an answer whose new item doesn't fit in a full vault.
pub const FULL_VAULT_ANSWER: &str = "Credential limit reached";

/// TS `SecretHttpRequest.method` (default GET).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
#[derive(Default)]
pub enum SecretHttpMethod {
    #[default]
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
}


/// TS `SecretHttpRequest.contentType` (default application/json).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[derive(Default)]
pub enum SecretHttpContentType {
    #[serde(rename = "application/json")]
    #[default]
    Json,
    #[serde(rename = "application/x-www-form-urlencoded")]
    FormUrlEncoded,
    #[serde(rename = "text/plain")]
    TextPlain,
}


/// validator schema fn for `SecretHttpRequest` (GET/HEAD cannot have a body).
pub fn validate_secret_http_request_schema(r: &SecretHttpRequest) -> Result<(), ValidationError> {
    if r.body.is_some() && matches!(r.method, SecretHttpMethod::Get | SecretHttpMethod::Head) {
        Err(ValidationError::new("This method cannot have a body"))
    } else {
        Ok(())
    }
}

/// TS `SecretHttpRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
#[validate(schema(function = "validate_secret_http_request_schema"))]
pub struct SecretHttpRequest {
    #[validate(custom(function = "validate_bot_secret_name"))]
    pub name: String,
    #[validate(length(max = 8192))]
    pub url: String,
    #[serde(default)]
    pub method: SecretHttpMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[validate(length(max = 100000))]
    pub body: Option<String>,
    #[serde(default)]
    pub content_type: SecretHttpContentType,
}

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn destination_rules() {
        let ok = BotSecretDestination {
            name: "router".into(),
            origin: "https://example.com".into(),
            auth: BotSecretAuth::Bearer,
        };
        assert!(ok.validate().is_ok());
        let mut siteless_bad = ok.clone();
        siteless_bad.auth = BotSecretAuth::Command;
        assert!(siteless_bad.validate().is_err());
        let mut command_ok = ok;
        command_ok.auth = BotSecretAuth::Command;
        command_ok.origin = String::new();
        command_ok.name = "my-key".into();
        assert!(command_ok.validate().is_ok());
        assert!(bot_secret_origin_ok("http://192.168.1.20:8080", true));
        assert!(!bot_secret_origin_ok("http://192.168.1.20:8080", false));
        assert!(!bot_secret_origin_ok("https://example.com/path", true));
        assert!(!bot_secret_origin_ok("https://user@example.com", true));
        assert!(!bot_secret_origin_ok("https://169.254.169.254", true));
        assert!(command_variable_problem("PATH") == Some(CommandVariableProblem::Reserved));
        assert!(command_variable_problem("LD_PRELOAD") == Some(CommandVariableProblem::Reserved));
        assert!(command_variable_problem("MY_KEY").is_none());
    }

    #[test]
    fn card_and_authenticator_rules() {
        assert!(luhn_valid("4242424242424242"));
        assert!(!luhn_valid("4242424242424241"));
        assert_eq!(card_brand("4242"), "Visa");
        assert_eq!(card_brand("5555"), "Mastercard");
        assert_eq!(parse_card_expiry("08/28"), Some((8, 2028)));
        assert_eq!(parse_card_expiry("0828"), Some((8, 2028)));
        assert!(authenticator_key("JBSWY3DPEHPK3PXP").is_some());
        assert!(authenticator_key("not-a-key!!").is_none());
        let legacy = decode_login_secret(r#"{"username":"u","password":"p"}"#).unwrap();
        assert_eq!(legacy.fields.len(), 2);
        assert_eq!(
            normalize_one_time_code("123 456"),
            Some("123456".to_string())
        );
    }
}
