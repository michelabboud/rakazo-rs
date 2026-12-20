use std::collections::HashSet;
use std::sync::Arc;

use rakazo_adapters::messaging_rest::{PLATFORM_DESCRIPTORS, split_outbound_body};
use rakazo_db::content_read::{ContentSource, open_json};
use rakazo_db::messaging_outbound::{Lane, NewOutboundRow};
use serde_json::Value;
use sqlx::{PgPool, Row};

use super::MessagingDelivery;
use super::asks::{ExtractOptions, extract_artifact_ids, extract_text};
use super::run_source::{Decision, RunContext};
use crate::{
    dispatch::{HandlerOutcome, JobHandler},
    queue::WorkerQueue,
};

/// TS `messagingReplyJobKey`.
pub fn reply_job_key(run_id: &str) -> String {
    format!("messaging.reply:{run_id}")
}

// ---------------------------------------------------------------------------
// deliverRun materialization (TS messaging-delivery.ts
// `deliverRun` / `recordDirectRun` / `recordReplies`, MSG-7):
// the dispatch lives in `run_source`, group posts in
// `group`, ask text in `asks`. Team-chat answers are
// MSG-16's; their call sites here record nothing yet.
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

/// Pages the run's replies already link by name (TS `linkedPageIds`).
pub(super) fn linked_page_ids(
    opened: &[(String, Value, Option<String>)],
) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for (_, blocks, _) in opened {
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

/// TS `extractText` for the 1:1 path with app cards (the
/// pre-MSG-7 terminal shape; the full options live in
/// `asks::extract_text`).
pub(super) fn extract_outbound_text(
    blocks: &Value,
    linked_pages: &std::collections::HashSet<String>,
    page_link: Option<PageLinkRenderer<'_>>,
    app_url: Option<&str>,
) -> String {
    extract_text(
        blocks,
        linked_pages,
        &ExtractOptions {
            asks: false,
            app_cards: true,
            app_url,
            page_link,
        },
    )
}

pub(super) fn random_outbound_id() -> String {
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
    pub(super) async fn open_blocks(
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

    /// TS `recordReplies` (R12): record each reply's parts
    /// together under the lane lock; a reply whose first
    /// part is already recorded gets no more parts, but its
    /// files are still recorded. Returns the created row ids.
    pub(super) async fn record_replies(
        &self,
        pool: &PgPool,
        lane: &Lane,
        replies: &[(Vec<NewOutboundRow>, Vec<NewOutboundRow>)],
    ) -> Result<Vec<String>, String> {
        let first_keys: Vec<String> = replies
            .iter()
            .filter_map(|(parts, _)| parts.first())
            .map(|row| row.idempotency_key.clone())
            .collect();
        if first_keys.is_empty()
            && replies
                .iter()
                .all(|(parts, files)| parts.is_empty() && files.is_empty())
        {
            return Ok(Vec::new());
        }
        // Delivery rows span spaces; as the runtime login a bare
        // transaction sees nothing (S5 audit, T5).
        let mut tx = rakazo_db::system_tx::begin(
            pool,
            "record messaging outbound rows",
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(|e| e.to_string())?;
        let recorded: HashSet<String> = if first_keys.is_empty() {
            HashSet::new()
        } else {
            sqlx::query_scalar(
                r#"SELECT "idempotencyKey" FROM "messaging_outbound" WHERE "idempotencyKey" = ANY($1)"#,
            )
            .bind(&first_keys)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect()
        };
        let mut filtered: Vec<NewOutboundRow> = Vec::new();
        for (parts, files) in replies {
            let split = parts
                .first()
                .map(|row| recorded.contains(&row.idempotency_key))
                .unwrap_or(false);
            if !split {
                filtered.extend(parts.clone());
            }
            filtered.extend(files.clone());
        }
        let created = if filtered.is_empty() {
            Vec::new()
        } else {
            self.repo
                .record_in(&mut tx, lane, &filtered, false)
                .await
                .map_err(|e| e.to_string())?
        };
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(created)
    }

    /// TS `recordDirectRun` (R5-R9): one row per platform
    /// part, then one per file, into the linked DM lane.
    /// `only_asks` sends only the questions the run waits
    /// on; `unsolicited` never reaches a reply-only platform.
    async fn record_direct_run(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        progress: bool,
        only_asks: bool,
        unsolicited: bool,
    ) -> Result<Option<Lane>, String> {
        let is_private = match ctx.conversation_mode.as_str() {
            "private" => true,
            "shared" => false,
            "" => return Ok(None),
            _ => return Err("stored bot has invalid conversation mode".to_owned()),
        };
        if ctx.member_user_id.is_none() && is_private {
            return Ok(None);
        }
        let target_user = ctx
            .member_user_id
            .as_deref()
            .unwrap_or(ctx.thread_user_id.as_str());
        let Some(identity) = self
            .repo
            .load_identity_by_bot_user(&ctx.bot_id, target_user)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if identity.user_id != ctx.user_id {
            return Ok(None);
        }
        let descriptor = PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == identity.provider.as_str());
        if unsolicited && descriptor.is_some_and(|d| d.capabilities.reply_only) {
            return Ok(None);
        }
        let outbound_spec = descriptor.and_then(|d| d.outbound);
        let markdown = outbound_spec.map(|spec| spec.markdown).unwrap_or(false);
        let takes_files = descriptor.is_some_and(|d| d.capabilities.files) && !only_asks;

        let opened = self.load_bot_messages(pool, ctx, &ctx.run_id).await?;
        let linked = linked_page_ids(&opened);
        let asks = !ctx.terminal();
        let origin = web_origin();
        let page_link = |title: &str, page_id: &str| -> String {
            render_page_link(title, page_id, &ctx.space_id, markdown, origin.as_deref())
        };
        let app_url = origin
            .as_ref()
            .map(|o| format!("{o}/app/{}", encode_uri_component(&ctx.bot_id)));

        let mut rows_by_message: Vec<(Vec<NewOutboundRow>, Vec<NewOutboundRow>)> = Vec::new();
        for (message_id, blocks, _) in &opened {
            let body_blocks = if only_asks {
                serde_json::Value::Array(super::asks::ask_blocks(blocks))
            } else {
                blocks.clone()
            };
            let body = extract_text(
                &body_blocks,
                &linked,
                &ExtractOptions {
                    asks,
                    app_cards: true,
                    app_url: app_url.as_deref(),
                    page_link: Some(&page_link),
                },
            );
            let parts: Vec<NewOutboundRow> = split_outbound_body(outbound_spec.as_ref(), &body)
                .into_iter()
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
                    body: part,
                    source_message_id: Some(message_id.clone()),
                })
                .collect();
            let files: Vec<NewOutboundRow> = if takes_files {
                extract_artifact_ids(blocks)
                    .into_iter()
                    .map(|artifact_id| NewOutboundRow {
                        id: random_outbound_id(),
                        idempotency_key: format!("msg:{message_id}:file:{artifact_id}"),
                        kind: "dm".to_owned(),
                        identity_id: Some(identity.id.clone()),
                        thread_id: None,
                        body: String::new(),
                        source_message_id: Some(message_id.clone()),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            rows_by_message.push((parts, files));
        }

        // R9: progress sends only the interim messages
        // before the first sending non-progress message.
        let sends = |rows: &(Vec<NewOutboundRow>, Vec<NewOutboundRow>)| {
            !rows.0.is_empty() || !rows.1.is_empty()
        };
        let replies: &[(Vec<NewOutboundRow>, Vec<NewOutboundRow>)] = if progress {
            let held = opened
                .iter()
                .zip(&rows_by_message)
                .position(|((_, _, nonce), rows)| {
                    sends(rows)
                        && !nonce
                            .as_deref()
                            .is_some_and(|n| n.starts_with("user-progress:"))
                });
            match held {
                Some(index) => &rows_by_message[..index],
                None => &rows_by_message,
            }
        } else {
            &rows_by_message
        };
        if !replies.iter().any(sends) {
            return Ok(None);
        }
        let lane = Lane::Dm(identity.id.clone());
        self.record_replies(pool, &lane, replies).await?;
        Ok(Some(lane))
    }

    /// MSG-16 call site: a team-chat run's answer and
    /// asks. Records nothing until that package lands.
    pub(super) async fn record_team_chat(&self, _ctx: &RunContext) -> Result<Option<Lane>, String> {
        Ok(None)
    }

    /// MSG-16 call site: a delegated run's team-chat reply.
    pub(super) async fn record_delegated_reply(
        &self,
        _ctx: &RunContext,
    ) -> Result<Option<Lane>, String> {
        Ok(None)
    }

    /// TS `deliverRun` (MSG-7): decide by trigger and origin
    /// where the run's replies go, record them, stamp the
    /// run mirrored, cancel its reply job, and drain the
    /// lanes now (R1-R4, R17).
    pub async fn deliver_run(
        &self,
        run_id: &str,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        self.deliver_run_opts(run_id, queue, false).await
    }

    /// TS `deliverRun(runId, { progress: true })` (R9).
    pub async fn deliver_run_progress(
        &self,
        run_id: &str,
        queue: &WorkerQueue,
    ) -> Result<HandlerOutcome, String> {
        self.deliver_run_opts(run_id, queue, true).await
    }

    async fn deliver_run_opts(
        &self,
        run_id: &str,
        queue: &WorkerQueue,
        progress: bool,
    ) -> Result<HandlerOutcome, String> {
        let pool = self.repo.pool().clone();
        let Some(ctx) = self.load_run_context(&pool, run_id).await? else {
            return Ok(HandlerOutcome::Ack);
        };
        let decision = self.resolve_decision(&pool, &ctx, progress).await?;
        let lane = match decision {
            Decision::Direct {
                only_asks,
                unsolicited,
                also_delegated,
            } => {
                let lane = self
                    .record_direct_run(&pool, &ctx, progress, only_asks, unsolicited)
                    .await?;
                if also_delegated {
                    self.record_delegated_reply(&ctx).await?;
                }
                lane
            }
            Decision::Group { channel_block } => {
                self.record_channel_run(&pool, &ctx, &channel_block).await?
            }
            Decision::TeamChat => self.record_team_chat(&ctx).await?,
            Decision::DelegatedReply => self.record_delegated_reply(&ctx).await?,
            Decision::None => None,
        };

        if !progress {
            if matches!(ctx.trigger.as_str(), "messaging" | "helper_result") {
                // R17: stamp both run rows.
                if let Err(error) =
                    sqlx::query(r#"UPDATE runs SET "messagingMirroredAt" = now() WHERE id = $1"#)
                        .bind(run_id)
                        .execute(&pool)
                        .await
                {
                    tracing::warn!(error = %error, run_id, "messaging mirrored stamp failed");
                }
                if let Err(error) = sqlx::query(
                    "UPDATE public.rakazo_runs SET messaging_mirrored_at = now() WHERE run_id = $1",
                )
                .bind(run_id)
                .execute(&pool)
                .await
                {
                    tracing::warn!(error = %error, run_id, "messaging mirrored stamp failed");
                }
            }
            if ctx.terminal()
                && matches!(
                    ctx.trigger.as_str(),
                    "messaging" | "bot_message" | "helper_result"
                )
            {
                queue
                    .cancel(&reply_job_key(run_id))
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        if let Some(lane) = lane {
            self.send_lanes(&[lane]).await;
        }
        Ok(HandlerOutcome::Ack)
    }

    /// TS `drainAll` (the `messaging.deliver` job, R18):
    /// send every lane that has waiting rows.
    pub async fn drain_all_lanes(&self) {
        let pool = self.repo.pool();
        let rows = sqlx::query(
            r#"SELECT DISTINCT "identityId", "threadId" FROM "messaging_outbound"
               WHERE status IN ('pending', 'retry')"#,
        )
        .fetch_all(pool)
        .await;
        let Ok(rows) = rows else {
            return;
        };
        let lanes: Vec<Lane> = rows
            .iter()
            .filter_map(|row| {
                let identity_id: Option<String> = row.try_get("identityId").ok().flatten();
                let thread_id: Option<String> = row.try_get("threadId").ok().flatten();
                match (identity_id, thread_id) {
                    (Some(id), _) => Some(Lane::Dm(id)),
                    (None, Some(thread)) => Some(Lane::Thread(thread)),
                    (None, None) => None,
                }
            })
            .collect();
        self.send_lanes(&lanes).await;
    }
}

/// The web origin for outbound links (TS `deps.webOrigin`).
pub(super) fn web_origin() -> Option<String> {
    std::env::var("WEB_ORIGIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().trim_end_matches('/').to_owned())
}

/// TS `pageLink`: a page link rendered for the platform
/// (markdown link where the platform formats, else title
/// and address).
pub(super) fn render_page_link(
    title: &str,
    page_id: &str,
    space_id: &str,
    markdown: bool,
    origin: Option<&str>,
) -> String {
    match origin {
        Some(origin) => {
            let href = format!(
                "{origin}{}",
                rakazo_contracts::artifacts::page_web_app_url(page_id, Some(space_id))
            );
            if markdown {
                format!("[{title}]({href})")
            } else {
                format!("{title} ({href})")
            }
        }
        None => title.to_owned(),
    }
}

/// F13: while the run's Space is paused the job is put
/// back without using an attempt (shared by the reply,
/// progress and deliver handlers).
async fn run_space_hold(
    delivery: &Arc<MessagingDelivery>,
    run_id: &str,
) -> Result<Option<i64>, String> {
    let space_id: Option<String> =
        sqlx::query_scalar(r#"SELECT "spaceId" FROM runs WHERE id = $1"#)
            .bind(run_id)
            .fetch_optional(delivery.repo.pool())
            .await
            .map_err(|e| e.to_string())?;
    rakazo_db::space_hold::paused_hold_secs(delivery.repo.pool(), space_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

fn payload_run_id(job_payload: &Value) -> String {
    job_payload
        .get("runId")
        .and_then(Value::as_str)
        .or_else(|| {
            job_payload
                .get("json")
                .and_then(|j| j.get("runId"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_owned()
}

/// The `messaging.reply` job handler (TS `background-job-handlers.ts`).
pub fn messaging_reply_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let run_id = payload_run_id(&job.payload);
            if run_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            if let Some(delay) = run_space_hold(&delivery, &run_id).await? {
                return Ok(HandlerOutcome::Hold { delay_secs: delay });
            }
            delivery.deliver_run(&run_id, &ctx.queue).await
        })
    })
}

/// The `messaging.progress` job handler (R9/R18; only
/// finishes jobs queued by earlier releases).
pub fn messaging_progress_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let run_id = payload_run_id(&job.payload);
            if run_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            if let Some(delay) = run_space_hold(&delivery, &run_id).await? {
                return Ok(HandlerOutcome::Hold { delay_secs: delay });
            }
            delivery.deliver_run_progress(&run_id, &ctx.queue).await
        })
    })
}

/// The `messaging.deliver` job handler (R18): the reply
/// for the given run if any, then every waiting lane.
pub fn messaging_deliver_handler(delivery: Arc<MessagingDelivery>) -> JobHandler {
    Arc::new(move |ctx, job| {
        let delivery = Arc::clone(&delivery);
        Box::pin(async move {
            let run_id = payload_run_id(&job.payload);
            if !run_id.is_empty() {
                if let Some(delay) = run_space_hold(&delivery, &run_id).await? {
                    return Ok(HandlerOutcome::Hold { delay_secs: delay });
                }
                delivery.deliver_run(&run_id, &ctx.queue).await?;
            }
            delivery.drain_all_lanes().await;
            Ok(HandlerOutcome::Ack)
        })
    })
}
