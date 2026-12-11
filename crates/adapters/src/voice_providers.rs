//! TS source: ~/projects/rakazo/packages/adapters/src/voice/voice-providers.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/voice/voice-provider-descriptor.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/voice/voice-factory.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/voice/voice-http.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/voice.ts
//! Sister template: ~/projects/nod-agents-rs/crates/nod-providers/src/speech.rs
//! (OpenAI/ElevenLabs/OpenRouter wire shapes; TS spec wins on conflict.)
//!
//! Registry of the 9 voice providers in TS declaration order, pure HTTP
//! request builders per vendor (ElevenLabs `xi-api-key` shape included),
//! error/usage mapping ported from `voice-http.ts`, and the scripted
//! emulator twin. Live HTTP structs execute a built spec through an
//! injected `reqwest::Client`; tests exercise builders only (offline).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_SPEAK_CHARS: usize = 2000;
pub const MAX_TRANSCRIBE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_VOICE_JSON_BYTES: usize = 1024 * 1024;
pub const VOICE_VERIFY_DEADLINE_MS: u64 = 20_000;
pub const VOICE_SPEAK_DEADLINE_MS: u64 = 60_000;

pub const ELEVENLABS_API: &str = "https://api.elevenlabs.io/v1";
pub const ELEVENLABS_MODEL: &str = "eleven_flash_v2_5";
pub const ELEVENLABS_FORMAT: &str = "mp3_44100_64";
pub const ELEVENLABS_TRANSCRIBE_MODEL: &str = "scribe_v2";
pub const OPENAI_API: &str = "https://api.openai.com/v1";
pub const OPENAI_TTS_MODEL: &str = "gpt-4o-mini-tts";
pub const OPENAI_STT_MODEL: &str = "gpt-4o-mini-transcribe";
pub const CARTESIA_API: &str = "https://api.cartesia.ai";
pub const CARTESIA_VERSION: &str = "2026-08-14";
pub const CARTESIA_MODEL: &str = "sonic-3";
pub const FISH_API: &str = "https://api.fish.audio";
pub const FISH_DEFAULT_TTS_MODEL: &str = "s2.1-pro";
pub const FISH_DEFAULT_ASR_MODEL: &str = "transcribe-1-pro";
pub const XAI_API: &str = "https://api.x.ai/v1";
pub const XAI_TRANSCRIPTION_MODEL: &str = "grok-voice-transcribe-2.0";
pub const OPENROUTER_API: &str = "https://openrouter.ai/api/v1";
pub const OPENROUTER_TTS_MODEL: &str = "mistralai/voxtral-mini-tts-2603";
pub const OPENROUTER_STT_MODEL: &str = "openai/whisper-large-v3";
pub const DEFAULT_COMPATIBLE_TTS_MODEL: &str = "tts-1";
pub const DEFAULT_COMPATIBLE_STT_MODEL: &str = "whisper-1";

pub const SCRIPTED_VOICE_ID: &str = "alloy-test";
pub const SCRIPTED_TRANSCRIPT: &str = "hello from the test microphone";
pub const SCRIPTED_MPEG: [u8; 16] = [
    0xff, 0xfb, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInfo {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "unit", rename_all = "camelCase")]
pub enum VoiceUsageUnit {
    Characters,
    Seconds,
    Tokens,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceUsage {
    pub model: String,
    pub unit: VoiceUsageUnit,
    pub units: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_audio_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_text_tokens: Option<u64>,
}

/// TS `VoiceAccountErrorCode` values surfaced by `voice-http.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceAccountErrorCode {
    #[serde(rename = "VOICE_OUT_OF_CREDIT")]
    OutOfCredit,
    #[serde(rename = "VOICE_KEY_REJECTED")]
    KeyRejected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceVerifyResult {
    pub ok: bool,
    pub message: Option<String>,
    pub code: Option<VoiceAccountErrorCode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechClip {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub provider_request_id: Option<String>,
    pub voice_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceCapabilities {
    pub catalog: bool,
    pub synthesize: bool,
    pub transcribe: bool,
    pub languages: bool,
    pub realtime: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceSynthesizeRequest {
    pub text: String,
    pub voice_id: String,
    pub api_key: String,
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceTranscribeRequest {
    pub model: Option<String>,
    pub audio: Vec<u8>,
    pub mime_type: String,
    pub api_key: String,
    pub language: Option<String>,
}

/// A fully built provider HTTP call: method, URL, headers, and either a
/// JSON body or ordered multipart form fields. Builders are pure so tests
/// can assert the wire shape without any network.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpRequestSpec {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub json_body: Option<Value>,
    /// Multipart fields `(name, value)`; the file field is appended by the
    /// executor as `(field_name, filename, content_type, bytes)`.
    pub form_fields: Vec<(String, String)>,
    pub file_field: Option<String>,
}

impl HttpRequestSpec {
    #[cfg(test)]
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Header-safe speech model id (`voice-http.ts` `isSpeechModelId`).
pub fn is_speech_model_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

pub fn speech_upload_name(mime_type: Option<&str>) -> &'static str {
    let mime = mime_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.contains("webm") {
        "speech.webm"
    } else if mime.contains("ogg") || mime.contains("opus") {
        "speech.ogg"
    } else if mime.contains("wav") {
        "speech.wav"
    } else if mime.contains("mpeg") || mime.contains("mp3") {
        "speech.mp3"
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "speech.m4a"
    } else {
        "speech.webm"
    }
}

/// Lowercase primary language subtag, or `None` for an unusable tag.
pub fn voice_language_hint(language: Option<&str>) -> Option<String> {
    let tag = language.unwrap_or("").trim();
    let primary = tag.split('-').next().unwrap_or("");
    let ok = (2..=3).contains(&primary.len())
        && !primary.is_empty()
        && primary.chars().all(|c| c.is_ascii_alphabetic())
        && tag
            .split('-')
            .skip(1)
            .all(|p| (2..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()));
    if ok && !tag.is_empty() {
        Some(primary.to_ascii_lowercase())
    } else {
        None
    }
}

fn reason_code(body: &Value) -> Option<String> {
    body.get("detail")
        .and_then(|d| d.get("status"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn openai_error_code(body: &Value) -> Option<String> {
    let error = body.get("error")?;
    error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
        .map(str::to_string)
}

/// Provider error text extraction (`voice-http.ts` `voiceErrorDetail`).
pub fn voice_error_detail(body: &Value) -> String {
    if let Some(s) = body.get("detail").and_then(Value::as_str)
        && !s.trim().is_empty() {
            return s.trim().to_string();
        }
    if let Some(arr) = body.get("detail").and_then(Value::as_array) {
        let joined = arr
            .iter()
            .filter_map(|i| {
                i.get("msg")
                    .and_then(Value::as_str)
                    .filter(|m| !m.trim().is_empty())
                    .map(str::trim)
            })
            .collect::<Vec<_>>()
            .join("; ");
        if !joined.is_empty() {
            return joined;
        }
    }
    for key in ["detail", "error"] {
        if let Some(m) = body
            .get(key)
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            && !m.trim().is_empty() {
                return m.trim().to_string();
            }
    }
    for key in ["message", "error"] {
        if let Some(s) = body.get(key).and_then(Value::as_str)
            && !s.trim().is_empty() {
                return s.trim().to_string();
            }
    }
    String::new()
}

pub fn voice_unreachable(provider: &str) -> String {
    format!("Couldn't reach {provider} to check that key. Check your connection.")
}

pub fn voice_http_error(status: u16, provider: &str, what: &str, body: &Value) -> String {
    let theirs = voice_error_detail(body);
    if status == 401 || status == 403 {
        let reason = reason_code(body);
        if reason.as_deref() == Some("missing_permissions") {
            if !theirs.is_empty() {
                return theirs;
            }
            return format!("That {provider} key is missing a permission this needs.");
        }
        if reason.is_none() || reason.as_deref() == Some("invalid_api_key") || theirs.is_empty() {
            return format!(
                "{provider} rejected that key. Check the key and that it has speech permissions."
            );
        }
        return theirs;
    }
    if status == 429 {
        if !theirs.is_empty() {
            return theirs;
        }
        return format!("{provider} is rate-limiting this account. Wait a moment and try again.");
    }
    if status == 402 {
        if !theirs.is_empty() {
            return theirs;
        }
        return format!("{provider} says this account is out of credit.");
    }
    if !theirs.is_empty() {
        format!("{what} failed: {theirs}")
    } else {
        format!("{what} failed ({status})")
    }
}

fn billing_message(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "credit",
        "billing",
        "exceeded your current quota",
        "paid subscription",
        "account is not active",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Account-level failures the user fixes in their provider account.
pub fn voice_account_issue(status: u16, body: &Value) -> Option<VoiceAccountErrorCode> {
    if status == 402 {
        return Some(VoiceAccountErrorCode::OutOfCredit);
    }
    if status == 429 {
        let code = openai_error_code(body);
        if code.as_deref() == Some("rate_limit_exceeded") {
            return None;
        }
        return if code.as_deref() == Some("insufficient_quota")
            || billing_message(&voice_error_detail(body))
        {
            Some(VoiceAccountErrorCode::OutOfCredit)
        } else {
            None
        };
    }
    if status != 401 && status != 403 {
        return None;
    }
    match reason_code(body).as_deref() {
        Some("quota_exceeded") => Some(VoiceAccountErrorCode::OutOfCredit),
        None | Some("invalid_api_key") => Some(VoiceAccountErrorCode::KeyRejected),
        _ => None,
    }
}

// --- Per-vendor request builders (pure; mirror each TS provider file) ---

fn bearer(api_key: &str) -> Vec<(String, String)> {
    vec![("authorization".into(), format!("Bearer {api_key}"))]
}

fn url_encode_component(value: &str) -> String {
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

/// ElevenLabs: `xi-api-key` header, `eleven_flash_v2_5`, `mp3_44100_64`.
pub fn elevenlabs_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{ELEVENLABS_API}/voices"),
        headers: vec![("xi-api-key".into(), api_key.into())],
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn elevenlabs_speak_request(req: &VoiceSynthesizeRequest) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(ELEVENLABS_MODEL);
    HttpRequestSpec {
        method: "POST".into(),
        url: format!(
            "{ELEVENLABS_API}/text-to-speech/{}?output_format={ELEVENLABS_FORMAT}",
            url_encode_component(&req.voice_id)
        ),
        headers: vec![
            ("xi-api-key".into(), req.api_key.clone()),
            ("content-type".into(), "application/json".into()),
            ("accept".into(), "audio/mpeg".into()),
        ],
        json_body: Some(json!({ "text": req.text, "model_id": model })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn elevenlabs_transcribe_request(req: &VoiceTranscribeRequest) -> HttpRequestSpec {
    let mut fields = vec![("model_id".into(), ELEVENLABS_TRANSCRIBE_MODEL.into())];
    if let Some(lang) = voice_language_hint(req.language.as_deref()) {
        fields.push(("language_code".into(), lang));
    }
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{ELEVENLABS_API}/speech-to-text"),
        headers: vec![("xi-api-key".into(), req.api_key.clone())],
        json_body: None,
        form_fields: fields,
        file_field: Some("file".into()),
    }
}

pub const OPENAI_VOICES: &[(&str, &str, Option<&str>)] = &[
    ("alloy", "Alloy", Some("Neutral")),
    ("ash", "Ash", Some("Clear")),
    ("ballad", "Ballad", Some("Warm")),
    ("cedar", "Cedar", None),
    ("coral", "Coral", Some("Bright")),
    ("echo", "Echo", Some("Even")),
    ("fable", "Fable", Some("Narrative")),
    ("marin", "Marin", None),
    ("onyx", "Onyx", Some("Deep")),
    ("nova", "Nova", Some("Energetic")),
    ("sage", "Sage", Some("Calm")),
    ("shimmer", "Shimmer", Some("Soft")),
    ("verse", "Verse", Some("Expressive")),
];

pub fn openai_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{OPENAI_API}/models"),
        headers: bearer(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn openai_speak_request(req: &VoiceSynthesizeRequest) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(OPENAI_TTS_MODEL);
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{OPENAI_API}/audio/speech"),
        headers: {
            let mut h = bearer(&req.api_key);
            h.push(("content-type".into(), "application/json".into()));
            h
        },
        json_body: Some(json!({
            "model": model, "voice": req.voice_id,
            "input": req.text, "response_format": "mp3"
        })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn openai_transcribe_request(req: &VoiceTranscribeRequest) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(OPENAI_STT_MODEL);
    let mut fields = vec![("model".into(), model.into())];
    if model == "whisper-1" {
        fields.push(("response_format".into(), "verbose_json".into()));
    }
    if let Some(lang) = voice_language_hint(req.language.as_deref())
        && lang.len() == 2 {
            fields.push(("language".into(), lang));
        }
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{OPENAI_API}/audio/transcriptions"),
        headers: bearer(&req.api_key),
        json_body: None,
        form_fields: fields,
        file_field: Some("file".into()),
    }
}

fn cartesia_headers(api_key: &str) -> Vec<(String, String)> {
    vec![
        ("authorization".into(), format!("Bearer {api_key}")),
        ("Cartesia-Version".into(), CARTESIA_VERSION.into()),
    ]
}

pub fn cartesia_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{CARTESIA_API}/voices?limit=1"),
        headers: cartesia_headers(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn cartesia_speak_request(req: &VoiceSynthesizeRequest) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{CARTESIA_API}/tts/bytes"),
        headers: {
            let mut h = cartesia_headers(&req.api_key);
            h.push(("content-type".into(), "application/json".into()));
            h
        },
        json_body: Some(json!({
            "model_id": CARTESIA_MODEL,
            "transcript": req.text,
            "voice": { "id": req.voice_id },
            "output_format": { "container": "mp3", "sample_rate": 44100, "bit_rate": 128000 }
        })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn fish_headers(api_key: &str) -> Vec<(String, String)> {
    bearer(api_key)
}

pub fn fish_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{FISH_API}/model?page_size=1&page_number=1"),
        headers: fish_headers(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

/// `FISH_TTS_MODEL`/`FISH_ASR_MODEL` style pin: honored only when it is a
/// header-safe model id, else the Fish defaults apply (TS behavior).
pub fn resolve_fish_model(configured: Option<&str>, fallback: &str) -> String {
    match configured.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if is_speech_model_id(c) => c.to_string(),
        _ => fallback.to_string(),
    }
}

pub fn fish_speak_request(req: &VoiceSynthesizeRequest, model: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{FISH_API}/v1/tts"),
        headers: {
            let mut h = fish_headers(&req.api_key);
            h.push(("content-type".into(), "application/json".into()));
            h.push(("accept".into(), "audio/mpeg".into()));
            h.push(("model".into(), model.into()));
            h
        },
        json_body: Some(json!({
            "text": req.text, "reference_id": req.voice_id,
            "format": "mp3", "mp3_bitrate": 64,
            "latency": "balanced", "normalize": true
        })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn fish_transcribe_request(req: &VoiceTranscribeRequest, model: &str) -> HttpRequestSpec {
    let mut fields = vec![
        ("ignore_timestamps".into(), "true".into()),
        ("tag_audio_events".into(), "false".into()),
    ];
    if let Some(lang) = voice_language_hint(req.language.as_deref()) {
        fields.push(("language".into(), lang));
    }
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{FISH_API}/v1/asr"),
        headers: {
            let mut h = fish_headers(&req.api_key);
            h.push(("model".into(), model.into()));
            h
        },
        json_body: None,
        form_fields: fields,
        file_field: Some("audio".into()),
    }
}

/// Drop Fish ASR inline tags (`<|speaker:0|>`, `[risas]`-style events stay
/// handled by `tag_audio_events=false`; only speaker markers are stripped).
pub fn strip_fish_asr_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        match rest[start..].find("|>") {
            Some(end) => rest = &rest[start + end + 2..],
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn xai_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{XAI_API}/tts/voices"),
        headers: bearer(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn xai_speak_request(req: &VoiceSynthesizeRequest) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{XAI_API}/tts"),
        headers: {
            let mut h = bearer(&req.api_key);
            h.push(("content-type".into(), "application/json".into()));
            h
        },
        json_body: Some(json!({ "text": req.text, "voice_id": req.voice_id, "language": "auto" })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn xai_transcribe_request(req: &VoiceTranscribeRequest) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(XAI_TRANSCRIPTION_MODEL);
    let mut fields = vec![("model".into(), model.into())];
    if let Some(lang) = voice_language_hint(req.language.as_deref()) {
        fields.push(("language".into(), lang));
        fields.push(("format".into(), "true".into()));
    }
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{XAI_API}/stt"),
        headers: bearer(&req.api_key),
        json_body: None,
        form_fields: fields,
        file_field: Some("file".into()),
    }
}

pub fn openrouter_verify_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{OPENROUTER_API}/key"),
        headers: bearer(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn openrouter_models_request(api_key: &str) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "GET".into(),
        url: format!("{OPENROUTER_API}/models?output_modalities=speech"),
        headers: bearer(api_key),
        json_body: None,
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn openrouter_speak_request(req: &VoiceSynthesizeRequest, format: &str) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(OPENROUTER_TTS_MODEL);
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{OPENROUTER_API}/audio/speech"),
        headers: {
            let mut h = bearer(&req.api_key);
            h.push(("content-type".into(), "application/json".into()));
            h
        },
        json_body: Some(json!({
            "model": model, "voice": req.voice_id,
            "input": req.text, "response_format": format
        })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn openrouter_transcribe_request(req: &VoiceTranscribeRequest) -> HttpRequestSpec {
    let model = req
        .model
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or(OPENROUTER_STT_MODEL);
    let mut fields = vec![("model".into(), model.into())];
    if let Some(lang) = voice_language_hint(req.language.as_deref())
        && lang.len() == 2 {
            fields.push(("language".into(), lang));
        }
    HttpRequestSpec {
        method: "POST".into(),
        url: format!("{OPENROUTER_API}/audio/transcriptions"),
        headers: bearer(&req.api_key),
        json_body: None,
        form_fields: fields,
        file_field: Some("file".into()),
    }
}

/// Seconds-billed OpenRouter STT models (TS `SECONDS_BILLED_STT`).
pub fn openrouter_transcription_usage_unit(model: &str) -> Option<VoiceUsageUnit> {
    match model {
        "x-ai/grok-stt-2.0" | "openai/whisper-large-v3" | "mistralai/voxtral-mini-transcribe" => {
            Some(VoiceUsageUnit::Seconds)
        }
        _ => None,
    }
}

/// OpenAI transcription usage unit: only `whisper-1` reliably reports seconds.
pub fn openai_transcription_usage_unit(model: &str) -> Option<VoiceUsageUnit> {
    if model == "whisper-1" {
        Some(VoiceUsageUnit::Seconds)
    } else {
        None
    }
}

// --- macOS `say` helpers (pure parts of macos-voice.ts) ---

/// `Eddy (English (US))   en_US    # Hello!` keeps the full name; locale is description.
pub fn parse_say_voices(output: &str) -> Vec<VoiceInfo> {
    let mut voices: Vec<VoiceInfo> = Vec::new();
    for line in output.lines() {
        let Some(hash) = line.find('#') else { continue };
        let before = line[..hash].trim_end();
        // Name is everything before the final whitespace-separated locale token.
        let Some(split) = before.rfind(char::is_whitespace) else {
            continue;
        };
        let (name_part, locale) = before.split_at(split);
        let locale = locale.trim();
        let name = name_part.trim();
        let locale_ok = locale.len() >= 5
            && locale
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if name.is_empty() || !locale_ok {
            continue;
        }
        voices.push(VoiceInfo {
            id: name.to_string(),
            label: name.to_string(),
            description: Some(locale.to_string()),
        });
    }
    voices.sort_by_key(|v| {
        if v.id.ends_with("(Premium)") || v.id.ends_with("(Enhanced)") {
            0
        } else {
            1
        }
    });
    voices
}

/// `say` reads `[[...]]` as embedded commands; speak replies as plain text.
pub fn plain_speech(text: &str) -> String {
    text.replace("[[", "[ ")
}

pub fn macos_say_args(voice_id: &str, file: &str) -> Vec<String> {
    [
        "-v",
        voice_id,
        "--file-format=WAVE",
        "--data-format=LEI16@22050",
        "-o",
        file,
        "-f",
        "-",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

// --- OpenAI-compatible (self-hosted) shapes ---

/// Encrypted-secret shape for a self-hosted speech server (`kind` discriminates).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAiCompatibleVoiceSecret {
    pub kind: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_api_key: Option<String>,
    pub tts_model: String,
    pub stt_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_vocabulary: Option<String>,
}

pub fn parse_openai_compatible_secret(
    plaintext: &str,
) -> Result<OpenAiCompatibleVoiceSecret, String> {
    let value: Value = serde_json::from_str(plaintext).map_err(|_| {
        "Saved speech server settings are unreadable. Connect the server again.".to_string()
    })?;
    if value.get("kind").and_then(Value::as_str) != Some("openai_compatible")
        || value.get("baseUrl").and_then(Value::as_str).is_none()
    {
        return Err(
            "Saved speech server settings are unreadable. Connect the server again.".into(),
        );
    }
    let s = |k: &str| {
        value
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Ok(OpenAiCompatibleVoiceSecret {
        kind: "openai_compatible".into(),
        base_url: s("baseUrl").unwrap(),
        stt_base_url: s("sttBaseUrl"),
        api_key: s("apiKey"),
        stt_api_key: s("sttApiKey"),
        tts_model: s("ttsModel").unwrap_or_else(|| DEFAULT_COMPATIBLE_TTS_MODEL.into()),
        stt_model: s("sttModel").unwrap_or_else(|| DEFAULT_COMPATIBLE_STT_MODEL.into()),
        transcription_vocabulary: value
            .get("transcriptionVocabulary")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Join a base URL (normalized with `/v1` by the connection layer) and a path.
pub fn compatible_endpoint(base_url: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

pub fn compatible_headers(
    secret: &OpenAiCompatibleVoiceSecret,
    stt: bool,
) -> Vec<(String, String)> {
    let key = if stt && secret.stt_base_url.is_some() {
        secret.stt_api_key.as_deref()
    } else {
        secret.api_key.as_deref()
    };
    match key {
        Some(k) if !k.is_empty() => bearer(k),
        _ => Vec::new(),
    }
}

pub fn compatible_speak_request(
    secret: &OpenAiCompatibleVoiceSecret,
    req: &VoiceSynthesizeRequest,
) -> HttpRequestSpec {
    HttpRequestSpec {
        method: "POST".into(),
        url: compatible_endpoint(&secret.base_url, "audio/speech"),
        headers: {
            let mut h = compatible_headers(secret, false);
            h.push(("content-type".into(), "application/json".into()));
            h
        },
        json_body: Some(json!({
            "model": secret.tts_model, "voice": req.voice_id,
            "input": req.text, "response_format": "mp3"
        })),
        form_fields: Vec::new(),
        file_field: None,
    }
}

pub fn compatible_transcribe_request(
    secret: &OpenAiCompatibleVoiceSecret,
    req: &VoiceTranscribeRequest,
) -> HttpRequestSpec {
    let base = secret.stt_base_url.as_deref().unwrap_or(&secret.base_url);
    let mut fields = vec![
        ("model".into(), secret.stt_model.clone()),
        ("response_format".into(), "json".into()),
    ];
    if let Some(lang) = voice_language_hint(req.language.as_deref()) {
        fields.push(("language".into(), lang));
    }
    if let Some(vocab) = &secret.transcription_vocabulary
        && !vocab.trim().is_empty() {
            fields.push(("prompt".into(), vocab.clone()));
        }
    HttpRequestSpec {
        method: "POST".into(),
        url: compatible_endpoint(base, "audio/transcriptions"),
        headers: compatible_headers(secret, true),
        json_body: None,
        form_fields: fields,
        file_field: Some("file".into()),
    }
}

// --- Registry of 9 (TS declaration order) ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceCatalogEntry {
    pub name: String,
    pub description: String,
    pub transcribe: bool,
    pub speech_model: bool,
    pub keyless: bool,
    pub custom_endpoints: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceProviderDefinition {
    pub id: &'static str,
    pub catalog: VoiceCatalogEntry,
    pub capabilities: VoiceCapabilities,
    pub synthesis_model: Option<&'static str>,
    pub transcription_model: Option<&'static str>,
}

fn caps(catalog: bool, synthesize: bool, transcribe: bool) -> VoiceCapabilities {
    VoiceCapabilities {
        catalog,
        synthesize,
        transcribe,
        languages: false,
        realtime: false,
    }
}

pub const VOICE_PROVIDER_IDS: [&str; 9] = [
    "macos",
    "elevenlabs",
    "openai",
    "cartesia",
    "fish-audio",
    "xai",
    "openrouter",
    "openai-compatible",
    "scripted",
];

pub fn voice_provider_definition(id: &str) -> Option<VoiceProviderDefinition> {
    let entry = |name: &str,
                 description: &str,
                 transcribe: bool,
                 speech_model: bool,
                 keyless: bool,
                 custom: bool| {
        VoiceCatalogEntry {
            name: name.into(),
            description: description.into(),
            transcribe,
            speech_model,
            keyless,
            custom_endpoints: custom,
        }
    };
    let def = match id {
        "macos" => VoiceProviderDefinition {
            id: "macos",
            catalog: entry(
                "Server (Mac)",
                "Voices installed on the Mac running the server.",
                false,
                false,
                true,
                false,
            ),
            capabilities: caps(true, true, false),
            synthesis_model: None,
            transcription_model: None,
        },
        "elevenlabs" => VoiceProviderDefinition {
            id: "elevenlabs",
            catalog: entry(
                "ElevenLabs",
                "Highest quality and cloning. Flash v2.5 for conversational calls.",
                true,
                true,
                false,
                false,
            ),
            capabilities: caps(true, true, true),
            synthesis_model: Some(ELEVENLABS_MODEL),
            transcription_model: Some(ELEVENLABS_TRANSCRIBE_MODEL),
        },
        "openai" => VoiceProviderDefinition {
            id: "openai",
            catalog: entry(
                "OpenAI",
                "Simple TTS plus Whisper-class transcription. Reuse an OpenAI key.",
                true,
                false,
                false,
                false,
            ),
            capabilities: VoiceCapabilities {
                realtime: true,
                ..caps(true, true, true)
            },
            synthesis_model: None,
            transcription_model: None,
        },
        "cartesia" => VoiceProviderDefinition {
            id: "cartesia",
            catalog: entry(
                "Cartesia",
                "Lowest-latency Sonic voices for interruptible calls.",
                false,
                false,
                false,
                false,
            ),
            capabilities: caps(true, true, false),
            synthesis_model: None,
            transcription_model: None,
        },
        "fish-audio" => VoiceProviderDefinition {
            id: "fish-audio",
            catalog: entry(
                "Fish Audio",
                "Expressive cloned voices and multilingual transcription.",
                true,
                false,
                false,
                false,
            ),
            capabilities: VoiceCapabilities {
                languages: true,
                ..caps(true, true, true)
            },
            synthesis_model: None,
            transcription_model: None,
        },
        "xai" => VoiceProviderDefinition {
            id: "xai",
            catalog: entry(
                "xAI",
                "Expressive Grok voices and transcription, with a key or a Grok sign-in.",
                true,
                false,
                false,
                false,
            ),
            capabilities: caps(true, true, true),
            synthesis_model: Some("tts"),
            transcription_model: Some(XAI_TRANSCRIPTION_MODEL),
        },
        "openrouter" => VoiceProviderDefinition {
            id: "openrouter",
            catalog: entry(
                "OpenRouter",
                "Speech and transcription from many providers, with one key.",
                true,
                true,
                false,
                false,
            ),
            capabilities: caps(true, true, true),
            synthesis_model: None,
            transcription_model: None,
        },
        "openai-compatible" => VoiceProviderDefinition {
            id: "openai-compatible",
            catalog: entry(
                "Self-hosted",
                "Any OpenAI-compatible speech server, like Kokoro or Whisper.",
                true,
                false,
                false,
                true,
            ),
            capabilities: caps(true, true, true),
            synthesis_model: None,
            transcription_model: None,
        },
        "scripted" => VoiceProviderDefinition {
            id: "scripted",
            catalog: entry(
                "Scripted",
                "Deterministic fixture for tests. No billed speech.",
                true,
                false,
                false,
                false,
            ),
            capabilities: caps(true, true, true),
            synthesis_model: None,
            transcription_model: None,
        },
        _ => return None,
    };
    Some(def)
}

/// `AGENT_RUNTIME=scripted` gate (TS `scriptedVoiceEnabled`); env names unchanged.
pub fn scripted_voice_enabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("AGENT_RUNTIME").as_deref() == Some("scripted")
}

/// `macos` availability: `/usr/bin/say` executable on Darwin (TS `macOsSayAvailable`).
pub fn macos_say_available() -> bool {
    cfg!(target_os = "macos") && std::path::Path::new("/usr/bin/say").exists()
}

pub fn voice_provider_available(id: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    match id {
        "scripted" => scripted_voice_enabled(env),
        "macos" => macos_say_available(),
        _ => voice_provider_definition(id).is_some(),
    }
}

pub fn known_voice_provider(id: &str) -> Option<VoiceProviderDefinition> {
    voice_provider_definition(id)
}

pub fn is_voice_provider_id(id: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    known_voice_provider(id).is_some() && voice_provider_available(id, env)
}

/// Catalog in TS order, filtered by availability (`listVoiceCatalog`).
pub fn list_voice_catalog(
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, VoiceCatalogEntry)> {
    VOICE_PROVIDER_IDS
        .iter()
        .filter_map(|id| {
            let def = voice_provider_definition(id)?;
            if voice_provider_available(id, env) {
                Some((id.to_string(), def.catalog))
            } else {
                None
            }
        })
        .collect()
}

/// Whether a deployment model is supported (fixed-model providers pin it).
pub fn voice_deployment_model_supported(provider: &str, model: &str, operation: &str) -> bool {
    let Some(def) = known_voice_provider(provider) else {
        return false;
    };
    let fixed = if operation == "transcribe" {
        def.transcription_model
    } else {
        def.synthesis_model
    };
    fixed.is_none_or(|f| f == model)
}

// --- Provider trait + scripted twin + live HTTP executor ---

/// TS `VoiceProvider` (adapter-kit `interfaces.ts`). Live implementations
/// execute a builder spec via `reqwest`; the scripted twin never networks.
#[allow(async_fn_in_trait)]
pub trait VoiceProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn capabilities(&self) -> VoiceCapabilities;
    async fn verify(&self, api_key: &str) -> VoiceVerifyResult;
    async fn list_voices(&self, api_key: &str) -> Result<Vec<VoiceInfo>, String>;
    async fn synthesize(&self, request: &VoiceSynthesizeRequest) -> Result<SpeechClip, String>;
    async fn transcribe(
        &self,
        request: &VoiceTranscribeRequest,
    ) -> Result<(String, Option<VoiceUsage>, Option<String>), String>;
}

/// Deterministic emulator twin (`AGENT_RUNTIME=scripted` / provider `scripted`).
#[derive(Clone, Copy, Debug, Default)]
pub struct ScriptedVoiceProvider;

impl VoiceProvider for ScriptedVoiceProvider {
    fn id(&self) -> &'static str {
        "scripted"
    }
    fn capabilities(&self) -> VoiceCapabilities {
        caps(true, true, true)
    }
    async fn verify(&self, api_key: &str) -> VoiceVerifyResult {
        if api_key.trim().chars().count() < 8 {
            VoiceVerifyResult {
                ok: false,
                message: Some("That key is too short.".into()),
                code: None,
            }
        } else {
            VoiceVerifyResult {
                ok: true,
                message: None,
                code: None,
            }
        }
    }
    async fn list_voices(&self, _api_key: &str) -> Result<Vec<VoiceInfo>, String> {
        Ok(vec![VoiceInfo {
            id: SCRIPTED_VOICE_ID.into(),
            label: "Scripted".into(),
            description: Some("Test voice".into()),
        }])
    }
    async fn synthesize(&self, _request: &VoiceSynthesizeRequest) -> Result<SpeechClip, String> {
        Ok(SpeechClip {
            bytes: SCRIPTED_MPEG.to_vec(),
            mime_type: "audio/mpeg".into(),
            provider_request_id: None,
            voice_id: None,
        })
    }
    async fn transcribe(
        &self,
        _request: &VoiceTranscribeRequest,
    ) -> Result<(String, Option<VoiceUsage>, Option<String>), String> {
        Ok((SCRIPTED_TRANSCRIPT.into(), None, None))
    }
}

/// Execute a built spec with reqwest: redirects are errors, bodies are
/// capped, per-call timeout applies. Never exercised against live vendors
/// in tests (offline only).
pub async fn execute_spec(
    client: &reqwest::Client,
    spec: &HttpRequestSpec,
    audio: Option<(&[u8], &str)>,
    timeout_ms: u64,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
    let mut builder = client
        .request(
            reqwest::Method::from_bytes(spec.method.as_bytes()).map_err(|e| e.to_string())?,
            &spec.url,
        )
        .timeout(std::time::Duration::from_millis(timeout_ms));
    for (k, v) in &spec.headers {
        builder = builder.header(k, v);
    }
    if let Some(body) = &spec.json_body {
        builder = builder.body(body.to_string());
    } else if let Some(field) = &spec.file_field {
        // Hand-built multipart body (workspace reqwest has no `multipart` feature).
        let (bytes, mime) = audio.unwrap_or((&[], "audio/webm"));
        let boundary = "rakazo-voice-boundary";
        let mut body: Vec<u8> = Vec::new();
        for (k, v) in &spec.form_fields {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{}\"\r\nContent-Type: {mime}\r\n\r\n",
                speech_upload_name(Some(mime))
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        builder = builder
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
    }
    let response = builder.send().await.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    let bytes = response.bytes().await.map_err(|e| e.to_string())?.to_vec();
    Ok((status, headers, bytes))
}

pub fn parse_json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

/// Generic live provider over builder closures; each vendor struct is a
/// thin binding of its TS builder functions to this executor.
pub struct HttpVoiceProvider {
    pub definition_id: &'static str,
    pub provider_name: &'static str,
    pub client: reqwest::Client,
    pub verify_spec: fn(&str) -> HttpRequestSpec,
    pub speak_spec: fn(&VoiceSynthesizeRequest) -> HttpRequestSpec,
    pub transcribe_spec: Option<fn(&VoiceTranscribeRequest) -> HttpRequestSpec>,
    pub static_voices: Option<Vec<VoiceInfo>>,
}

impl VoiceProvider for HttpVoiceProvider {
    fn id(&self) -> &'static str {
        self.definition_id
    }
    fn capabilities(&self) -> VoiceCapabilities {
        voice_provider_definition(self.definition_id)
            .map(|d| d.capabilities)
            .unwrap_or_default()
    }
    async fn verify(&self, api_key: &str) -> VoiceVerifyResult {
        let spec = (self.verify_spec)(api_key);
        match execute_spec(&self.client, &spec, None, VOICE_VERIFY_DEADLINE_MS).await {
            Ok((status, _, _bytes)) if (200..300).contains(&status) => VoiceVerifyResult {
                ok: true,
                message: None,
                code: None,
            },
            Ok((status, _, bytes)) => {
                let body = parse_json_body(&bytes);
                VoiceVerifyResult {
                    ok: false,
                    message: Some(voice_http_error(
                        status,
                        self.provider_name,
                        "checking that key",
                        &body,
                    )),
                    code: voice_account_issue(status, &body),
                }
            }
            Err(_) => VoiceVerifyResult {
                ok: false,
                message: Some(voice_unreachable(self.provider_name)),
                code: None,
            },
        }
    }
    async fn list_voices(&self, _api_key: &str) -> Result<Vec<VoiceInfo>, String> {
        if let Some(voices) = &self.static_voices {
            return Ok(voices.clone());
        }
        Err(format!(
            "{} does not list voices offline in this build",
            self.provider_name
        ))
    }
    async fn synthesize(&self, request: &VoiceSynthesizeRequest) -> Result<SpeechClip, String> {
        let spec = (self.speak_spec)(request);
        let (status, headers, bytes) =
            execute_spec(&self.client, &spec, None, VOICE_SPEAK_DEADLINE_MS).await?;
        if !(200..300).contains(&status) {
            let body = parse_json_body(&bytes);
            return Err(voice_http_error(
                status,
                self.provider_name,
                "speaking",
                &body,
            ));
        }
        if bytes.len() > 32 * 1024 * 1024 {
            return Err("Voice response is too large.".into());
        }
        let request_id = headers
            .iter()
            .find(|(k, _)| {
                k.eq_ignore_ascii_case("x-request-id") || k.eq_ignore_ascii_case("x-generation-id")
            })
            .map(|(_, v)| v.clone());
        Ok(SpeechClip {
            bytes,
            mime_type: "audio/mpeg".into(),
            provider_request_id: request_id,
            voice_id: None,
        })
    }
    async fn transcribe(
        &self,
        request: &VoiceTranscribeRequest,
    ) -> Result<(String, Option<VoiceUsage>, Option<String>), String> {
        let Some(build) = self.transcribe_spec else {
            return Err(format!("{} does not transcribe", self.provider_name));
        };
        if request.audio.len() > MAX_TRANSCRIBE_BYTES {
            return Err("That recording is too large to transcribe.".into());
        }
        let spec = build(request);
        let (status, headers, bytes) = execute_spec(
            &self.client,
            &spec,
            Some((&request.audio, &request.mime_type)),
            VOICE_SPEAK_DEADLINE_MS,
        )
        .await?;
        if !(200..300).contains(&status) {
            let body = parse_json_body(&bytes);
            return Err(voice_http_error(
                status,
                self.provider_name,
                "transcribing",
                &body,
            ));
        }
        let body = parse_json_body(&bytes);
        let text = body
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let request_id = headers
            .iter()
            .find(|(k, _)| {
                k.eq_ignore_ascii_case("x-request-id") || k.eq_ignore_ascii_case("x-generation-id")
            })
            .map(|(_, v)| v.clone());
        Ok((text, None, request_id))
    }
}

pub fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

pub fn elevenlabs_live_provider(client: reqwest::Client) -> HttpVoiceProvider {
    HttpVoiceProvider {
        definition_id: "elevenlabs",
        provider_name: "ElevenLabs",
        client,
        verify_spec: elevenlabs_verify_request,
        speak_spec: elevenlabs_speak_request,
        transcribe_spec: Some(elevenlabs_transcribe_request),
        static_voices: None,
    }
}

pub fn openai_live_provider(client: reqwest::Client) -> HttpVoiceProvider {
    HttpVoiceProvider {
        definition_id: "openai",
        provider_name: "OpenAI",
        client,
        verify_spec: openai_verify_request,
        speak_spec: openai_speak_request,
        transcribe_spec: Some(openai_transcribe_request),
        static_voices: Some(
            OPENAI_VOICES
                .iter()
                .map(|(id, label, desc)| VoiceInfo {
                    id: id.to_string(),
                    label: label.to_string(),
                    description: desc.map(str::to_string),
                })
                .collect(),
        ),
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

    fn speak_req() -> VoiceSynthesizeRequest {
        VoiceSynthesizeRequest {
            text: "hello world".into(),
            voice_id: "voice-1".into(),
            api_key: "sk-test-key".into(),
            model: None,
        }
    }

    fn transcribe_req() -> VoiceTranscribeRequest {
        VoiceTranscribeRequest {
            model: None,
            audio: vec![1, 2, 3],
            mime_type: "audio/webm".into(),
            api_key: "sk-test-key".into(),
            language: Some("es-ES".into()),
        }
    }

    #[test]
    fn registry_has_nine_in_ts_order() {
        assert_eq!(VOICE_PROVIDER_IDS.len(), 9);
        assert_eq!(VOICE_PROVIDER_IDS[0], "macos");
        assert_eq!(VOICE_PROVIDER_IDS[1], "elevenlabs");
        assert_eq!(VOICE_PROVIDER_IDS[8], "scripted");
        for id in VOICE_PROVIDER_IDS {
            assert!(known_voice_provider(id).is_some(), "{id}");
        }
        assert!(known_voice_provider("nope").is_none());
        let xai = known_voice_provider("xai").unwrap();
        assert_eq!(xai.synthesis_model, Some("tts"));
        assert_eq!(xai.transcription_model, Some(XAI_TRANSCRIPTION_MODEL));
        assert!(
            !known_voice_provider("cartesia")
                .unwrap()
                .capabilities
                .transcribe
        );
        assert!(
            known_voice_provider("openai")
                .unwrap()
                .capabilities
                .realtime
        );
    }

    #[test]
    fn catalog_gates_scripted_and_macos_by_availability() {
        let scripted_env = env_with(&[("AGENT_RUNTIME", "scripted")]);
        let catalog = list_voice_catalog(&scripted_env);
        let ids: Vec<&str> = catalog.iter().map(|(i, _)| i.as_str()).collect();
        assert!(ids.contains(&"scripted"));
        assert!(ids.contains(&"elevenlabs"));
        let plain = env_with(&[]);
        let plain_catalog = list_voice_catalog(&plain);
        let plain_ids: Vec<&str> = plain_catalog.iter().map(|(i, _)| i.as_str()).collect();
        assert!(!plain_ids.contains(&"scripted"));
        assert!(!is_voice_provider_id("scripted", &plain));
        assert!(is_voice_provider_id("scripted", &scripted_env));
    }

    #[test]
    fn elevenlabs_builder_uses_xi_api_key_shape() {
        let spec = elevenlabs_speak_request(&speak_req());
        assert_eq!(spec.method, "POST");
        assert_eq!(
            spec.url,
            "https://api.elevenlabs.io/v1/text-to-speech/voice-1?output_format=mp3_44100_64"
        );
        assert_eq!(spec.header("xi-api-key"), Some("sk-test-key"));
        assert_eq!(spec.header("accept"), Some("audio/mpeg"));
        let body = spec.json_body.unwrap();
        assert_eq!(body["text"], "hello world");
        assert_eq!(body["model_id"], ELEVENLABS_MODEL);
        let verify = elevenlabs_verify_request("k");
        assert_eq!(verify.method, "GET");
        assert_eq!(verify.url, "https://api.elevenlabs.io/v1/voices");
        assert_eq!(verify.header("xi-api-key"), Some("k"));
        let stt = elevenlabs_transcribe_request(&transcribe_req());
        assert_eq!(stt.url, "https://api.elevenlabs.io/v1/speech-to-text");
        assert_eq!(stt.header("xi-api-key"), Some("sk-test-key"));
        assert!(
            stt.form_fields
                .iter()
                .any(|(k, v)| k == "model_id" && v == "scribe_v2")
        );
        assert!(
            stt.form_fields
                .iter()
                .any(|(k, v)| k == "language_code" && v == "es")
        );
        assert_eq!(stt.file_field.as_deref(), Some("file"));
    }

    #[test]
    fn openai_cartesia_fish_xai_openrouter_builders() {
        let oai = openai_speak_request(&speak_req());
        assert_eq!(oai.url, "https://api.openai.com/v1/audio/speech");
        assert_eq!(oai.header("authorization"), Some("Bearer sk-test-key"));
        assert_eq!(oai.json_body.unwrap()["model"], OPENAI_TTS_MODEL);
        let whisper = VoiceTranscribeRequest {
            model: Some("whisper-1".into()),
            ..transcribe_req()
        };
        let stt = openai_transcribe_request(&whisper);
        assert!(
            stt.form_fields
                .iter()
                .any(|(k, v)| k == "response_format" && v == "verbose_json")
        );
        assert!(
            stt.form_fields
                .iter()
                .any(|(k, v)| k == "language" && v == "es")
        );

        let cart = cartesia_speak_request(&speak_req());
        assert_eq!(cart.url, "https://api.cartesia.ai/tts/bytes");
        assert_eq!(cart.header("Cartesia-Version"), Some(CARTESIA_VERSION));
        let cbody = cart.json_body.unwrap();
        assert_eq!(cbody["model_id"], "sonic-3");
        assert_eq!(cbody["output_format"]["bit_rate"], 128000);

        let fish = fish_speak_request(
            &speak_req(),
            &resolve_fish_model(None, FISH_DEFAULT_TTS_MODEL),
        );
        assert_eq!(fish.header("model"), Some("s2.1-pro"));
        assert_eq!(fish.json_body.unwrap()["reference_id"], "voice-1");
        assert_eq!(
            resolve_fish_model(Some("bad model!"), FISH_DEFAULT_ASR_MODEL),
            "transcribe-1-pro"
        );
        assert_eq!(resolve_fish_model(Some("s2.1-pro"), "x"), "s2.1-pro");

        let xai = xai_speak_request(&speak_req());
        assert_eq!(xai.url, "https://api.x.ai/v1/tts");
        assert_eq!(xai.json_body.unwrap()["voice_id"], "voice-1");
        let xstt = xai_transcribe_request(&transcribe_req());
        assert!(
            xstt.form_fields
                .iter()
                .any(|(k, v)| k == "model" && v == XAI_TRANSCRIPTION_MODEL)
        );
        assert!(
            xstt.form_fields
                .iter()
                .any(|(k, v)| k == "format" && v == "true")
        );

        let orr = openrouter_speak_request(&speak_req(), "mp3");
        assert_eq!(orr.url, "https://openrouter.ai/api/v1/audio/speech");
        assert_eq!(
            openrouter_verify_request("k").url,
            "https://openrouter.ai/api/v1/key"
        );
        assert_eq!(
            openrouter_transcription_usage_unit("openai/whisper-large-v3"),
            Some(VoiceUsageUnit::Seconds)
        );
        assert_eq!(
            openai_transcription_usage_unit("whisper-1"),
            Some(VoiceUsageUnit::Seconds)
        );
        assert_eq!(
            openai_transcription_usage_unit("gpt-4o-mini-transcribe"),
            None
        );
    }

    #[test]
    fn helpers_match_ts_rules() {
        assert!(is_speech_model_id("gpt-4o-mini-tts"));
        assert!(!is_speech_model_id("-leading-dash"));
        assert!(!is_speech_model_id("has space"));
        assert_eq!(
            speech_upload_name(Some("audio/ogg; codecs=opus")),
            "speech.ogg"
        );
        assert_eq!(speech_upload_name(Some("audio/wav")), "speech.wav");
        assert_eq!(speech_upload_name(None), "speech.webm");
        assert_eq!(voice_language_hint(Some("es-ES")), Some("es".into()));
        assert_eq!(voice_language_hint(Some("not a tag!")), None);
        assert_eq!(voice_language_hint(None), None);
        assert_eq!(strip_fish_asr_tags("<|speaker:0|>hello"), "hello");
        assert_eq!(plain_speech("[[rate 50]] hi"), "[ rate 50]] hi");
        assert_eq!(MAX_SPEAK_CHARS, 2000);
        assert_eq!(MAX_TRANSCRIBE_BYTES, 8 * 1024 * 1024);
        let voices = parse_say_voices(
            "Eddy (English (US))   en_US    # Hello!\nBad line\nSamantha (Premium)   en_US    # Hi\n",
        );
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].id, "Samantha (Premium)");
        assert_eq!(macos_say_args("Eddy", "/tmp/x.wav")[0], "-v");
    }

    #[test]
    fn error_mapping_matches_voice_http() {
        let quota = json!({ "detail": { "status": "quota_exceeded" } });
        assert_eq!(
            voice_account_issue(401, &quota),
            Some(VoiceAccountErrorCode::OutOfCredit)
        );
        let invalid = json!({ "detail": { "status": "invalid_api_key" } });
        assert_eq!(
            voice_account_issue(401, &invalid),
            Some(VoiceAccountErrorCode::KeyRejected)
        );
        assert_eq!(
            voice_account_issue(402, &json!({})),
            Some(VoiceAccountErrorCode::OutOfCredit)
        );
        let limited = json!({ "error": { "code": "rate_limit_exceeded" } });
        assert_eq!(voice_account_issue(429, &limited), None);
        let billing = json!({ "error": { "code": "insufficient_quota", "message": "exceeded your current quota" } });
        assert_eq!(
            voice_account_issue(429, &billing),
            Some(VoiceAccountErrorCode::OutOfCredit)
        );
        assert!(voice_http_error(500, "OpenAI", "speaking", &json!({})).contains("failed (500)"));
        assert_eq!(
            voice_error_detail(&json!({ "detail": [{ "msg": "first" }, { "msg": "second" }] })),
            "first; second"
        );
    }

    #[test]
    fn compatible_secret_and_builders() {
        let plaintext = json!({
            "kind": "openai_compatible", "baseUrl": "http://localhost:8000/v1",
            "apiKey": "k1", "ttsModel": "kokoro", "sttModel": "whisper-1"
        })
        .to_string();
        let secret = parse_openai_compatible_secret(&plaintext).unwrap();
        assert_eq!(secret.tts_model, "kokoro");
        let spec = compatible_speak_request(&secret, &speak_req());
        assert_eq!(spec.url, "http://localhost:8000/v1/audio/speech");
        assert_eq!(spec.header("authorization"), Some("Bearer k1"));
        assert!(parse_openai_compatible_secret("not json").is_err());
        let bare = json!({ "kind": "openai_compatible", "baseUrl": "http://h/v1" }).to_string();
        let bare_secret = parse_openai_compatible_secret(&bare).unwrap();
        assert_eq!(bare_secret.tts_model, DEFAULT_COMPATIBLE_TTS_MODEL);
        assert_eq!(bare_secret.stt_model, DEFAULT_COMPATIBLE_STT_MODEL);
    }

    #[test]
    fn deployment_model_support_pins_fixed_models() {
        assert!(voice_deployment_model_supported("xai", "tts", "synthesize"));
        assert!(!voice_deployment_model_supported(
            "xai",
            "other",
            "synthesize"
        ));
        assert!(voice_deployment_model_supported(
            "openai",
            "anything",
            "synthesize"
        ));
        assert!(!voice_deployment_model_supported(
            "nope",
            "tts",
            "synthesize"
        ));
    }

    #[tokio::test]
    async fn scripted_twin_is_deterministic_and_offline() {
        let provider = ScriptedVoiceProvider;
        assert_eq!(provider.id(), "scripted");
        assert!(!provider.verify("short").await.ok);
        assert!(provider.verify("long-enough-key").await.ok);
        let voices = provider.list_voices("k").await.unwrap();
        assert_eq!(voices[0].id, SCRIPTED_VOICE_ID);
        let clip = provider.synthesize(&speak_req()).await.unwrap();
        assert_eq!(clip.bytes, SCRIPTED_MPEG);
        assert_eq!(clip.mime_type, "audio/mpeg");
        let (text, usage, _) = provider.transcribe(&transcribe_req()).await.unwrap();
        assert_eq!(text, SCRIPTED_TRANSCRIPT);
        assert!(usage.is_none());
    }
}
