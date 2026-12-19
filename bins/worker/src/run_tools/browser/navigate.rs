//! `browser_navigate` (TOOL-19 T19-2): open an
//! http(s) address without embedded credentials
//! in the run computer's live browser and return
//! the page. TS `browserNavigateFromTool` in
//! `browser-tools.ts` over `pageBrowserTool` in
//! `run-tools-computer.ts`.

use std::sync::Arc;

use serde_json::json;

use super::super::context::RunToolContext;
use super::super::files::arg_string;
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::super::screen::lease::screen_blocked;
use super::{
    desktop_tools, downloads_of, format_browser_result, redact_browser_value, refused_input,
    reply_for_browser, seen,
};

/// The refused-address text (TS
/// `NAVIGATE_URL_REQUIRED`).
const NAVIGATE_URL_REQUIRED: &str = "An HTTP(S) URL without embedded credentials is required";

/// An http(s) address with no embedded
/// credentials (TS navigate's checks): parseable,
/// `http` or `https`, and no user name or
/// password. An empty userinfo (`http://@host`)
/// names neither, as URL reports them empty.
fn valid_navigate_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    let host = match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            if !userinfo.is_empty() {
                return false;
            }
            host
        }
        None => authority,
    };
    if host.is_empty() {
        return false;
    }
    // A bracketed host is an IPv6 literal; a port
    // after it (or after the last colon) is digits.
    let host_part = if let Some(end) = host.find(']') {
        let (literal, tail) = host.split_at(end + 1);
        if !tail.is_empty() && !tail.starts_with(':') {
            return false;
        }
        if let Some(port) = tail.strip_prefix(':')
            && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        literal
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                name
            }
            None => host,
        }
    };
    !host_part.is_empty()
}

/// `browser_navigate` (T19-2): the text result is
/// the snapshot; a refused address touches
/// nothing on the page.
pub async fn browser_navigate(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
) -> Result<ToolReply, ToolError> {
    let computer = ctx
        .computer
        .clone()
        .ok_or_else(|| ToolError::Failed(super::super::files::NO_COMPUTER.to_owned()))?;
    if let Some(blocked) = screen_blocked(&ctx, false).await {
        return Ok(ToolReply::new(json!({ "error": blocked })));
    }
    computer.mark_dirty();
    let ready = computer.get("tool", &call.name).await?;
    let url = arg_string(&call.args, "url", "").trim().to_owned();
    if !valid_navigate_url(&url) {
        return Ok(ToolReply::new(refused_input(NAVIGATE_URL_REQUIRED)));
    }
    let scope = super::super::files::core_scope(&ready, &ctx.run.bot_id);
    let downloads = downloads_of(&scope);
    let adapter = computer.adapter_ctx(&ready);
    let sandbox = computer.sandbox();
    let mut result = rakazo_adapters::page_browser_live::navigate(
        sandbox.as_ref(),
        &ready.reference,
        &url,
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
    if result.get("downloads").is_some() {
        computer.mark_dirty();
    }
    Ok(reply_for_browser(result))
}
