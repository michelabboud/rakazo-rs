//! The realtime voice session contract (MTG-17 step 2):
//! a live speech-to-speech session that hears and speaks
//! G.711 μ-law, reports finished lines and tool calls, and
//! is closed on purpose or by the provider. TS source:
//! `packages/adapter-kit/src/voice.ts`
//! (`RealtimeVoiceSession`, `RealtimeVoiceEvent`).
//! Object-safe: boxed futures, owned arguments, an event
//! channel in place of TS's callback, and a shared cancel
//! flag in place of its abort signal.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde_json::Value;

use crate::telephony::LineSpeaker;

/// One boxed session future.
pub type SessionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Events are delivered in order on this channel.
pub type SessionEvents = tokio::sync::mpsc::UnboundedSender<RealtimeVoiceEvent>;

/// A function the model may call during a session.
#[derive(Clone, Debug, PartialEq)]
pub struct RealtimeVoiceTool {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: Value,
}

/// One event from a live session.
#[derive(Clone, Debug, PartialEq)]
pub enum RealtimeVoiceEvent {
    /// Base64 G.711 μ-law at 8 kHz to play.
    Audio {
        payload: String,
    },
    /// The far end started talking: stop playing what is queued.
    SpeechStarted,
    /// A finished line: the model's own (`agent`) or the far
    /// end's (`party`).
    Transcript {
        speaker: LineSpeaker,
        text: String,
    },
    /// The model called a function; `arguments` is its raw
    /// JSON text.
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// The session ended; `error` says why when it was not
    /// closed on purpose.
    Closed {
        error: Option<String>,
    },
}

/// What opening a session needs. The bearer key never
/// appears in error text.
#[derive(Clone)]
pub struct RealtimeSessionRequest {
    pub api_key: String,
    /// Without one, the provider uses its default model.
    pub model: Option<String>,
    pub voice_id: Option<String>,
    pub instructions: String,
    pub tools: Vec<RealtimeVoiceTool>,
    /// BCP-47 language the call is expected in, as a
    /// transcription hint.
    pub language: Option<String>,
    /// Set by the caller to tear the socket down (the
    /// holder lost the call, the socket closed).
    pub cancelled: Option<Arc<AtomicBool>>,
}

/// A live speech-to-speech session with a realtime model.
pub trait RealtimeVoiceSession: Send + Sync {
    /// Base64 G.711 μ-law at 8 kHz from the far end.
    fn append_audio(&self, payload: &str);
    /// Adds text the model reads as an instruction from its
    /// operator, then lets it reply.
    fn instruct(&self, text: &str);
    /// Answers a `ToolCall`; `respond` lets the model speak
    /// after reading it.
    fn tool_result(&self, call_id: &str, output: &str, respond: bool);
    /// Closes on purpose; resolves once the socket is gone.
    fn close(&self) -> SessionFuture<'_, ()>;
}

/// A voice provider that can hold live sessions. Opening
/// resolves only once the provider accepts the session
/// configuration; errors carry no credential text.
pub trait RealtimeVoiceProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn open_realtime_session<'a>(
        &'a self,
        request: RealtimeSessionRequest,
        events: SessionEvents,
    ) -> SessionFuture<'a, Result<Arc<dyn RealtimeVoiceSession>, String>>;
}
