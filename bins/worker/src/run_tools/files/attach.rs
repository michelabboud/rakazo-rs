//! `attach_file` (TOOL-16 T16-10/T16-11/T16-12):
//! read a workspace file, store it as an artifact
//! of this run, and post it as a block of the bot's
//! message — artifact, message and effect result
//! commit together, so a retry cannot post twice.
//! TS: `run-tools-files.ts` `attach_file` over
//! `attachWorkspaceFileToThread` (PAG-19). The
//! screenshot form lands with the screen tools
//! (TOOL-18).

use std::sync::Arc;

use rakazo_contracts::threads_attachments::infer_attachment_mime_type;
use rakazo_db::run_artifacts::{AttachError, FileDeps, RunFile, attach_run_file};
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::{FILE_NOT_READABLE, arg_string, read_workspace_bytes, record_action, upload_limit};

const EFFECT_CHANGED: &str = "attach_file effect changed";

pub async fn attach_file(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let file_path = arg_string(&call.args, "path", "");
    let fail_path = file_path.clone();
    let fail = move |ctx: &RunToolContext, error: &str| {
        let text = ctx.redact(error);
        json!({ "error": text, "path": fail_path.clone() })
    };
    let read = match read_workspace_bytes(&ctx, &call.name, &file_path).await {
        Ok(read) => read,
        Err(error) => {
            record_action(
                &ctx,
                &call,
                "attach_file",
                &file_path,
                Some(&error.to_string()),
                None,
            )
            .await;
            return Err(error);
        }
    };
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) => {
            let text = if error == FILE_NOT_READABLE {
                attachable_home_error(&ctx, &file_path).await
            } else {
                error
            };
            let value = fail(&ctx, &text);
            record_action(&ctx, &call, "attach_file", &file_path, Some(&text), None).await;
            return Ok(ToolReply::new(value));
        }
    };
    let shown = attached_text(&ctx, &file_path, &bytes);
    let background =
        rakazo_core::runs::run_state::is_background_run_trigger(Some(&ctx.run.trigger));
    let deps = FileDeps {
        pool: ctx.deps.pool.clone(),
        files: ctx.deps.files.clone(),
        ring: ctx.deps.ring.clone(),
        max_upload_size_bytes: Some(upload_limit(&ctx)),
    };
    let name_arg = match call.args.get("name") {
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    let description_arg = match call.args.get("description") {
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    let effect_id = call.effect_id.clone();
    let mark_unread = ctx.run.trigger != "bot_message";
    let lease = ctx.lease.clone();
    let run_write = (
        ctx.run.run_id.clone(),
        ctx.run.space_id.clone(),
        ctx.run.thread_id.clone(),
        ctx.run.bot_id.clone(),
    );
    let ring = ctx.deps.ring.clone();
    let posted_seq: Arc<std::sync::Mutex<Option<i32>>> = Arc::new(std::sync::Mutex::new(None));
    let posted_for_closure = Arc::clone(&posted_seq);
    let file_path_for_closure = file_path.clone();
    let shown_for_closure = shown.clone();
    let saved = attach_run_file(
        &deps,
        RunFile {
            space_id: &ctx.run.space_id,
            user_id: &ctx.run.user_id,
            bot_id: &ctx.run.bot_id,
            group_id: ctx.run.group_id.as_deref(),
            run_id: &ctx.run.run_id,
            path: &file_path,
            name: name_arg.as_deref(),
            description: description_arg.as_deref(),
            bytes: &bytes,
        },
        move |tx, artifact| {
            let effect_id = effect_id.clone();
            let run_write = run_write.clone();
            let ring = ring.clone();
            let posted = Arc::clone(&posted_for_closure);
            let shown = shown_for_closure.clone();
            let file_path = file_path_for_closure.clone();
            let lease = lease.clone();
            let background = background;
            Box::pin(async move {
                // Background runs post no message; the
                // executor stores the returned result.
                if background {
                    return Ok(());
                }
                let block = json!({
                    "kind": if artifact_is_image(&artifact.mime_type) { "image" } else { "file" },
                    "artifactId": artifact.id,
                    "mimeType": artifact.mime_type,
                    "name": artifact.name,
                });
                let mut block = block;
                if block["kind"] == "file" {
                    block["size"] = json!(artifact.size);
                }
                let write = rakazo_db::run_history::RunWrite {
                    run_id: &run_write.0,
                    space_id: &run_write.1,
                    thread_id: &run_write.2,
                    bot_id: &run_write.3,
                    lease: lease
                        .as_ref()
                        .map(|lease| (lease.owner.as_str(), lease.fence)),
                };
                let written = rakazo_db::run_history::add_message_in(
                    tx,
                    ring.as_ref(),
                    &write,
                    &rakazo_db::run_history::NewMessage {
                        role: rakazo_db::run_history::Role::Bot,
                        blocks: vec![block],
                        tool_history: None,
                        mark_unread: Some(mark_unread),
                        client_nonce: None,
                    },
                )
                .await
                .map_err(|error| AttachError::Message(error.to_string()))?;
                if let Some(seq) = written.event_seq
                    && let Ok(mut slot) = posted.lock()
                {
                    *slot = Some(seq);
                }
                if let Some(effect_id) = &effect_id {
                    let mut result = json!({
                        "ok": true,
                        "artifactId": artifact.id,
                        "path": file_path,
                    });
                    if let serde_json::Value::Object(fields) = &shown {
                        for (key, value) in fields {
                            result[key] = value.clone();
                        }
                    }
                    let completed = rakazo_db::external_effects::complete_in(
                        tx,
                        effect_id,
                        rakazo_db::external_effects::EffectStatus::Executing,
                        &result,
                    )
                    .await
                    .map_err(|error| AttachError::Message(error.to_string()))?;
                    if !completed {
                        return Err(AttachError::Message(EFFECT_CHANGED.to_owned()));
                    }
                }
                Ok(())
            })
        },
    )
    .await;
    match saved {
        Ok(attached) => {
            let posted_seq = *posted_seq.lock().expect("posted lock");
            if let Some(seq) = posted_seq {
                rakazo_db::run_history::notify_thread(&ctx.deps.pool, &ctx.run.thread_id, seq)
                    .await;
            }
            record_action(&ctx, &call, "attach_file", &file_path, None, None).await;
            let mut result = json!({
                "ok": true,
                "artifactId": attached.artifact_id,
                "path": file_path,
            });
            if let serde_json::Value::Object(fields) = &shown {
                for (key, value) in fields {
                    result[key] = value.clone();
                }
            }
            let mut reply = ToolReply::new(result);
            if !background {
                reply.store_effect = false;
            }
            Ok(reply)
        }
        Err(AttachError::Message(text)) if text == EFFECT_CHANGED => {
            // Another attempt settled this effect while
            // we worked: its stored result stands.
            if let Some(effect_id) = &call.effect_id
                && let Ok(Some(row)) =
                    rakazo_db::external_effects::find_by_id(&ctx.deps.pool, effect_id).await
                && row.status() == Some(rakazo_db::external_effects::EffectStatus::Completed)
            {
                let mut reply =
                    ToolReply::new(row.result.clone().unwrap_or(serde_json::Value::Null));
                reply.store_effect = false;
                return Ok(reply);
            }
            Err(ToolError::Unknown)
        }
        Err(error) => {
            let text = error.to_string();
            let value = fail(&ctx, &text);
            record_action(&ctx, &call, "attach_file", &file_path, Some(&text), None).await;
            Ok(ToolReply::new(value))
        }
    }
}

fn artifact_is_image(mime_type: &str) -> bool {
    rakazo_contracts::threads_attachments::is_attachment_image_mime_type(mime_type)
}

/// What a text file holds (T16-12): the first 1,000
/// UTF-16 units, redacted, when the file is text.
fn attached_text(ctx: &RunToolContext, file_path: &str, bytes: &[u8]) -> serde_json::Value {
    let Some(mime) = infer_attachment_mime_type(file_path, None) else {
        return json!({});
    };
    if !mime.starts_with("text/") && mime != "application/json" {
        return json!({});
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return json!({});
    };
    let text = ctx.redact(text);
    if text.encode_utf16().count() <= 1000 {
        json!({ "content": text })
    } else {
        let units: Vec<u16> = text.encode_utf16().take(1000).collect();
        let units = match units.last() {
            Some(unit) if (0xd800..=0xdbff).contains(unit) => &units[..units.len() - 1],
            _ => &units[..],
        };
        json!({ "contentStart": String::from_utf16_lossy(units) })
    }
}

/// The home error for a file that could not be read
/// (TS `attachableHomeError` in `run-tools-files.ts`
/// over `run-tools-files.prompt.ts`).
async fn attachable_home_error(ctx: &RunToolContext, file_path: &str) -> String {
    let shown = ctx.redact(file_path);
    let kind: Option<String> = sqlx::query_scalar(
        r#"SELECT c.kind FROM computers c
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
    let host_environment = kind.as_deref().is_some_and(|kind| {
        rakazo_adapters::computer_providers::sandbox_kind_capabilities(kind).runs_on_user_machine
    });
    if host_environment {
        return format!("{shown}: {FILE_NOT_READABLE}");
    }
    if rakazo_core::workspace_paths::outside_workspace_home(file_path) {
        return format!(
            "{shown} was not found. Only files in your home can be attached, and an absolute path like this one is looked up inside your home. If the file is elsewhere on the computer, copy it into your home first, then attach the copy."
        );
    }
    let scope = super::stored_scope(ctx).await;
    let home = match &scope {
        rakazo_core::workspace_paths::WorkspaceScope::Team { bot_id } => {
            match rakazo_core::workspace_paths::team_bot_workspace_directory(bot_id) {
                Ok(dir) => format!("your home ({dir})"),
                Err(_) => "your home".to_owned(),
            }
        }
        rakazo_core::workspace_paths::WorkspaceScope::Own => "your home".to_owned(),
    };
    format!(
        "{shown} was not found in your home or could not be read. A relative path starts at {home}, not at the folder a shell command ran in."
    )
}
