//! The OpenAI Realtime session (MTG-17): a WebSocket that
//! speaks and hears G.711 μ-law. Resolves open only once the
//! provider accepts the session configuration; an `error`
//! event before that refuses the open, after that it is
//! logged by type and code only. TS source:
//! `providers/voice/openai/openai-realtime.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};

use rakazo_core::realtime_voice::{
    RealtimeSessionRequest, RealtimeVoiceEvent, RealtimeVoiceProvider, RealtimeVoiceSession,
    SessionEvents, SessionFuture,
};
use rakazo_core::telephony::LineSpeaker;

pub const OPENAI_REALTIME_MODEL: &str = "gpt-realtime-2.1";
const REALTIME_URL: &str = "wss://api.openai.com/v1/realtime";
const TRANSCRIPTION_MODEL: &str = "gpt-4o-mini-transcribe";
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_VOICE: &str = "marin";
const UNAVAILABLE: &str = "The voice service is not responding. Try again in a moment.";
const REALTIME_VOICES: &[&str] = &[
    "alloy", "ash", "ballad", "cedar", "coral", "echo", "marin", "sage", "shimmer", "verse",
];

enum Outbound {
    Text(String),
    Close,
}

struct SessionImpl {
    out: mpsc::UnboundedSender<Outbound>,
    purpose: Arc<AtomicBool>,
    done_rx: Mutex<Option<oneshot::Receiver<()>>>,
}

impl SessionImpl {
    fn send(&self, event: Value) {
        let _ = self.out.send(Outbound::Text(event.to_string()));
    }
}

impl RealtimeVoiceSession for SessionImpl {
    fn append_audio(&self, payload: &str) {
        self.send(json!({ "type": "input_audio_buffer.append", "audio": payload }));
    }

    fn instruct(&self, text: &str) {
        self.send(json!({
            "type": "conversation.item.create",
            "item": { "type": "message", "role": "system", "content": [{ "type": "input_text", "text": text }] },
        }));
        self.send(json!({ "type": "response.create" }));
    }

    fn tool_result(&self, call_id: &str, output: &str, respond: bool) {
        self.send(json!({
            "type": "conversation.item.create",
            "item": { "type": "function_call_output", "call_id": call_id, "output": output },
        }));
        if respond {
            self.send(json!({ "type": "response.create" }));
        }
    }

    fn close(&self) -> SessionFuture<'_, ()> {
        Box::pin(async move {
            self.purpose.store(true, Ordering::SeqCst);
            let _ = self.out.send(Outbound::Close);
            let receiver = self.done_rx.lock().await.take();
            if let Some(receiver) = receiver {
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, receiver).await;
            }
        })
    }
}

/// TS `voiceLanguageHint`: the language subtag, lowercased.
fn language_hint(language: Option<&str>) -> Option<String> {
    let raw = language?.trim();
    let first = raw.split('-').next()?;
    let rest_ok = raw
        .split('-')
        .skip(1)
        .all(|part| (2..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric()));
    let first_ok = (2..=3).contains(&first.len()) && first.bytes().all(|b| b.is_ascii_alphabetic());
    if first_ok && rest_ok {
        Some(first.to_lowercase())
    } else {
        None
    }
}

fn handshake_error_text(status: u16) -> String {
    if status == 401 || status == 403 {
        "OpenAI rejected that key. Check the key and that it has speech permissions.".to_owned()
    } else {
        format!("starting a call failed ({status})")
    }
}

fn session_update(request: &RealtimeSessionRequest, model: &str) -> Value {
    let voice = request
        .voice_id
        .as_deref()
        .filter(|voice| REALTIME_VOICES.contains(voice))
        .unwrap_or(DEFAULT_VOICE);
    let language = language_hint(request.language.as_deref());
    let transcription = match &language {
        Some(language) if language.len() == 2 => {
            json!({ "model": TRANSCRIPTION_MODEL, "language": language })
        }
        _ => json!({ "model": TRANSCRIPTION_MODEL }),
    };
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "model": model,
            "instructions": request.instructions,
            "output_modalities": ["audio"],
            "audio": {
                "input": {
                    "format": { "type": "audio/pcmu" },
                    "transcription": transcription,
                    "turn_detection": {
                        "type": "semantic_vad",
                        "create_response": true,
                        "interrupt_response": true,
                    },
                },
                "output": { "format": { "type": "audio/pcmu" }, "voice": voice },
            },
            "tools": tools,
            "tool_choice": "auto",
        },
    })
}

/// The OpenAI realtime provider. `url` may point at a local
/// server in tests, as TS's options do.
pub struct OpenAiRealtimeProvider {
    url: String,
}

impl Default for OpenAiRealtimeProvider {
    fn default() -> Self {
        Self::new(REALTIME_URL)
    }
}

impl OpenAiRealtimeProvider {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }
}

impl RealtimeVoiceProvider for OpenAiRealtimeProvider {
    fn provider_id(&self) -> &str {
        "openai"
    }

    fn open_realtime_session<'a>(
        &'a self,
        request: RealtimeSessionRequest,
        events: SessionEvents,
    ) -> SessionFuture<'a, Result<Arc<dyn RealtimeVoiceSession>, String>> {
        Box::pin(async move {
            if request.cancelled.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err("The call was cancelled.".to_owned());
            }
            let model = request
                .model
                .clone()
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| OPENAI_REALTIME_MODEL.to_owned());
            let mut url = self.url.clone();
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str("model=");
            url.push_str(&model);
            let authority = url
                .split_once("://")
                .map(|(_, rest)| rest.split('/').next().unwrap_or(rest))
                .unwrap_or_default();
            let http_request = match tokio_tungstenite::tungstenite::http::Request::builder()
                .uri(url.as_str())
                .header("host", authority)
                .header("connection", "upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header(
                    "sec-websocket-key",
                    tokio_tungstenite::tungstenite::handshake::client::generate_key(),
                )
                .header("authorization", format!("Bearer {}", request.api_key))
                .body(())
            {
                Ok(request) => request,
                Err(_) => return Err(UNAVAILABLE.to_owned()),
            };
            let mut config = WebSocketConfig::default();
            config.max_message_size = Some(MAX_MESSAGE_BYTES);
            config.max_frame_size = Some(MAX_MESSAGE_BYTES);
            let connected = tokio::time::timeout(
                OPEN_TIMEOUT,
                tokio_tungstenite::connect_async_with_config(http_request, Some(config), false),
            )
            .await;
            let (stream, _response) = match connected {
                Ok(Ok(pair)) => pair,
                Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
                    return Err(handshake_error_text(response.status().as_u16()));
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "realtime connect failed");
                    return Err(UNAVAILABLE.to_owned());
                }
                Err(_) => return Err(UNAVAILABLE.to_owned()),
            };
            let (mut sink, mut read) = stream.split();
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
            let (done_tx, done_rx) = oneshot::channel::<()>();
            let (open_tx, open_rx) = oneshot::channel::<Result<(), String>>();
            let purpose = Arc::new(AtomicBool::new(false));
            let cancelled = request.cancelled.clone();
            let update = session_update(&request, &model);
            let writer_purpose = Arc::clone(&purpose);
            let writer = tokio::spawn(async move {
                // The session.update goes first, as on open.
                if sink.send(Message::Text(update.to_string().into())).await.is_err() {
                    writer_purpose.store(true, Ordering::SeqCst);
                    return;
                }
                while let Some(outbound) = out_rx.recv().await {
                    match outbound {
                        Outbound::Text(text) => {
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        Outbound::Close => {
                            let _ = sink.send(Message::Close(None)).await;
                            break;
                        }
                    }
                }
            });
            let reader_purpose = Arc::clone(&purpose);
            let reader = tokio::spawn(async move {
                let mut opened = false;
                let mut last_error: Option<String> = None;
                let mut close_code: Option<u16> = None;
                let mut open_tx = Some(open_tx);
                'reader: loop {
                    let next = tokio::select! {
                        frame = read.next() => frame,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {
                            if cancelled.as_ref().is_some_and(|f| f.load(Ordering::SeqCst)) {
                                reader_purpose.store(true, Ordering::SeqCst);
                                break 'reader;
                            }
                            continue 'reader;
                        }
                    };
                    let Some(frame) = next else { break 'reader };
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(error) => {
                            last_error.get_or_insert_with(|| error.to_string());
                            break 'reader;
                        }
                    };
                    match frame {
                        Message::Text(text) => {
                            let event: Value = match serde_json::from_str(&text) {
                                Ok(event) => event,
                                Err(_) => {
                                    tracing::warn!("OpenAI realtime sent an unreadable event");
                                    continue 'reader;
                                }
                            };
                            let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
                            match kind {
                                "session.updated" => {
                                    opened = true;
                                    if let Some(tx) = open_tx.take() {
                                        let _ = tx.send(Ok(()));
                                    }
                                }
                                "response.output_audio.delta" | "response.audio.delta" => {
                                    if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                                        let _ = events.send(RealtimeVoiceEvent::Audio { payload: delta.to_owned() });
                                    }
                                }
                                "input_audio_buffer.speech_started" => {
                                    let _ = events.send(RealtimeVoiceEvent::SpeechStarted);
                                }
                                "response.output_audio_transcript.done"
                                | "response.audio_transcript.done" => {
                                    let text = event.get("transcript").and_then(Value::as_str).unwrap_or("").trim();
                                    if !text.is_empty() {
                                        let _ = events.send(RealtimeVoiceEvent::Transcript {
                                            speaker: LineSpeaker::Agent,
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                                "conversation.item.input_audio_transcription.completed" => {
                                    let text = event.get("transcript").and_then(Value::as_str).unwrap_or("").trim();
                                    if !text.is_empty() {
                                        let _ = events.send(RealtimeVoiceEvent::Transcript {
                                            speaker: LineSpeaker::Party,
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                                "response.done" => {
                                    let items = event
                                        .pointer("/response/output")
                                        .and_then(Value::as_array)
                                        .cloned()
                                        .unwrap_or_default();
                                    for item in items {
                                        if item.get("type").and_then(Value::as_str) != Some("function_call") {
                                            continue;
                                        }
                                        let (Some(call_id), Some(name)) = (
                                            item.get("call_id").and_then(Value::as_str),
                                            item.get("name").and_then(Value::as_str),
                                        ) else {
                                            continue;
                                        };
                                        let _ = events.send(RealtimeVoiceEvent::ToolCall {
                                            call_id: call_id.to_owned(),
                                            name: name.to_owned(),
                                            arguments: item
                                                .get("arguments")
                                                .and_then(Value::as_str)
                                                .unwrap_or("{}")
                                                .to_owned(),
                                        });
                                    }
                                }
                                "error" => {
                                    let error = event.get("error");
                                    let error_type = error.and_then(|e| e.get("type")).and_then(Value::as_str).unwrap_or_default();
                                    let error_code = error.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or_default();
                                    tracing::warn!(error_type, error_code, "OpenAI realtime error");
                                    if !opened {
                                        last_error = error
                                            .and_then(|e| e.get("message"))
                                            .and_then(Value::as_str)
                                            .map(str::to_owned)
                                            .or_else(|| (!error_code.is_empty()).then(|| error_code.to_owned()))
                                            .or_else(|| Some("The voice service refused the call.".to_owned()));
                                        break 'reader;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Message::Close(frame) => {
                            close_code = frame.map(|f| f.code.into());
                            break 'reader;
                        }
                        Message::Binary(_) => {}
                        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                    }
                }
                if let Some(tx) = open_tx.take() {
                    let cause = last_error.clone().unwrap_or_else(|| {
                        format!("closed {}", close_code.unwrap_or(1006))
                    });
                    let _ = tx.send(Err(cause));
                }
                if opened {
                    let error = if reader_purpose.load(Ordering::SeqCst) {
                        None
                    } else {
                        Some(last_error.clone().unwrap_or_else(|| {
                            format!("The voice service hung up ({}).", close_code.unwrap_or(1006))
                        }))
                    };
                    let _ = events.send(RealtimeVoiceEvent::Closed { error });
                }
                let _ = done_tx.send(());
            });
            match tokio::time::timeout(OPEN_TIMEOUT, open_rx).await {
                Ok(Ok(Ok(()))) => Ok(Arc::new(SessionImpl {
                    out: out_tx,
                    purpose: Arc::clone(&purpose),
                    done_rx: Mutex::new(Some(done_rx)),
                }) as Arc<dyn RealtimeVoiceSession>),
                Ok(Ok(Err(_cause))) => {
                    writer.abort();
                    reader.abort();
                    Err(UNAVAILABLE.to_owned())
                }
                Ok(Err(_)) => {
                    writer.abort();
                    reader.abort();
                    Err(UNAVAILABLE.to_owned())
                }
                Err(_) => {
                    purpose.store(true, Ordering::SeqCst);
                    writer.abort();
                    reader.abort();
                    Err("The voice service did not start the call in time.".to_owned())
                }
            }
        })
    }
}
