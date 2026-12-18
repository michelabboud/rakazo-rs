//! Carrying one call (MTG-17): bridges audio both ways
//! under the call's lease, runs the call agent's tools,
//! delivers the person's messages, and warns before the
//! time limit. TS source: `PhoneCallBridge.carry` in
//! `phone-call-bridge.ts`. Split from the bridge along
//! responsibilities (ratchet).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::NaiveDateTime;
use futures_util::SinkExt;
use serde_json::Value;
use tokio::sync::{Mutex, mpsc, watch};

use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket};

use rakazo_core::call_agent::{
    CALL_AGENT_TIME_WARNING, CallAgentReplies, CallBriefing, call_agent_instructions,
    call_agent_tools, call_agent_user_message,
};
use rakazo_core::realtime_voice::{
    RealtimeSessionRequest, RealtimeVoiceEvent, RealtimeVoiceSession,
};
use rakazo_core::telephony::{CallEndReason, CallStatus, LineSpeaker, PhoneCallLine, PhoneMediaEvent};
use rakazo_db::leases::HeldLease;
use rakazo_db::phone_calls as repo;

use crate::phone_call_bridge::{BridgeError, PhoneCallBridge, PhoneCallOwner, started_at};

type Sink = futures_util::stream::SplitSink<WebSocket, WsMessage>;

/// What one carried call needs.
pub struct CarryInput {
    pub sink: Arc<Mutex<Sink>>,
    pub stream_id: String,
    pub call: repo::PhoneCallRow,
    pub lease: HeldLease,
    pub socket_closed: Arc<AtomicBool>,
}

/// The done signal: lease lost, socket gone, session ended,
/// or hand-over.
#[derive(Clone)]
pub struct Done {
    flag: Arc<AtomicBool>,
    tx: watch::Sender<bool>,
}

impl Done {
    fn new() -> (Self, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (
            Self {
                flag: Arc::new(AtomicBool::new(false)),
                tx,
            },
            rx,
        )
    }

    fn stop(&self) {
        self.flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(true);
    }

    fn is_done(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

fn at_ms(started: NaiveDateTime) -> i64 {
    (chrono::Utc::now().naive_utc() - started).num_milliseconds().max(0)
}

/// Bridges audio both ways and runs the call agent's tools
/// while the lease holds. Returns true when the call should
/// move to another process.
pub async fn carry_call(
    bridge: &Arc<PhoneCallBridge>,
    input: CarryInput,
    media_rx: &mut mpsc::UnboundedReceiver<PhoneMediaEvent>,
) -> Result<bool, BridgeError> {
    // A stream that arrives while this process stops moves
    // on before it costs a voice session.
    if bridge.is_draining() {
        return Ok(true);
    }
    let CarryInput {
        sink,
        stream_id,
        call,
        lease,
        socket_closed,
    } = input;
    let service = Arc::clone(bridge.service());
    let codec_owner = Arc::clone(bridge.service());
    let user_name = crate::phone_call_bridge::owner_name(bridge.pool(), &call.user_id).await;
    let transcript = call.transcript.clone();
    // Only a call someone has spoken on is resuming; messages
    // sent while it rang are delivered instead.
    let earlier: Vec<PhoneCallLine> = if transcript.iter().any(|line| line.speaker != LineSpeaker::User) {
        transcript.clone()
    } else {
        Vec::new()
    };
    let started = started_at(&call);
    let on_hold = Arc::new(AtomicBool::new(call.status == "on_hold"));
    let ended = Arc::new(AtomicBool::new(false));
    let handing_over = Arc::new(AtomicBool::new(false));
    let mut delivered_user_lines = earlier
        .iter()
        .filter(|line| line.speaker == LineSpeaker::User)
        .count();
    let (done, mut done_rx) = Done::new();
    // Lease loss and socket loss both stop the carry.
    {
        let done = done.clone();
        let lease = lease.clone();
        tokio::spawn(async move {
            loop {
                if done.is_done() || lease.lost() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            done.stop();
        });
    }
    {
        let done = done.clone();
        let socket_closed = Arc::clone(&socket_closed);
        tokio::spawn(async move {
            loop {
                if done.is_done() || socket_closed.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            done.stop();
        });
    }

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<RealtimeVoiceEvent>();
    let owner = PhoneCallOwner {
        user_id: call.user_id.clone(),
        space_id: call.space_id.clone(),
        bot_id: call.bot_id.clone(),
    };
    let request = RealtimeSessionRequest {
        api_key: String::new(),
        model: None,
        voice_id: None,
        instructions: call_agent_instructions(
            &CallBriefing {
                user_name: &user_name,
                to_label: &call.to_label,
                goal: &call.goal,
                facts: &call.facts,
                language: call.language.as_deref(),
            },
            &earlier,
            on_hold.load(Ordering::SeqCst),
        ),
        tools: call_agent_tools(),
        language: call.language.clone(),
        cancelled: Some(Arc::clone(&done.flag)),
    };
    let session = match (bridge.factory())(owner, request, events_tx).await {
        Ok(session) => session,
        Err(error) => {
            // The line dropped or the call moved while the
            // agent connected: nothing failed here.
            if done.is_done() {
                return Ok(false);
            }
            // Nobody would speak on the line: end the call
            // rather than leave it silent.
            tracing::warn!(call_id = %call.id, error = %error, "phone call voice unavailable");
            if let Some(external_id) = &call.external_id {
                bridge.hang_up(external_id).await;
            }
            service
                .finish(
                    &call.id,
                    CallEndReason::Failed,
                    Some("The call could not start because the voice connection was unavailable."),
                    None,
                    true,
                )
                .await?;
            return Ok(false);
        }
    };

    let topic = repo::topic(&call.id);
    let (subscription, mut signal_rx) = bridge.hub().subscribe(&topic).await;
    // Lines the user sent since the agent last read them;
    // one read at a time (this loop is the serializer).
    deliver_user_lines(bridge, &call, &session, &mut delivered_user_lines, &user_name, &done).await;
    // A missed signal must not lose the user's reply for the
    // rest of the call.
    let mut sweep = tokio::time::interval(Duration::from_secs(15));
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let warn_in_ms = i64::from(call.max_seconds) * 1000 - 60_000 - at_ms(started);
    let mut warning_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = (warn_in_ms > 0)
        .then(|| Box::pin(tokio::time::sleep(Duration::from_millis(warn_in_ms.max(0) as u64))));
    let mut warning_armed = warning_timer.is_some();

    let hand_over_flag = Arc::clone(&handing_over);
    bridge
        .register_live(&call.id, hand_over_flag, done.tx.clone())
        .await;
    // A drain that began while this call was being set up
    // did not see it.
    if bridge.is_draining() {
        handing_over.store(true, Ordering::SeqCst);
        done.stop();
    }

    let mut tool_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let codec = codec_owner.telephony().media();
    'carry: loop {
        if done.is_done() {
            break;
        }
        tokio::select! {
            event = events_rx.recv() => {
                match event {
                    Some(RealtimeVoiceEvent::Audio { payload }) => {
                        if !on_hold.load(Ordering::SeqCst) {
                            send_text(&sink, codec.audio(&stream_id, &payload)).await;
                        }
                    }
                    Some(RealtimeVoiceEvent::SpeechStarted) => {
                        if !on_hold.load(Ordering::SeqCst) {
                            send_text(&sink, codec.clear(&stream_id)).await;
                        }
                    }
                    Some(RealtimeVoiceEvent::Transcript { speaker, text }) => {
                        // Hold announcements would fill the
                        // transcript before real conversation.
                        if !on_hold.load(Ordering::SeqCst) {
                            let service = Arc::clone(&service);
                            let call_id = call.id.clone();
                            let thread_id = call.thread_id.clone();
                            let line = PhoneCallLine { speaker, text, at_ms: at_ms(started) };
                            tokio::spawn(async move {
                                if let Err(error) = service.add_lines(&call_id, &thread_id, &[line], false).await {
                                    tracing::warn!(call_id = %call_id, error = %error, "phone call transcript record failed");
                                }
                            });
                        }
                    }
                    Some(RealtimeVoiceEvent::ToolCall { call_id: tool_call_id, name, arguments }) => {
                        tool_handles.push(tokio::spawn(handle_tool(ToolWork {
                            bridge: Arc::clone(bridge),
                            sink: Arc::clone(&sink),
                            session: Arc::clone(&session),
                            call: call.clone(),
                            stream_id: stream_id.clone(),
                            on_hold: Arc::clone(&on_hold),
                            ended: Arc::clone(&ended),
                            done: done.clone(),
                            started,
                            tool_call_id,
                            name,
                            arguments,
                        })));
                    }
                    Some(RealtimeVoiceEvent::Closed { error }) => {
                        if error.is_some() {
                            tracing::warn!(call_id = %call.id, "phone call session closed with an error");
                        }
                        done.stop();
                    }
                    None => done.stop(),
                }
            }
            media = media_rx.recv() => {
                match media {
                    Some(PhoneMediaEvent::Audio { payload }) => session.append_audio(&payload),
                    Some(PhoneMediaEvent::Stop) => done.stop(),
                    Some(_) => {}
                    None => done.stop(),
                }
            }
            _ = signal_rx.recv() => {
                deliver_user_lines(bridge, &call, &session, &mut delivered_user_lines, &user_name, &done).await;
            }
            _ = sweep.tick() => {
                deliver_user_lines(bridge, &call, &session, &mut delivered_user_lines, &user_name, &done).await;
            }
            _ = async {
                match &mut warning_timer {
                    Some(timer) => timer.await,
                    None => std::future::pending::<()>().await,
                }
            }, if warning_armed => {
                warning_armed = false;
                session.instruct(CALL_AGENT_TIME_WARNING);
            }
            _ = done_rx.changed() => {
                if *done_rx.borrow() {
                    break 'carry;
                }
            }
        }
    }

    bridge.hub().unsubscribe(&topic, subscription).await;
    bridge.unregister_live(&call.id).await;
    let _ = futures_util::future::join_all(tool_handles).await;
    let _ = session.close().await;
    if !handing_over.load(Ordering::SeqCst) && !socket_closed.load(Ordering::SeqCst) {
        let mut sink = sink.lock().await;
        let _ = sink
            .send(WsMessage::Close(Some(CloseFrame {
                code: 1000,
                reason: "done".into(),
            })))
            .await;
    }
    Ok(handing_over.load(Ordering::SeqCst) && !ended.load(Ordering::SeqCst))
}

async fn send_text(sink: &Arc<Mutex<Sink>>, text: String) {
    let mut sink = sink.lock().await;
    let _ = sink.send(WsMessage::Text(text.into())).await;
}

struct ToolWork {
    bridge: Arc<PhoneCallBridge>,
    sink: Arc<Mutex<Sink>>,
    session: Arc<dyn RealtimeVoiceSession>,
    call: repo::PhoneCallRow,
    stream_id: String,
    on_hold: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    done: Done,
    started: NaiveDateTime,
    tool_call_id: String,
    name: String,
    arguments: String,
}

async fn handle_tool(work: ToolWork) {
    if let Err(error) = run_tool(&work).await {
        tracing::warn!(call_id = %work.call.id, error = %error, "phone call tool failed");
    }
}

async fn run_tool(work: &ToolWork) -> Result<(), BridgeError> {
    let service = work.bridge.service();
    let codec = service.telephony().media();
    let args: Value = serde_json::from_str::<Value>(&work.arguments).ok().filter(|v| v.is_object()).unwrap_or(Value::Null);
    let reply = |output: &str, respond: bool| {
        work.session.tool_result(&work.tool_call_id, output, respond);
    };
    let record = |line: PhoneCallLine| {
        let service = Arc::clone(service);
        let call_id = work.call.id.clone();
        let thread_id = work.call.thread_id.clone();
        async move {
            if let Err(error) = service.add_lines(&call_id, &thread_id, &[line], false).await {
                tracing::warn!(call_id = %call_id, error = %error, "phone call transcript record failed");
            }
        }
    };
    match work.name.as_str() {
        "press_keys" => {
            let digits: String = args
                .get("digits")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let valid = !digits.is_empty()
                && digits.len() <= 32
                && digits.bytes().all(|b| b.is_ascii_digit() || b == b'*' || b == b'#');
            if !valid {
                reply(CallAgentReplies::BAD_KEYS, true);
                return Ok(());
            }
            send_text(&work.sink, codec.keys(&work.stream_id, &digits)).await;
            record(PhoneCallLine {
                speaker: LineSpeaker::Note,
                text: format!("Pressed {digits}"),
                at_ms: at_ms(work.started),
            })
            .await;
            reply(CallAgentReplies::PRESSED, false);
        }
        "wait_on_hold" => {
            work.on_hold.store(true, Ordering::SeqCst);
            send_text(&work.sink, codec.clear(&work.stream_id)).await;
            if let Err(error) = service
                .set_status(&work.call.id, &work.call.thread_id, CallStatus::OnHold)
                .await
            {
                tracing::warn!(call_id = %work.call.id, error = %error, "phone call hold mark failed");
            }
            reply(CallAgentReplies::ON_HOLD, false);
        }
        "person_answered" => {
            work.on_hold.store(false, Ordering::SeqCst);
            if let Err(error) = service
                .set_status(&work.call.id, &work.call.thread_id, CallStatus::Connected)
                .await
            {
                tracing::warn!(call_id = %work.call.id, error = %error, "phone call connected mark failed");
            }
            reply(CallAgentReplies::PERSON_ANSWERED, true);
        }
        "ask_user" => {
            let question = args.get("question").and_then(Value::as_str).unwrap_or("");
            if let Err(error) = service
                .set_question(
                    &work.call.id,
                    &work.call.thread_id,
                    (!question.is_empty()).then_some(question),
                )
                .await
            {
                tracing::warn!(call_id = %work.call.id, error = %error, "phone call question failed");
            }
            reply(CallAgentReplies::ASKED, true);
        }
        "end_call" => {
            let outcome = args.get("outcome").and_then(Value::as_str).map(str::to_owned);
            work.ended.store(true, Ordering::SeqCst);
            // Saved first: the other side may hang up during
            // the goodbye, and whichever end settles keeps it.
            if let Some(outcome) = &outcome
                && let Err(error) = service.save_outcome(&work.call.id, outcome).await
            {
                tracing::warn!(call_id = %work.call.id, error = %error, "phone call outcome save failed");
            }
            reply(CallAgentReplies::HANGING_UP, false);
            // The goodbye plays out before the line drops.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(2500)) => {}
                _ = async { loop { if work.done.flag.load(Ordering::SeqCst) { break } tokio::time::sleep(Duration::from_millis(50)).await } } => {}
            }
            if let Some(external_id) = &work.call.external_id {
                work.bridge.hang_up(external_id).await;
            }
            service
                .finish(&work.call.id, CallEndReason::Completed, outcome.as_deref(), None, true)
                .await?;
            work.done.stop();
        }
        other => {
            reply(&CallAgentReplies::unknown(other), false);
        }
    }
    Ok(())
}

/// Delivers the lines the user sent since the agent last
/// read them; on a removed or ended call it stops instead.
async fn deliver_user_lines(
    bridge: &Arc<PhoneCallBridge>,
    call: &repo::PhoneCallRow,
    session: &Arc<dyn RealtimeVoiceSession>,
    delivered: &mut usize,
    user_name: &str,
    done: &Done,
) {
    let fresh = match bridge.load(&call.id).await {
        Ok(fresh) => fresh,
        Err(_) => return,
    };
    let Some(fresh) = fresh else {
        // Gone with its Space, or settled elsewhere: nobody
        // should stay on the line.
        if let Some(external_id) = &call.external_id {
            bridge.hang_up(external_id).await;
        }
        done.stop();
        return;
    };
    if fresh.status == "ended" {
        done.stop();
        return;
    }
    let user_lines: Vec<&PhoneCallLine> = fresh
        .transcript
        .iter()
        .filter(|line| line.speaker == LineSpeaker::User)
        .collect();
    let pending: Vec<String> = user_lines
        .iter()
        .skip(*delivered)
        .map(|line| line.text.clone())
        .collect();
    *delivered = user_lines.len();
    if !pending.is_empty() {
        let _ = bridge.service().set_question(&call.id, &call.thread_id, None).await;
        for text in pending {
            session.instruct(&call_agent_user_message(user_name, &text));
        }
    }
}
