//! Slack workspace installation exchange (MSG-2): the
//! authorize address `start` hands the browser and the
//! code exchange `complete` makes.
//! TS source: `packages/adapters/src/providers/messaging/
//! slack/slack-install-provider.ts`.

use sha2::{Digest, Sha256};

/// Slack OAuth endpoints (overridable for tests).
pub const SLACK_AUTHORIZE_URL: &str = "https://slack.com/oauth/v2/authorize";
pub const SLACK_TOKEN_URL: &str = "https://slack.com/api/oauth.v2.access";
const EXCHANGE_TIMEOUT_SECS: u64 = 15;
const MAX_EXCHANGE_BODY_BYTES: usize = 64 * 1024;

/// The Slack app registration the exchange runs under.
#[derive(Clone, Debug)]
pub struct SlackInstallConfig {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub authorize_base: String,
    pub token_base: String,
}

impl SlackInstallConfig {
    pub fn new(client_id: String, client_secret: String) -> Self {
        Self {
            client_id,
            client_secret,
            redirect_uri: String::new(),
            authorize_base: SLACK_AUTHORIZE_URL.to_owned(),
            token_base: SLACK_TOKEN_URL.to_owned(),
        }
    }
}

/// What a finished exchange installed (TS `Installed`):
/// the bot token, the team, and the installing user when
/// Slack names one.
#[derive(Clone, Debug, PartialEq)]
pub struct InstalledWorkspace {
    pub bot_token: String,
    pub team_id: String,
    pub team_name: String,
    pub user_id: Option<String>,
}

/// The exchange's two failure classes: the provider
/// refused the code (bad or already-used code, enterprise
/// installs), or the exchange itself faulted.
#[derive(Clone, Debug, PartialEq)]
pub enum ExchangeError {
    Refused,
    Fault(String),
}

/// How a session id is stored (I5): the SHA-256 hex of
/// the state that travels to Slack, so the stored id is
/// never itself a usable state.
pub fn install_state_digest(state: &str) -> String {
    let digest = Sha256::digest(state.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The scopes the install asks for (TS `SCOPES`).
const SCOPES: &[&str] = &[
    "app_mentions:read",
    "chat:write",
    "channels:read",
    "channels:history",
    "groups:read",
    "groups:history",
    "im:read",
    "im:write",
    "im:history",
    "mpim:read",
    "mpim:history",
    "users:read",
    "reactions:write",
    "files:read",
    "files:write",
];

/// Slack answers for a code the person can get again by
/// starting over (TS `SLACK_REFUSED_CODES`).
const REFUSED_CODES: [&str; 2] = ["invalid_code", "code_already_used"];

const FAULT_MESSAGE: &str = "Slack workspace authorization failed";

/// The Slack OAuth endpoints under one app registration.
pub struct SlackInstallClient {
    http: reqwest::Client,
    config: SlackInstallConfig,
}

impl SlackInstallClient {
    pub fn new(config: SlackInstallConfig) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(EXCHANGE_TIMEOUT_SECS))
            .build()
            .unwrap_or_default();
        Self { http, config }
    }

    /// The address the browser authorizes at (TS
    /// `authorizeUrl`): client id, the app scopes, the
    /// deployment's callback, and the session state.
    pub fn authorize_url(&self, state: &str) -> String {
        let mut url = reqwest::Url::parse(&self.config.authorize_base)
            .expect("authorize base is a valid URL by construction");
        url.query_pairs_mut()
            .append_pair("client_id", &self.config.client_id)
            .append_pair("scope", &SCOPES.join(","))
            .append_pair("redirect_uri", &self.config.redirect_uri)
            .append_pair("state", state);
        url.to_string()
    }

    /// Exchanges one authorization code (TS `exchange`):
    /// a refused code or enterprise install is `Refused`;
    /// transport failures, non-2xx answers, unreadable
    /// bodies, missing fields, and rotating tokens are
    /// `Fault` with TS's one fault message.
    pub async fn exchange(&self, code: &str) -> Result<InstalledWorkspace, ExchangeError> {
        if code.trim().is_empty() {
            return Err(ExchangeError::Refused);
        }
        let form = [
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", self.config.client_secret.as_str()),
            ("redirect_uri", self.config.redirect_uri.as_str()),
            ("code", code),
        ];
        // The workspace reqwest has no form feature; encode
        // the urlencoded body through a throwaway URL.
        let mut encoded = reqwest::Url::parse("http://install.invalid/?")
            .expect("static encoding base is a valid URL");
        {
            let mut pairs = encoded.query_pairs_mut();
            for (key, value) in form {
                pairs.append_pair(key, value);
            }
        }
        let body = encoded.query().unwrap_or_default().to_owned();
        let response = self
            .http
            .post(&self.config.token_base)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|error| ExchangeError::Fault(error.to_string()))?;
        let status_ok = response.status().is_success();
        let parsed: Option<serde_json::Value> = read_bounded(response)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let fault = || ExchangeError::Fault(FAULT_MESSAGE.to_owned());
        let flag = |name: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(name))
                .and_then(serde_json::Value::as_bool)
        };
        let text = |name: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(name))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
        };
        if status_ok
            && flag("ok") == Some(false)
            && text("error").is_some_and(|error| REFUSED_CODES.contains(&error))
        {
            return Err(ExchangeError::Refused);
        }
        // Org-wide installs need distinct lifecycle support.
        if status_ok && flag("ok") == Some(true) && flag("is_enterprise_install") == Some(true) {
            return Err(ExchangeError::Refused);
        }
        // Rotating tokens are an app setting this does not
        // support, so they are a fault too.
        let refresh_present = text("refresh_token").is_some();
        let team_id = parsed
            .as_ref()
            .and_then(|v| v.get("team"))
            .and_then(|team| team.get("id"))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty());
        if !status_ok || flag("ok") != Some(true) || refresh_present {
            return Err(fault());
        }
        let (Some(bot_token), Some(team_id)) = (text("access_token"), team_id) else {
            return Err(fault());
        };
        let team_name = parsed
            .as_ref()
            .and_then(|v| v.get("team"))
            .and_then(|team| team.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Slack")
            .to_owned();
        let user_id = parsed
            .as_ref()
            .and_then(|v| v.get("authed_user"))
            .and_then(|user| user.get("id"))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        Ok(InstalledWorkspace {
            bot_token: bot_token.to_owned(),
            team_id: team_id.to_owned(),
            team_name,
            user_id,
        })
    }
}

/// Reads at most the bounded body; more is a fault.
async fn read_bounded(mut response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.to_string())?
    {
        if body.len() + chunk.len() > MAX_EXCHANGE_BODY_BYTES {
            return Err("slack exchange response too large".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
