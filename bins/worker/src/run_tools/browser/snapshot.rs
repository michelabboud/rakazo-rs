//! `browser_snapshot` (TOOL-19 T19-3): the
//! current page with element refs, optionally
//! filtered to one query. TS
//! `browserSnapshotFromTool` in
//! `browser-tools.ts` over `pageBrowserTool` in
//! `run-tools-computer.ts`. A look tool: it is
//! how the bot catches up after a person used
//! the screen, so a fresh page clears the owed
//! look.

use std::sync::Arc;

use serde_json::json;

use super::super::context::RunToolContext;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::super::screen::lease::screen_blocked;
use super::{
    desktop_tools, downloads_of, format_browser_result, redact_browser_value, reply_for_browser,
    seen,
};

/// The most query characters kept (TS
/// `MAX_QUERY`, UTF-16 units).
const MAX_QUERY: usize = 200;

/// The query trimmed to its first `MAX_QUERY`
/// UTF-16 units (TS `trim().slice(0, 200)`),
/// never splitting a character.
fn snapshot_query(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut units = 0usize;
    let mut kept = String::new();
    for c in trimmed.chars() {
        let width = c.len_utf16();
        if units + width > MAX_QUERY {
            break;
        }
        units += width;
        kept.push(c);
    }
    kept
}

/// `browser_snapshot` (T19-3): the query at most
/// 200 characters, the result without its
/// `elements` list for the model (the reply
/// shaping keeps them as details).
pub async fn browser_snapshot(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let computer = ctx
        .computer
        .clone()
        .ok_or_else(|| ToolError::Failed(super::super::files::NO_COMPUTER.to_owned()))?;
    if let Some(blocked) = screen_blocked(&ctx, true).await {
        return Ok(ToolReply::new(json!({ "error": blocked })));
    }
    let ready = computer.get("tool", &call.name).await?;
    let query = call
        .args
        .get("query")
        .and_then(serde_json::Value::as_str)
        .map(snapshot_query)
        .filter(|query| !query.is_empty());
    let scope = super::super::files::core_scope(&ready, &ctx.run.bot_id);
    let downloads = downloads_of(&scope);
    let adapter = computer.adapter_ctx(&ready);
    let sandbox = computer.sandbox();
    let mut result = rakazo_adapters::page_browser_live::snapshot(
        sandbox.as_ref(),
        &ready.reference,
        query.as_deref(),
        Some(downloads.folder()),
        &adapter,
    )
    .await;
    if ctx.signal.is_aborted() {
        return Err(ToolError::Failed("aborted".to_owned()));
    }
    seen(&ctx, &result);
    super::downloads::with_bot_paths(&mut result, &downloads);
    let mut result = format_browser_result(result, desktop_tools(&ctx));
    redact_browser_value(&mut result, &ctx.secret_values());
    // A snapshot saves the PDF its tab shows,
    // which is a new file on the computer; and a
    // page returned without error is the fresh
    // look a person's use asked for.
    if result.get("downloads").is_some() {
        computer.mark_dirty();
    }
    if result.get("error").is_none() {
        ctx.screen.lock().expect("screen lock").must_look = false;
    }
    Ok(reply_for_browser(result))
}
