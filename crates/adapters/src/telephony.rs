//! TS source: ~/projects/rakazo/packages/adapters/src/phone-calls/telephony-provider.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/phone-calls/twilio-wire-format.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/telephony/twilio/twilio-telephony.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/telephony/twilio/configuration.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/telephony/emulator/telephony-emulator.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/telephony.ts
//! Sister template: ~/projects/nod-agents-rs/crates/nod-providers (webhook
//! verify shapes); TS spec wins on conflict.
//!
//! Twilio TelephonyProvider shapes (buyNumber/placeCall/hangUp/getCall/
//! inboundResponse/verifyWebhook), the G.711 media codec trait, the
//! in-memory emulator twin, and the production ban on the emulator.
//! Env names unchanged: TELEPHONY_PROVIDER, TELEPHONY_ACCOUNT_ID,
//! TELEPHONY_API_KEY, TELEPHONY_API_SECRET, TELEPHONY_WEBHOOK_SECRET,
//! TELEPHONY_MAX_NUMBERS, TELEPHONY_DAILY_CALLS, TELEPHONY_MAX_CALL_MINUTES,
//! TELEPHONY_SPACE_IDS, NODE_ENV.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Deployment caps (TS `telephonyLimits` defaults).
pub const DEFAULT_MAX_NUMBERS: u32 = 50;
pub const DEFAULT_DAILY_CALLS: u32 = 10;
pub const DEFAULT_MAX_CALL_MINUTES: u32 = 60;
pub const TELEPHONY_TIMEOUT_MS: u64 = 15_000;
pub const TELEPHONY_MAX_RESPONSE_BYTES: usize = 256 * 1024;
pub const TWILIO_API_BASE: &str = "https://api.twilio.com/2010-04-01/Accounts";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneCallStatus {
    Ringing,
    Answered,
    Completed,
    Busy,
    NoAnswer,
    Failed,
    Canceled,
}

impl PhoneCallStatus {
    pub fn is_ended(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Busy | Self::NoAnswer | Self::Failed | Self::Canceled
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneCallObservation {
    pub external_id: String,
    pub status: PhoneCallStatus,
    pub duration_seconds: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneStreamTarget {
    pub url: String,
    pub parameters: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacePhoneCallRequest {
    pub from: String,
    pub to: String,
    pub stream: PhoneStreamTarget,
    pub status_url: String,
    pub time_limit_seconds: u32,
    pub ring_seconds: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneMediaEvent {
    Start {
        stream_id: String,
        call_external_id: String,
        parameters: Vec<(String, String)>,
    },
    Audio {
        payload: String,
    },
    Keys {
        digits: String,
    },
    Stop,
}

/// G.711 μ-law media-socket codec (TS `PhoneMediaCodec`).
pub trait PhoneMediaCodec: Send + Sync {
    fn parse(&self, message: &str) -> Option<PhoneMediaEvent>;
    fn audio(&self, stream_id: &str, payload: &str) -> String;
    fn clear(&self, stream_id: &str) -> String;
    fn keys(&self, stream_id: &str, digits: &str) -> String;
}

/// Twilio Media Streams wire format (`twilio-wire-format.ts`).
#[derive(Clone, Copy, Debug, Default)]
pub struct TwilioMediaCodec;

impl PhoneMediaCodec for TwilioMediaCodec {
    fn parse(&self, message: &str) -> Option<PhoneMediaEvent> {
        let value: Value = serde_json::from_str(message).ok()?;
        match value.get("event")?.as_str()? {
            "start" => {
                let start = value.get("start")?;
                let params = start
                    .get("customParameters")
                    .and_then(Value::as_object)
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(PhoneMediaEvent::Start {
                    stream_id: start.get("streamSid")?.as_str()?.to_string(),
                    call_external_id: start.get("callSid")?.as_str()?.to_string(),
                    parameters: params,
                })
            }
            "media" => {
                let media = value.get("media")?;
                let track = media.get("track").and_then(Value::as_str);
                if track.is_some() && track != Some("inbound") {
                    return None;
                }
                Some(PhoneMediaEvent::Audio {
                    payload: media.get("payload")?.as_str()?.to_string(),
                })
            }
            "dtmf" => Some(PhoneMediaEvent::Keys {
                digits: value.get("dtmf")?.get("digit")?.as_str()?.to_string(),
            }),
            "stop" => Some(PhoneMediaEvent::Stop),
            _ => None,
        }
    }
    fn audio(&self, stream_id: &str, payload: &str) -> String {
        json!({ "event": "media", "streamSid": stream_id, "media": { "payload": payload } })
            .to_string()
    }
    fn clear(&self, stream_id: &str) -> String {
        json!({ "event": "clear", "streamSid": stream_id }).to_string()
    }
    fn keys(&self, stream_id: &str, digits: &str) -> String {
        // TS sends `{ dtmf: { digits } }`; Twilio echoes `digit` on parse.
        json!({ "event": "dtmf", "streamSid": stream_id, "dtmf": { "digits": digits } }).to_string()
    }
}

/// Twilio status string -> neutral observation status.
pub fn map_twilio_status(status: &str) -> Option<PhoneCallStatus> {
    Some(match status {
        "queued" | "initiated" | "ringing" => PhoneCallStatus::Ringing,
        "in-progress" => PhoneCallStatus::Answered,
        "completed" => PhoneCallStatus::Completed,
        "busy" => PhoneCallStatus::Busy,
        "no-answer" => PhoneCallStatus::NoAnswer,
        "failed" => PhoneCallStatus::Failed,
        "canceled" => PhoneCallStatus::Canceled,
        _ => return None,
    })
}

pub fn observation(
    external_id: Option<&str>,
    status: Option<&str>,
    duration: Option<&str>,
) -> Option<PhoneCallObservation> {
    let external_id = external_id.filter(|s| !s.is_empty())?;
    let status = status.and_then(map_twilio_status)?;
    let duration_seconds = duration
        .and_then(|d| d.parse::<i64>().ok())
        .filter(|s| *s >= 0);
    Some(PhoneCallObservation {
        external_id: external_id.to_string(),
        status,
        duration_seconds,
    })
}

pub fn parse_form_body(body: &str) -> Vec<(String, String)> {
    body.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (k, v) = part.split_once('=').unwrap_or((part, ""));
            (url_decode(k), url_decode(v))
        })
        .collect()
}

fn form_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

pub fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn url_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn form_encode(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Outcome of a status-callback verification.
#[derive(Clone, Debug, PartialEq)]
pub enum WebhookVerdict {
    Observation(PhoneCallObservation),
    Ignored,
    Invalid,
}

pub fn status_callback_observation(params: &[(String, String)]) -> WebhookVerdict {
    match observation(
        form_get(params, "CallSid"),
        form_get(params, "CallStatus"),
        form_get(params, "CallDuration"),
    ) {
        Some(obs) => WebhookVerdict::Observation(obs),
        None => WebhookVerdict::Ignored,
    }
}

// --- SHA-1 + HMAC-SHA1 (Twilio signature; no extra deps) ---

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1(key);
        block[..20].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(data);
    let inner_hash = sha1(&inner);
    let mut outer: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(BASE64[(b[0] >> 2) as usize] as char);
        out.push(BASE64[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Twilio signs the full callback URL followed by every form field, sorted
/// by name, as name + value, HMAC-SHA1 keyed by the auth token, base64.
pub fn twilio_signature(secret: &str, url: &str, params: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = params.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut data = url.to_string();
    for (k, v) in sorted {
        data.push_str(k);
        data.push_str(v);
    }
    base64_encode(&hmac_sha1(secret.as_bytes(), data.as_bytes()))
}

pub fn verify_twilio_signature(
    secret: &str,
    url: &str,
    params: &[(String, String)],
    signature: Option<&str>,
) -> bool {
    let Some(signature) = signature else {
        return false;
    };
    let expected = twilio_signature(secret, url, params);
    // Constant-time compare over equal-length inputs.
    expected.len() == signature.len()
        && expected
            .bytes()
            .zip(signature.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

pub fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `<Response><Connect><Stream>` TwiML; stream URL must be `wss:` with no
/// query string or fragment (TS `streamTwiml`).
pub fn stream_twiml(target: &PhoneStreamTarget) -> Result<String, String> {
    if !target.url.starts_with("wss://") || target.url.contains('?') || target.url.contains('#') {
        return Err("A phone media stream needs a wss URL without a query string".into());
    }
    let values = target
        .parameters
        .iter()
        .map(|(n, v)| {
            format!(
                "<Parameter name=\"{}\" value=\"{}\"/>",
                escape_xml(n),
                escape_xml(v)
            )
        })
        .collect::<Vec<_>>()
        .join("");
    Ok(format!(
        "<Response><Connect><Stream url=\"{}\">{}</Stream></Connect></Response>",
        escape_xml(&target.url),
        values
    ))
}

// --- Provider trait ---

#[allow(async_fn_in_trait)]
pub trait TelephonyProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn offline(&self) -> bool;
    fn media(&self) -> &dyn PhoneMediaCodec;
    async fn buy_number(&self, voice_url: &str) -> Result<(String, String), String>;
    async fn release_number(&self, external_id: &str) -> Result<(), String>;
    async fn place_call(&self, request: &PlacePhoneCallRequest) -> Result<String, String>;
    async fn redirect_call(
        &self,
        external_id: &str,
        stream: &PhoneStreamTarget,
    ) -> Result<(), String>;
    async fn hang_up(&self, external_id: &str) -> Result<(), String>;
    async fn get_call(&self, external_id: &str) -> Result<Option<PhoneCallObservation>, String>;
    fn inbound_response(&self, message: &str) -> (String, String);
    fn verify_webhook(&self, url: &str, body: &str, signature: Option<&str>) -> WebhookVerdict;
}

// --- Emulator twin ---

#[derive(Clone, Debug)]
pub struct EmulatedCall {
    pub external_id: String,
    pub request: PlacePhoneCallRequest,
    pub status: PhoneCallStatus,
    pub redirects: Vec<PhoneStreamTarget>,
}

/// Banned-in-production guard ported from `configuredTelephony`:
/// `NODE_ENV=production` refuses the emulator.
pub fn ensure_emulator_allowed(node_env: Option<&str>) -> Result<(), String> {
    if node_env == Some("production") {
        Err("The telephony emulator is for local use".into())
    } else {
        Ok(())
    }
}

/// In-memory phone network for local use and tests. Calls are answered at
/// once; media speaks the Twilio format; callbacks are accepted unsigned.
pub struct TelephonyEmulator {
    pub numbers: Mutex<HashMap<String, (String, String)>>,
    pub calls: Mutex<HashMap<String, EmulatedCall>>,
    sequence: Mutex<u32>,
    codec: TwilioMediaCodec,
}

impl Default for TelephonyEmulator {
    fn default() -> Self {
        Self::new()
    }
}

impl TelephonyEmulator {
    pub fn new() -> Self {
        Self {
            numbers: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
            sequence: Mutex::new(0),
            codec: TwilioMediaCodec,
        }
    }

    fn next_sequence(&self) -> u32 {
        let mut seq = self.sequence.lock().expect("emulator lock poisoned");
        *seq += 1;
        *seq
    }
}

impl TelephonyProvider for TelephonyEmulator {
    fn id(&self) -> &'static str {
        "emulator"
    }
    fn offline(&self) -> bool {
        true
    }
    fn media(&self) -> &dyn PhoneMediaCodec {
        &self.codec
    }
    async fn buy_number(&self, voice_url: &str) -> Result<(String, String), String> {
        let seq = self.next_sequence();
        let external_id = format!("PN-emulator-{seq}");
        let number = format!("+1555{seq:07}");
        self.numbers
            .lock()
            .expect("emulator lock poisoned")
            .insert(external_id.clone(), (number.clone(), voice_url.to_string()));
        Ok((external_id, number))
    }
    async fn release_number(&self, external_id: &str) -> Result<(), String> {
        self.numbers
            .lock()
            .expect("emulator lock poisoned")
            .remove(external_id);
        Ok(())
    }
    async fn place_call(&self, request: &PlacePhoneCallRequest) -> Result<String, String> {
        let seq = self.next_sequence();
        let external_id = format!("CA-emulator-{seq}");
        self.calls.lock().expect("emulator lock poisoned").insert(
            external_id.clone(),
            EmulatedCall {
                external_id: external_id.clone(),
                request: request.clone(),
                status: PhoneCallStatus::Answered,
                redirects: Vec::new(),
            },
        );
        Ok(external_id)
    }
    async fn redirect_call(
        &self,
        external_id: &str,
        stream: &PhoneStreamTarget,
    ) -> Result<(), String> {
        let mut calls = self.calls.lock().expect("emulator lock poisoned");
        let call = calls
            .get_mut(external_id)
            .filter(|c| c.status == PhoneCallStatus::Answered)
            .ok_or_else(|| "The call is not in progress".to_string())?;
        call.redirects.push(stream.clone());
        call.request.stream = stream.clone();
        Ok(())
    }
    async fn hang_up(&self, external_id: &str) -> Result<(), String> {
        if let Some(call) = self
            .calls
            .lock()
            .expect("emulator lock poisoned")
            .get_mut(external_id)
            && matches!(
                call.status,
                PhoneCallStatus::Answered | PhoneCallStatus::Ringing
            )
        {
            call.status = PhoneCallStatus::Completed;
        }
        Ok(())
    }
    async fn get_call(&self, external_id: &str) -> Result<Option<PhoneCallObservation>, String> {
        Ok(self
            .calls
            .lock()
            .expect("emulator lock poisoned")
            .get(external_id)
            .map(|c| PhoneCallObservation {
                external_id: c.external_id.clone(),
                status: c.status,
                duration_seconds: None,
            }))
    }
    fn inbound_response(&self, message: &str) -> (String, String) {
        ("text/plain".into(), message.to_string())
    }
    fn verify_webhook(&self, _url: &str, body: &str, _signature: Option<&str>) -> WebhookVerdict {
        status_callback_observation(&parse_form_body(body))
    }
}

// --- Twilio live provider (builders pure; execution via reqwest) ---

#[derive(Clone, Debug)]
pub struct TwilioConfig {
    pub account_id: String,
    pub api_key: String,
    pub api_secret: String,
    pub webhook_secret: String,
}

impl TwilioConfig {
    /// Env names unchanged (`configuration.ts`): AC-prefixed account, SK key.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (Some(account_id), Some(api_key), Some(api_secret), Some(webhook_secret)) = (
            get("TELEPHONY_ACCOUNT_ID"),
            get("TELEPHONY_API_KEY"),
            get("TELEPHONY_API_SECRET"),
            get("TELEPHONY_WEBHOOK_SECRET"),
        ) else {
            return Err("The telephony provider needs an account ID, API key, API secret, and webhook secret".into());
        };
        if !account_id.starts_with("AC") || !api_key.starts_with("SK") {
            return Err("The telephony provider needs an account ID, API key, API secret, and webhook secret".into());
        }
        Ok(Self {
            account_id,
            api_key,
            api_secret,
            webhook_secret,
        })
    }
}

pub fn twilio_account_url(account_id: &str, path: &str) -> String {
    format!("{}/{}/{}", TWILIO_API_BASE, url_encode(account_id), path)
}

pub fn twilio_basic_auth_header(api_key: &str, api_secret: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{api_key}:{api_secret}").as_bytes())
    )
}

pub fn twilio_available_numbers_path() -> String {
    "AvailablePhoneNumbers/US/Local.json?VoiceEnabled=true&PageSize=1".into()
}

pub fn twilio_buy_number_form(phone_number: &str, voice_url: &str) -> Vec<(String, String)> {
    vec![
        ("PhoneNumber".into(), phone_number.into()),
        ("VoiceUrl".into(), voice_url.into()),
        ("VoiceMethod".into(), "POST".into()),
    ]
}

pub fn twilio_place_call_form(
    request: &PlacePhoneCallRequest,
) -> Result<Vec<(String, String)>, String> {
    let mut form = vec![
        ("To".into(), request.to.clone()),
        ("From".into(), request.from.clone()),
        ("Twiml".into(), stream_twiml(&request.stream)?),
        ("StatusCallback".into(), request.status_url.clone()),
        ("StatusCallbackMethod".into(), "POST".into()),
        ("Timeout".into(), request.ring_seconds.to_string()),
        ("TimeLimit".into(), request.time_limit_seconds.to_string()),
    ];
    for event in ["initiated", "ringing", "answered", "completed"] {
        form.push(("StatusCallbackEvent".into(), event.into()));
    }
    Ok(form)
}

pub fn valid_call_sid(value: &str) -> bool {
    value.len() == 34
        && value.starts_with("CA")
        && value[2..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub fn valid_number_sid(value: &str) -> bool {
    value.len() == 34
        && value.starts_with("PN")
        && value[2..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn checked_sid(value: &str, valid: fn(&str) -> bool) -> Result<&str, String> {
    if valid(value) {
        Ok(value)
    } else {
        Err("Invalid telephony provider resource ID".into())
    }
}

pub struct TwilioTelephonyProvider {
    pub config: TwilioConfig,
    pub client: reqwest::Client,
    codec: TwilioMediaCodec,
}

impl TwilioTelephonyProvider {
    pub fn new(config: TwilioConfig) -> Self {
        Self {
            config,
            client: crate::voice_providers::default_http_client(),
            codec: TwilioMediaCodec,
        }
    }

    async fn call(
        &self,
        path: &str,
        method: &str,
        form: Option<&[(String, String)]>,
        deadline: std::time::Duration,
    ) -> Result<(u16, Vec<u8>), String> {
        let url = twilio_account_url(&self.config.account_id, path);
        let mut builder = self
            .client
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?,
                &url,
            )
            .timeout(deadline)
            .header(
                "Authorization",
                twilio_basic_auth_header(&self.config.api_key, &self.config.api_secret),
            )
            .header("Accept", "application/json");
        if let Some(form) = form {
            builder = builder
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(form_encode(form));
        }
        let response = builder
            .send()
            .await
            .map_err(|_| "Telephony provider request failed".to_string())?;
        let status = response.status().as_u16();
        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            if bytes.len() + chunk.as_ref().map_or(0, |c| c.len()) > TELEPHONY_MAX_RESPONSE_BYTES {
                return Err("Telephony provider returned an unexpected response".into());
            }
            bytes.extend_from_slice(
                &chunk.map_err(|_| "Telephony provider request failed".to_string())?,
            );
        }
        Ok((status, bytes))
    }

    async fn read_json(&self, status: u16, bytes: &[u8]) -> Result<Value, String> {
        if !(200..300).contains(&status) {
            let code = serde_json::from_slice::<Value>(&bytes[..bytes.len().min(16 * 1024)])
                .ok()
                .and_then(|v| v.get("code").and_then(Value::as_i64));
            return Err(match code {
                Some(code) => format!("Telephony provider returned HTTP {status} (code {code})"),
                None => format!("Telephony provider returned HTTP {status}"),
            });
        }
        serde_json::from_slice(bytes)
            .map_err(|_| "Telephony provider returned an unexpected response".to_string())
    }
}

impl TelephonyProvider for TwilioTelephonyProvider {
    fn id(&self) -> &'static str {
        "twilio"
    }
    fn offline(&self) -> bool {
        false
    }
    fn media(&self) -> &dyn PhoneMediaCodec {
        &self.codec
    }
    async fn buy_number(&self, voice_url: &str) -> Result<(String, String), String> {
        let (status, bytes) = self
            .call(&twilio_available_numbers_path(), "GET", None, std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS))
            .await?;
        let body = self.read_json(status, &bytes).await?;
        let candidate = body
            .get("available_phone_numbers")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|n| n.get("phone_number"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Telephony provider has no numbers available".to_string())?
            .to_string();
        let form = twilio_buy_number_form(&candidate, voice_url);
        let (status, bytes) = self
            .call("IncomingPhoneNumbers.json", "POST", Some(&form), std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS))
            .await?;
        let bought = self.read_json(status, &bytes).await?;
        let sid = bought
            .get("sid")
            .and_then(Value::as_str)
            .filter(|s| valid_number_sid(s))
            .ok_or_else(|| "Telephony provider returned an unexpected response".to_string())?;
        let number = bought
            .get("phone_number")
            .and_then(Value::as_str)
            .ok_or_else(|| "Telephony provider returned an unexpected response".to_string())?;
        Ok((sid.to_string(), number.to_string()))
    }
    async fn release_number(&self, external_id: &str) -> Result<(), String> {
        let sid = checked_sid(external_id, valid_number_sid)?;
        let (status, bytes) = self
            .call(&format!("IncomingPhoneNumbers/{sid}.json"), "DELETE", None, std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS))
            .await?;
        if status == 200 || status == 204 || status == 404 {
            return Ok(());
        }
        self.read_json(status, &bytes).await.map(|_| ())
    }
    async fn place_call(&self, request: &PlacePhoneCallRequest) -> Result<String, String> {
        let form = twilio_place_call_form(request)?;
        let (status, bytes) = self.call("Calls.json", "POST", Some(&form), std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS)).await?;
        let call = self.read_json(status, &bytes).await?;
        call.get("sid")
            .and_then(Value::as_str)
            .filter(|s| valid_call_sid(s))
            .map(str::to_string)
            .ok_or_else(|| "Telephony provider returned an unexpected response".to_string())
    }
    async fn redirect_call(
        &self,
        external_id: &str,
        stream: &PhoneStreamTarget,
    ) -> Result<(), String> {
        let sid = checked_sid(external_id, valid_call_sid)?;
        let form = vec![("Twiml".into(), stream_twiml(stream)?)];
        let (status, bytes) = self
            .call(&format!("Calls/{sid}.json"), "POST", Some(&form), std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS))
            .await?;
        self.read_json(status, &bytes).await.map(|_| ())
    }
    async fn hang_up(&self, external_id: &str) -> Result<(), String> {
        let sid = checked_sid(external_id, valid_call_sid)?;
        let form = vec![("Status".into(), "completed".into())];
        let (status, bytes) = self
            .call(&format!("Calls/{sid}.json"), "POST", Some(&form), std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS))
            .await?;
        if status == 404 {
            return Ok(());
        }
        if status == 400 {
            // Twilio refuses to update an ended call; only fail if still live.
            return match self.get_call(external_id).await? {
                None => Ok(()),
                Some(obs) if obs.status.is_ended() => Ok(()),
                _ => Err("Telephony provider could not hang up the call (HTTP 400)".into()),
            };
        }
        self.read_json(status, &bytes).await.map(|_| ())
    }
    async fn get_call(&self, external_id: &str) -> Result<Option<PhoneCallObservation>, String> {
        let sid = checked_sid(external_id, valid_call_sid)?;
        let (status, bytes) = self.call(&format!("Calls/{sid}.json"), "GET", None, std::time::Duration::from_millis(TELEPHONY_TIMEOUT_MS)).await?;
        if status == 404 {
            return Ok(None);
        }
        let call = self.read_json(status, &bytes).await?;
        let sid = call
            .get("sid")
            .and_then(Value::as_str)
            .filter(|s| valid_call_sid(s))
            .ok_or_else(|| "Telephony provider returned an unexpected response".to_string())?;
        Ok(observation(
            Some(sid),
            call.get("status").and_then(Value::as_str),
            call.get("duration").and_then(Value::as_str),
        ))
    }
    fn inbound_response(&self, message: &str) -> (String, String) {
        (
            "text/xml".into(),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Say>{}</Say><Hangup/></Response>",
                escape_xml(message)
            ),
        )
    }
    fn verify_webhook(&self, url: &str, body: &str, signature: Option<&str>) -> WebhookVerdict {
        let params = parse_form_body(body);
        if !verify_twilio_signature(&self.config.webhook_secret, url, &params, signature) {
            return WebhookVerdict::Invalid;
        }
        status_callback_observation(&params)
    }
}

// --- Config / factory (env names unchanged) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelephonyLimits {
    pub max_numbers: u32,
    pub daily_calls: u32,
    pub max_call_minutes: u32,
}

fn positive_integer(value: Option<String>, fallback: u32) -> u32 {
    let Some(raw) = value else { return fallback };
    let raw = raw.trim();
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return fallback;
    }
    raw.parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}

pub fn telephony_limits(env: &dyn Fn(&str) -> Option<String>) -> TelephonyLimits {
    TelephonyLimits {
        max_numbers: positive_integer(env("TELEPHONY_MAX_NUMBERS"), DEFAULT_MAX_NUMBERS),
        daily_calls: positive_integer(env("TELEPHONY_DAILY_CALLS"), DEFAULT_DAILY_CALLS),
        max_call_minutes: positive_integer(
            env("TELEPHONY_MAX_CALL_MINUTES"),
            DEFAULT_MAX_CALL_MINUTES,
        ),
    }
}

/// `configuredTelephony`: emulator banned in production, twilio needs config.
pub fn configured_telephony_kind(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<&'static str>, String> {
    let provider = env("TELEPHONY_PROVIDER")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    match provider.as_deref() {
        None => Ok(None),
        Some("emulator") => {
            ensure_emulator_allowed(env("NODE_ENV").as_deref())?;
            Ok(Some("emulator"))
        }
        Some("twilio") => {
            TwilioConfig::from_env(env)?;
            Ok(Some("twilio"))
        }
        Some(_) => Err("Unknown telephony provider".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn stream_target() -> PhoneStreamTarget {
        PhoneStreamTarget {
            url: "wss://example.test/media".into(),
            parameters: vec![("callId".into(), "c-1".into())],
        }
    }

    fn place_request() -> PlacePhoneCallRequest {
        PlacePhoneCallRequest {
            from: "+15550001111".into(),
            to: "+15550002222".into(),
            stream: stream_target(),
            status_url: "https://example.test/calls/status".into(),
            time_limit_seconds: 3600,
            ring_seconds: 30,
        }
    }

    #[test]
    fn caps_defaults_and_env_parsing() {
        assert_eq!(DEFAULT_MAX_NUMBERS, 50);
        assert_eq!(DEFAULT_DAILY_CALLS, 10);
        assert_eq!(DEFAULT_MAX_CALL_MINUTES, 60);
        let empty = env_with(&[]);
        assert_eq!(telephony_limits(&empty).max_numbers, 50);
        assert_eq!(telephony_limits(&empty).daily_calls, 10);
        let custom = env_with(&[
            ("TELEPHONY_MAX_NUMBERS", "7"),
            ("TELEPHONY_DAILY_CALLS", "0"),
            ("TELEPHONY_MAX_CALL_MINUTES", "abc"),
        ]);
        let limits = telephony_limits(&custom);
        assert_eq!(limits.max_numbers, 7);
        assert_eq!(limits.daily_calls, 10);
        assert_eq!(limits.max_call_minutes, 60);
    }

    #[test]
    fn emulator_banned_in_production() {
        assert!(ensure_emulator_allowed(Some("production")).is_err());
        assert!(ensure_emulator_allowed(Some("development")).is_ok());
        assert!(ensure_emulator_allowed(None).is_ok());
        let prod = env_with(&[
            ("TELEPHONY_PROVIDER", "emulator"),
            ("NODE_ENV", "production"),
        ]);
        assert_eq!(
            configured_telephony_kind(&prod).unwrap_err(),
            "The telephony emulator is for local use"
        );
        let dev = env_with(&[
            ("TELEPHONY_PROVIDER", "emulator"),
            ("NODE_ENV", "development"),
        ]);
        assert_eq!(configured_telephony_kind(&dev).unwrap(), Some("emulator"));
        let unknown = env_with(&[("TELEPHONY_PROVIDER", "carrier-pigeon")]);
        assert_eq!(
            configured_telephony_kind(&unknown).unwrap_err(),
            "Unknown telephony provider"
        );
        let unset = env_with(&[]);
        assert_eq!(configured_telephony_kind(&unset).unwrap(), None);
    }

    #[test]
    fn twilio_config_requires_ac_and_sk_prefixes() {
        let good = env_with(&[
            ("TELEPHONY_ACCOUNT_ID", "AC123"),
            ("TELEPHONY_API_KEY", "SK123"),
            ("TELEPHONY_API_SECRET", "secret"),
            ("TELEPHONY_WEBHOOK_SECRET", "hook"),
        ]);
        assert!(TwilioConfig::from_env(&good).is_ok());
        assert_eq!(
            configured_telephony_kind(&env_with(&[
                ("TELEPHONY_PROVIDER", "twilio"),
                ("TELEPHONY_ACCOUNT_ID", "AC123"),
                ("TELEPHONY_API_KEY", "SK123"),
                ("TELEPHONY_API_SECRET", "secret"),
                ("TELEPHONY_WEBHOOK_SECRET", "hook"),
            ]))
            .unwrap(),
            Some("twilio")
        );
        let bad = env_with(&[("TELEPHONY_ACCOUNT_ID", "XX123")]);
        assert!(TwilioConfig::from_env(&bad).is_err());
    }

    #[test]
    fn place_call_and_buy_number_form_shapes() {
        let form = twilio_place_call_form(&place_request()).unwrap();
        let get = |k: &str| form.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        assert_eq!(get("To").as_deref(), Some("+15550002222"));
        assert_eq!(get("From").as_deref(), Some("+15550001111"));
        assert_eq!(get("StatusCallbackMethod").as_deref(), Some("POST"));
        assert_eq!(get("Timeout").as_deref(), Some("30"));
        assert_eq!(get("TimeLimit").as_deref(), Some("3600"));
        let events: Vec<&str> = form
            .iter()
            .filter(|(k, _)| k == "StatusCallbackEvent")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            events,
            vec!["initiated", "ringing", "answered", "completed"]
        );
        assert!(
            get("Twiml")
                .unwrap()
                .contains("<Stream url=\"wss://example.test/media\">")
        );
        let buy = twilio_buy_number_form("+15550001111", "https://example.test/voice");
        assert!(buy.iter().any(|(k, v)| k == "VoiceMethod" && v == "POST"));
        assert_eq!(
            twilio_account_url("AC123", "Calls.json"),
            "https://api.twilio.com/2010-04-01/Accounts/AC123/Calls.json"
        );
        assert!(valid_call_sid(&format!("CA{}", "a".repeat(32))));
        assert!(!valid_call_sid("CA-short"));
        assert!(valid_number_sid(&format!(
            "PN{}",
            "0123456789abcdef".repeat(2)
        )));
    }

    #[test]
    fn stream_twiml_requires_wss_without_query() {
        assert!(stream_twiml(&stream_target()).is_ok());
        let http = PhoneStreamTarget {
            url: "https://x.test/s".into(),
            parameters: vec![],
        };
        assert!(stream_twiml(&http).is_err());
        let query = PhoneStreamTarget {
            url: "wss://x.test/s?a=1".into(),
            parameters: vec![],
        };
        assert!(stream_twiml(&query).is_err());
        let twiml = stream_twiml(&stream_target()).unwrap();
        assert!(twiml.contains("<Parameter name=\"callId\" value=\"c-1\"/>"));
    }

    #[test]
    fn codec_round_trip_g711_wire_format() {
        let codec = TwilioMediaCodec;
        let start = codec.parse(r#"{"event":"start","start":{"streamSid":"MZ1","callSid":"CA1","customParameters":{"k":"v"}}}"#).unwrap();
        assert_eq!(
            start,
            PhoneMediaEvent::Start {
                stream_id: "MZ1".into(),
                call_external_id: "CA1".into(),
                parameters: vec![("k".into(), "v".into())],
            }
        );
        let media = codec
            .parse(r#"{"event":"media","media":{"payload":"AA==","track":"inbound"}}"#)
            .unwrap();
        assert_eq!(
            media,
            PhoneMediaEvent::Audio {
                payload: "AA==".into()
            }
        );
        assert!(
            codec
                .parse(r#"{"event":"media","media":{"payload":"AA==","track":"outbound"}}"#)
                .is_none()
        );
        assert_eq!(
            codec.parse(r#"{"event":"dtmf","dtmf":{"digit":"5"}}"#),
            Some(PhoneMediaEvent::Keys { digits: "5".into() })
        );
        assert_eq!(
            codec.parse(r#"{"event":"stop"}"#),
            Some(PhoneMediaEvent::Stop)
        );
        assert!(codec.parse("not json").is_none());
        assert!(codec.parse(r#"{"event":"nope"}"#).is_none());
        let audio = codec.audio("MZ1", "AA==");
        assert!(audio.contains("\"event\":\"media\"") && audio.contains("\"payload\":\"AA==\""));
        assert!(codec.clear("MZ1").contains("\"event\":\"clear\""));
        assert!(codec.keys("MZ1", "9").contains("\"digits\":\"9\""));
    }

    #[test]
    fn webhook_signature_verifies_and_rejects_tampering() {
        // RFC 2202 HMAC-SHA1 vectors anchor the hand-rolled SHA-1.
        // Reference values cross-checked with Python hmac/hashlib.
        assert_eq!(
            base64_encode(&hmac_sha1(&[0x0bu8; 20], b"Hi There")),
            "thcxhlUFcmTii8C2+zeMjvFGvgA="
        );
        assert_eq!(
            base64_encode(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "7/zfauXrL6LSdBbV8YTfnCWafHk="
        );
        let secret = "hook-secret";
        let url = "https://example.test/twilio/status";
        let body = "CallSid=CA123&CallStatus=in-progress&CallDuration=42";
        let params = parse_form_body(body);
        let sig = twilio_signature(secret, url, &params);
        assert!(verify_twilio_signature(secret, url, &params, Some(&sig)));
        assert!(!verify_twilio_signature(secret, url, &params, None));
        assert!(!verify_twilio_signature("wrong", url, &params, Some(&sig)));
        let tampered = parse_form_body("CallSid=CA123&CallStatus=failed&CallDuration=42");
        assert!(!verify_twilio_signature(secret, url, &tampered, Some(&sig)));

        let provider = TwilioTelephonyProvider::new(TwilioConfig {
            account_id: "AC123".into(),
            api_key: "SK123".into(),
            api_secret: "secret".into(),
            webhook_secret: secret.into(),
        });
        match provider.verify_webhook(url, body, Some(&sig)) {
            WebhookVerdict::Observation(obs) => {
                assert_eq!(obs.external_id, "CA123");
                assert_eq!(obs.status, PhoneCallStatus::Answered);
                assert_eq!(obs.duration_seconds, Some(42));
            }
            other => panic!("expected observation, got {other:?}"),
        }
        assert_eq!(
            provider.verify_webhook(url, body, Some("bogus")),
            WebhookVerdict::Invalid
        );
        let unknown = parse_form_body("CallSid=CA123&CallStatus=mystery");
        let usig = twilio_signature(secret, url, &unknown);
        assert_eq!(
            provider.verify_webhook(url, "CallSid=CA123&CallStatus=mystery", Some(&usig)),
            WebhookVerdict::Ignored
        );
        // Inbound TwiML.
        let (ct, xml) = provider.inbound_response("hi <there>");
        assert_eq!(ct, "text/xml");
        assert!(xml.contains("<Say>hi &lt;there&gt;</Say><Hangup/>"));
    }

    #[test]
    fn status_mapping_matches_ts() {
        assert_eq!(map_twilio_status("queued"), Some(PhoneCallStatus::Ringing));
        assert_eq!(
            map_twilio_status("in-progress"),
            Some(PhoneCallStatus::Answered)
        );
        assert_eq!(
            map_twilio_status("no-answer"),
            Some(PhoneCallStatus::NoAnswer)
        );
        assert_eq!(
            map_twilio_status("canceled"),
            Some(PhoneCallStatus::Canceled)
        );
        assert_eq!(map_twilio_status("bogus"), None);
        assert!(
            observation(Some("CA1"), Some("completed"), Some("9"))
                .unwrap()
                .duration_seconds
                == Some(9)
        );
        assert!(observation(None, Some("completed"), None).is_none());
    }

    #[tokio::test]
    async fn emulator_lifecycle() {
        let emulator = TelephonyEmulator::new();
        assert_eq!(emulator.id(), "emulator");
        assert!(emulator.offline());
        let (pn, number) = emulator
            .buy_number("https://example.test/voice")
            .await
            .unwrap();
        assert_eq!(pn, "PN-emulator-1");
        assert_eq!(number, "+15550000001");
        let ca = emulator.place_call(&place_request()).await.unwrap();
        assert_eq!(ca, "CA-emulator-2");
        let live = emulator.get_call(&ca).await.unwrap().unwrap();
        assert_eq!(live.status, PhoneCallStatus::Answered);
        emulator.redirect_call(&ca, &stream_target()).await.unwrap();
        assert_eq!(
            emulator
                .calls
                .lock()
                .unwrap()
                .get(&ca)
                .unwrap()
                .redirects
                .len(),
            1
        );
        emulator.hang_up(&ca).await.unwrap();
        assert_eq!(
            emulator.get_call(&ca).await.unwrap().unwrap().status,
            PhoneCallStatus::Completed
        );
        assert!(emulator.redirect_call(&ca, &stream_target()).await.is_err());
        assert!(emulator.get_call("CA-missing").await.unwrap().is_none());
        emulator.release_number(&pn).await.unwrap();
        assert!(emulator.numbers.lock().unwrap().is_empty());
        let (ct, text) = emulator.inbound_response("hello");
        assert_eq!(ct, "text/plain");
        assert_eq!(text, "hello");
        match emulator.verify_webhook("https://x.test", "CallSid=CA9&CallStatus=completed", None) {
            WebhookVerdict::Observation(obs) => assert_eq!(obs.status, PhoneCallStatus::Completed),
            other => panic!("expected observation, got {other:?}"),
        }
        assert!(emulator.media().parse(r#"{"event":"stop"}"#).is_some());
    }
}
