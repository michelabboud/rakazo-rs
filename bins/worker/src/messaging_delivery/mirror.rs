use std::collections::HashSet;
use std::sync::Arc;

use rakazo_adapters::messaging_rest::{PLATFORM_DESCRIPTORS, split_outbound_body};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::content_read::{ContentSource, open_json};
use rakazo_db::messaging_outbound::{Lane, NewOutboundRow};
use serde_json::Value;
use sqlx::{PgPool, Row};

use super::MessagingDelivery;
use crate::{
    dispatch::{HandlerOutcome, JobHandler},
    queue::WorkerQueue,
};

/// TS `messagingReplyJobKey`.
pub fn reply_job_key(run_id: &str) -> String {
    format!("messaging.reply:{run_id}")
}

// ---------------------------------------------------------------------------
// deliverRun materialization (TS messaging-delivery.ts `deliverRun` /
// `recordDirectRun`, terminal 1:1 path). Channel/team-chat/delegated
// lanes and file attachments remain deferred; a channel source stays
// in the app instead of posting to a direct chat (TS keeps it too).
// ---------------------------------------------------------------------------

fn code_skip_ranges(text: &str) -> Vec<(usize, usize)> {
    // Fenced blocks (``` toggle lines) and inline code spans are left
    // as written by the TS converter; approximate with fence toggles
    // plus same-line backtick pairs.
    let mut ranges = Vec::new();
    let mut fence_start: Option<usize> = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            match fence_start {
                None => fence_start = Some(offset),
                Some(start) => {
                    ranges.push((start, offset + line.len()));
                    fence_start = None;
                }
            }
        }
        offset += line.len();
    }
    if let Some(start) = fence_start {
        ranges.push((start, text.len()));
    }
    // Inline spans outside fences: pair backticks per line.
    let mut in_fence = false;
    let mut line_offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            line_offset += line.len();
            continue;
        }
        if !in_fence {
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'`'
                    && let Some(close) = line[i + 1..].find('`')
                {
                    ranges.push((line_offset + i, line_offset + i + 1 + close + 1));
                    i += close + 2;
                    continue;
                }
                i += 1;
            }
        }
        line_offset += line.len();
    }
    ranges
}

fn in_ranges(ranges: &[(usize, usize)], at: usize) -> bool {
    ranges.iter().any(|(s, e)| at >= *s && at < *e)
}

/// TS `pageLinksAsTitles`: `[title](page:<id>)` becomes the title (or
/// the linker's rendering), outside code spans/fences and escapes.
/// Renders a page link `(title, page_id)` for outbound text.
pub type PageLinkRenderer<'a> = &'a dyn Fn(&str, &str) -> String;

pub fn page_links_as_titles(text: &str, link: Option<PageLinkRenderer<'_>>) -> String {
    let skips = if text.contains('`') {
        code_skip_ranges(text)
    } else {
        Vec::new()
    };
    let bytes: Vec<char> = text.chars().collect();
    let byte_at: Vec<usize> = {
        let mut v = Vec::with_capacity(bytes.len() + 1);
        let mut acc = 0;
        for c in &bytes {
            v.push(acc);
            acc += c.len_utf8();
        }
        v.push(acc);
        v
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == '\\' {
            if i + 1 < bytes.len() {
                out.push(ch);
                out.push(bytes[i + 1]);
                i += 2;
            } else {
                out.push(ch);
                i += 1;
            }
            continue;
        }
        if ch == '[' && !in_ranges(&skips, byte_at[i]) {
            // Parse a title up to ']' (no unescaped '[' or newline).
            let mut title = String::new();
            let mut j = i + 1;
            let mut closed = false;
            while j < bytes.len() {
                let next = bytes[j];
                if next == '\\' && j + 1 < bytes.len() && "\\`*_{}()#+-.!|".contains(bytes[j + 1]) {
                    title.push(bytes[j + 1]);
                    j += 2;
                } else if next == ']' {
                    closed = true;
                    break;
                } else if next == '[' || next == '\n' {
                    break;
                } else {
                    title.push(next);
                    j += 1;
                }
            }
            if closed {
                let rest: String = bytes[j + 1..].iter().collect();
                if let Some(after) = rest.strip_prefix("(page:") {
                    let id_end = after
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .unwrap_or(after.len());
                    let id = &after[..id_end];
                    if !id.is_empty() && id.len() <= 64 && after[id_end..].starts_with(')') {
                        match link {
                            Some(render) => out.push_str(&render(&title, id)),
                            None => out.push_str(&title),
                        }
                        i = j + 1 + 6 + id.len() + 1;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn strip_directional_controls(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !matches!(*c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

fn flat_product_text(value: Option<&str>) -> Option<String> {
    let flat = value.map(|v| {
        strip_directional_controls(v)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    })?;
    if flat.is_empty() { None } else { Some(flat) }
}

/// TS `productTextLines` over a raw blocks value.
fn product_text_lines(block: &Value) -> Vec<String> {
    let Some(items) = block.get("items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for item in items {
        let Some(title) = flat_product_text(item.get("title").and_then(Value::as_str)) else {
            continue;
        };
        let variant = flat_product_text(item.get("variant").and_then(Value::as_str));
        let price = flat_product_text(item.get("price").and_then(Value::as_str));
        let out_of_stock = item.get("inStock").and_then(Value::as_bool) == Some(false);
        let details: Vec<&str> = [
            price.as_deref().unwrap_or(""),
            if out_of_stock { "out of stock" } else { "" },
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let store = flat_product_text(item.get("store").and_then(Value::as_str));
        let href = flat_product_text(item.get("href").and_then(Value::as_str));
        let mut line = title;
        if let Some(variant) = variant {
            line.push_str(&format!(" ({variant})"));
        }
        if !details.is_empty() {
            line.push_str(&format!(": {}", details.join(", ")));
        }
        if let Some(store) = store {
            line.push_str(&format!(" ({store})"));
        }
        if let Some(href) = href {
            line.push_str(&format!(" ({href})"));
        }
        lines.push(line);
    }
    lines
}

/// Pages the run's replies already link by name (TS `linkedPageIds`).
fn linked_page_ids(blocks_per_message: &[Value]) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for blocks in blocks_per_message {
        let Some(blocks) = blocks.as_array() else {
            continue;
        };
        for block in blocks {
            if block.get("kind").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = block.get("text").and_then(Value::as_str) else {
                continue;
            };
            let converted = page_links_as_titles(text, None);
            let mut rest = text;
            while let Some(start) = rest.find("](page:") {
                let after = &rest[start + 8..];
                let id_end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(after.len());
                let id = &after[..id_end];
                if !id.is_empty() && id.len() <= 64 && after[id_end..].starts_with(')') {
                    let link_text = &rest[start..start + 8 + id_end + 1];
                    let before = text.matches(link_text).count();
                    let after_count = converted.matches(link_text).count();
                    if after_count < before {
                        ids.insert(id.to_owned());
                    }
                }
                rest = &after[id_end..];
            }
        }
    }
    ids
}

/// TS `extractText` for the terminal 1:1 path (asks off): text with
/// page links titled, products as lines, app cards as one line, page
/// blocks as their link/title when not already linked.
pub(super) fn extract_outbound_text(
    blocks: &Value,
    linked_pages: &std::collections::HashSet<String>,
    page_link: Option<PageLinkRenderer<'_>>,
    app_url: Option<&str>,
) -> String {
    let Some(blocks) = blocks.as_array() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block.get("kind").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    parts.push(page_links_as_titles(text, page_link));
                }
            }
            Some("products") => parts.extend(product_text_lines(block)),
            Some("app") => {
                parts.push(match app_url {
                    Some(url) => format!("A connected app sent a card. Open it in the app: {url}"),
                    None => "A connected app sent a card. (Open it in the app.)".to_owned(),
                });
            }
            Some("page") => {
                let title = block.get("title").and_then(Value::as_str);
                let page_id = block.get("pageId").and_then(Value::as_str);
                if let (Some(title), Some(page_id)) = (title, page_id)
                    && !linked_pages.contains(page_id)
                {
                    parts.push(match page_link {
                        Some(render) => render(title, page_id),
                        None => title.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
    parts.join("\n").trim().to_owned()
}

pub(super) fn count_artifact_refs(blocks: &Value) -> usize {
    let Some(blocks) = blocks.as_array() else {
        return 0;
    };
    blocks
        .iter()
        .filter(|b| {
            matches!(
                b.get("kind").and_then(Value::as_str),
                Some("image") | Some("file") | Some("attachment")
            )
        })
        .count()
}

fn random_outbound_id() -> String {
    let mut bytes = [0u8; 12];
    if getrandom::fill(&mut bytes).is_ok() {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return format!("out_{hex}");
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("out_fallback{nanos:x}")
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl MessagingDelivery {
    async fn open_blocks(
        &self,
        pool: &PgPool,
        space_id: &str,
        thread_id: &str,
        message_id: &str,
        value: Value,
    ) -> Result<Value, String> {
        let location = rakazo_auth::content_crypto::ContentLocation {
            table: "messages".to_owned(),
            column: "blocks".to_owned(),
            row_id: message_id.to_owned(),
            owner: thread_id.to_owned(),
        };
        let blocks = open_json(
            ContentSource::Pool(pool),
            self.ring.as_deref(),
            space_id,
            &location,
            value,
        )
        .await
        .map_err(|_| "stored message blocks could not be read".to_owned())?;
        if blocks
            .as_array()
            .is_none_or(|items| items.iter().any(|item| !item["kind"].is_string()))
        {
            return Err("stored message has invalid blocks".to_owned());
        }
        Ok(blocks)
    }

    /// TS `deliverRun` (terminal 1:1 path): records the run's bot
    /// messages into the linked DM lane (one row per platform part),
    /// stamps the run mirrored, and drains the lane now. Missing
    /// identity/source, channel sources, and non-terminal runs stay
    /// in the app (Ack, nothing recorded).
    pub async fn deliver_run(
        &self,
        run_id: &str,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        let pool = self.repo.pool().clone();
        let run_row = sqlx::query(
            "SELECT bot_id, thread_id, status FROM public.rakazo_runs WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(run_row) = run_row else {
            return Ok(HandlerOutcome::Ack);
        };
        let bot_id: String = run_row.try_get("bot_id").map_err(|e| e.to_string())?;
        let thread_id: String = run_row.try_get("thread_id").map_err(|e| e.to_string())?;
        let status: String = run_row
            .try_get("status")
            .map_err(|_| "stored run status lookup failed".to_owned())?;
        let status = crate::run_store::status_parse(&status).map_err(|e| e.to_string())?;
        if !matches!(
            status,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        ) {
            // Non-terminal asks/progress delivery is deferred; the
            // terminal reply job covers the ended run.
            return Ok(HandlerOutcome::Ack);
        }
        let thread_row = sqlx::query(
            r#"SELECT "spaceId", "userId", "memberUserId" FROM "threads" WHERE "id" = $1"#,
        )
        .bind(&thread_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(thread_row) = thread_row else {
            return Ok(HandlerOutcome::Ack);
        };
        let space_id: String = thread_row.try_get("spaceId").map_err(|e| e.to_string())?;
        let thread_user: String = thread_row.try_get("userId").map_err(|e| e.to_string())?;
        let member_user: Option<String> = thread_row
            .try_get("memberUserId")
            .map_err(|e| e.to_string())?;

        let conversation_mode: Option<String> =
            sqlx::query_scalar(r#"SELECT "conversationMode" FROM "bots" WHERE "id" = $1"#)
                .bind(&bot_id)
                .fetch_optional(&pool)
                .await
                .map_err(|e| e.to_string())?;
        let is_private = match conversation_mode.as_deref() {
            Some("private") => true,
            Some("shared") => false,
            None => return Ok(HandlerOutcome::Ack),
            Some(_) => return Err("stored bot has invalid conversation mode".to_owned()),
        };
        if member_user.is_none() && is_private {
            return Ok(HandlerOutcome::Ack);
        }
        let target_user = member_user.as_deref().unwrap_or(thread_user.as_str());
        let Some(identity) = self
            .repo
            .load_identity_by_bot_user(&bot_id, target_user)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(HandlerOutcome::Ack);
        };
        if identity.user_id != thread_user {
            return Ok(HandlerOutcome::Ack);
        }

        // A channel reply stays in the originating app.
        let source = sqlx::query(
            r#"SELECT "id", "blocks" FROM "messages"
               WHERE "runId" = $1 AND "role" = 'user' ORDER BY "seq" ASC LIMIT 1"#,
        )
        .bind(run_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(source) = source {
            let source_id: String = source.try_get("id").map_err(|e| e.to_string())?;
            let stored: Value = source
                .try_get("blocks")
                .map_err(|_| "source blocks lookup failed".to_owned())?;
            let blocks = self
                .open_blocks(&pool, &space_id, &thread_id, &source_id, stored)
                .await?;
            let has_channel = blocks.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|b| b.get("kind").and_then(Value::as_str) == Some("channel_message"))
            });
            if has_channel {
                tracing::debug!(
                    run_id,
                    "messaging.reply: channel source stays in app (deferred)"
                );
                return Ok(HandlerOutcome::Ack);
            }
        }

        let bot_messages = sqlx::query(
            r#"SELECT "id", "blocks" FROM "messages"
               WHERE "runId" = $1 AND "role" = 'bot' ORDER BY "seq" ASC"#,
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut opened: Vec<(String, Value)> = Vec::new();
        for message in &bot_messages {
            let message_id: String = message.try_get("id").map_err(|e| e.to_string())?;
            let stored: Value = message
                .try_get("blocks")
                .map_err(|_| "message blocks lookup failed".to_owned())?;
            let blocks = self
                .open_blocks(&pool, &space_id, &thread_id, &message_id, stored)
                .await?;
            opened.push((message_id, blocks));
        }
        let linked = linked_page_ids(&opened.iter().map(|(_, b)| b.clone()).collect::<Vec<_>>());

        let descriptor = PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == identity.provider.as_str());
        let outbound_spec = descriptor.and_then(|d| d.outbound);
        let markdown = outbound_spec.map(|s| s.markdown).unwrap_or(false);
        let web_origin = std::env::var("WEB_ORIGIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| v.trim_end_matches('/').to_owned());
        let page_link = |title: &str, page_id: &str| -> String {
            match &web_origin {
                Some(origin) => {
                    let href = format!(
                        "{origin}{}",
                        rakazo_contracts::artifacts::page_web_app_url(page_id, Some(&space_id))
                    );
                    if markdown {
                        format!("[{title}]({href})")
                    } else {
                        format!("{title} ({href})")
                    }
                }
                None => title.to_owned(),
            }
        };
        let app_url = web_origin
            .as_ref()
            .map(|origin| format!("{origin}/app/{}", encode_uri_component(&bot_id)));

        // One row per message part; a reply whose first part is
        // already recorded keeps no further parts (recordReplies
        // split guard). File rows are deferred (logged, in-app only).
        let mut rows: Vec<NewOutboundRow> = Vec::new();
        let mut first_keys: Vec<String> = Vec::new();
        let mut per_message_parts: Vec<(String, Vec<NewOutboundRow>)> = Vec::new();
        for (message_id, blocks) in &opened {
            let body = extract_outbound_text(blocks, &linked, Some(&page_link), app_url.as_deref());
            let parts = split_outbound_body(outbound_spec.as_ref(), &body);
            let files = count_artifact_refs(blocks);
            if files > 0 {
                tracing::warn!(
                    run_id,
                    message_id,
                    files,
                    "messaging.reply: file attachments deferred; text parts still recorded"
                );
            }
            let part_rows: Vec<NewOutboundRow> = parts
                .iter()
                .enumerate()
                .map(|(index, part)| NewOutboundRow {
                    id: random_outbound_id(),
                    idempotency_key: if index == 0 {
                        format!("msg:{message_id}")
                    } else {
                        format!("msg:{message_id}:{}", index + 1)
                    },
                    kind: "dm".to_owned(),
                    identity_id: Some(identity.id.clone()),
                    thread_id: None,
                    body: part.clone(),
                    source_message_id: Some(message_id.clone()),
                })
                .collect();
            if let Some(first) = part_rows.first() {
                first_keys.push(first.idempotency_key.clone());
            }
            per_message_parts.push((message_id.clone(), part_rows));
        }
        for (_, part_rows) in &per_message_parts {
            rows.extend(part_rows.iter().cloned());
        }

        let mut created: Vec<String> = Vec::new();
        if !rows.is_empty() {
            // Delivery rows span spaces; as the runtime login a bare
            // transaction sees nothing (S5 audit, T5).
            let mut tx = rakazo_db::system_tx::begin(
                &pool,
                "record messaging outbound rows",
                rakazo_db::system_tx::Isolation::ReadCommitted,
            )
            .await
            .map_err(|e| e.to_string())?;
            let recorded: HashSet<String> = if first_keys.is_empty() {
                HashSet::new()
            } else {
                let keys: Vec<String> = sqlx::query_scalar(
                    r#"SELECT "idempotencyKey" FROM "messaging_outbound" WHERE "idempotencyKey" = ANY($1)"#,
                )
                .bind(&first_keys)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .collect();
                keys.into_iter().collect()
            };
            let filtered: Vec<NewOutboundRow> = per_message_parts
                .iter()
                .flat_map(|(_, part_rows)| {
                    let split = part_rows
                        .first()
                        .map(|r| recorded.contains(&r.idempotency_key))
                        .unwrap_or(false);
                    if split { Vec::new() } else { part_rows.clone() }
                })
                .collect();
            if !filtered.is_empty() {
                created = self
                    .repo
                    .record_in(&mut tx, &Lane::Dm(identity.id.clone()), &filtered, false)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            tx.commit().await.map_err(|e| e.to_string())?;
        }

        // TS stamps messagingMirroredAt for messaging-trigger runs
        // once recording was attempted against a linked identity.
        if sqlx::query(
            "UPDATE public.rakazo_runs SET messaging_mirrored_at = now() WHERE run_id = $1",
        )
        .bind(run_id)
        .execute(&pool)
        .await
        .is_err()
        {
            tracing::warn!(
                class = "database",
                run_id,
                "messaging mirrored stamp failed"
            );
        }

        // Drain the lane now (TS `send(lanes)`); failures stay with
        // the backup jobs record_in scheduled.
        let drain_id = match created.first() {
            Some(id) => Some(id.clone()),
            None => match rows.first() {
                Some(row) => self
                    .repo
                    .id_by_idempotency_key(&row.idempotency_key)
                    .await
                    .map_err(|e| e.to_string())?,
                None => None,
            },
        };
        if let Some(drain_id) = drain_id
            && let Err(error) = self.send_job(&drain_id, None, queue).await
        {
            tracing::warn!(error = %error, run_id, "messaging.reply direct drain failed; backup job remains");
        }
        Ok(HandlerOutcome::Ack)
    }
}

/// The `messaging.reply` job handler (TS `background-job-handlers.ts`).
pub fn messaging_reply_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let run_id = job
                .payload
                .get("runId")
                .and_then(Value::as_str)
                .or_else(|| {
                    job.payload
                        .get("json")
                        .and_then(|j| j.get("runId"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if run_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            delivery.deliver_run(&run_id, &ctx.queue).await
        })
    })
}
