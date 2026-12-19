//! The bot's own-computer file tools (TOOL-16):
//! `list_files`, `read_file`, `write_file` and
//! `attach_file` over the run's computer (TOOL-43),
//! plus the reader other areas call for a file a
//! connector takes as input. TS: `run-tools-files.ts`
//! handlers over `workspace-file-tools.ts`, the
//! stopped reads in `run-stopped-file.ts`, and the
//! path rules in `computer-support.ts` (now
//! `rakazo_core::workspace_paths`).

pub mod attach;
pub mod list;
pub mod range;
pub mod read;
pub mod stopped;
pub mod write;

use std::sync::Arc;

use rakazo_adapters::computers::{SandboxError, SandboxProvider};
use rakazo_contracts::threads_attachments::{ATTACHMENT_MAX_BYTES, infer_attachment_mime_type};
use rakazo_core::workspace_paths::WorkspaceScope as CoreScope;
use serde_json::Value;

use super::context::{RunToolContext, ToolDeps};
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{ToolCall, ToolError};
use crate::run_computer::{ReadyComputer, WorkspaceScope};

/// `readWorkspaceFile`'s unreadable answer.
pub const FILE_NOT_READABLE: &str = "file not found or unreadable";
/// `readWorkspaceFile`'s too-large answer.
pub const FILE_TOO_LARGE: &str = "file is too large to attach";
const COMPUTER_UNREACHABLE: &str =
    "the computer could not be reached to read the file; try again later";
/// No computer is configured for this bot.
pub const NO_COMPUTER: &str = "no computer is configured for this bot";

/// Largest picture a tool reads to show the model
/// (TS `TOOL_IMAGE_MAX_BYTES`).
pub const TOOL_IMAGE_MAX_BYTES: usize = ATTACHMENT_MAX_BYTES;
/// A file a connected app gets, at most (T16-13).
pub const CONNECTOR_FILE_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// `String(args[key] ?? fallback)` as the model
/// arguments carry it.
pub fn arg_string(args: &Value, key: &str, fallback: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => flag.to_string(),
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(_) => "[object Object]".to_owned(),
    }
}

/// TS `textContentArg`: nullish falls back, an object
/// stringifies pretty, anything else reads as text.
pub fn text_content_arg(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(Value::Object(_)) | Some(Value::Array(_)) => {
            serde_json::to_string_pretty(value.unwrap_or(&Value::Null))
                .unwrap_or_else(|_| fallback.to_owned())
        }
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
    }
}

/// The core path scope for a started computer.
pub fn core_scope(ready: &ReadyComputer, bot_id: &str) -> CoreScope {
    match ready.scope {
        WorkspaceScope::Team => CoreScope::Team {
            bot_id: bot_id.to_owned(),
        },
        WorkspaceScope::Dedicated => CoreScope::Own,
    }
}

/// The bot's stored computer mode before any start
/// (TS assembly's `computer.mode`), read from the
/// computers row that serves the bot.
pub async fn stored_scope(ctx: &RunToolContext) -> CoreScope {
    let scope: Option<String> = sqlx::query_scalar(
        r#"SELECT c.scope FROM computers c
           WHERE c."spaceId" = $1 AND (
             EXISTS (SELECT 1 FROM bots b WHERE b."computerId" = c.id
                     AND b.id = $2 AND b."archivedAt" IS NULL)
             OR EXISTS (SELECT 1 FROM bots b WHERE c.scope = 'member'
                     AND c."memberBotId" = b.id AND b.id = $2
                     AND b."archivedAt" IS NULL
                     AND b."conversationMode" = 'private'))
           ORDER BY c."createdAt" DESC LIMIT 1"#,
    )
    .bind(&ctx.run.space_id)
    .bind(&ctx.run.bot_id)
    .fetch_optional(&ctx.deps.pool)
    .await
    .ok()
    .flatten();
    // A started computer's own scope wins over the row.
    if let Some(computer) = &ctx.computer
        && let Some(ready) = computer.started()
    {
        return core_scope(&ready, &ctx.run.bot_id);
    }
    CoreScope::from_mode(scope.as_deref().unwrap_or(""), &ctx.run.bot_id)
}

/// Resolve a requested path to its stored form.
pub fn resolve_stored(scope: &CoreScope, requested: &str) -> Result<String, ToolError> {
    scope
        .resolve(requested)
        .map_err(|error| ToolError::Failed(error.to_string()))
}

/// The path as the shell sees it (TS `shellPathOf`):
/// on a team computer the shell starts in the bot's
/// folder, so the stored path reads relative to it.
pub fn shell_path_of(scope: &CoreScope, stored: &str) -> String {
    let CoreScope::Team { bot_id } = scope else {
        return stored.to_owned();
    };
    let Ok(bot_dir) = rakazo_core::workspace_paths::team_bot_workspace_directory(bot_id) else {
        return stored.to_owned();
    };
    posix_relative(&bot_dir, stored)
}

/// Node `path.posix.relative` for two relative paths.
fn posix_relative(from: &str, to: &str) -> String {
    let from_parts: Vec<&str> = from
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let to_parts: Vec<&str> = to
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut out: Vec<&str> = vec![".."; from_parts.len() - common];
    out.extend(&to_parts[common..]);
    out.join("/")
}

pub fn file_too_large_text(scope: &CoreScope, stored: &str, max_bytes: usize) -> String {
    format!(
        "file is over {}; read parts of {} with shell (grep, sed -n, tail)",
        rakazo_contracts::threads_attachments::attachment_size_label(max_bytes),
        shell_path_of(scope, stored)
    )
}

pub fn image_too_large_text(scope: &CoreScope, stored: &str) -> String {
    let source = shell_path_of(scope, stored);
    let (dir, name) = match source.rsplit_once('/') {
        Some((dir, name)) => (format!("{dir}/"), name),
        None => (String::new(), source.as_str()),
    };
    let copy = format!("{dir}{name}-small.jpg");
    format!(
        "image is over {} MB; save a smaller copy with shell (convert {} -resize 2000x2000 {}) and read that",
        TOOL_IMAGE_MAX_BYTES / 1024 / 1024,
        rakazo_adapters::sandbox::workspace_shell::shell_quote(&source),
        rakazo_adapters::sandbox::workspace_shell::shell_quote(&copy),
    )
}

/// The deployment upload limit in bytes (TS
/// `maxUploadSizeBytes` from `MAX_UPLOAD_SIZE_MB`).
pub fn upload_limit(ctx: &RunToolContext) -> usize {
    match rakazo_core::attachments::upload_limit_from_env(
        (ctx.deps.env)("MAX_UPLOAD_SIZE_MB").as_deref(),
    ) {
        Ok(limit) => limit,
        Err(error) => {
            tracing::warn!(%error, "upload limit setting ignored");
            ATTACHMENT_MAX_BYTES
        }
    }
}

/// Record a finished file action for the Activity
/// view (TS `recordComputerAction`): a
/// `computer.command` thread event, best-effort.
pub async fn record_action(
    ctx: &RunToolContext,
    call: &ToolCall,
    kind: &str,
    target: &str,
    error: Option<&str>,
    bytes: Option<i64>,
) {
    let kind = match kind {
        "write_file" => rakazo_contracts::computers::ComputerCommandKind::WriteFile,
        "open_path" => rakazo_contracts::computers::ComputerCommandKind::OpenPath,
        "launch_app" => rakazo_contracts::computers::ComputerCommandKind::LaunchApp,
        _ => rakazo_contracts::computers::ComputerCommandKind::AttachFile,
    };
    let command = rakazo_contracts::computers::ComputerCommand {
        execution_id: call.execution_id.clone(),
        kind,
        command: ctx.redact(target),
        cwd: ".".to_owned(),
        status: rakazo_contracts::computers::ComputerCommandStatus::Done,
        exit_code: Some(i64::from(error.is_some())),
        output: error.map(|text| ctx.redact(text)).unwrap_or_default(),
        bytes,
    };
    if let Ok(payload) = serde_json::to_value(&command) {
        let _ = ctx.append_event("computer.command", &payload).await;
    }
}

/// Read a file from this bot's computer that can
/// become an attachment, without saving it (TS
/// `readWorkspaceFile`). The outer error failed the
/// call (a start failure); the inner is the text a
/// finished `{error}` result carries.
pub async fn read_workspace_bytes(
    ctx: &RunToolContext,
    tool_name: &str,
    file_path: &str,
) -> Result<Result<Vec<u8>, String>, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Ok(Err(NO_COMPUTER.to_owned()));
    };
    let limit = upload_limit(ctx);
    let scope = stored_scope(ctx).await;
    let stored = match scope.resolve(file_path) {
        Ok(stored) => stored,
        Err(_) => return Ok(Err(FILE_NOT_READABLE.to_owned())),
    };
    let ready = computer.get("tool", tool_name).await?;
    let adapter = computer.adapter_ctx(&ready);
    let bytes = match computer
        .sandbox()
        .read_file(&ready.reference, &stored, &adapter, Some(limit as u64))
        .await
    {
        Ok(bytes) => bytes,
        Err(SandboxError::FileTooLarge { .. }) => {
            return Ok(Err(FILE_TOO_LARGE.to_owned()));
        }
        Err(error) => {
            return Ok(Err(if is_outage(&error) {
                COMPUTER_UNREACHABLE.to_owned()
            } else {
                FILE_NOT_READABLE.to_owned()
            }));
        }
    };
    if infer_attachment_mime_type(file_path, None).is_none() {
        return Ok(Err("unsupported attachment type".to_owned()));
    }
    Ok(Ok(bytes))
}

/// Whether the provider error reads as an outage
/// (TS `isSandboxProviderOutage`): the provider
/// could not be reached or answered at all.
fn is_outage(error: &SandboxError) -> bool {
    match error {
        SandboxError::Other(text) => {
            let text = text.to_ascii_lowercase();
            text.contains("outage")
                || text.contains("unavailable")
                || text.contains("provider account")
        }
        _ => false,
    }
}

/// A file a connected app gets: at most 50 MiB,
/// path rules as the tools' (T16-13).
#[derive(Debug)]
pub struct ConnectorFile {
    pub name: String,
    pub mime_type: String,
    pub content: Vec<u8>,
}

/// Read a file from this bot's computer that a
/// connector tool takes as a file input (TS
/// `connectorFileReader`).
pub async fn read_for_connector(
    ctx: &RunToolContext,
    path: &str,
) -> Result<ConnectorFile, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(NO_COMPUTER.to_owned()));
    };
    let scope = stored_scope(ctx).await;
    let stored = scope
        .resolve(path)
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    let ready = computer.get("tool", "read_file").await?;
    let adapter = computer.adapter_ctx(&ready);
    let content = computer
        .sandbox()
        .read_file(
            &ready.reference,
            &stored,
            &adapter,
            Some(CONNECTOR_FILE_MAX_BYTES),
        )
        .await
        .map_err(|error| match error {
            too_large @ SandboxError::FileTooLarge { .. } => {
                ToolError::Failed(too_large.to_string())
            }
            _ => ToolError::Failed(format!(
                "{path} was not found on your computer or could not be read"
            )),
        })?;
    let name = path
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
        .to_owned();
    let mime_type = infer_attachment_mime_type(&name, None)
        .unwrap_or("application/octet-stream")
        .to_owned();
    Ok(ConnectorFile {
        name,
        mime_type,
        content,
    })
}

/// User turns whose attachments the recent listing
/// spans (TS `RECENT_TURN_IMAGE_TURNS`).
const RECENT_TURNS: usize = 3;

/// The turn's file listings for dispatch (TOOL-16):
/// the current source message's blocks and the
/// recent files across the last user turns, resolved
/// against artifact rows the way TS
/// `listCurrentTurnFiles` / `listRecentThreadFiles`
/// do. `history` is `(message id, is user)` in
/// turn order.
#[allow(clippy::too_many_arguments)]
pub async fn turn_listings(
    pool: &sqlx::PgPool,
    ring: Option<&Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    source_message_id: Option<&str>,
    history: &[(Option<String>, bool)],
    limit_bytes: usize,
) -> Result<
    (
        Vec<rakazo_contracts::threads_message_blocks::MessageBlock>,
        Vec<crate::run_computer::files::MaterializedFile>,
    ),
    String,
> {
    use rakazo_auth::content_crypto::ContentLocation;
    use rakazo_contracts::threads_attachments::{
        attachment_extension_for_mime_type, attachment_max_count, attachment_size_label,
    };
    use rakazo_contracts::threads_message_blocks::MessageBlock;
    use rakazo_db::content_read::{ContentSource, open_json};

    // Candidate messages: the source plus the newest
    // user turns before it.
    let mut candidate_ids: Vec<String> = Vec::new();
    if let Some(source) = source_message_id {
        candidate_ids.push(source.to_owned());
    }
    let mut turns = 0usize;
    for (id, is_user) in history.iter().rev() {
        if turns >= RECENT_TURNS {
            break;
        }
        let Some(id) = id else { continue };
        if !is_user || Some(id.as_str()) == source_message_id {
            continue;
        }
        turns += 1;
        if !candidate_ids.contains(id) {
            candidate_ids.push(id.clone());
        }
    }
    let mut blocks_by_id: std::collections::HashMap<String, Vec<MessageBlock>> =
        std::collections::HashMap::new();
    if !candidate_ids.is_empty() {
        let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
            r#"SELECT id, blocks FROM messages WHERE id = ANY($1) AND "spaceId" = $2"#,
        )
        .bind(&candidate_ids)
        .bind(space_id)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
        for (id, blocks) in rows {
            let opened = open_json(
                ContentSource::Pool(pool),
                ring.map(Arc::as_ref),
                space_id,
                &ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: id.clone(),
                    owner: thread_id.to_owned(),
                },
                blocks,
            )
            .await
            .unwrap_or(serde_json::Value::Null);
            let parsed: Vec<MessageBlock> = serde_json::from_value(opened).unwrap_or_default();
            blocks_by_id.insert(id, parsed);
        }
    }
    let current: Vec<MessageBlock> = source_message_id
        .and_then(|id| blocks_by_id.get(id).cloned())
        .unwrap_or_default();
    let attachment_ids = |blocks: &[MessageBlock]| -> Vec<String> {
        blocks
            .iter()
            .filter_map(|block| match block {
                MessageBlock::File { artifact_id, .. }
                | MessageBlock::Image { artifact_id, .. } => Some(artifact_id.clone()),
                _ => None,
            })
            .collect()
    };
    let artifact_rows = |ids: Vec<String>| {
        let space_id = space_id.to_owned();
        let pool = pool.clone();
        async move {
            let mut rows: std::collections::HashMap<String, (String, String, i64)> =
                std::collections::HashMap::new();
            if !ids.is_empty() {
                let found: Vec<(String, String, String, i64)> = sqlx::query_as(
                    r#"SELECT id, name, "mimeType", size FROM artifacts
                       WHERE id = ANY($1) AND "spaceId" = $2"#,
                )
                .bind(&ids)
                .bind(&space_id)
                .fetch_all(&pool)
                .await
                .map_err(|error| error.to_string())?;
                for (id, name, mime, size) in found {
                    rows.insert(id, (name, mime, size));
                }
            }
            Ok::<_, String>(rows)
        }
    };
    // Current turn: every attached row must resolve
    // within the limit (TS throws otherwise).
    let current_ids = attachment_ids(&current);
    let current_rows = artifact_rows(current_ids.clone()).await?;
    for block in &current {
        let (artifact_id, name) = match block {
            MessageBlock::File {
                artifact_id, name, ..
            }
            | MessageBlock::Image {
                artifact_id, name, ..
            } => (artifact_id, name),
            _ => continue,
        };
        match current_rows.get(artifact_id) {
            None => {
                return Err(format!("Attached file is unavailable: {name}"));
            }
            Some((_, _, size)) if *size as usize > limit_bytes => {
                return Err(format!(
                    "Attached file exceeds the {} limit: {name}",
                    attachment_size_label(limit_bytes)
                ));
            }
            _ => {}
        }
    }
    // Recent: newest attachments across the last
    // user turns, first sighting wins.
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut turns = 0usize;
    for (id, is_user) in history.iter().rev() {
        if turns >= RECENT_TURNS {
            break;
        }
        let Some(id) = id else { continue };
        if !is_user || Some(id.as_str()) == source_message_id {
            continue;
        }
        turns += 1;
        let Some(blocks) = blocks_by_id.get(id) else {
            continue;
        };
        for artifact_id in attachment_ids(blocks).into_iter().rev() {
            if seen.insert(artifact_id.clone()) {
                selected.push(artifact_id);
            }
        }
    }
    let recent_rows = artifact_rows(selected.clone()).await?;
    let recent: Vec<crate::run_computer::files::MaterializedFile> = selected
        .iter()
        .filter_map(|id| {
            let (name, mime, size) = recent_rows.get(id)?;
            if *size as usize > limit_bytes {
                return None;
            }
            Some(crate::run_computer::files::MaterializedFile {
                name: name.clone(),
                mime_type: mime.clone(),
                size: *size,
                path: format!(
                    "attachments/{id}{}",
                    attachment_extension_for_mime_type(mime)
                ),
            })
        })
        .take(attachment_max_count(None))
        .collect();
    Ok((current, recent))
}

fn offer_for(name: &'static str) -> super::registry::OfferFn {
    Arc::new(move |ctx: &RunToolContext| {
        if !ctx.computer_off && ctx.computer.is_some() && !ctx.disabled_tools.contains(name) {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    })
}

/// Register the four file tools (T16-1: offered only
/// when the bot's computer is not off and a provider
/// exists; descriptions and schemas are TS's
/// `builtin-computer.tool-definition.ts` word for word).
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "list_files",
            "List files and directories in this bot's home. On a Team Computer, relative paths use the bot folder; use shared/... for shared work or bots/... to inspect the Team root.",
            Arc::new(|ctx, call| Box::pin(list::list_files(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
        });
        spec.offer = offer_for("list_files");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::read_only(
            "read_file",
            "Read a UTF-8 text file or an image from this bot's home. On a Team Computer, relative paths use the bot folder and shared/... accesses shared work. Open other binary files with open_path. Long text comes in line ranges; follow nextOffset.",
            Arc::new(|ctx, call| Box::pin(read::read_file(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "offset": { "type": "integer", "description": "First line to read, 1-based." },
                "limit": { "type": "integer", "description": "Maximum number of lines." },
            },
            "required": ["path"],
        });
        spec.offer = offer_for("read_file");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "write_file",
            "Write a UTF-8 file into this bot's home. On a Team Computer, relative paths use the bot folder; use shared/... only for work other bots should share.",
            Arc::new(|ctx, call| Box::pin(write::write_file(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
            },
            "required": ["path", "content"],
        });
        spec.offer = offer_for("write_file");
        spec
    });
    registrar.tool({
        let mut spec = ToolSpec::effect(
            "attach_file",
            "Attach a workspace file from this bot's home to the chat thread as an image or common file. The user sees it. Read a file you did not make before attaching it, and say plainly if it does not hold what the user expects. The file stays in place; users can open it from the message and from the Artifacts tab. For a self-contained HTML page, document, or anything else meant to be viewed on its own — give it name and description: a title and a one-line summary. Skip them for an ordinary attachment like a log file or export. To UPDATE something you already made, call this again with the exact same name — it becomes a new version of that same artifact instead of a separate one; a different name always starts a new artifact.",
            Arc::new(|ctx, call| Box::pin(attach::attach_file(ctx, call))),
        );
        spec.input_schema = serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
            },
            "required": ["path"],
        });
        spec.offer = offer_for("attach_file");
        spec
    });
}
