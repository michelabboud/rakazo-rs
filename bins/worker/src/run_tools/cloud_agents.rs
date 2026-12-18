//! The four cloud-agent tools (TOOL-24): launch,
//! status, reply, cancel. Arguments are checked in
//! `prepare` before any effect row exists (T24-4);
//! the handler writes the intent row, its card
//! message, and the event in one thread-locked
//! transaction, then queues the poll job. TS
//! source: `cloud-agent-service.ts`,
//! `cloud-agent-tools.ts`, descriptions from
//! `builtin-services.tool-definition.ts`.

use std::sync::Arc;

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};

use rakazo_adapters::cloud_agents::{
    CloudAgentActor, CloudAgentConnection, USER_CLOUD_AGENT_KEY_PREFIX, cloud_agent_https_url,
    cloud_agents_enabled,
};
use rakazo_db::cloud_agents::{
    CloudAgentRow, CloudAgentUpdate, NewCloudAgent, block_json,
};
use rakazo_db::run_history::{NewMessage, Role};

use super::context::RunToolContext;
use super::post::history_error;
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{PreparedCall, ToolCall, ToolError, ToolReply};

const LAUNCH_DESCRIPTION: &str = "Launch a remote cloud coding agent on a connected repository. Returns immediately with a tracking id and status; the agent link appears when launched. Opens a PR when openPr is true. Not the bot computer.";
const STATUS_DESCRIPTION: &str = "Get status, branch, and PR url for a cloud coding agent.";
const REPLY_DESCRIPTION: &str = "Send a follow-up prompt to an existing cloud coding agent.";
const CANCEL_DESCRIPTION: &str = "Cancel the active run on a cloud coding agent.";

const REFUSAL_TEXT: &str =
    "Invalid cloud agent arguments. Raw environment variables are not supported.";
const IMAGE_MIME_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first line, at most 80 UTF-16 units (TS
/// `prompt.split(/\r?\n/, 1)[0].slice(0, 80)`).
fn title_of(prompt: &str) -> String {
    let line = prompt.lines().next().unwrap_or_default();
    let mut out = String::new();
    let mut used = 0usize;
    for ch in line.chars() {
        let width = ch.len_utf16();
        if used + width > 80 {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn refused() -> ToolError {
    ToolError::refused("invalid_cloud_agent_arguments", REFUSAL_TEXT)
}

fn image_ok(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    if keys == ["url"] {
        return object
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| cloud_agent_https_url(url).is_some());
    }
    if keys.len() == 2 && keys.contains(&"data") && keys.contains(&"mimeType") {
        let data = object.get("data").and_then(Value::as_str).unwrap_or_default();
        let mime = object.get("mimeType").and_then(Value::as_str).unwrap_or_default();
        return !data.is_empty()
            && utf16_len(data) <= 20_000_000
            && IMAGE_MIME_TYPES.contains(&mime);
    }
    false
}

fn prompt_object_ok(object: &Map<String, Value>) -> Option<(String, Vec<Value>)> {
    let prompt = object.get("prompt").and_then(Value::as_str)?;
    let prompt = prompt.trim();
    let length = utf16_len(prompt);
    if length == 0 || length > 100_000 {
        return None;
    }
    let mut images = Vec::new();
    if let Some(images_value) = object.get("images") {
        let list = images_value.as_array()?;
        if list.len() > 5 || !list.iter().all(image_ok) {
            return None;
        }
        images = list.clone();
    }
    Some((prompt.to_owned(), images))
}

fn id_of(object: &Map<String, Value>) -> Option<String> {
    let id = object.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_owned())
    }
}

struct Parsed {
    id: Option<String>,
    prompt: Option<String>,
    images: Vec<Value>,
    repository: Option<String>,
    open_pr: Option<bool>,
}

/// TS `validCloudAgentArgs` over the parsed shapes:
/// strict objects, trimmed prompt 1-100,000, at
/// most 5 valid pictures, an https repository.
fn parse_args(name: &str, args: &Value) -> Option<Parsed> {
    let object = args.as_object()?;
    let allowed: &[&str] = match name {
        "cloud_agent_launch" => &["prompt", "images", "repository", "openPr"],
        "cloud_agent_reply" => &["prompt", "images", "id"],
        _ => &["id"],
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    if name == "cloud_agent_status" || name == "cloud_agent_cancel" {
        return Some(Parsed {
            id: Some(id_of(object)?),
            prompt: None,
            images: Vec::new(),
            repository: None,
            open_pr: None,
        });
    }
    let (prompt, images) = prompt_object_ok(object)?;
    let mut parsed = Parsed {
        id: None,
        prompt: Some(prompt),
        images,
        repository: None,
        open_pr: None,
    };
    if name == "cloud_agent_reply" {
        parsed.id = Some(id_of(object)?);
    }
    if name == "cloud_agent_launch" {
        if let Some(repository) = object.get("repository") {
            let repository = repository.as_str()?;
            cloud_agent_https_url(repository)?;
            parsed.repository = Some(repository.to_owned());
        }
        if let Some(open_pr) = object.get("openPr") {
            parsed.open_pr = Some(open_pr.as_bool()?);
        }
    }
    Some(parsed)
}

fn launch_request_json(parsed: &Parsed) -> Value {
    let mut request = Map::new();
    request.insert("prompt".to_owned(), json!(parsed.prompt.clone().unwrap_or_default()));
    if !parsed.images.is_empty() {
        request.insert("images".to_owned(), Value::Array(parsed.images.clone()));
    }
    if let Some(repository) = &parsed.repository {
        request.insert("repository".to_owned(), json!(repository));
    }
    if let Some(open_pr) = parsed.open_pr {
        request.insert("openPr".to_owned(), json!(open_pr));
    }
    Value::Object(request)
}

fn followup_json(parsed: &Parsed) -> Value {
    let mut followup = Map::new();
    followup.insert("prompt".to_owned(), json!(parsed.prompt.clone().unwrap_or_default()));
    if !parsed.images.is_empty() {
        followup.insert("images".to_owned(), Value::Array(parsed.images.clone()));
    }
    Value::Object(followup)
}

/// The tool result for a row (T24-15): the card's
/// fields under `id`, plus the pending markers.
fn result_value(row: &CloudAgentRow) -> Value {
    let block = block_json(row);
    let mut result = Map::new();
    result.insert("id".to_owned(), json!(row.id));
    if let Some(object) = block.as_object() {
        for (key, value) in object {
            if key != "kind" && key != "agentId" {
                result.insert(key.clone(), value.clone());
            }
        }
    }
    if row.cancel_requested {
        result.insert("cancellationPending".to_owned(), json!(true));
    }
    if row.followup_dispatched_at.is_some() {
        result.insert("followupPending".to_owned(), json!(true));
    }
    Value::Object(result)
}

/// The tool-offer facts at turn load (T24-3): a
/// connection may start work, or the person still
/// has agents on their own environments.
pub async fn offer_flags(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<(bool, bool), sqlx::Error> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let deployment = rakazo_adapters::cloud_agents::env::create_cloud_agent_connection(&env);
    let configured = cloud_agents_enabled(deployment.as_ref(), space_id);
    let cleanup = !configured
        && rakazo_db::cloud_agents::exists_user_agent(conn, space_id, user_id)
            .await
            .map_err(|error| match error {
                rakazo_db::error::DbError::Sqlx(inner) => inner,
                other => sqlx::Error::Io(std::io::Error::other(other.to_string())),
            })?;
    Ok((configured, cleanup))
}

async fn connection_for_actor(
    ctx: &RunToolContext,
) -> Option<Arc<CloudAgentConnection>> {
    if let Some(seam) = &ctx.deps.user_cloud_agents {
        let actor = CloudAgentActor {
            space_id: ctx.run.space_id.clone(),
            user_id: ctx.run.user_id.clone(),
            bot_ids: None,
        };
        if let Some(connection) = seam.for_actor(&actor).await {
            return Some(connection);
        }
    }
    let deployment = ctx.deps.cloud_agent.as_ref()?;
    cloud_agents_enabled(Some(deployment), &ctx.run.space_id).then(|| Arc::clone(deployment))
}

fn deployment_enabled(ctx: &RunToolContext) -> Option<Arc<CloudAgentConnection>> {
    let deployment = ctx.deps.cloud_agent.as_ref()?;
    cloud_agents_enabled(Some(deployment), &ctx.run.space_id).then(|| Arc::clone(deployment))
}

async fn enqueue_poll(ctx: &RunToolContext, row: &CloudAgentRow) {
    if row.next_poll_at.is_none() {
        return;
    }
    crate::cloud_agent_poll::enqueue_poll(&ctx.deps.queue, &row.id, None).await;
}

async fn execute(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let name = call.name.as_str();
    let cleanup = name == "cloud_agent_status" || name == "cloud_agent_cancel";
    let per_run = connection_for_actor(&ctx).await;
    if per_run.is_none() && !cleanup {
        return Err(ToolError::Failed(
            "Cloud agents are not configured for this space.".to_owned(),
        ));
    }
    let parsed = parse_args(name, &call.args).ok_or_else(refused)?;
    match name {
        "cloud_agent_launch" => launch(ctx, call, parsed, per_run).await,
        _ => {
            let row = owned_row(&ctx, &parsed).await?;
            match name {
                "cloud_agent_status" => Ok(ToolReply::new(result_value(&row))),
                "cloud_agent_cancel" => cancel(ctx, row).await,
                _ => reply(ctx, call, parsed, row).await,
            }
        }
    }
}

fn tool_error_text(text: &str) -> ToolError {
    ToolError::Failed(text.to_owned())
}

async fn launch(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
    parsed: Parsed,
    connection: Option<Arc<CloudAgentConnection>>,
) -> Result<ToolReply, ToolError> {
    let Some(connection) = connection else {
        return Err(tool_error_text("Cloud agents are not configured for this space."));
    };
    let mut tx = ctx.begin_thread_write(&ctx.run.thread_id).await?;
    let existing = rakazo_db::cloud_agents::find_by_operation_key(&mut tx, &call.effect_key)
        .await
        .map_err(storage)?;
    let (row, event_seq) = if let Some(existing) = existing {
        if existing.space_id != ctx.run.space_id || existing.user_id != ctx.run.user_id {
            return Err(tool_error_text("Cloud agent operation scope changed"));
        }
        // A retry returns the agent it started even
        // when new agents now go elsewhere.
        (existing, None)
    } else {
        let request = launch_request_json(&parsed);
        let created = rakazo_db::cloud_agents::insert(
            &mut tx,
            &NewCloudAgent {
                operation_key: &call.effect_key,
                provider_key: &connection.key,
                space_id: &ctx.run.space_id,
                user_id: &ctx.run.user_id,
                bot_id: &ctx.run.bot_id,
                thread_id: &ctx.run.thread_id,
                title: &title_of(parsed.prompt.as_deref().unwrap_or_default()),
                launch_request: &request,
            },
        )
        .await
        .map_err(storage)?;
        let written = rakazo_db::run_history::add_message_in(
            &mut tx,
            ctx.deps.ring.as_ref(),
            &ctx.run_write(),
            &NewMessage {
                role: Role::Bot,
                blocks: vec![block_json(&created)],
                tool_history: None,
                mark_unread: None,
                client_nonce: None,
            },
        )
        .await
        .map_err(history_error)?;
        let message_id = written.message_id.clone().ok_or(ToolError::Storage)?;
        let saved = rakazo_db::cloud_agents::set_message_id(&mut tx, &created.id, &message_id)
            .await
            .map_err(storage)?;
        (saved, written.event_seq)
    };
    tx.commit().await.map_err(|error| {
        tracing::warn!(error = %error, "cloud agent launch commit failed");
        ToolError::Storage
    })?;
    if let Some(seq) = event_seq {
        rakazo_db::run_history::notify_thread(&ctx.deps.pool, &ctx.run.thread_id, seq).await;
    }
    enqueue_poll(&ctx, &row).await;
    Ok(ToolReply::new(result_value(&row)))
}

fn storage(error: rakazo_db::error::DbError) -> ToolError {
    tracing::warn!(error = %error, "cloud agent storage failed");
    ToolError::Storage
}

async fn owned_row(ctx: &RunToolContext, parsed: &Parsed) -> Result<CloudAgentRow, ToolError> {
    let id = parsed.id.clone().unwrap_or_default();
    let per_run = connection_for_actor(ctx).await;
    let deployment = deployment_enabled(ctx);
    let mut keys: Vec<String> = Vec::new();
    if let Some(connection) = &per_run {
        keys.push(connection.key.clone());
    }
    if let Some(deployment) = &deployment
        && !keys.contains(&deployment.key)
    {
        keys.push(deployment.key.clone());
    }
    let mut tx = ctx.begin_read().await?;
    let row = rakazo_db::cloud_agents::find_owned(
        &mut tx,
        &id,
        &ctx.run.space_id,
        &ctx.run.user_id,
        &keys,
        true,
    )
    .await
    .map_err(storage)?;
    match row {
        Some(row) => Ok(row),
        None => Err(tool_error_text("Unknown cloud agent.")),
    }
}

async fn reply(
    ctx: Arc<RunToolContext>,
    _call: ToolCall,
    parsed: Parsed,
    row: CloudAgentRow,
) -> Result<ToolReply, ToolError> {
    if row.provider_key.starts_with(USER_CLOUD_AGENT_KEY_PREFIX) {
        // A follow-up stays with the bot whose
        // identity the worker will reauthorize.
        let allowed = row.bot_id == ctx.run.bot_id
            && match &ctx.deps.user_cloud_agents {
                Some(seam) => {
                    let actor = CloudAgentActor {
                        space_id: ctx.run.space_id.clone(),
                        user_id: ctx.run.user_id.clone(),
                        bot_ids: Some(vec![ctx.run.bot_id.clone()]),
                    };
                    seam.for_key(&row.provider_key, &actor).await.is_some()
                }
                None => false,
            };
        if !allowed {
            return Err(tool_error_text("Unknown cloud agent."));
        }
    }
    if row.status == "running"
        || row.followup.is_some()
        || row.cancel_requested
        || row.remote_id.is_none()
    {
        return Err(tool_error_text(
            "Wait for the current cloud agent operation to finish.",
        ));
    }
    let now = chrono::Utc::now().naive_utc();
    let update = CloudAgentUpdate {
        followup: Some(Some(followup_json(&parsed))),
        followup_dispatched_at: Some(None),
        status: Some("running".to_owned()),
        generation_inc: true,
        version_inc: true,
        next_poll_at: Some(Some(now)),
        error_count_set: Some(0),
        ..CloudAgentUpdate::default()
    };
    let mut tx = ctx.begin_thread_write(&ctx.run.thread_id).await?;
    let changed = rakazo_db::cloud_agents::update_fenced(&mut tx, &row.id, row.version, &update)
        .await
        .map_err(storage)?;
    if changed == 0 {
        return Err(tool_error_text(
            "Cloud agent changed; check its status and try again.",
        ));
    }
    let saved = rakazo_db::cloud_agents::find_by_id(&mut tx, &row.id)
        .await
        .map_err(storage)?
        .ok_or(ToolError::Storage)?;
    tx.commit().await.map_err(|error| {
        tracing::warn!(error = %error, "cloud agent reply commit failed");
        ToolError::Storage
    })?;
    enqueue_poll(&ctx, &saved).await;
    Ok(ToolReply::new(result_value(&saved)))
}

async fn cancel(
    ctx: Arc<RunToolContext>,
    row: CloudAgentRow,
) -> Result<ToolReply, ToolError> {
    let mut tx = ctx.begin_thread_write(&ctx.run.thread_id).await?;
    rakazo_db::cloud_agents::request_cancel(&mut tx, &row.id)
        .await
        .map_err(storage)?;
    let saved = rakazo_db::cloud_agents::find_by_id(&mut tx, &row.id)
        .await
        .map_err(storage)?
        .ok_or(ToolError::Storage)?;
    tx.commit().await.map_err(|error| {
        tracing::warn!(error = %error, "cloud agent cancel commit failed");
        ToolError::Storage
    })?;
    enqueue_poll(&ctx, &saved).await;
    Ok(ToolReply::new(result_value(&saved)))
}

fn prepare(name: &'static str) -> super::reply::PrepareFn {
    Arc::new(move |_ctx, prepared: PreparedCall| {
        Box::pin(async move {
            if parse_args(name, &prepared.args).is_none() {
                return Err(refused());
            }
            Ok(prepared)
        })
    })
}

fn offer_for(name: &'static str) -> super::registry::OfferFn {
    Arc::new(move |ctx: &RunToolContext| {
        let cleanup_tool = name == "cloud_agent_status" || name == "cloud_agent_cancel";
        if ctx.cloud_agent_configured || (ctx.cloud_agent_cleanup && cleanup_tool) {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    })
}

fn images_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": 5,
        "description": "Optional images (data+mimeType or url).",
        "items": { "type": "object" },
    })
}

/// Register the four cloud-agent tools.
pub fn register(registrar: &mut ToolRegistrar, _deps: &super::context::ToolDeps) {
    let mut launch_spec = ToolSpec::effect(
        "cloud_agent_launch",
        LAUNCH_DESCRIPTION,
        Arc::new(|ctx, call| Box::pin(execute(ctx, call))),
    );
    launch_spec.input_schema = json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string", "description": "Task for the remote agent." },
            "repository": { "type": "string", "description": "Git repository URL (optional for no-repo agents)." },
            "openPr": { "type": "boolean", "description": "Open a pull request when the run finishes." },
            "images": images_schema(),
        },
        "required": ["prompt"],
    });
    launch_spec.prepare = Some(prepare("cloud_agent_launch"));
    launch_spec.offer = offer_for("cloud_agent_launch");
    registrar.tool(launch_spec);

    let mut status_spec = ToolSpec::read_only(
        "cloud_agent_status",
        STATUS_DESCRIPTION,
        Arc::new(|ctx, call| Box::pin(execute(ctx, call))),
    );
    status_spec.input_schema = json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "Cloud agent id from launch." },
        },
        "required": ["id"],
    });
    status_spec.prepare = Some(prepare("cloud_agent_status"));
    status_spec.offer = offer_for("cloud_agent_status");
    registrar.tool(status_spec);

    let mut reply_spec = ToolSpec::effect(
        "cloud_agent_reply",
        REPLY_DESCRIPTION,
        Arc::new(|ctx, call| Box::pin(execute(ctx, call))),
    );
    reply_spec.input_schema = json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "Cloud agent id." },
            "prompt": { "type": "string", "description": "Follow-up instruction." },
            "images": images_schema(),
        },
        "required": ["id", "prompt"],
    });
    reply_spec.prepare = Some(prepare("cloud_agent_reply"));
    reply_spec.offer = offer_for("cloud_agent_reply");
    registrar.tool(reply_spec);

    let mut cancel_spec = ToolSpec::effect(
        "cloud_agent_cancel",
        CANCEL_DESCRIPTION,
        Arc::new(|ctx, call| Box::pin(execute(ctx, call))),
    );
    cancel_spec.input_schema = json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "Cloud agent id." },
        },
        "required": ["id"],
    });
    cancel_spec.prepare = Some(prepare("cloud_agent_cancel"));
    cancel_spec.offer = offer_for("cloud_agent_cancel");
    registrar.tool(cancel_spec);
}

/// The scheduled poll time a stored row carries
/// (kept for the enqueue helper's callers).
pub fn poll_due(row: &CloudAgentRow) -> Option<NaiveDateTime> {
    row.next_poll_at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_refuses_like_zod() {
        let ok = json!({ "prompt": "  Do it  ", "openPr": true });
        let parsed = parse_args("cloud_agent_launch", &ok).expect("valid");
        assert_eq!(parsed.prompt.as_deref(), Some("Do it"));
        assert_eq!(parsed.open_pr, Some(true));
        for (name, args) in [
            ("cloud_agent_launch", json!({ "prompt": "   " })),
            ("cloud_agent_launch", json!({ "prompt": "x", "env": {} })),
            ("cloud_agent_launch", json!({ "prompt": "x", "repository": "http://h/r" })),
            ("cloud_agent_launch", json!({ "prompt": "x", "repository": "https://u:p@h/r" })),
            ("cloud_agent_launch", json!({ "prompt": "x", "openPr": "yes" })),
            ("cloud_agent_launch", json!({ "prompt": "x", "images": [{ "url": "http://h/i" }] })),
            ("cloud_agent_launch", json!({ "prompt": "x", "images": [{ "data": "", "mimeType": "image/png" }] })),
            ("cloud_agent_launch", json!({ "prompt": "x", "images": [{ "data": "AA==", "mimeType": "image/bmp" }] })),
            ("cloud_agent_reply", json!({ "prompt": "x" })),
            ("cloud_agent_status", json!({ "id": "  " })),
            ("cloud_agent_status", json!({ "id": "a", "extra": 1 })),
        ] {
            assert!(parse_args(name, &args).is_none(), "{name} {args}");
        }
        let images: Vec<Value> = (0..6)
            .map(|_| json!({ "url": "https://example.com/i.png" }))
            .collect();
        assert!(parse_args(
            "cloud_agent_launch",
            &json!({ "prompt": "x", "images": images })
        )
        .is_none());
        assert!(parse_args("cloud_agent_reply", &json!({ "id": " a ", "prompt": "x" })).is_some());
    }

    #[test]
    fn titles_take_the_first_line_at_80_units() {
        assert_eq!(title_of("one\ntwo"), "one");
        assert_eq!(title_of(&"x".repeat(100)).len(), 80);
    }
}
