//! `list_files` (TOOL-16 T16-4): direct children of
//! a folder, shown as the model writes paths. A
//! stopped computer answers from its snapshot
//! without starting (T16-8). TS: `listFilesFromTool`
//! in `workspace-file-tools.ts`.

use std::sync::Arc;

use rakazo_adapters::computers::SandboxProvider;
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::{arg_string, core_scope, stored_scope};

pub async fn list_files(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(super::NO_COMPUTER.to_owned()));
    };
    let requested = arg_string(&call.args, "path", "");
    let scope = stored_scope(&ctx).await;
    let stored = scope
        .resolve(&requested)
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    let entries = match super::stopped::list_stopped(&ctx, &stored).await {
        Some(entries) => entries,
        None => {
            let ready = computer.get("tool", &call.name).await?;
            let adapter = computer.adapter_ctx(&ready);
            computer
                .sandbox()
                .list_files(&ready.reference, &stored, &adapter)
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?
        }
    };
    let display_scope = computer
        .started()
        .map(|ready| core_scope(&ready, &ctx.run.bot_id))
        .unwrap_or(scope);
    let entries: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|entry| {
            let shown = display_scope
                .display(&requested, &entry.path)
                .unwrap_or_else(|_| entry.path.clone());
            let mut value = json!({
                "path": ctx.redact(&shown),
                "kind": entry.kind,
                "size": entry.size,
            });
            if entry.executable {
                value["executable"] = json!(true);
            }
            value
        })
        .collect();
    Ok(ToolReply::new(json!({
        "path": requested,
        "entries": entries,
    })))
}
