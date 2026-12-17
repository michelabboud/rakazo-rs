//! The own-computer gate (ACC-24 G1/G2): TS
//! `userComputerGate` in `run-tool-gate.ts`. A block
//! rule denies; a routine that read outside content
//! asks; Never mode allows; otherwise an approval
//! the person already gave this space — for shell
//! generally, for one screen app — allows, and
//! anything else asks. Consent readings fail safe
//! to asking.

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::Row;

use rakazo_contracts::integrations::ApprovalMode;
use rakazo_core::computers::host_screen::{
    USER_COMPUTER_SCREEN_TOOLS, USER_COMPUTER_SHELL_TOOL, app_name,
};

use super::super::context::RunToolContext;
use super::super::reply::PreparedCall;

/// The gate's answer for one own-computer call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UcVerdict {
    Allow,
    Ask,
    DenyBlocked,
}

const CONSENT_STATUSES: [&str; 4] = ["approved", "executing", "completed", "uncertain"];
const CONSENT_PAGE: i64 = 200;

async fn shell_consent(ctx: &RunToolContext, owner: &str, since: NaiveDateTime) -> bool {
    let count: Result<i64, sqlx::Error> = sqlx::query_scalar(
        r#"SELECT count(*) FROM external_effects e
           JOIN runs r ON r.id = e."runId"
           WHERE e."spaceId" = $1 AND r."userId" = $2
             AND e.status = ANY($3::text[]) AND e.kind = $4
             AND e."createdAt" >= $5"#,
    )
    .bind(&ctx.run.space_id)
    .bind(owner)
    .bind(CONSENT_STATUSES)
    .bind(USER_COMPUTER_SHELL_TOOL)
    .bind(since)
    .fetch_one(&ctx.deps.pool)
    .await;
    match count {
        Ok(count) => count > 0,
        Err(error) => {
            tracing::warn!(error = %error, "shell consent read failed; asking");
            false
        }
    }
}

async fn screen_consent(
    ctx: &RunToolContext,
    owner: &str,
    since: NaiveDateTime,
    app: &str,
) -> bool {
    let mut cursor: Option<(NaiveDateTime, String)> = None;
    loop {
        let rows = sqlx::query(
            r#"SELECT e."createdAt", e.id, e.request FROM external_effects e
               JOIN runs r ON r.id = e."runId"
               WHERE e."spaceId" = $1 AND r."userId" = $2
                 AND e.status = ANY($3::text[]) AND e.kind = ANY($4::text[])
                 AND e."createdAt" >= $5
                 AND ($6::timestamp IS NULL OR (e."createdAt", e.id) < ($6, $7))
               ORDER BY e."createdAt" DESC, e.id DESC LIMIT $8"#,
        )
        .bind(&ctx.run.space_id)
        .bind(owner)
        .bind(CONSENT_STATUSES)
        .bind(USER_COMPUTER_SCREEN_TOOLS)
        .bind(since)
        .bind(cursor.as_ref().map(|(at, _)| *at))
        .bind(cursor.as_ref().map(|(_, id)| id.clone()))
        .bind(CONSENT_PAGE)
        .fetch_all(&ctx.deps.pool)
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(error = %error, "screen consent read failed; asking");
                return false;
            }
        };
        let page_len = rows.len();
        let mut last: Option<(NaiveDateTime, String)> = None;
        for row in &rows {
            let request: Value = row.try_get("request").unwrap_or(Value::Null);
            let seen = request.get("app").cloned().unwrap_or(Value::Null);
            if app_name(&seen).eq_ignore_ascii_case(app) {
                return true;
            }
            last = Some((
                row.try_get("createdAt").unwrap_or(since),
                row.try_get::<String, _>("id").unwrap_or_default(),
            ));
        }
        if (page_len as i64) < CONSENT_PAGE {
            return false;
        }
        cursor = last;
    }
}

/// G1+G2 for one prepared own-computer call.
pub async fn verdict(
    ctx: &RunToolContext,
    mode: ApprovalMode,
    blocked: bool,
    prepared: &PreparedCall,
) -> UcVerdict {
    let v = verdict_inner(ctx, mode, blocked, prepared).await;
    eprintln!("UCVERDICT {v:?} mode={mode:?} blocked={blocked} name={}", prepared.name);
    v
}

async fn verdict_inner(
    ctx: &RunToolContext,
    mode: ApprovalMode,
    blocked: bool,
    prepared: &PreparedCall,
) -> UcVerdict {
    if blocked {
        return UcVerdict::DenyBlocked;
    }
    // G1: a routine that read outside content asks again.
    if ctx.run.trigger == "routine"
        && ctx
            .is_run_tainted_beyond_own_computer()
            .await
            .unwrap_or(false)
    {
        return UcVerdict::Ask;
    }
    // G1: Never mode allows (the block rule above already won).
    if mode == ApprovalMode::Never {
        return UcVerdict::Allow;
    }
    // G2: with no pairing time or no recorded consent, ask.
    let Some(gateway) = ctx.deps.computers.as_ref() else {
        return UcVerdict::Ask;
    };
    let Some(owner) = ctx.user_computer_owner.as_deref() else {
        return UcVerdict::Ask;
    };
    let Ok(Some(paired_since)) = gateway.paired_since(owner).await else {
        return UcVerdict::Ask;
    };
    match prepared.name.as_str() {
        USER_COMPUTER_SHELL_TOOL => {
            if shell_consent(ctx, owner, paired_since).await {
                UcVerdict::Allow
            } else {
                UcVerdict::Ask
            }
        }
        name if USER_COMPUTER_SCREEN_TOOLS.contains(&name) => {
            let app = app_name(prepared.args.get("app").unwrap_or(&Value::Null));
            if app.is_empty() {
                return UcVerdict::Ask;
            }
            if screen_consent(ctx, owner, paired_since, &app).await {
                UcVerdict::Allow
            } else {
                UcVerdict::Ask
            }
        }
        _ => UcVerdict::Ask,
    }
}
