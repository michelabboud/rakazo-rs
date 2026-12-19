//! `write_file` (TOOL-16 T16-9): text into the bot's
//! home through the provider, marking the computer
//! dirty first so a failed write still saves what
//! may have landed. Secret placeholders in the
//! content are not replaced. TS: `run-tools-files.ts`.

use std::sync::Arc;

use rakazo_adapters::computers::{PortableFile, SandboxProvider};
use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::{arg_string, record_action, stored_scope, text_content_arg};

pub async fn write_file(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let Some(computer) = &ctx.computer else {
        return Err(ToolError::Failed(super::NO_COMPUTER.to_owned()));
    };
    let file_path = arg_string(&call.args, "path", "notes/result.txt");
    let content = text_content_arg(call.args.get("content"), "");
    let bytes = content.into_bytes();
    computer.mark_dirty();
    let outcome: Result<(), ToolError> = async {
        let scope = stored_scope(&ctx).await;
        let stored = scope
            .resolve(&file_path)
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        let ready = computer.get("tool", &call.name).await?;
        let adapter = computer.adapter_ctx(&ready);
        computer
            .sandbox()
            .write_file(
                &ready.reference,
                PortableFile {
                    path: stored,
                    content: bytes.clone(),
                    executable: false,
                },
                &adapter,
            )
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))
    }
    .await;
    match outcome {
        Ok(()) => {
            record_action(
                &ctx,
                &call,
                "write_file",
                &file_path,
                None,
                Some(bytes.len() as i64),
            )
            .await;
            Ok(ToolReply::new(json!({ "ok": true, "path": file_path })))
        }
        Err(error) => {
            let text = error.to_string();
            record_action(&ctx, &call, "write_file", &file_path, Some(&text), None).await;
            Err(error)
        }
    }
}
