//! Whose computer or phone a run may use (ACC-24):
//! TS `routine-owner-computer.ts` (D1 owner rule is in
//! `run-assembly-capabilities.ts`, D2 is
//! `routineRunUsesOwnerComputer`, D3 is the
//! `ownerDeviceRefusal` closure in the assembly, V1 is
//! `offlineCalls` there).

use std::collections::HashSet;

use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use rakazo_adapters::paired_computer::UserDeviceGateway;

use super::context::RunToolContext;
use super::reply::ToolError;

/// A device kind a person can lend a run (computer
/// now, phone with ACC-16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Computer,
    Phone,
}

impl DeviceKind {
    pub fn noun(self) -> &'static str {
        match self {
            DeviceKind::Computer => "computer",
            DeviceKind::Phone => "phone",
        }
    }
}

/// D1: the person whose computer this run may use.
/// A person talking to the bot (except a messaging
/// channel run with a non-owner chat) or an approved
/// owner-computer routine, in either case only the
/// bot owner's own runs.
pub fn user_computer_owner(
    trigger: &str,
    source_is_user: bool,
    messaging_channel_run: bool,
    run_user_id: &str,
    bot_owner_id: &str,
    owner_computer_routine: bool,
) -> Option<String> {
    let person_talking = source_is_user && !(trigger == "messaging" && messaging_channel_run);
    if (person_talking || owner_computer_routine) && run_user_id == bot_owner_id {
        Some(run_user_id.to_owned())
    } else {
        None
    }
}

/// The stored fingerprint prefix (TS
/// `routineComputerFingerprint`): the hash commits to
/// the prompt text a routine run gets.
const PROMPT_FINGERPRINT_PREFIX: &str = "rakazo-routine-computer-prompt-v1\n";

/// `promptFingerprint`: SHA-256 hex of the text a
/// routine run gets (`None` reads as empty).
pub fn prompt_fingerprint(prompt: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(PROMPT_FINGERPRINT_PREFIX);
    hasher.update(prompt.unwrap_or(""));
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The run fields D2 reads.
#[derive(Clone, Copy, Debug)]
pub struct RoutineRunRef<'a> {
    pub trigger: &'a str,
    pub routine_id: Option<&'a str>,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub task_id: Option<&'a str>,
    /// Whether the routine's chat is a group chat.
    pub thread_is_group: bool,
}

/// Bots that have a routine outside events start
/// (webhook, GitHub, message provider, or email),
/// apart from `except_routine_id` (TS
/// `botsWithEventRoutines`; no active filter there).
async fn bots_with_event_routines(
    conn: &mut PgConnection,
    bot_ids: &[&str],
    except_routine_id: Option<&str>,
) -> Result<HashSet<String>, sqlx::Error> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT "botId" FROM routines
           WHERE "botId" = ANY($1::text[])
             AND ($2::text IS NULL OR id <> $2)
             AND ("webhookEnabled" OR "githubEnabled"
                  OR "messageProvider" IS NOT NULL
                  OR "emailSenders" IS NOT NULL)"#,
    )
    .bind(bot_ids)
    .bind(except_routine_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// D3's refusal text per kind, once a refusal is known.
pub fn owner_device_refusal_text(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Computer => {
            "This run cannot use its owner's computer: the routine is no longer allowed to, or the user just wrote in this chat. Do not try again; the computer tools are not here."
        }
        DeviceKind::Phone => {
            "This run cannot use its owner's phone: the routine is no longer allowed to, or the user just wrote in this chat. Do not try again; the phone tools are not here."
        }
    }
}

/// Pure D3: the routine lost its approval, or the
/// person steering this run claimed a message, so
/// the device tools step aside.
pub fn owner_device_refusal(
    owner_computer_routine: bool,
    routine_uses_owner_computer: bool,
    steering_claimed: bool,
    kind: DeviceKind,
) -> Option<&'static str> {
    if (owner_computer_routine && !routine_uses_owner_computer) || steering_claimed {
        Some(owner_device_refusal_text(kind))
    } else {
        None
    }
}

/// D2: whether this routine run may use its owner's
/// computer (TS `routineRunUsesOwnerComputer`).
/// Refusals log `routine.owner_computer_refused`.
/// The routine row the D2 check reads, in query order.
type RoutineRow = (
    String,
    String,
    Option<serde_json::Value>,
    bool,
    Option<String>,
    bool,
    bool,
    Option<String>,
    Option<String>,
);

pub async fn routine_run_uses_owner_computer(
    conn: &mut PgConnection,
    run: &RoutineRunRef<'_>,
) -> Result<bool, sqlx::Error> {
    if run.trigger != "routine" {
        return Ok(false);
    }
    let Some(routine_id) = run.routine_id else {
        return Ok(false);
    };
    let row: Option<RoutineRow> = sqlx::query_as(
        r#"SELECT "userId", "botId", watch, "inChat", "computerPromptHash",
                  "webhookEnabled", "githubEnabled", "messageProvider", "emailSenders"
           FROM routines WHERE id = $1 AND "userId" = $2 AND "botId" = $3"#,
    )
    .bind(routine_id)
    .bind(run.user_id)
    .bind(run.bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, _, watch, in_chat, hash, webhook, github, message_provider, email_senders)) = row
    else {
        return Ok(false);
    };
    let starts_from_events =
        webhook || github || message_provider.is_some() || email_senders.is_some();
    let mut current: Option<String> = None;
    if starts_from_events && watch.is_none() {
        let stopped_by_user = bots_with_event_routines(conn, &[run.bot_id], None)
            .await?
            .contains(run.bot_id);
        current = Some(format!(
            "stopped:{}",
            if stopped_by_user { run.bot_id } else { run.user_id }
        ));
    } else if watch.is_some() {
        current = Some("watch".to_owned());
    } else if in_chat || run.thread_is_group {
        let prompt: Option<String> = match run.task_id {
            Some(task_id) => {
                sqlx::query_scalar(r#"SELECT prompt FROM tasks WHERE id = $1"#)
                    .bind(task_id)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            None => None,
        };
        current = Some(prompt_fingerprint(prompt.as_deref()));
    }
    let refused = match &current {
        None => hash.is_some(),
        Some(value) => hash.as_deref() != Some(value.as_str()),
    };
    if refused {
        tracing::info!(
            routine_id,
            task_id = run.task_id.unwrap_or(""),
            current = current.as_deref().unwrap_or(""),
            hash = hash.as_deref().unwrap_or(""),
            "routine.owner_computer_refused"
        );
    }
    Ok(!refused)
}

fn storage(error: impl std::fmt::Display) -> ToolError {
    tracing::warn!(error = %error, "owner device check failed");
    ToolError::Storage
}

/// D3 at call time: rechecks the routine approval
/// (which can lapse mid-run) and the steering claim
/// (the person just wrote). `Ok(None)` may proceed.
pub async fn owner_device_refusal_for(
    ctx: &RunToolContext,
    kind: DeviceKind,
) -> Result<Option<String>, ToolError> {
    if ctx.is_owner_computer_routine() {
        let mut conn = ctx.deps.pool.acquire().await.map_err(storage)?;
        let routine_ref = RoutineRunRef {
            trigger: &ctx.run.trigger,
            routine_id: ctx.run.routine_id.as_deref(),
            user_id: &ctx.run.user_id,
            bot_id: &ctx.run.bot_id,
            task_id: ctx.run.task_id.as_deref(),
            thread_is_group: ctx.run.group_id.is_some(),
        };
        let uses = routine_run_uses_owner_computer(&mut conn, &routine_ref)
            .await
            .map_err(storage)?;
        if !uses {
            return Ok(Some(owner_device_refusal_text(kind).to_owned()));
        }
    }
    let claimed: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM steering_messages
           WHERE "runId" = $1 AND "claimedAt" IS NOT NULL"#,
    )
    .bind(&ctx.run.run_id)
    .fetch_one(&ctx.deps.pool)
    .await
    .map_err(storage)?;
    if claimed > 0 {
        return Ok(Some(owner_device_refusal_text(kind).to_owned()));
    }
    Ok(None)
}

/// One pending call for V1: its id, tool name, and
/// the computer it targets (`computer_id` invalid
/// when the argument itself was malformed).
#[derive(Clone, Debug)]
pub struct OfflineCall {
    pub id: String,
    pub tool_name: String,
    pub computer_id: Option<String>,
    pub target_invalid: bool,
}

/// V1: ids of pending own-computer calls whose
/// computer is no longer connected; a resumed turn
/// waits for those instead of running (TS
/// `offlineUserComputerCalls`). A named computer
/// waits while paired but disconnected; an unnamed
/// call waits while a computer able to run it is
/// paired but none able is connected. Unknown ids
/// and failed listings resume (the call refuses).
/// The resume hook that consults this lands with
/// TOOL-10's step 6 wiring.
pub async fn offline_calls(
    computers: &dyn UserDeviceGateway,
    owner: &str,
    calls: &[OfflineCall],
) -> HashSet<String> {
    let mut offline = HashSet::new();
    let devices = match computers.list(owner).await {
        Ok(devices) if !devices.is_empty() => devices,
        _ => return offline,
    };
    for call in calls {
        if !rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS
            .contains(&call.tool_name.as_str())
            || call.target_invalid
        {
            continue;
        }
        let waits = match &call.computer_id {
            Some(id) => {
                let named: Vec<_> = devices.iter().filter(|d| &d.device_id == id).collect();
                !named.is_empty() && named.iter().all(|d| !d.connected)
            }
            None => {
                let able: Vec<_> = devices
                    .iter()
                    .filter(|d| {
                        super::user_computer::mismatch_for(
                            &call.tool_name,
                            d.platform.as_deref(),
                            d.screen_only,
                        )
                        .is_none()
                    })
                    .collect();
                !able.is_empty() && able.iter().all(|d| !d.connected)
            }
        };
        if waits {
            offline.insert(call.id.clone());
        }
    }
    offline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_rule_covers_talking_and_routine() {
        assert_eq!(
            user_computer_owner("user", true, false, "u1", "u1", false).as_deref(),
            Some("u1")
        );
        assert_eq!(user_computer_owner("messaging", true, true, "u1", "u1", false), None);
        assert_eq!(
            user_computer_owner("routine", false, false, "u1", "u1", true).as_deref(),
            Some("u1")
        );
        assert_eq!(user_computer_owner("user", true, false, "u2", "u1", false), None);
        assert_eq!(user_computer_owner("routine", false, false, "u1", "u1", false), None);
    }

    #[test]
    fn fingerprint_commits_to_the_versioned_text() {
        let empty = prompt_fingerprint(None);
        assert_eq!(empty.len(), 64);
        assert_eq!(prompt_fingerprint(Some("")), empty);
        assert_ne!(prompt_fingerprint(Some("Check mail")), empty);
        assert_eq!(
            owner_device_refusal(true, false, false, DeviceKind::Computer),
            Some(owner_device_refusal_text(DeviceKind::Computer))
        );
        assert_eq!(
            owner_device_refusal(true, true, true, DeviceKind::Phone),
            Some(owner_device_refusal_text(DeviceKind::Phone))
        );
        assert_eq!(owner_device_refusal(true, true, false, DeviceKind::Computer), None);
        assert_eq!(owner_device_refusal(false, false, false, DeviceKind::Computer), None);
    }
}
