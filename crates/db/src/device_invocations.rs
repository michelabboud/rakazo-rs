//! Paired-phone invocations (ACC-16): the phone a credential
//! names under its sign-in, its grants, the claim/answer cycle
//! against a run's external effect, and expiry settlement.
//! TS sources: packages/adapters/src/devices/registry/
//! paired-phones.ts (P), packages/adapters/src/devices/
//! execution/device-invocations.ts (I).

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_contracts::device_actions::{
    EXPIRY_MARGIN_MS, MAX_CLAIMED, action_of, action_platforms, action_version, no_answer,
    not_started, parse_input, parse_result, tool_result,
};
use rakazo_contracts::devices::{
    DeviceActionId, DevicePhone, DeviceWork, PAIRED_DEVICE_KIND_MOBILE,
};

use crate::error::DbError;
use crate::paired_devices::hash_device_token;
use crate::queue::{Job, PgJobQueue};
use crate::security_events::{Caller, SecurityEvent};
use crate::system_tx::{Isolation, begin};

pub type Result<T> = std::result::Result<T, DbError>;

fn new_uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let tick = FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        bytes = (nanos ^ tick)
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap_or([0u8; 16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn iso_ms(deadline: &NaiveDateTime) -> String {
    deadline.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn deadline_ms(deadline: &NaiveDateTime) -> i64 {
    deadline.and_utc().timestamp_millis()
}

async fn publish_device_work(pool: &PgPool, scope: &str) {
    crate::space_changes::publish(
        pool,
        scope,
        rakazo_contracts::spaces::SpaceChangeKind::DeviceWork,
    )
    .await;
}

async fn complete_effect(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    effect_id: &str,
    result: &Value,
) -> Result<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects
           SET status = 'completed', result = $2::jsonb, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND status = 'executing'"#,
    )
    .bind(effect_id)
    .bind(result)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

// ---------------------------------------------------------------------------
// The phone (D1-D3, P).

/// `PairedPhone`: the device a credential names, tied to the
/// exact sign-in that paired it.
#[derive(Clone, Debug, PartialEq)]
pub struct PairedPhone {
    pub id: String,
    pub user_id: String,
    pub platform: String,
    pub session_id: String,
}

/// D1: the phone counts only as a live mobile of this person
/// under exactly this session; anything else is not paired.
pub async fn phone(
    pool: &PgPool,
    token: &str,
    user_id: &str,
    session_id: Option<&str>,
) -> Result<Option<PairedPhone>> {
    let Some(session_id) = session_id else {
        return Ok(None);
    };
    let row = sqlx::query(
        r#"SELECT id, "userId" AS user_id, "sessionId" AS session_id, kind, platform,
                  "revokedAt" AS revoked_at
           FROM user_devices WHERE "tokenHash" = $1"#,
    )
    .bind(hash_device_token(token))
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let revoked: Option<NaiveDateTime> = row.try_get("revoked_at")?;
    let kind: String = row.try_get("kind")?;
    let owner: String = row.try_get("user_id")?;
    let tied: String = row.try_get("session_id")?;
    if revoked.is_some()
        || kind != PAIRED_DEVICE_KIND_MOBILE
        || owner != user_id
        || tied != session_id
    {
        return Ok(None);
    }
    Ok(Some(PairedPhone {
        id: row.try_get("id")?,
        user_id: owner,
        platform: row.try_get("platform")?,
        session_id: tied,
    }))
}

/// D2: the phone's answer shape; unknown stored actions left out.
pub async fn phone_state(pool: &PgPool, phone: Option<&PairedPhone>) -> Result<DevicePhone> {
    let Some(phone) = phone else {
        return Ok(DevicePhone {
            paired: false,
            grants: Vec::new(),
        });
    };
    let rows: Vec<String> =
        sqlx::query_scalar(r#"SELECT action FROM device_grants WHERE "deviceId" = $1"#)
            .bind(&phone.id)
            .fetch_all(pool)
            .await?;
    Ok(DevicePhone {
        paired: true,
        grants: rows.iter().filter_map(|word| action_of(word)).collect(),
    })
}

/// D3: grant or revoke one action, platform-checked, locked
/// against unpairing; only a real change writes the event.
pub async fn set_grant(
    pool: &PgPool,
    caller: &Caller,
    phone: Option<&PairedPhone>,
    action: DeviceActionId,
    granted: bool,
) -> Result<DevicePhone> {
    let Some(phone) = phone else {
        return Ok(DevicePhone {
            paired: false,
            grants: Vec::new(),
        });
    };
    if granted && !action_platforms(action).contains(&phone.platform.as_str()) {
        return phone_state(pool, Some(phone)).await;
    }
    let word = rakazo_contracts::device_actions::action_word(action);
    let mut tx = begin(
        pool,
        "change a paired phone's grant",
        Isolation::ReadCommitted,
    )
    .await?;
    let live: Option<String> = sqlx::query_scalar::<_, String>(
        r#"SELECT id FROM user_devices
           WHERE id = $1 AND "revokedAt" IS NULL AND kind = $2 AND "sessionId" = $3
           FOR SHARE"#,
    )
    .bind(&phone.id)
    .bind(PAIRED_DEVICE_KIND_MOBILE)
    .bind(&phone.session_id)
    .fetch_optional(&mut *tx)
    .await?;
    if live.is_none() {
        tx.commit().await?;
        return Ok(DevicePhone {
            paired: false,
            grants: Vec::new(),
        });
    }
    let changed = if granted {
        let done = sqlx::query(
            r#"INSERT INTO device_grants ("deviceId", action) VALUES ($1, $2)
               ON CONFLICT ("deviceId", action) DO NOTHING"#,
        )
        .bind(&phone.id)
        .bind(word)
        .execute(&mut *tx)
        .await?;
        done.rows_affected() > 0
    } else {
        let done =
            sqlx::query(r#"DELETE FROM device_grants WHERE "deviceId" = $1 AND action = $2"#)
                .bind(&phone.id)
                .bind(word)
                .execute(&mut *tx)
                .await?;
        done.rows_affected() > 0
    };
    tx.commit().await?;
    if changed {
        let mut metadata = serde_json::Map::new();
        metadata.insert("deviceId".to_string(), json!(phone.id));
        metadata.insert("action".to_string(), json!(word));
        let event = SecurityEvent::new(
            if granted {
                "device.granted"
            } else {
                "device.grant_revoked"
            },
            caller,
            &metadata,
        )
        .with_user_space(Some(&phone.user_id), None);
        crate::security_events::record(pool, &event).await;
    }
    phone_state(pool, Some(phone)).await
}

// ---------------------------------------------------------------------------
// The work cycle (W1-W4, I).

/// W1/W2: claim up to 8 queued rows under lock, re-reading the
/// clock after the locks; rows that ran out, changed version,
/// or no longer parse their input are left alone.
pub async fn claim(pool: &PgPool, phone: &PairedPhone) -> Result<Vec<DeviceWork>> {
    let mut tx = begin(
        pool,
        "claim a paired phone's work",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT i.id AS id, i.action AS action, i."actionVersion" AS version,
                  i.input AS input, i.deadline AS deadline
           FROM device_invocations i
           JOIN device_grants g ON g."deviceId" = i."deviceId" AND g.action = i.action
           JOIN user_devices d ON d.id = i."deviceId"
           WHERE i."deviceId" = $1 AND i.phase = 'queued' AND i.deadline > now()
             AND d."revokedAt" IS NULL AND d.kind = $2 AND d."sessionId" = $3
           ORDER BY i.deadline
           LIMIT $4
           FOR UPDATE OF i SKIP LOCKED
           FOR SHARE OF d, g"#,
    )
    .bind(&phone.id)
    .bind(PAIRED_DEVICE_KIND_MOBILE)
    .bind(&phone.session_id)
    .bind(MAX_CLAIMED as i64)
    .fetch_all(&mut *tx)
    .await?;
    let locked_at: NaiveDateTime = sqlx::query_scalar("SELECT clock_timestamp()::timestamp")
        .fetch_one(&mut *tx)
        .await?;
    let mut work = Vec::new();
    for row in &rows {
        let deadline: NaiveDateTime = row.try_get("deadline")?;
        if deadline <= locked_at {
            continue;
        }
        let word: String = row.try_get("action")?;
        let Some(action) = action_of(&word) else {
            continue;
        };
        let version: i32 = row.try_get("version")?;
        if action_version(action) != i64::from(version) {
            continue;
        }
        let raw: Value = row.try_get("input")?;
        let Some(input) = parse_input(action, &raw) else {
            let id: String = row.try_get("id")?;
            tracing::warn!(invocation_id = %id, "invalid device invocation input");
            continue;
        };
        let id: String = row.try_get("id")?;
        work.push(DeviceWork {
            invocation_id: id,
            action,
            action_version: i64::from(version),
            input,
            deadline: iso_ms(&deadline),
        });
    }
    if !work.is_empty() {
        let ids: Vec<&str> = work
            .iter()
            .map(|item| item.invocation_id.as_str())
            .collect();
        sqlx::query(
            r#"UPDATE device_invocations SET phase = 'claimed', "updatedAt" = clock_timestamp()
               WHERE id = ANY($1) AND phase = 'queued'"#,
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(work)
}

/// W3/W4: accept the phone's answer to claimed work under lock
/// and settle the run's effect in the same transaction.
pub async fn submit(
    pool: &PgPool,
    phone: &PairedPhone,
    invocation_id: &str,
    raw: &Value,
) -> Result<bool> {
    let mut tx = begin(
        pool,
        "accept a paired phone's result",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT i."effectId" AS effect_id, i.action AS action,
                  i."actionVersion" AS version, i.phase AS phase, i.deadline AS deadline
           FROM device_invocations i
           JOIN device_grants g ON g."deviceId" = i."deviceId" AND g.action = i.action
           JOIN user_devices d ON d.id = i."deviceId"
           WHERE i.id = $1 AND i."deviceId" = $2
             AND d."revokedAt" IS NULL AND d.kind = $3 AND d."sessionId" = $4
           FOR UPDATE OF i
           FOR SHARE OF d, g"#,
    )
    .bind(invocation_id)
    .bind(&phone.id)
    .bind(PAIRED_DEVICE_KIND_MOBILE)
    .bind(&phone.session_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let phase: String = row.try_get("phase")?;
    if phase != "claimed" {
        return Ok(false);
    }
    let locked_at: NaiveDateTime = sqlx::query_scalar("SELECT clock_timestamp()::timestamp")
        .fetch_one(&mut *tx)
        .await?;
    let deadline: NaiveDateTime = row.try_get("deadline")?;
    if deadline <= locked_at {
        return Ok(false);
    }
    let word: String = row.try_get("action")?;
    let Some(action) = action_of(&word) else {
        return Ok(false);
    };
    let version: i32 = row.try_get("version")?;
    if action_version(action) != i64::from(version) {
        return Ok(false);
    }
    let Some(result) = parse_result(action, raw) else {
        return Ok(false);
    };
    let effect_id: String = row.try_get("effect_id")?;
    let tool = tool_result(&result);
    if !complete_effect(&mut tx, &effect_id, &tool).await? {
        return Ok(false);
    }
    let succeeded = matches!(
        result,
        rakazo_contracts::device_actions::AppUsageTodayResult::Ok { .. }
    );
    let stored = serde_json::to_value(&result).unwrap_or(Value::Null);
    sqlx::query(
        r#"UPDATE device_invocations
           SET phase = $2, result = $3::jsonb, "updatedAt" = clock_timestamp()
           WHERE id = $1"#,
    )
    .bind(invocation_id)
    .bind(if succeeded { "succeeded" } else { "failed" })
    .bind(&stored)
    .execute(&mut *tx)
    .await?;
    PgJobQueue::cancel_in(&mut tx, &expiry_job_key(invocation_id)).await?;
    tx.commit().await?;
    publish_device_work(pool, &invocation_scope(invocation_id)).await;
    Ok(true)
}

// ---------------------------------------------------------------------------
// The run side (R1, R4, R5, J1 helpers).

/// One run asking a phone (R1's `run`).
#[derive(Clone, Debug)]
pub struct InvocationRun {
    pub id: String,
    pub user_id: String,
    pub space_id: String,
}

/// The run's lease claim (R1's `lease`).
#[derive(Clone, Debug)]
pub struct InvocationLease {
    pub fence: i64,
    pub owner: Option<String>,
}

/// A started invocation the run waits on.
#[derive(Clone, Debug, PartialEq)]
pub struct Waiting {
    pub id: String,
    pub effect_id: String,
    pub deadline_ms: i64,
}

/// `deviceWorkScope(userId)` (R1).
pub fn device_work_scope(user_id: &str) -> String {
    format!("device-work:{user_id}")
}

/// `invocationScope(id)` (W4, R4).
pub fn invocation_scope(invocation_id: &str) -> String {
    format!("device-invocation:{invocation_id}")
}

/// `deviceInvocationExpiryJobKey(id)` (J1).
pub fn expiry_job_key(invocation_id: &str) -> String {
    format!("device.invocation-expire:{invocation_id}")
}

/// `device.invocation-expire` job name (J1).
pub const EXPIRY_JOB_NAME: &str = "device.invocation-expire";

/// R1: record (or find) the invocation for a claimed effect.
/// None when the phone cannot take it now (R2 completes the
/// effect as unavailable). A lease that no longer holds is an
/// error, as TS throws.
pub async fn start(
    pool: &PgPool,
    run: &InvocationRun,
    lease: &InvocationLease,
    effect_id: &str,
    device_id: &str,
    action: DeviceActionId,
    input: &Value,
) -> Result<Option<Waiting>> {
    let Some(input) = parse_input(action, input) else {
        return Ok(None);
    };
    let mut tx = begin(pool, "start a device invocation", Isolation::ReadCommitted).await?;
    // The lease check of TOOL-1 (assertRunCanWriteHistory).
    let lease_row = sqlx::query(
        r#"SELECT status, "leaseFence" AS fence, "leaseOwner" AS owner
           FROM runs WHERE id = $1 FOR SHARE"#,
    )
    .bind(&run.id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(lease_row) = lease_row else {
        return Err(DbError::Message("run cannot write history".to_string()));
    };
    let status: String = lease_row.try_get("status")?;
    let fence: i32 = lease_row.try_get("fence")?;
    let fence = i64::from(fence);
    let owner: Option<String> = lease_row.try_get("owner")?;
    if status == "cancelled"
        || fence != lease.fence
        || owner
            .as_deref()
            .is_some_and(|current| lease.owner.as_deref() != Some(current))
    {
        return Err(DbError::Message("run cannot write history".to_string()));
    }
    let existing = sqlx::query(
        r#"SELECT id, "effectId" AS effect_id, deadline FROM device_invocations
           WHERE "effectId" = $1"#,
    )
    .bind(effect_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(existing) = existing {
        let deadline: NaiveDateTime = existing.try_get("deadline")?;
        let waiting = Waiting {
            id: existing.try_get("id")?,
            effect_id: existing.try_get("effect_id")?,
            deadline_ms: deadline_ms(&deadline),
        };
        tx.commit().await?;
        return Ok(Some(waiting));
    }
    let word = rakazo_contracts::device_actions::action_word(action);
    let phone_row: Option<String> = sqlx::query_scalar::<_, String>(
        r#"SELECT id FROM user_devices
           WHERE id = $1 AND "userId" = $2 AND kind = $3 AND "revokedAt" IS NULL
             AND EXISTS (SELECT 1 FROM device_grants g
                         WHERE g."deviceId" = user_devices.id AND g.action = $4)"#,
    )
    .bind(device_id)
    .bind(&run.user_id)
    .bind(PAIRED_DEVICE_KIND_MOBILE)
    .bind(word)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(phone_id) = phone_row else {
        return Ok(None);
    };
    let id = new_uuid();
    let row = sqlx::query(
        r#"INSERT INTO device_invocations
           (id, "effectId", "deviceId", "userId", "spaceId", "runId", action,
            "actionVersion", input, deadline, phase, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb,
            clock_timestamp() + interval '90 seconds', 'queued',
            clock_timestamp(), clock_timestamp())
           RETURNING deadline AS deadline"#,
    )
    .bind(&id)
    .bind(effect_id)
    .bind(&phone_id)
    .bind(&run.user_id)
    .bind(&run.space_id)
    .bind(&run.id)
    .bind(word)
    .bind(action_version(action))
    .bind(&input)
    .fetch_one(&mut *tx)
    .await;
    let row = match row {
        Ok(row) => row,
        // Lost a concurrent start race for this effect: the
        // winner's invocation is the one to wait on (R5).
        Err(sqlx::Error::Database(ref db)) if db.code().as_deref() == Some("23505") => {
            drop(tx);
            return waiting_for_effect(pool, effect_id).await;
        }
        Err(error) => return Err(error.into()),
    };
    let deadline: NaiveDateTime = row.try_get("deadline")?;
    let available_at: DateTime<Utc> =
        deadline.and_utc() + chrono::Duration::milliseconds(EXPIRY_MARGIN_MS);
    PgJobQueue::enqueue_after_claim_in(
        &mut tx,
        &Job {
            name: EXPIRY_JOB_NAME.to_string(),
            payload: json!({ "invocationId": id }),
            queue_name: None,
            available_at: Some(available_at),
            max_attempts: None,
            replace_key: Some(expiry_job_key(&id)),
        },
    )
    .await?;
    tx.commit().await?;
    publish_device_work(pool, &device_work_scope(&run.user_id)).await;
    Ok(Some(Waiting {
        id,
        effect_id: effect_id.to_string(),
        deadline_ms: deadline_ms(&deadline),
    }))
}

/// R5: the invocation a restarted run waits on, if it started one.
pub async fn waiting_for_effect(pool: &PgPool, effect_id: &str) -> Result<Option<Waiting>> {
    let row = sqlx::query(
        r#"SELECT id, "effectId" AS effect_id, deadline FROM device_invocations
           WHERE "effectId" = $1"#,
    )
    .bind(effect_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(Waiting {
            id: row.try_get("id")?,
            effect_id: row.try_get("effect_id")?,
            deadline_ms: deadline_ms(&row.try_get("deadline")?),
        })),
        None => Ok(None),
    }
}

/// What an expiry settlement decided (R4).
#[derive(Clone, Debug, PartialEq)]
pub struct ExpireOutcome {
    pub effect_id: Option<String>,
    pub completed: Option<Value>,
    pub changed: bool,
}

/// R4: settle an unanswered invocation. `queued` never started,
/// `claimed` may have; the effect completes only while still
/// `executing`. The signal goes out when anything changed.
pub async fn expire(
    pool: &PgPool,
    invocation_id: &str,
    cancel_backup: bool,
) -> Result<ExpireOutcome> {
    let mut tx = begin(pool, "expire a device invocation", Isolation::ReadCommitted).await?;
    let row = sqlx::query(
        r#"SELECT "effectId" AS effect_id, phase FROM device_invocations
           WHERE id = $1 FOR UPDATE"#,
    )
    .bind(invocation_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(ExpireOutcome {
            effect_id: None,
            completed: None,
            changed: false,
        });
    };
    let effect_id: String = row.try_get("effect_id")?;
    let phase: String = row.try_get("phase")?;
    if phase != "queued" && phase != "claimed" {
        return Ok(ExpireOutcome {
            effect_id: Some(effect_id),
            completed: None,
            changed: false,
        });
    }
    let claimed = phase == "claimed";
    let text = if claimed { no_answer() } else { not_started() };
    sqlx::query(
        r#"UPDATE device_invocations
           SET phase = $2, "updatedAt" = clock_timestamp() WHERE id = $1"#,
    )
    .bind(invocation_id)
    .bind(if claimed { "uncertain" } else { "expired" })
    .execute(&mut *tx)
    .await?;
    let completed = if complete_effect(&mut tx, &effect_id, &text).await? {
        Some(text)
    } else {
        None
    };
    if cancel_backup {
        PgJobQueue::cancel_in(&mut tx, &expiry_job_key(invocation_id)).await?;
    }
    tx.commit().await?;
    publish_device_work(pool, &invocation_scope(invocation_id)).await;
    Ok(ExpireOutcome {
        effect_id: Some(effect_id),
        completed,
        changed: true,
    })
}

/// J1: the deadline the backup job must wait for, or None once
/// there is nothing to settle.
pub async fn due(pool: &PgPool, invocation_id: &str) -> Result<Option<NaiveDateTime>> {
    let row = sqlx::query(r#"SELECT phase, deadline FROM device_invocations WHERE id = $1"#)
        .bind(invocation_id)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => {
            let phase: String = row.try_get("phase")?;
            if phase == "queued" || phase == "claimed" {
                Ok(Some(row.try_get("deadline")?))
            } else {
                Ok(None)
            }
        }
        None => Ok(None),
    }
}
