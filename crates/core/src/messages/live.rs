//! The live projection (ORG-31 step 1): TS
//! `projectMessages` over the live event types a snapshot
//! reads (`thread.progress`, `agent.tool.called`,
//! `thread.subagent`, and the events that stop a run's
//! helpers). `thread.message.created` and
//! `thread.cloud_agent` never reach this port — the
//! snapshot's event query filters them out upstream.
//! `preserveIdentitySource` is runtime-only symbol
//! provenance in TS and a no-op here.

use serde_json::Value;

use rakazo_contracts::threads::ThreadMessage;
use rakazo_contracts::threads_message_blocks::{
    MessageBlock, MessageRole, StepEntry, SubagentStatus,
};

/// One persisted event, opened, as the reducer reads it.
#[derive(Clone, Debug)]
pub struct LiveEvent {
    pub id: String,
    pub thread_id: String,
    pub seq: i64,
    pub ty: String,
    pub payload: Value,
    pub run_id: Option<String>,
    pub bot_id: Option<String>,
    pub created_at: String,
}

/// One run as the settle pass sees it.
#[derive(Clone, Debug)]
pub struct RunSample {
    pub id: String,
    pub status: String,
}

struct LiveProjection {
    id: String,
    thread_id: String,
    seq: i64,
    bot_id: Option<String>,
    run_id: Option<String>,
    created_at: String,
    blocks: Vec<MessageBlock>,
}

fn is_terminal(ty: &str) -> bool {
    matches!(ty, "run.completed" | "run.failed" | "run.cancelled")
}

fn stops_run_helpers(ty: &str) -> bool {
    is_terminal(ty) || ty == "run.waiting_input" || ty == "computer.takeover.requested"
}

fn progress_message_id(event: &LiveEvent) -> String {
    match &event.run_id {
        Some(run_id) => format!("progress:{run_id}"),
        None => format!("progress:{}", event.id),
    }
}

fn js_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(_) => String::new(),
    }
}

fn truthy_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::Number(number)) if number.as_f64().is_some_and(|n| n != 0.0) => {
            Some(number.to_string())
        }
        Some(Value::Bool(true)) => Some("true".to_owned()),
        _ => None,
    }
}

fn subagent_block(payload: &Value) -> MessageBlock {
    let status = payload.get("status").and_then(Value::as_str);
    MessageBlock::Subagent {
        agent_id: js_string(payload.get("agentId")),
        name: js_string(payload.get("name")),
        task: js_string(payload.get("task")),
        status: match status {
            Some("completed") => SubagentStatus::Completed,
            Some("failed") => SubagentStatus::Failed,
            _ => SubagentStatus::Running,
        },
        progress: truthy_string(payload.get("progress")),
        result: truthy_string(payload.get("result")),
    }
}

fn settle_run_subagents(messages: &mut [ThreadMessage], run_id: &str) {
    for message in messages.iter_mut() {
        if message.run_id.as_deref() != Some(run_id) {
            continue;
        }
        for block in message.blocks.iter_mut() {
            if let MessageBlock::Subagent {
                status,
                result,
                ..
            } = block
                && *status == SubagentStatus::Running
            {
                *status = SubagentStatus::Failed;
                *result = Some("stopped".to_owned());
            }
        }
    }
}

fn humanize_tool_name(name: &str) -> String {
    let spaced = name.replace('_', " ").trim().to_owned();
    if spaced.is_empty() {
        return name.to_owned();
    }
    let lower = spaced.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => lower,
    }
}

fn append_tool_step(steps: &mut Vec<StepEntry>, tool_name: &str) {
    let label = humanize_tool_name(tool_name);
    if let Some(last) = steps.last_mut()
        && last.label == label
    {
        last.count += 1;
        return;
    }
    steps.push(StepEntry {
        label,
        count: 1,
        note: None,
        outcomes: None,
    });
}

fn append_text_segment(segments: &mut Vec<MessageBlock>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(MessageBlock::Text { text: last, .. }) = segments.last_mut() {
        last.push_str(text);
        return;
    }
    segments.push(MessageBlock::Text {
        text: text.to_owned(),
        peer_inline: None,
    });
}

fn append_tool_call_segment(segments: &mut Vec<MessageBlock>, tool_name: &str) {
    let mut steps = match segments.last() {
        Some(MessageBlock::Steps { steps, .. }) => steps.clone(),
        _ => Vec::new(),
    };
    append_tool_step(&mut steps, tool_name);
    let block = MessageBlock::Steps {
        steps,
        duration_ms: None,
        peer_inline: None,
        peer_reply: None,
    };
    if matches!(segments.last(), Some(MessageBlock::Steps { .. })) {
        *segments.last_mut().expect("steps tail") = block;
    } else {
        segments.push(block);
    }
}

fn ends_sentence(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return true;
    }
    let mut rest = trimmed;
    while let Some(c @ ('"' | '\'' | '\u{201d}' | '\u{2019}' | ')' | ']')) = rest.chars().last() {
        rest = &rest[..rest.len() - c.len_utf8()];
    }
    matches!(rest.chars().last(), Some('.' | '!' | '?'))
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS `slice(from)` in UTF-16 units, clamped to a char boundary.
fn slice_utf16_from(text: &str, from_units: usize) -> String {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        if units >= from_units {
            return text[index..].to_owned();
        }
        units += ch.len_utf16();
    }
    String::new()
}

fn live_message_text(blocks: &[MessageBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            MessageBlock::Text { text, .. } | MessageBlock::Progress { text, .. } => {
                out.push_str(text);
            }
            _ => {}
        }
    }
    out
}

fn progress_message_text(payload: &Value, previous: &str) -> String {
    if let Some(delta) = payload.get("delta").and_then(Value::as_str) {
        return format!("{previous}{delta}");
    }
    payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

enum LiveUpdate<'a> {
    Progress(&'a Value),
    Tool(String),
}

fn reduce_live_message_blocks(
    current: Vec<MessageBlock>,
    update: LiveUpdate<'_>,
) -> Vec<MessageBlock> {
    let mut blocks = current;
    if let LiveUpdate::Progress(payload) = &update
        && payload.get("reset").and_then(Value::as_bool) == Some(true)
    {
        let waiting_names: Vec<String> = match blocks.last() {
            Some(MessageBlock::Progress {
                pending_tool_names: Some(names),
                ..
            }) => names.clone(),
            _ => Vec::new(),
        };
        blocks.retain(|block| {
            !matches!(block, MessageBlock::Text { .. } | MessageBlock::Progress { .. })
        });
        for name in waiting_names {
            append_tool_call_segment(&mut blocks, &name);
        }
    }
    let tail_is_progress = matches!(blocks.last(), Some(MessageBlock::Progress { .. }));
    let mut segments: Vec<MessageBlock> = if tail_is_progress {
        blocks[..blocks.len() - 1].to_vec()
    } else {
        blocks.clone()
    };
    let prior_text = live_message_text(&blocks);
    let flushed_len = if tail_is_progress {
        let tail_text = match blocks.last() {
            Some(MessageBlock::Progress { text, .. }) => text.clone(),
            _ => String::new(),
        };
        utf16_len(&prior_text) - utf16_len(&tail_text)
    } else {
        utf16_len(&prior_text)
    };
    let tail_text = match &update {
        LiveUpdate::Progress(payload) => {
            slice_utf16_from(&progress_message_text(payload, &prior_text), flushed_len)
        }
        LiveUpdate::Tool(_) => match blocks.last() {
            Some(MessageBlock::Progress { text, .. }) => text.clone(),
            _ => String::new(),
        },
    };
    let mut pending: Vec<String> = match blocks.last() {
        Some(MessageBlock::Progress {
            pending_tool_names: Some(names),
            ..
        }) => names.clone(),
        _ => Vec::new(),
    };
    if let LiveUpdate::Tool(name) = &update {
        pending.push(name.clone());
    }
    let activity = match &update {
        LiveUpdate::Progress(payload) => payload.get("activity").and_then(Value::as_bool) == Some(true),
        LiveUpdate::Tool(_) => matches!(
            blocks.last(),
            Some(MessageBlock::Progress {
                activity: Some(true),
                ..
            })
        ),
    };
    let shown = match &update {
        LiveUpdate::Progress(payload) => payload.get("shown").and_then(Value::as_bool) == Some(true),
        LiveUpdate::Tool(_) => matches!(
            blocks.last(),
            Some(MessageBlock::Progress {
                shown: Some(true),
                ..
            })
        ),
    };
    if !pending.is_empty() && ends_sentence(&tail_text) {
        if !activity {
            append_text_segment(&mut segments, &tail_text);
        }
        for name in &pending {
            append_tool_call_segment(&mut segments, name);
        }
        return segments;
    }
    if tail_text.is_empty() {
        return segments;
    }
    segments.push(MessageBlock::Progress {
        text: tail_text,
        activity: activity.then_some(true),
        shown: shown.then_some(true),
        pending_tool_names: (!pending.is_empty()).then_some(pending),
    });
    segments
}

fn blank_message(
    id: String,
    thread_id: &str,
    seq: i64,
    bot_id: Option<String>,
    run_id: Option<String>,
    created_at: String,
    blocks: Vec<MessageBlock>,
) -> ThreadMessage {
    ThreadMessage {
        id,
        thread_id: thread_id.to_owned(),
        seq,
        role: MessageRole::Bot,
        blocks,
        bot_id,
        author: None,
        reply_to_message_id: None,
        reply_quote: None,
        reply_quotes: None,
        reply_preview: None,
        run_id,
        call_id: None,
        created_at,
    }
}

/// TS `projectMessages(events, [], runs)` over the live
/// types: progress and tool calls fold into one live
/// message per run, subagent chips ride beside it (a
/// running chip settles failed when its run is no longer
/// running), and a stop event clears the live projection.
pub fn project_live(events: &[LiveEvent], runs: &[RunSample]) -> Vec<ThreadMessage> {
    let mut messages: Vec<ThreadMessage> = Vec::new();
    let mut live_by_id: Vec<LiveProjection> = Vec::new();
    let mut live_subagents: Vec<ThreadMessage> = Vec::new();
    let mut durable_subagents: Vec<String> = Vec::new();

    let projection_index =
        |live_by_id: &[LiveProjection], id: &str| live_by_id.iter().position(|l| l.id == id);

    for event in events {
        if stops_run_helpers(&event.ty)
            && let Some(run_id) = &event.run_id
        {
            settle_run_subagents(&mut live_subagents, run_id);
        }
        match event.ty.as_str() {
            "thread.progress" => {
                let id = progress_message_id(event);
                let index = match projection_index(&live_by_id, &id) {
                    Some(index) => index,
                    None => {
                        live_by_id.push(LiveProjection {
                            id: id.clone(),
                            thread_id: event.thread_id.clone(),
                            seq: event.seq,
                            bot_id: event.bot_id.clone(),
                            run_id: event.run_id.clone(),
                            created_at: event.created_at.clone(),
                            blocks: Vec::new(),
                        });
                        live_by_id.len() - 1
                    }
                };
                let live = &mut live_by_id[index];
                let blocks = std::mem::take(&mut live.blocks);
                live.blocks = reduce_live_message_blocks(blocks, LiveUpdate::Progress(&event.payload));
                live.seq = event.seq;
                live.bot_id = event.bot_id.clone();
                live.created_at = event.created_at.clone();
            }
            "agent.tool.called" => {
                let name = js_string(event.payload.get("name"));
                if name == "ask_user" {
                    continue;
                }
                let id = progress_message_id(event);
                let index = match projection_index(&live_by_id, &id) {
                    Some(index) => index,
                    None => {
                        live_by_id.push(LiveProjection {
                            id: id.clone(),
                            thread_id: event.thread_id.clone(),
                            seq: event.seq,
                            bot_id: event.bot_id.clone(),
                            run_id: event.run_id.clone(),
                            created_at: event.created_at.clone(),
                            blocks: Vec::new(),
                        });
                        live_by_id.len() - 1
                    }
                };
                let live = &mut live_by_id[index];
                let blocks = std::mem::take(&mut live.blocks);
                live.blocks = reduce_live_message_blocks(blocks, LiveUpdate::Tool(name));
                live.seq = event.seq;
                live.bot_id = event.bot_id.clone();
                live.created_at = event.created_at.clone();
            }
            "thread.cleared" => {
                messages.clear();
                live_by_id.clear();
                live_subagents.clear();
                durable_subagents.clear();
                continue;
            }
            "thread.subagent" => {
                let block = subagent_block(&event.payload);
                let agent_id = match &block {
                    MessageBlock::Subagent { agent_id, .. } => agent_id.clone(),
                    _ => unreachable!(),
                };
                if durable_subagents.contains(&agent_id) {
                    continue;
                }
                let message = blank_message(
                    format!("subagent:{agent_id}"),
                    &event.thread_id,
                    event.seq,
                    event.bot_id.clone(),
                    event.run_id.clone(),
                    event.created_at.clone(),
                    vec![block],
                );
                match live_subagents
                    .iter_mut()
                    .find(|m| m.id == message.id)
                {
                    Some(existing) => *existing = message,
                    None => live_subagents.push(message),
                }
                continue;
            }
            _ => {}
        }
        if stops_run_helpers(&event.ty) {
            match &event.run_id {
                Some(run_id) => {
                    let id = format!("progress:{run_id}");
                    live_by_id.retain(|live| live.id != id);
                }
                None => live_by_id.clear(),
            }
        }
    }

    let running: Vec<&str> = runs
        .iter()
        .filter(|run| run.status == "running")
        .map(|run| run.id.as_str())
        .collect();
    let mut helper_run_ids: Vec<String> = Vec::new();
    for message in &live_subagents {
        if let Some(run_id) = &message.run_id
            && !helper_run_ids.contains(run_id)
        {
            helper_run_ids.push(run_id.clone());
        }
    }
    for run_id in &helper_run_ids {
        if !running.contains(&run_id.as_str()) {
            settle_run_subagents(&mut live_subagents, run_id);
        }
    }
    messages.extend(live_subagents);
    for live in live_by_id {
        if !live.blocks.is_empty() {
            messages.push(blank_message(
                live.id,
                &live.thread_id,
                live.seq,
                live.bot_id,
                live.run_id,
                live.created_at,
                live.blocks,
            ));
        }
    }
    messages
}
