//! Wave 9 batch 2 voice + phone-call procedures (13 client-called from
//! the Wave-7 gap inventory): `voice/catalog|status|credentials|
//! connect|disconnect|setVoice|setSpeechModel|voices|models|prepare`
//! and `phoneCalls/transcript|end|say`. TS sources: routes
//! `apps/api/src/routes/account.ts` (voice block), behaviour in
//! `apps/api/src/calls/voice.ts` + `voice-model-connection.ts` +
//! `voice-catalog-cache.ts`, phone routes in
//! `apps/api/src/phone-calls/phone-call-routes.ts` delegating to
//! `PhoneCallService` (`packages/adapters/src/phone-calls/
//! phone-call-service.ts`); contracts `models/models-rpc.ts` voice
//! block, `models/voice.ts`, `phone-calls/phone-calls.ts`.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC
//! `{"json": ...}` envelope with typed `rpc::RpcError` errors, like
//! the sibling routers. Voice provider dispatch shapes come from the
//! `rakazo-adapters` `voice_providers` builders (pure request specs;
//! the scripted twin serves tests offline); provider verify/list
//! calls for live vendors are the Wave-8 seam — connect applies the
//! TS key rules (unknown provider, server URL, minimum key length,
//! speech-model id) and the scripted verify rule, and accepts other
//! providers after those checks. `accountVoiceCatalog`'s
//! model-connection decoration has no model-credential store in this
//! module, so `modelConnection` flags are stripped exactly as TS
//! strips them when an account has no connection to list. Phone
//! calls live behind the `telephony` emulator twin: `place_call` is
//! the internal seam the bot tool drives in TS (no place/list RPC
//! exists in the contract); transcript/end/say mirror
//! `PhoneCallService` including the 600-line transcript cap.
//!
//! Auth: every procedure is `signedIn` in TS. Mount with
//! [`router_with_guard`] so `auth_guard` resolves the actor; the
//! plain [`router`] falls back to the fixture actor
//! `user_fixture`/`space_fixture` (see `rpc_memory2`).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_adapters::{
    telephony::{
        DEFAULT_MAX_CALL_MINUTES, PhoneStreamTarget, PlacePhoneCallRequest, TelephonyEmulator,
        TelephonyProvider, ensure_emulator_allowed,
    },
    voice_providers::{
        OPENAI_VOICES, SCRIPTED_VOICE_ID, VoiceProviderDefinition, is_speech_model_id,
        macos_say_available, voice_provider_definition,
    },
};
use rakazo_contracts::{
    ids::{Actor, Id},
    models::{VoiceCatalogEntry, VoiceCredential, VoiceInfo, VoiceModelInfo, VoiceStatus},
    spaces::SettingsScope,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

const SEED_TIME_MS: i64 = 1_766_227_200_000; // 2025-12-11T00:00:00Z
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
const FIXTURE_BOT: &str = "bot_fixture_voice";
/// TS `MIN_VOICE_API_KEY_LENGTH` (contracts `models/voice.ts`).
const MIN_VOICE_API_KEY_LENGTH: usize = 8;
/// TS `MAX_TRANSCRIPTION_VOCABULARY_LENGTH`.
const MAX_TRANSCRIPTION_VOCABULARY_LENGTH: usize = 500;
/// TS `PHONE_CALL_MAX_LINES`.
const PHONE_CALL_MAX_LINES: usize = 600;
/// TS `PHONE_CALL_SAY_MAX_CHARS`.
const PHONE_CALL_SAY_MAX_CHARS: usize = 1000;
/// TS voice `prepare` contract text cap.
const PREPARE_MAX_CHARS: usize = 20_000;
const OPENAI_COMPATIBLE_PROVIDER_ID: &str = "openai-compatible";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: 409,
    }
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
    }
}

fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn parse_input<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| bad_request(format!("Input validation failed: {err}")))
}

/// TS catalog flag row (`catalog:` blocks in
/// `packages/adapters/src/providers/voice/*-voice.ts`). Only `true`
/// flags are carried; absent flags stay absent on the wire.
#[derive(Clone, Copy, Default)]
struct CatalogFlags {
    transcription_vocabulary: bool,
    keyless: bool,
    server_endpoint: bool,
    speech_model: bool,
    model_connection: bool,
    languages: bool,
    speech_models: bool,
    freeform_voice: bool,
}

fn catalog_flags(provider: &str) -> CatalogFlags {
    match provider {
        "macos" => CatalogFlags {
            keyless: true,
            ..CatalogFlags::default()
        },
        "elevenlabs" => CatalogFlags {
            speech_model: true,
            ..CatalogFlags::default()
        },
        "fish-audio" => CatalogFlags {
            speech_model: true,
            languages: true,
            ..CatalogFlags::default()
        },
        "xai" => CatalogFlags {
            model_connection: true,
            ..CatalogFlags::default()
        },
        "openrouter" => CatalogFlags {
            speech_model: true,
            speech_models: true,
            freeform_voice: true,
            model_connection: true,
            ..CatalogFlags::default()
        },
        "openai-compatible" => CatalogFlags {
            transcription_vocabulary: true,
            server_endpoint: true,
            freeform_voice: true,
            ..CatalogFlags::default()
        },
        _ => CatalogFlags::default(),
    }
}

/// TS `voiceCatalogEntry` over the local flag table; the definition
/// (name/description/transcribe) comes from the adapters registry.
fn catalog_entry(def: &VoiceProviderDefinition) -> VoiceCatalogEntry {
    let flags = catalog_flags(def.id);
    let on = |value: bool| if value { Some(true) } else { None };
    VoiceCatalogEntry {
        id: def.id.to_string(),
        name: def.catalog.name.clone(),
        // TS fish-audio catalog copy wins over the adapters twin.
        description: if def.id == "fish-audio" {
            "Voice models, cloning, and expressive speech with optional transcription.".to_string()
        } else {
            def.catalog.description.clone()
        },
        transcribe: def.catalog.transcribe,
        transcription_vocabulary: on(flags.transcription_vocabulary),
        keyless: on(flags.keyless),
        server_endpoint: on(flags.server_endpoint),
        speech_model: on(flags.speech_model),
        // `accountVoiceCatalog` strips this until connections exist.
        model_connection: None,
        model_connections: None,
        model_sign_in: None,
        languages: on(flags.languages),
        speech_models: on(flags.speech_models),
        freeform_voice: on(flags.freeform_voice),
    }
}

#[derive(Debug, Clone)]
struct CredRecord {
    id: String,
    user_id: String,
    provider: String,
    /// Server-side only; never serialized (credential DTOs omit it).
    #[allow(dead_code)]
    api_key: String,
    has_key: bool,
    model_credential_id: Option<String>,
    endpoint: String,
    stt_endpoint: String,
    tts_model: String,
    stt_model: String,
    transcription_vocabulary: Option<String>,
    seq: u64,
}

#[derive(Debug, Clone, Default)]
struct PrefRecord {
    voice_id: String,
    speech_model: String,
}

#[derive(Debug, Clone)]
struct CallLine {
    speaker: String,
    text: String,
    at_ms: i64,
}

#[derive(Debug, Clone)]
struct CallRecord {
    user_id: String,
    space_id: String,
    status: String,
    lines: Vec<CallLine>,
    created_ms: i64,
    connected_ms: Option<i64>,
    external_id: String,
}

#[derive(Debug)]
struct Inner {
    creds: Vec<CredRecord>,
    // (user, scope_key, credential_id) -> saved voice choice.
    prefs: HashMap<(String, String, String), PrefRecord>,
    // (user, scope_key) -> default credential id in that scope.
    defaults: HashMap<(String, String), String>,
    calls: HashMap<String, CallRecord>,
    bots: HashMap<String, String>, // bot id -> space id
    cred_seq: u64,
    call_seq: u64,
}

/// Seeded in-memory voice + phone-call store (offline seam; the
/// Postgres twins swap in behind [`Voice2Store`] later).
pub struct Voice2Store {
    inner: Mutex<Inner>,
    scripted_enabled: bool,
    emulator: Arc<TelephonyEmulator>,
}

impl Default for Voice2Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Voice2Store {
    pub fn new() -> Self {
        let scripted = std::env::var("AGENT_RUNTIME").ok().as_deref() == Some("scripted");
        Self::build(scripted)
    }

    /// Store with the scripted provider gate forced (tests).
    pub fn with_scripted(scripted_enabled: bool) -> Self {
        Self::build(scripted_enabled)
    }

    fn build(scripted_enabled: bool) -> Self {
        let mut inner = Inner {
            creds: Vec::new(),
            prefs: HashMap::new(),
            defaults: HashMap::new(),
            calls: HashMap::new(),
            bots: HashMap::new(),
            cred_seq: 0,
            call_seq: 0,
        };
        inner.bots.insert(FIXTURE_BOT.into(), FIXTURE_SPACE.into());
        let seed_call =
            |inner: &mut Inner, id: &str, status: &str, lines: Vec<CallLine>, offset_ms: i64| {
                inner.calls.insert(
                    id.to_string(),
                    CallRecord {
                        user_id: FIXTURE_USER.into(),
                        space_id: FIXTURE_SPACE.into(),
                        status: status.into(),
                        lines,
                        created_ms: SEED_TIME_MS + offset_ms,
                        connected_ms: Some(SEED_TIME_MS + offset_ms),
                        external_id: format!("CA-emulator-seed-{id}"),
                    },
                );
            };
        seed_call(
            &mut inner,
            "11111111-1111-4111-8111-111111111111",
            "connected",
            vec![
                CallLine {
                    speaker: "agent".into(),
                    text: "Hello, calling about order 42.".into(),
                    at_ms: 1_200,
                },
                CallLine {
                    speaker: "party".into(),
                    text: "Yes, hello.".into(),
                    at_ms: 3_400,
                },
            ],
            0,
        );
        seed_call(
            &mut inner,
            "22222222-2222-4222-8222-222222222222",
            "ended",
            vec![CallLine {
                speaker: "note".into(),
                text: "Pressed 1 for sales.".into(),
                at_ms: 800,
            }],
            60_000,
        );
        Self {
            inner: Mutex::new(inner),
            scripted_enabled,
            emulator: Arc::new(TelephonyEmulator::new()),
        }
    }

    fn provider_available(&self, provider: &str) -> bool {
        match provider {
            "scripted" => self.scripted_enabled,
            "macos" => macos_say_available(),
            _ => voice_provider_definition(provider).is_some(),
        }
    }

    fn is_voice_provider_id(&self, provider: &str) -> bool {
        voice_provider_definition(provider).is_some() && self.provider_available(provider)
    }

    pub fn dispatch(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("voice", "catalog") => self.catalog(),
            ("voice", "status") => {
                let input: ScopeInput = parse_input(input)?;
                self.status(actor, input.scope)
            }
            ("voice", "credentials") => {
                let input: ScopeInput = parse_input(input)?;
                self.credentials(actor, input.scope)
            }
            ("voice", "connect") => {
                let input: ConnectInput = parse_input(input)?;
                self.connect(actor, &input)
            }
            ("voice", "disconnect") => {
                let input: DisconnectInput = parse_input(input)?;
                self.disconnect(actor, &input)
            }
            ("voice", "setVoice") => {
                let input: SetVoiceInput = parse_input(input)?;
                self.set_voice(actor, &input)
            }
            ("voice", "setSpeechModel") => {
                let input: SetSpeechModelInput = parse_input(input)?;
                self.set_speech_model(actor, &input)
            }
            ("voice", "voices") => {
                let input: VoicesInput = parse_input(input)?;
                self.voices(actor, &input)
            }
            ("voice", "models") => {
                let input: ModelsInput = parse_input(input)?;
                self.models(actor, &input)
            }
            ("voice", "prepare") => {
                let input: PrepareInput = parse_input(input)?;
                self.prepare(actor, &input)
            }
            ("phoneCalls", "transcript") => {
                let input: CallInput = parse_input(input)?;
                self.transcript(actor, &input.call_id)
            }
            ("phoneCalls", "end") => {
                let input: CallInput = parse_input(input)?;
                self.end_call(actor, &input.call_id)?;
                Ok(Value::Null)
            }
            ("phoneCalls", "say") => {
                let input: SayInput = parse_input(input)?;
                self.say(actor, &input.call_id, &input.text)?;
                Ok(Value::Null)
            }
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ScopeInput {
    scope: Option<SettingsScope>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct ConnectInput {
    provider: String,
    api_key: String,
    model_credential_id: Option<String>,
    voice_id: Option<String>,
    speech_model: Option<String>,
    base_url: Option<String>,
    stt_base_url: Option<String>,
    stt_api_key: Option<String>,
    tts_model: Option<String>,
    stt_model: Option<String>,
    transcription_vocabulary: Option<String>,
    scope: Option<SettingsScope>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct DisconnectInput {
    provider: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SetVoiceInput {
    scope: Option<SettingsScope>,
    voice_id: String,
    provider: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SetSpeechModelInput {
    scope: Option<SettingsScope>,
    provider: String,
    speech_model: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct VoicesInput {
    scope: Option<SettingsScope>,
    provider: Option<String>,
    language: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ModelsInput {
    scope: Option<SettingsScope>,
    provider: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PrepareInput {
    text: String,
    voice_id: Option<String>,
    bot_id: Option<String>,
    scope: Option<SettingsScope>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct CallInput {
    call_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SayInput {
    call_id: String,
    text: String,
}

/// TS `speechModelValue`: blank clears, anything else must be a
/// header-safe model id.
fn speech_model_value(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !is_speech_model_id(trimmed) {
        return Err(bad_request("That speech model id is not valid."));
    }
    Ok(trimmed.to_string())
}

impl Voice2Store {
    /// TS `voicePreferenceTarget`: an explicit scope names its copy;
    /// omitted is the copy that applies (the Space's when it has a
    /// default, else the account's).
    fn resolve_scope_key(inner: &Inner, actor: &Actor, scope: Option<SettingsScope>) -> String {
        match scope {
            Some(SettingsScope::Account) => "account".to_string(),
            Some(SettingsScope::Space) => actor.space_id.as_str().to_string(),
            None => {
                let space_key = actor.space_id.as_str().to_string();
                if inner
                    .defaults
                    .contains_key(&(actor.user_id.as_str().to_string(), space_key.clone()))
                {
                    space_key
                } else {
                    "account".to_string()
                }
            }
        }
    }

    fn cred_by_id<'a>(inner: &'a Inner, user: &str, id: &str) -> Option<&'a CredRecord> {
        inner
            .creds
            .iter()
            .find(|row| row.user_id == user && row.id == id)
    }

    fn cred_by_provider<'a>(
        inner: &'a Inner,
        user: &str,
        provider: &str,
    ) -> Option<&'a CredRecord> {
        inner
            .creds
            .iter()
            .filter(|row| row.user_id == user && row.provider == provider)
            .max_by_key(|row| row.seq)
    }

    fn default_cred<'a>(
        inner: &'a Inner,
        actor: &Actor,
        scope_key: &str,
    ) -> Option<&'a CredRecord> {
        let id = inner
            .defaults
            .get(&(actor.user_id.as_str().to_string(), scope_key.to_string()))?;
        Self::cred_by_id(inner, actor.user_id.as_str(), id)
    }

    fn to_credential(
        &self,
        row: &CredRecord,
        pref: Option<&PrefRecord>,
        is_default: bool,
    ) -> VoiceCredential {
        let entry = voice_provider_definition(&row.provider).map(|def| catalog_entry(&def));
        VoiceCredential {
            id: id_of(&row.id),
            provider: row.provider.clone(),
            provider_name: entry.as_ref().map(|e| e.name.clone()),
            has_key: row.has_key,
            model_credential_id: row.model_credential_id.clone(),
            is_default,
            voice_id: pref.map(|p| p.voice_id.clone()).unwrap_or_default(),
            speech_model: pref.map(|p| p.speech_model.clone()).unwrap_or_default(),
            transcribe: entry.map(|e| e.transcribe).unwrap_or(false),
            endpoint: row.endpoint.clone(),
            stt_endpoint: row.stt_endpoint.clone(),
            tts_model: row.tts_model.clone(),
            stt_model: row.stt_model.clone(),
            transcription_vocabulary: row.transcription_vocabulary.clone(),
        }
    }

    /// TS `toVoiceStatus`.
    fn to_status(cred: Option<(&CredRecord, &PrefRecord)>) -> VoiceStatus {
        match cred {
            None => VoiceStatus {
                configured: false,
                ready: false,
                transcribe: false,
                provider: None,
                voice_id: String::new(),
            },
            Some((row, pref)) => VoiceStatus {
                configured: true,
                ready: !pref.voice_id.is_empty(),
                transcribe: voice_provider_definition(&row.provider)
                    .map(|def| def.catalog.transcribe)
                    .unwrap_or(false),
                provider: Some(row.provider.clone()),
                voice_id: pref.voice_id.clone(),
            },
        }
    }

    fn catalog(&self) -> Result<Value, RpcError> {
        let entries: Vec<VoiceCatalogEntry> = rakazo_adapters::voice_providers::VOICE_PROVIDER_IDS
            .iter()
            .filter(|id| self.provider_available(id))
            .filter_map(|id| voice_provider_definition(id).as_ref().map(catalog_entry))
            .collect();
        Ok(serde_json::to_value(entries).expect("catalog serializes"))
    }

    fn status(&self, actor: &Actor, scope: Option<SettingsScope>) -> Result<Value, RpcError> {
        let inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, scope);
        let found = Self::default_cred(&inner, actor, &key).map(|row| {
            let pref = inner
                .prefs
                .get(&(
                    actor.user_id.as_str().to_string(),
                    key.clone(),
                    row.id.clone(),
                ))
                .cloned()
                .unwrap_or_default();
            (row.clone(), pref)
        });
        let status = Self::to_status(found.as_ref().map(|(r, p)| (r, p)));
        Ok(serde_json::to_value(status).expect("status serializes"))
    }

    fn credentials(&self, actor: &Actor, scope: Option<SettingsScope>) -> Result<Value, RpcError> {
        let inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, scope);
        let user = actor.user_id.as_str().to_string();
        let mut rows: Vec<&CredRecord> = inner
            .creds
            .iter()
            .filter(|row| row.user_id == user)
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.seq));
        let out: Vec<VoiceCredential> = rows
            .iter()
            .map(|row| {
                let pref = inner
                    .prefs
                    .get(&(user.clone(), key.clone(), row.id.clone()));
                let is_default = inner
                    .defaults
                    .get(&(user.clone(), key.clone()))
                    .is_some_and(|id| id == &row.id);
                self.to_credential(row, pref, is_default)
            })
            .collect();
        Ok(serde_json::to_value(out).expect("credentials serialize"))
    }

    /// First voice a provider lists offline (scripted twin / static
    /// OpenAI list); live listings are the Wave-8 seam.
    fn first_listed_voice(&self, provider: &str) -> Option<String> {
        match provider {
            "scripted" => Some(SCRIPTED_VOICE_ID.to_string()),
            "openai" => OPENAI_VOICES.first().map(|(id, _, _)| (*id).to_string()),
            _ => None,
        }
    }

    fn connect(&self, actor: &Actor, input: &ConnectInput) -> Result<Value, RpcError> {
        let provider = input.provider.as_str();
        if !self.is_voice_provider_id(provider) {
            return Err(bad_request("Unknown voice provider."));
        }
        let flags = catalog_flags(provider);
        let compat = provider == OPENAI_COMPATIBLE_PROVIDER_ID;
        if compat && input.base_url.as_deref().unwrap_or("").trim().is_empty() {
            return Err(bad_request("Enter a server URL."));
        }
        if let Some(vocab) = &input.transcription_vocabulary
            && vocab.trim().chars().count() > MAX_TRANSCRIPTION_VOCABULARY_LENGTH
        {
            return Err(bad_request(format!(
                "Transcription vocabulary is too long (max {MAX_TRANSCRIPTION_VOCABULARY_LENGTH} characters)."
            )));
        }
        // TS `voiceCredentialPlaintext` key rules.
        let key_trimmed = input.api_key.trim();
        let linked = !compat && !flags.keyless && flags.model_connection && key_trimmed.is_empty();
        if !flags.keyless
            && !compat
            && !linked
            && key_trimmed.chars().count() < MIN_VOICE_API_KEY_LENGTH
        {
            return Err(bad_request("Enter an API key."));
        }
        // Scripted verify rule (adapters twin): too-short keys fail.
        if provider == "scripted" && key_trimmed.chars().count() < MIN_VOICE_API_KEY_LENGTH {
            return Err(bad_request("That key is too short."));
        }
        let requested_speech_model = if flags.speech_model {
            match &input.speech_model {
                Some(raw) => Some(speech_model_value(raw)?),
                None => None,
            }
        } else {
            None
        };

        let user = actor.user_id.as_str().to_string();
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, input.scope);
        let existing = Self::cred_by_provider(&inner, &user, provider).cloned();
        let previous_pref = existing.as_ref().and_then(|row| {
            inner
                .prefs
                .get(&(user.clone(), key.clone(), row.id.clone()))
                .cloned()
        });
        // A changed self-hosted server/model invalidates saved voices
        // (TS `voiceChoicesChanged`).
        let choices_changed = compat
            && existing.as_ref().is_some_and(|row| {
                row.endpoint != input.base_url.as_deref().unwrap_or("").trim()
                    || row.tts_model != input.tts_model.as_deref().unwrap_or("")
            });
        let voice_id = {
            let given = input.voice_id.as_deref().unwrap_or("").trim();
            if !given.is_empty() {
                given.to_string()
            } else if choices_changed {
                self.first_listed_voice(provider).unwrap_or_default()
            } else if let Some(prev) = &previous_pref {
                if !prev.voice_id.is_empty() {
                    prev.voice_id.clone()
                } else {
                    self.first_listed_voice(provider).unwrap_or_default()
                }
            } else {
                self.first_listed_voice(provider).unwrap_or_default()
            }
        };
        let speech_model = match &requested_speech_model {
            Some(value) => value.clone(),
            None => previous_pref
                .as_ref()
                .map(|p| p.speech_model.clone())
                .unwrap_or_default(),
        };
        inner.cred_seq += 1;
        let cred = CredRecord {
            id: match &existing {
                Some(row) => row.id.clone(),
                None => format!("voicecred{}", inner.cred_seq),
            },
            user_id: user.clone(),
            provider: provider.to_string(),
            api_key: input.api_key.clone(),
            has_key: !linked,
            model_credential_id: if linked {
                input.model_credential_id.clone()
            } else {
                None
            },
            endpoint: if compat {
                input
                    .base_url
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            } else {
                String::new()
            },
            stt_endpoint: if compat {
                input
                    .stt_base_url
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            } else {
                String::new()
            },
            tts_model: if compat {
                input.tts_model.clone().unwrap_or_default()
            } else {
                String::new()
            },
            stt_model: if compat {
                input.stt_model.clone().unwrap_or_default()
            } else {
                String::new()
            },
            transcription_vocabulary: if compat {
                input
                    .transcription_vocabulary
                    .as_ref()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            } else {
                None
            },
            seq: inner.cred_seq,
        };
        match inner
            .creds
            .iter_mut()
            .find(|row| row.user_id == user && row.id == cred.id)
        {
            Some(slot) => *slot = cred.clone(),
            None => inner.creds.push(cred.clone()),
        }
        inner.prefs.insert(
            (user.clone(), key.clone(), cred.id.clone()),
            PrefRecord {
                voice_id,
                speech_model,
            },
        );
        inner.defaults.insert((user, key.clone()), cred.id.clone());
        let pref = inner
            .prefs
            .get(&(actor.user_id.as_str().to_string(), key, cred.id.clone()))
            .cloned()
            .unwrap_or_default();
        let dto = self.to_credential(&cred, Some(&pref), true);
        Ok(serde_json::to_value(dto).expect("credential serializes"))
    }

    fn disconnect(&self, actor: &Actor, input: &DisconnectInput) -> Result<Value, RpcError> {
        let provider = input.provider.trim();
        if provider.is_empty() {
            return Err(bad_request("Unknown voice provider."));
        }
        let user = actor.user_id.as_str().to_string();
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        let ids: Vec<String> = inner
            .creds
            .iter()
            .filter(|row| row.user_id == user && row.provider == provider)
            .map(|row| row.id.clone())
            .collect();
        inner
            .creds
            .retain(|row| !(row.user_id == user && ids.contains(&row.id)));
        inner
            .prefs
            .retain(|(u, _, cid), _| !(u == &user && ids.contains(cid)));
        inner
            .defaults
            .retain(|(u, _), cid| !(u == &user && ids.contains(cid)));
        Ok(json!({ "ok": true }))
    }

    fn set_voice(&self, actor: &Actor, input: &SetVoiceInput) -> Result<Value, RpcError> {
        let user = actor.user_id.as_str().to_string();
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, input.scope);
        let found = match &input.provider {
            Some(provider) => Self::cred_by_provider(&inner, &user, provider).cloned(),
            None => Self::default_cred(&inner, actor, &key).cloned(),
        };
        let Some(found) = found else {
            return Err(bad_request("Connect a voice provider first."));
        };
        // Picking a voice also makes its provider the default.
        let pref_key = (user.clone(), key.clone(), found.id.clone());
        let mut pref = inner.prefs.get(&pref_key).cloned().unwrap_or_default();
        pref.voice_id = input.voice_id.clone();
        inner.prefs.insert(pref_key, pref.clone());
        inner.defaults.insert((user, key), found.id.clone());
        let status = Self::to_status(Some((&found, &pref)));
        Ok(serde_json::to_value(status).expect("status serializes"))
    }

    fn set_speech_model(
        &self,
        actor: &Actor,
        input: &SetSpeechModelInput,
    ) -> Result<Value, RpcError> {
        if !catalog_flags(&input.provider).speech_model {
            return Err(bad_request("This voice provider has no speech model."));
        }
        let speech_model = speech_model_value(&input.speech_model)?;
        let user = actor.user_id.as_str().to_string();
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, input.scope);
        let Some(found) = Self::cred_by_provider(&inner, &user, &input.provider).cloned() else {
            return Err(bad_request("Connect a voice provider first."));
        };
        let pref_key = (user.clone(), key.clone(), found.id.clone());
        let is_default = inner
            .defaults
            .get(&(user.clone(), key.clone()))
            .is_some_and(|id| id == &found.id);
        let mut pref = inner.prefs.get(&pref_key).cloned().unwrap_or_default();
        pref.speech_model = speech_model;
        inner.prefs.insert(pref_key, pref.clone());
        let dto = self.to_credential(&found, Some(&pref), is_default);
        Ok(serde_json::to_value(dto).expect("credential serializes"))
    }

    fn voices(&self, actor: &Actor, input: &VoicesInput) -> Result<Value, RpcError> {
        let user = actor.user_id.as_str().to_string();
        let inner = self.inner.lock().expect("voice store lock poisoned");
        let key = Self::resolve_scope_key(&inner, actor, input.scope);
        let found = match &input.provider {
            Some(provider) => Self::cred_by_provider(&inner, &user, provider),
            None => Self::default_cred(&inner, actor, &key),
        };
        let Some(found) = found else {
            return Ok(json!([]));
        };
        // Offline listings: scripted twin and the static OpenAI list;
        // live vendor listings are the Wave-8 seam.
        let voices: Vec<VoiceInfo> = match found.provider.as_str() {
            "scripted" => vec![VoiceInfo {
                id: SCRIPTED_VOICE_ID.to_string(),
                label: "Scripted".to_string(),
                description: Some("Test voice".to_string()),
            }],
            "openai" => OPENAI_VOICES
                .iter()
                .map(|(id, label, description)| VoiceInfo {
                    id: (*id).to_string(),
                    label: (*label).to_string(),
                    description: description.map(str::to_string),
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(serde_json::to_value(voices).expect("voices serialize"))
    }

    fn models(&self, actor: &Actor, input: &ModelsInput) -> Result<Value, RpcError> {
        let user = actor.user_id.as_str().to_string();
        let inner = self.inner.lock().expect("voice store lock poisoned");
        if Self::cred_by_provider(&inner, &user, &input.provider).is_none() {
            return Ok(json!([]));
        }
        // Only providers with a live `listModels` answer here; the
        // offline module lists none (builder seam in adapters).
        let models: Vec<VoiceModelInfo> = Vec::new();
        Ok(serde_json::to_value(models).expect("models serialize"))
    }

    fn prepare(&self, actor: &Actor, input: &PrepareInput) -> Result<Value, RpcError> {
        if input.text.chars().count() > PREPARE_MAX_CHARS {
            return Err(bad_request(format!(
                "Text is too long (max {PREPARE_MAX_CHARS} characters)."
            )));
        }
        let user = actor.user_id.as_str().to_string();
        let inner = self.inner.lock().expect("voice store lock poisoned");
        if let Some(bot_id) = &input.bot_id {
            if bot_id.contains('\0') {
                return Err(bad_request("Resource not found"));
            }
            match inner.bots.get(bot_id) {
                Some(space_id) if space_id == actor.space_id.as_str() => {}
                _ => return Err(not_found("Resource not found")),
            }
        }
        let key = Self::resolve_scope_key(&inner, actor, input.scope);
        let Some(cred) = Self::default_cred(&inner, actor, &key) else {
            return Ok(json!({ "ready": false, "utterances": [] }));
        };
        let pref = inner
            .prefs
            .get(&(user, key, cred.id.clone()))
            .cloned()
            .unwrap_or_default();
        let voice_id = input
            .voice_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or(pref.voice_id);
        if voice_id.is_empty() {
            return Ok(json!({ "ready": false, "utterances": [] }));
        }
        Ok(json!({
            "ready": true,
            "utterances": to_utterances(&input.text),
        }))
    }
}

// --- Speech text port (`packages/core/src/calls/speech-text.ts`) ---

fn describe_code_block(fence: &str) -> String {
    let lang_raw = fence.split_whitespace().next().unwrap_or("");
    let lang: String = lang_raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '#')
        .collect();
    let spoken = match lang.to_ascii_lowercase().as_str() {
        "ts" | "tsx" => Some("TypeScript"),
        "js" | "jsx" => Some("JavaScript"),
        "py" => Some("Python"),
        "sh" | "bash" | "zsh" => Some("shell"),
        "json" => Some("JSON"),
        "yml" | "yaml" => Some("YAML"),
        "sql" => Some("SQL"),
        "rs" => Some("Rust"),
        "go" => Some("Go"),
        "diff" => Some("diff"),
        _ => None,
    };
    match spoken {
        Some(name) => format!(". (a {name} code block) "),
        None => ". (a code block) ".to_string(),
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// TS `stripSingleEmphasis` core: `*word*`/`_word_` markers that open
/// after no letter/digit and close before no letter/digit drop out.
fn strip_single_emphasis(chars: &[char]) -> String {
    let n = chars.len();
    let closer = |marker: char, from: usize| -> Option<usize> {
        let mut k = from;
        while k < n {
            let c = chars[k];
            if c == '\n' || c == '\r' {
                return None;
            }
            if c == marker
                && k > 0
                && !chars[k - 1].is_whitespace()
                && chars[k - 1] != marker
                && !chars.get(k + 1).is_some_and(|next| is_word_char(*next))
            {
                return Some(k);
            }
            k += 1;
        }
        None
    };
    let mut out = String::new();
    let mut i = 0;
    while i < n {
        let c = chars[i];
        if (c == '*' || c == '_')
            && !chars
                .get(i.wrapping_sub(1))
                .is_some_and(|prev| i > 0 && is_word_char(*prev))
            && i > 0
            && chars.get(i + 1).is_some_and(|next| !next.is_whitespace())
            && chars.get(i + 1) != Some(&c)
            && let Some(close) = closer(c, i + 1)
        {
            i += 1;
            while i < close {
                out.push(chars[i]);
                i += 1;
            }
            i = close + 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// TS `speakable`: markdown/prose down to a line a voice can read.
/// Hand-rolled line/replacement passes (no regex dependency here);
/// emphasis and path shortening follow the TS originals.
fn speakable(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut text = String::with_capacity(input.len());
    let mut lines = input.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence = &trimmed[3..];
            // Swallow through the closing fence (or end of input).
            for body in lines.by_ref() {
                if body.trim_start().starts_with("```") || body.trim_start().starts_with("~~~") {
                    break;
                }
            }
            text.push_str(&describe_code_block(fence));
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    // Inline images / links / bare URLs.
    text = replace_images(&text);
    text = replace_links(&text);
    // Tables: drop separator rows, join cells with ", ".
    let mut kept: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let body = t.trim_matches('|');
        let is_separator = !body.is_empty()
            && body
                .chars()
                .all(|c| c == '|' || c == ':' || c == '-' || c.is_whitespace())
            && body.contains('-');
        if is_separator {
            continue;
        }
        if t.starts_with('|') && t.matches('|').count() >= 2 {
            let cells: Vec<&str> = body
                .split('|')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            kept.push(cells.join(", "));
        } else {
            kept.push(line.to_string());
        }
    }
    text = kept.join("\n");
    // Inline code spans: short ones read aloud, long ones do not.
    text = replace_inline_code(&text);
    // Headings, bullets, numbered lists, blockquotes, rules.
    let mut kept: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.chars().all(|c| c == '-' || c == '*' || c == '_') && t.len() >= 3 {
            continue;
        }
        let mut body = t;
        if let Some(rest) = body.strip_prefix('#') {
            body = rest.trim_start_matches('#').trim_start();
            if !matches!(body.chars().last(), Some('.' | '!' | '?' | ':' | ';')) {
                kept.push(format!("{body}."));
                continue;
            }
            kept.push(body.to_string());
            continue;
        }
        for marker in ["- ", "* ", "+ "] {
            if let Some(rest) = body.strip_prefix(marker) {
                body = rest;
                break;
            }
        }
        if let Some(gt) = body.strip_prefix('>') {
            body = gt.strip_prefix(' ').unwrap_or(gt);
        }
        // Numbered list `1. ` / `1) `.
        let digits: usize = body.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            let rest = &body[digits..];
            if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                body = after;
            }
        }
        kept.push(body.to_string());
    }
    text = kept.join("\n");
    // Strong emphasis, then single emphasis, then strikethrough.
    text = replace_pairs(&text, "**");
    text = replace_pairs(&text, "__");
    let chars: Vec<char> = text.chars().collect();
    text = strip_single_emphasis(&chars);
    text = replace_pairs(&text, "~~");
    // Task checkboxes.
    text = text
        .lines()
        .map(|line| {
            let t = line.trim_start();
            for box_marker in ["[ ] ", "[x] ", "[X] "] {
                if let Some(rest) = t.strip_prefix(box_marker) {
                    return rest.to_string();
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    text = shorten_paths(&text);
    // Emoji / pictograph ranges from the TS original.
    text.retain(|c| {
        let cp = c as u32;
        !(0x1F000..=0x1FAFF).contains(&cp)
            && !(0x2600..=0x27BF).contains(&cp)
            && !(0xFE00..=0xFE0F).contains(&cp)
            && !(0x2190..=0x21FF).contains(&cp)
            && !(0x2B00..=0x2BFF).contains(&cp)
    });
    // Paragraph breaks become sentence stops; single newlines too.
    text = text.replace("\n\n", "\u{1}").replace('\n', ". ");
    text = text.replace('\u{1}', ". ");
    // Collapse whitespace; pull punctuation back to its word.
    let mut collapsed = String::with_capacity(text.len());
    let mut last_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !last_space {
                collapsed.push(' ');
                last_space = true;
            }
        } else {
            collapsed.push(c);
            last_space = false;
        }
    }
    let mut tight = String::with_capacity(collapsed.len());
    for c in collapsed.chars() {
        if matches!(c, '.' | ',' | '!' | '?' | ';' | ':') && tight.ends_with(' ') {
            tight.pop();
        }
        tight.push(c);
    }
    let text = tight.trim().to_string();
    if text.chars().any(|c| c.is_alphanumeric()) {
        text
    } else {
        String::new()
    }
}

fn replace_images(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '!'
            && chars.get(i + 1) == Some(&'[')
            && let Some(close) = chars[i + 2..].iter().position(|c| *c == ']')
        {
            let alt: String = chars[i + 2..i + 2 + close].iter().collect();
            let after = i + 2 + close + 1;
            if chars.get(after) == Some(&'(')
                && let Some(paren) = chars[after..].iter().position(|c| *c == ')')
            {
                if alt.is_empty() {
                    out.push_str(". (an image) ");
                } else {
                    out.push_str(&format!(". (image: {alt}) "));
                }
                i = after + paren + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn replace_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '['
            && let Some(close) = chars[i..].iter().position(|c| *c == ']')
        {
            let after = i + close + 1;
            if chars.get(after) == Some(&'(')
                && let Some(paren) = chars[after..].iter().position(|c| *c == ')')
            {
                let label: String = chars[i + 1..after - 1].iter().collect();
                out.push_str(&label);
                i = after + paren + 1;
                continue;
            }
        }
        if text[char_byte(&chars, i)..].starts_with('<') {
            let rest: String = chars[i..].iter().collect();
            if let Some(end) = rest.find('>') {
                let inner = &rest[1..end];
                if inner.starts_with("http://") || inner.starts_with("https://") {
                    out.push_str(" a link ");
                    i += end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    // Bare URLs become "a link".
    let mut result = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(pos) = rest.find("http") {
        let tail = &rest[pos..];
        if tail.starts_with("http://") || tail.starts_with("https://") {
            result.push_str(&rest[..pos]);
            result.push_str(" a link ");
            let end_len = tail.find(|c: char| c.is_whitespace()).unwrap_or(tail.len());
            rest = &tail[end_len..];
        } else {
            result.push_str(&rest[..pos + 4]);
            rest = &rest[pos + 4..];
        }
    }
    result.push_str(rest);
    result
}

fn char_byte(chars: &[char], idx: usize) -> usize {
    chars[..idx].iter().map(|c| c.len_utf8()).sum()
}

fn replace_inline_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`'
            && let Some(close) = chars[i + 1..].iter().position(|c| *c == '`')
        {
            let code: String = chars[i + 1..i + 1 + close].iter().collect();
            out.push_str(if code.chars().count() <= 40 {
                &code
            } else {
                " that snippet "
            });
            i = i + 1 + close + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn replace_pairs(text: &str, marker: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find(marker) {
        let after_open = &rest[open + marker.len()..];
        // Opener must precede a non-space (TS lookahead).
        if after_open.starts_with(|c: char| c.is_whitespace()) {
            out.push_str(&rest[..open + marker.len()]);
            rest = after_open;
            continue;
        }
        if let Some(close) = after_open.find(marker) {
            out.push_str(&rest[..open]);
            out.push_str(&after_open[..close]);
            rest = &after_open[close + marker.len()..];
        } else {
            out.push_str(rest);
            return out;
        }
    }
    out.push_str(rest);
    out
}

/// TS `shortenPaths`: `a/b/c/file.ts` reads as `file.ts`.
fn shorten_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &str, out: &mut String| {
        if run.len() > 512 {
            if let Some(slash) = run.rfind('/') {
                let name = &run[slash + 1..];
                let looks_file = name.contains('.')
                    && name.rsplit('.').next().is_some_and(|ext| {
                        !ext.is_empty()
                            && ext.len() <= 6
                            && ext.chars().all(|c| c.is_alphanumeric())
                    });
                if looks_file {
                    out.push_str(name);
                    return;
                }
            }
            out.push_str(run);
            return;
        }
        // Keep only the trailing file name for path-like runs.
        if run.contains('/')
            && let Some(slash) = run.rfind('/')
        {
            let name = &run[slash + 1..];
            let has_dot = name.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && !ext.is_empty()
                    && ext.len() <= 6
                    && ext.chars().all(|c| c.is_alphanumeric())
            });
            if has_dot {
                out.push_str(name);
                return;
            }
        }
        out.push_str(run);
    };
    for c in text.chars() {
        if c.is_alphanumeric() || matches!(c, '.' | '@' | '/' | '-' | '_') {
            run.push(c);
        } else {
            flush(&run, &mut out);
            run.clear();
            out.push(c);
        }
    }
    flush(&run, &mut out);
    out
}

const SENTENCE_ABBREVIATIONS: [&str; 10] = [
    "e.g", "i.e", "etc", "vs", "Dr", "Mr", "Mrs", "Ms", "No", "approx",
];

/// TS `splitSentences`: speakable text cut after sentence punctuation
/// (with the abbreviation/decimal guards), full-width CJK stops kept.
fn split_sentences(input: &str) -> Vec<String> {
    let text = speakable(input);
    let chars: Vec<char> = text.chars().collect();
    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        current.push(c);
        let is_ascii_stop = matches!(c, '.' | '!' | '?');
        let is_cjk_stop = matches!(c, '。' | '！' | '？' | '｡' | '…');
        i += 1;
        if is_ascii_stop || is_cjk_stop {
            // Decimal point guard: digit '.' digit never splits.
            let prev_digit = current
                .chars()
                .rev()
                .nth(1)
                .is_some_and(|p| p.is_ascii_digit());
            let next_digit = chars.get(i).is_some_and(|n| n.is_ascii_digit());
            if c == '.' && prev_digit && next_digit {
                continue;
            }
            // Abbreviation guard on the word before the stop.
            let before: String = current
                .trim_end_matches(['.', '!', '?'])
                .rsplit(|p: char| !p.is_alphanumeric())
                .next()
                .unwrap_or("")
                .to_string();
            if SENTENCE_ABBREVIATIONS.contains(&before.as_str()) && c == '.' {
                continue;
            }
            // Closing quotes/brackets ride along with the sentence.
            let mut j = i;
            while j < chars.len() && matches!(chars[j], '"' | '\'' | ')' | ']') {
                current.push(chars[j]);
                j += 1;
            }
            let followed_by_space = chars.get(j).is_some_and(|n| n.is_whitespace());
            if followed_by_space || is_cjk_stop || j >= chars.len() {
                let piece = current.trim().to_string();
                if !piece.is_empty() {
                    pieces.push(piece);
                }
                current.clear();
                i = j;
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
            }
        }
    }
    let last = current.trim().to_string();
    if !last.is_empty() {
        pieces.push(last);
    }
    pieces
}

fn split_long(text: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim().to_string();
    while rest.chars().count() > max_chars {
        let window: String = rest.chars().take(max_chars).collect();
        let byte_at = |char_idx: usize| -> usize {
            rest.char_indices()
                .nth(char_idx)
                .map(|(b, _)| b)
                .unwrap_or(rest.len())
        };
        let mut cut_char: Option<usize> = None;
        for sep in [", ", "; ", " — "] {
            if let Some(pos) = window.rfind(sep) {
                let char_pos = window[..pos].chars().count();
                if char_pos + 1 > max_chars / 2 {
                    cut_char = Some(char_pos + 1);
                }
            }
        }
        let cut = match cut_char {
            Some(c) => c,
            None => match window.rfind(' ') {
                Some(pos) if pos > 0 => window[..pos].chars().count() + 1,
                _ => max_chars,
            },
        };
        let cut = cut.max(1).min(rest.chars().count());
        let (head, tail) = rest.split_at(byte_at(cut));
        out.push(head.trim().to_string());
        rest = tail.trim().to_string();
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

/// TS `toUtterances` (min 12 / max 320 defaults): short fragments glue
/// onto their neighbour; unspaced-script edges glue without a space.
fn to_utterances(input: &str) -> Vec<String> {
    const MIN_CHARS: usize = 12;
    const MAX_CHARS: usize = 320;
    let rough = split_sentences(input);
    let mut out: Vec<String> = Vec::new();
    for piece in rough {
        let parts: Vec<String> = if piece.chars().count() <= MAX_CHARS {
            vec![piece]
        } else {
            split_long(&piece, MAX_CHARS)
        };
        for (index, part) in parts.into_iter().enumerate() {
            let part_len = part.chars().count();
            let glue = index == 0
                && out.last().is_some_and(|prev| {
                    let prev_len = prev.chars().count();
                    (prev_len < MIN_CHARS || part_len < MIN_CHARS)
                        && prev_len + 1 + part_len <= MAX_CHARS
                });
            if glue {
                let prev = out.pop().expect("glue needs a previous piece");
                let unspaced = prev.chars().next().is_some_and(is_unspaced_edge)
                    || prev.chars().last().is_some_and(is_unspaced_edge)
                    || part.chars().next().is_some_and(is_unspaced_edge)
                    || part.chars().last().is_some_and(is_unspaced_edge);
                out.push(if unspaced {
                    format!("{prev}{part}")
                } else {
                    format!("{prev} {part}")
                });
            } else {
                out.push(part);
            }
        }
    }
    out
}

fn is_unspaced_edge(c: char) -> bool {
    matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{0E00}'..='\u{0E7F}' | '。' | '！' | '？' | '｡' | '．' | '…' | '」' | '』' | '）' | '】' | '”' | '’')
}

// --- Phone calls (`PhoneCallService` transcript/end/say) ---

/// Drives an emulator future that never pends (sync dispatch seam).
fn block_on_ready<F: std::future::Future>(future: F) -> F::Output {
    use std::task::{Context, Poll};
    let mut future = Box::pin(future);
    loop {
        let waker = std::task::Waker::noop().clone();
        match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

fn is_uuid_shape(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == 5
        && [8usize, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(len, part)| part.len() == *len && part.chars().all(|c| c.is_ascii_hexdigit()))
}

fn require_call_id(call_id: &str) -> Result<(), RpcError> {
    if is_uuid_shape(call_id) {
        Ok(())
    } else {
        Err(bad_request(
            "Input validation failed: callId must be a uuid",
        ))
    }
}

impl Voice2Store {
    /// Places a call through the telephony emulator — the seam the
    /// bot's place-call tool drives in TS (the RPC contract has no
    /// place/list; cards read `transcript`). Refuses the emulator in
    /// production like `configuredTelephony`.
    pub fn place_call(
        &self,
        actor: &Actor,
        from_number: &str,
        to_number: &str,
    ) -> Result<String, RpcError> {
        ensure_emulator_allowed(std::env::var("NODE_ENV").ok().as_deref()).map_err(bad_request)?;
        let request = PlacePhoneCallRequest {
            from: from_number.to_string(),
            to: to_number.to_string(),
            stream: PhoneStreamTarget {
                url: "wss://emulator.invalid/media".to_string(),
                parameters: Vec::new(),
            },
            status_url: "https://emulator.invalid/phone-calls/status".to_string(),
            time_limit_seconds: DEFAULT_MAX_CALL_MINUTES * 60,
            ring_seconds: 30,
        };
        let external_id =
            block_on_ready(self.emulator.place_call(&request)).map_err(bad_request)?;
        let at = now_ms();
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        inner.call_seq += 1;
        let call_id = format!("00000000-0000-4000-8000-{:012}", inner.call_seq);
        inner.calls.insert(
            call_id.clone(),
            CallRecord {
                user_id: actor.user_id.as_str().to_string(),
                space_id: actor.space_id.as_str().to_string(),
                status: "connected".to_string(),
                lines: Vec::new(),
                created_ms: at,
                connected_ms: Some(at),
                external_id,
            },
        );
        Ok(call_id)
    }

    fn own_call<'a>(inner: &'a Inner, actor: &Actor, call_id: &str) -> Option<&'a CallRecord> {
        inner.calls.get(call_id).filter(|call| {
            call.user_id == actor.user_id.as_str() && call.space_id == actor.space_id.as_str()
        })
    }

    fn transcript(&self, actor: &Actor, call_id: &str) -> Result<Value, RpcError> {
        require_call_id(call_id)?;
        let inner = self.inner.lock().expect("voice store lock poisoned");
        let Some(call) = Self::own_call(&inner, actor, call_id) else {
            return Err(not_found("That call was not found."));
        };
        let lines: Vec<Value> = call
            .lines
            .iter()
            .take(PHONE_CALL_MAX_LINES)
            .map(|line| {
                json!({
                    "speaker": line.speaker,
                    "text": line.text,
                    "atMs": line.at_ms,
                })
            })
            .collect();
        Ok(json!({
            "callId": call_id,
            "status": call.status,
            "lines": lines,
        }))
    }

    fn end_call(&self, actor: &Actor, call_id: &str) -> Result<(), RpcError> {
        require_call_id(call_id)?;
        let external_id = {
            let mut inner = self.inner.lock().expect("voice store lock poisoned");
            let Some(call) = inner.calls.get_mut(call_id) else {
                return Ok(());
            };
            if call.user_id != actor.user_id.as_str()
                || call.space_id != actor.space_id.as_str()
                || call.status == "ended"
            {
                return Ok(());
            }
            call.status = "ended".to_string();
            call.external_id.clone()
        };
        // TS hangs up after marking `ended_by_user`; a failed hang-up
        // would undo the mark — the emulator never fails here.
        let _ = block_on_ready(self.emulator.hang_up(&external_id));
        Ok(())
    }

    fn say(&self, actor: &Actor, call_id: &str, text: &str) -> Result<(), RpcError> {
        require_call_id(call_id)?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.chars().count() > PHONE_CALL_SAY_MAX_CHARS {
            return Err(bad_request(format!(
                "Text must be 1–{PHONE_CALL_SAY_MAX_CHARS} characters."
            )));
        }
        let mut inner = self.inner.lock().expect("voice store lock poisoned");
        let Some(call) = Self::own_call(&inner, actor, call_id).cloned() else {
            return Err(not_found("That call was not found."));
        };
        if call.status == "ended" {
            return Err(conflict("The call has ended."));
        }
        if call.lines.len() >= PHONE_CALL_MAX_LINES {
            return Err(conflict("The call has ended or its transcript is full."));
        }
        let started = call.connected_ms.unwrap_or(call.created_ms);
        let at_ms = (now_ms() - started).max(0);
        if let Some(record) = inner.calls.get_mut(call_id) {
            record.lines.push(CallLine {
                speaker: "user".to_string(),
                text: trimmed.to_string(),
                at_ms,
            });
        }
        Ok(())
    }
}

// --- Router (sibling pattern: static routes shadow generic rpc.rs) ---

/// Router with a freshly seeded store (unguarded legacy mount; see
/// the module doc for the fixture-actor fallback).
pub fn router() -> Router {
    router_with_store(Arc::new(Voice2Store::new()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<Voice2Store>) -> Router {
    build_router(store, None, true)
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_guard(store: Arc<Voice2Store>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard), true)
}

#[derive(Clone)]
struct Voice2State {
    store: Arc<Voice2Store>,
}

/// Router whose phoneCalls paths are answered by `phone`
/// (the Postgres twin, MTG-16); the memory store keeps voice.
pub fn router_with_phone_pg(phone: Router) -> Router {
    build_router(Arc::new(Voice2Store::new()), None, false).merge(phone)
}

fn build_router(store: Arc<Voice2Store>, guard: Option<SignedInGuard>, include_phone: bool) -> Router {
    let mut router = Router::new();
    for (domain, procedures) in [
        (
            "voice",
            &[
                "catalog",
                "status",
                "credentials",
                "connect",
                "disconnect",
                "setVoice",
                "setSpeechModel",
                "voices",
                "models",
                "prepare",
            ][..],
        ),
        ("phoneCalls", &["transcript", "end", "say"][..]),
    ] {
        for &procedure in procedures {
            if domain == "phoneCalls" && !include_phone {
                continue;
            }
            let path = format!("/rpc/{domain}/{procedure}");
            router = router.route(&path, procedure_route(domain, procedure));
        }
    }
    let router = router.with_state(Voice2State { store });
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(domain: &'static str, procedure: &'static str) -> MethodRouter<Voice2State> {
    post(
        move |State(state): State<Voice2State>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let actor = actor
                .map(|Extension(ctx)| ctx.actor)
                .unwrap_or_else(fixture_actor);
            handle_envelope(&state.store, &actor, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Voice2Store>,
    actor: &Actor,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(actor, domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> Actor {
        actor(FIXTURE_USER, FIXTURE_SPACE)
    }

    fn call(
        store: &Voice2Store,
        who: &Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> Value {
        store
            .dispatch(who, domain, procedure, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &Voice2Store,
        who: &Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> RpcError {
        store
            .dispatch(who, domain, procedure, &input)
            .expect_err("procedure fails")
    }

    fn connect_scripted(store: &Voice2Store, who: &Actor) -> Value {
        call(
            store,
            who,
            "voice",
            "connect",
            json!({"provider": "scripted", "apiKey": "test-key-123"}),
        )
    }

    #[test]
    fn catalog_flags_and_scripted_gate() {
        let on = Voice2Store::with_scripted(true);
        let catalog = call(&on, &fixture(), "voice", "catalog", Value::Null);
        let entries = catalog.as_array().unwrap();
        let by_id = |id: &str| {
            entries
                .iter()
                .find(|e| e["id"] == id)
                .unwrap_or_else(|| panic!("{id} in catalog"))
                .clone()
        };
        assert_eq!(by_id("elevenlabs")["speechModel"], true);
        assert_eq!(by_id("fish-audio")["languages"], true);
        assert_eq!(by_id("fish-audio")["speechModel"], true);
        assert_eq!(
            by_id("fish-audio")["description"],
            "Voice models, cloning, and expressive speech with optional transcription."
        );
        assert_eq!(by_id("openai-compatible")["serverEndpoint"], true);
        assert_eq!(by_id("openai-compatible")["transcriptionVocabulary"], true);
        assert_eq!(by_id("openai-compatible")["freeformVoice"], true);
        assert_eq!(by_id("openrouter")["speechModels"], true);
        assert_eq!(by_id("xai")["transcribe"], true);
        // Model-connection decoration is stripped without connections.
        assert!(
            by_id("xai")
                .get("modelConnection")
                .is_none_or(|v| v.is_null())
        );
        assert!(by_id("scripted")["transcribe"].as_bool().unwrap());

        let off = Voice2Store::with_scripted(false);
        let catalog = call(&off, &fixture(), "voice", "catalog", Value::Null);
        assert!(
            catalog
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["id"] != "scripted")
        );
    }

    #[test]
    fn connect_provider_required_validation() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        // Unknown provider.
        let err = call_err(
            &store,
            &who,
            "voice",
            "connect",
            json!({"provider": "nope", "apiKey": "test-key-123"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Unknown voice provider.");
        // Short key.
        let err = call_err(
            &store,
            &who,
            "voice",
            "connect",
            json!({"provider": "elevenlabs", "apiKey": "short"}),
        );
        assert_eq!(err.message, "Enter an API key.");
        // Blank key for a keyed provider.
        let err = call_err(
            &store,
            &who,
            "voice",
            "connect",
            json!({"provider": "elevenlabs", "apiKey": ""}),
        );
        assert_eq!(err.message, "Enter an API key.");
        // Self-hosted without a server URL.
        let err = call_err(
            &store,
            &who,
            "voice",
            "connect",
            json!({"provider": "openai-compatible", "apiKey": ""}),
        );
        assert_eq!(err.message, "Enter a server URL.");
        // Scripted connects and defaults to the scripted voice.
        let cred = connect_scripted(&store, &who);
        assert_eq!(cred["provider"], "scripted");
        assert_eq!(cred["providerName"], "Scripted");
        assert_eq!(cred["hasKey"], true);
        assert_eq!(cred["isDefault"], true);
        assert_eq!(cred["voiceId"], SCRIPTED_VOICE_ID);
        assert_eq!(cred["transcribe"], true);
        assert!(cred.get("apiKey").is_none());
        // Status reflects the connection; disconnect clears it.
        let status = call(&store, &who, "voice", "status", json!({}));
        assert_eq!(status["configured"], true);
        assert_eq!(status["ready"], true);
        assert_eq!(status["provider"], "scripted");
        let creds = call(&store, &who, "voice", "credentials", json!({}));
        assert_eq!(creds.as_array().unwrap().len(), 1);
        let done = call(
            &store,
            &who,
            "voice",
            "disconnect",
            json!({"provider": "scripted"}),
        );
        assert_eq!(done["ok"], true);
        let status = call(&store, &who, "voice", "status", json!({}));
        assert_eq!(status["configured"], false);
        assert!(status["provider"].is_null());
        // Disconnecting again is a no-op success.
        let done = call(
            &store,
            &who,
            "voice",
            "disconnect",
            json!({"provider": "scripted"}),
        );
        assert_eq!(done["ok"], true);
    }

    #[test]
    fn connect_compat_and_linked_shapes() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        let cred = call(
            &store,
            &who,
            "voice",
            "connect",
            json!({
                "provider": "openai-compatible",
                "apiKey": "local-key-1",
                "baseUrl": "http://localhost:8000/v1",
                "ttsModel": "kokoro",
                "sttModel": "whisper-1",
                "transcriptionVocabulary": "Rakazo, emulator",
            }),
        );
        assert_eq!(cred["endpoint"], "http://localhost:8000/v1");
        assert_eq!(cred["ttsModel"], "kokoro");
        assert_eq!(cred["sttModel"], "whisper-1");
        assert_eq!(cred["transcriptionVocabulary"], "Rakazo, emulator");
        assert_eq!(cred["hasKey"], true);
        // Vocabulary cap.
        let err = call_err(
            &store,
            &who,
            "voice",
            "connect",
            json!({
                "provider": "openai-compatible",
                "baseUrl": "http://localhost:8000/v1",
                "transcriptionVocabulary": "x".repeat(501),
            }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Model-linked xAI: no key, preferred model connection named.
        let cred = call(
            &store,
            &who,
            "voice",
            "connect",
            json!({
                "provider": "xai",
                "apiKey": "",
                "modelCredentialId": "modelcred1",
            }),
        );
        assert_eq!(cred["hasKey"], false);
        assert_eq!(cred["modelCredentialId"], "modelcred1");
    }

    #[test]
    fn set_voice_and_speech_model_rules() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        // Nothing connected yet.
        let err = call_err(
            &store,
            &who,
            "voice",
            "setVoice",
            json!({"voiceId": "alloy-test"}),
        );
        assert_eq!(err.message, "Connect a voice provider first.");
        connect_scripted(&store, &who);
        let status = call(
            &store,
            &who,
            "voice",
            "setVoice",
            json!({"voiceId": "nova-test"}),
        );
        assert_eq!(status["voiceId"], "nova-test");
        assert_eq!(status["ready"], true);
        // OpenAI has no speech-model field.
        let err = call_err(
            &store,
            &who,
            "voice",
            "setSpeechModel",
            json!({"provider": "openai", "speechModel": "tts-1"}),
        );
        assert_eq!(err.message, "This voice provider has no speech model.");
        // ElevenLabs: invalid id rejected, valid id saved and clearable.
        call(
            &store,
            &who,
            "voice",
            "connect",
            json!({"provider": "elevenlabs", "apiKey": "test-key-123"}),
        );
        let err = call_err(
            &store,
            &who,
            "voice",
            "setSpeechModel",
            json!({"provider": "elevenlabs", "speechModel": "not a model!"}),
        );
        assert_eq!(err.message, "That speech model id is not valid.");
        let cred = call(
            &store,
            &who,
            "voice",
            "setSpeechModel",
            json!({"provider": "elevenlabs", "speechModel": "eleven_v3"}),
        );
        assert_eq!(cred["speechModel"], "eleven_v3");
        let cred = call(
            &store,
            &who,
            "voice",
            "setSpeechModel",
            json!({"provider": "elevenlabs", "speechModel": ""}),
        );
        assert_eq!(cred["speechModel"], "");
    }

    #[test]
    fn voices_models_and_prepare() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        // No connection: empty listings, prepare not ready.
        assert_eq!(call(&store, &who, "voice", "voices", json!({})), json!([]));
        assert_eq!(
            call(
                &store,
                &who,
                "voice",
                "models",
                json!({"provider": "openai"})
            ),
            json!([])
        );
        let prepared = call(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "Hello there. This is a test."}),
        );
        assert_eq!(prepared["ready"], false);
        assert_eq!(prepared["utterances"], json!([]));

        connect_scripted(&store, &who);
        let voices = call(&store, &who, "voice", "voices", json!({}));
        assert_eq!(voices.as_array().unwrap().len(), 1);
        assert_eq!(voices[0]["id"], SCRIPTED_VOICE_ID);
        let prepared = call(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "# Results\n\nAll **done** now. See https://example.com/x for details."}),
        );
        assert_eq!(prepared["ready"], true);
        let utterances = prepared["utterances"].as_array().unwrap();
        assert!(!utterances.is_empty());
        assert!(utterances.iter().all(|u| u.as_str().unwrap().len() <= 320));
        // Short fragments glue together (min 12 chars).
        let prepared = call(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "Hi. This sentence is longer."}),
        );
        assert_eq!(prepared["utterances"].as_array().unwrap().len(), 1);
        // Oversized text is a typed BAD_REQUEST.
        let err = call_err(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "x".repeat(PREPARE_MAX_CHARS + 1)}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Unknown bot is isolation-not-found.
        let err = call_err(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "Hello.", "botId": "bot_nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        // Seeded bot in this Space prepares fine.
        let prepared = call(
            &store,
            &who,
            "voice",
            "prepare",
            json!({"text": "Hello there friend.", "botId": FIXTURE_BOT}),
        );
        assert_eq!(prepared["ready"], true);
    }

    #[test]
    fn speech_text_port_utterances() {
        // Code fences are named, not read.
        let out = to_utterances("Before.\n\n```rs\nfn main() {}\n```\n\nAfter the block here.");
        assert!(out.iter().any(|u| u.contains("Rust code block")));
        assert!(out.iter().all(|u| !u.contains("fn main")));
        // Long sentences split at the 320-char budget.
        let long = "word ".repeat(120);
        let out = to_utterances(&long);
        assert!(out.len() > 1);
        assert!(out.iter().all(|u| u.chars().count() <= 320));
        // Decimals and abbreviations do not split.
        let out = to_utterances("Pi is 3.14 roughly. Dr. Smith agreed.");
        assert!(out.iter().any(|u| u.contains("3.14")));
    }

    #[test]
    fn phone_call_emulator_lifecycle() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        // Seeded live call reads back its transcript.
        let live = "11111111-1111-4111-8111-111111111111";
        let transcript = call(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": live}),
        );
        assert_eq!(transcript["status"], "connected");
        assert_eq!(transcript["lines"].as_array().unwrap().len(), 2);
        assert_eq!(transcript["lines"][0]["speaker"], "agent");

        // Place a fresh call through the emulator.
        let placed = store
            .place_call(&who, "+15550001111", "+15559998888")
            .expect("emulator places the call");
        assert!(is_uuid_shape(&placed));
        let transcript = call(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": placed}),
        );
        assert_eq!(transcript["status"], "connected");
        assert_eq!(transcript["lines"].as_array().unwrap().len(), 0);

        // Say appends a user line.
        let said = call(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "Ask about invoice 9."}),
        );
        assert!(said.is_null());
        let transcript = call(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": placed}),
        );
        let lines = transcript["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["speaker"], "user");
        assert_eq!(lines[0]["text"], "Ask about invoice 9.");

        // End hangs up; further say conflicts; end is idempotent.
        let ended = call(&store, &who, "phoneCalls", "end", json!({"callId": placed}));
        assert!(ended.is_null());
        let transcript = call(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": placed}),
        );
        assert_eq!(transcript["status"], "ended");
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "Still there?"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "The call has ended.");
        let ended_again = call(&store, &who, "phoneCalls", "end", json!({"callId": placed}));
        assert!(ended_again.is_null());

        // Unknown calls: transcript/say NOT_FOUND, end a void no-op.
        let ghost = "99999999-9999-4999-8999-999999999999";
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": ghost}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "That call was not found.");
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": ghost, "text": "Hello?"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let ended = call(&store, &who, "phoneCalls", "end", json!({"callId": ghost}));
        assert!(ended.is_null());
        // Another user's call is invisible.
        let stranger = actor("user_other", FIXTURE_SPACE);
        let err = call_err(
            &store,
            &stranger,
            "phoneCalls",
            "transcript",
            json!({"callId": live}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        // Malformed id is a validation failure.
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": "not-a-uuid"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn phone_call_caps() {
        let store = Voice2Store::with_scripted(true);
        let who = fixture();
        let placed = store
            .place_call(&who, "+15550001111", "+15559998888")
            .expect("emulator places the call");
        // Say text cap: 1000 chars ok, 1001 rejected.
        call_err(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "x".repeat(PHONE_CALL_SAY_MAX_CHARS + 1)}),
        );
        call(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "x".repeat(PHONE_CALL_SAY_MAX_CHARS)}),
        );
        // Blank after trim is rejected.
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "   "}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Fill to the 600-line cap (1 line already said).
        for i in 0..(PHONE_CALL_MAX_LINES - 1) {
            call(
                &store,
                &who,
                "phoneCalls",
                "say",
                json!({"callId": placed, "text": format!("line {i}")}),
            );
        }
        let err = call_err(
            &store,
            &who,
            "phoneCalls",
            "say",
            json!({"callId": placed, "text": "one too many"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.message, "The call has ended or its transcript is full.");
        let transcript = call(
            &store,
            &who,
            "phoneCalls",
            "transcript",
            json!({"callId": placed}),
        );
        assert_eq!(
            transcript["lines"].as_array().unwrap().len(),
            PHONE_CALL_MAX_LINES
        );
    }

    #[test]
    fn adapter_builder_shapes() {
        use rakazo_adapters::voice_providers::{
            VoiceSynthesizeRequest, elevenlabs_speak_request, openai_speak_request,
        };
        let req = VoiceSynthesizeRequest {
            text: "Hello there.".into(),
            voice_id: "voice-1".into(),
            api_key: "test-key-123".into(),
            model: None,
        };
        let spec = elevenlabs_speak_request(&req);
        assert!(spec.url.contains("api.elevenlabs.io"));
        assert!(spec.url.contains("voice-1"));
        assert!(
            spec.headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("xi-api-key") && v == "test-key-123")
        );
        let spec = openai_speak_request(&req);
        assert!(spec.url.contains("api.openai.com"));
        assert_eq!(spec.json_body.as_ref().unwrap()["voice"], "voice-1");
    }

    #[tokio::test]
    async fn http_envelope_round_trip() {
        let router = router_with_store(Arc::new(Voice2Store::with_scripted(true)));
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/voice/status")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["json"]["configured"], false);

        let router = router_with_store(Arc::new(Voice2Store::with_scripted(true)));
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/phoneCalls/transcript")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"callId":"99999999-9999-4999-8999-999999999999"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["code"], "NOT_FOUND");
    }
}
