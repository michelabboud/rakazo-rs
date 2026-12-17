//! The saved turn row (TOOL-10): TS
//! `packages/db/src/runs/run-turn-checkpoint.ts`. One
//! reserved `external_effects` row per run holds the sealed
//! (or plain) turn-checkpoint text in its `result` JSON
//! string; `request` may carry the intro-effect receipt
//! identities a later pause must not lose. Checkpoint
//! text never goes into an event, a log, or an API answer.

use std::sync::Arc;

use rakazo_auth::content_crypto::{ContentLocation, ciphertext_key_id, open_text, seal_text};
use rakazo_auth::content_rows::ContentKeyRing;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

/// The reserved effect kind/status of the checkpoint row.
pub const RUN_TURN_CHECKPOINT_KIND: &str = "runtime_checkpoint";

#[derive(Debug)]
pub enum TurnError {
    /// The lease no longer matches; nothing was saved.
    LeaseExpired,
    /// The sealed text's key belongs to another space.
    SpaceMismatch,
    /// Sealed text but no ring or key to open it.
    EncryptionUnavailable,
    /// The stored text does not open under its key.
    Decrypt,
    /// The stored request does not match the expected shape.
    InvalidRequest(String),
    Storage(sqlx::Error),
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TurnError::LeaseExpired => write!(formatter, "Run lease expired before checkpoint"),
            TurnError::SpaceMismatch => write!(formatter, "Turn checkpoint space mismatch"),
            TurnError::EncryptionUnavailable => {
                write!(formatter, "Turn checkpoint encryption is unavailable")
            }
            TurnError::Decrypt => write!(formatter, "Turn checkpoint cannot be opened"),
            TurnError::InvalidRequest(message) => write!(formatter, "{message}"),
            TurnError::Storage(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for TurnError {}

impl From<sqlx::Error> for TurnError {
    fn from(error: sqlx::Error) -> Self {
        TurnError::Storage(error)
    }
}

/// Receipt identities kept beside the checkpoint so an
/// intro turn's effects survive a pause with no transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct IntroEffect {
    pub id: String,
    pub kind: String,
    pub idempotency_key: String,
}

/// The loaded checkpoint text (opened) and intro receipts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnState {
    pub checkpoint: Option<String>,
    pub intro_effects: Vec<IntroEffect>,
}

/// The reserved row's idempotency key: compact JSON
/// `["runtime_checkpoint","<run id>"]`.
pub fn checkpoint_key(run_id: &str) -> String {
    json!([RUN_TURN_CHECKPOINT_KIND, run_id]).to_string()
}

fn location_of(run_id: &str) -> ContentLocation {
    ContentLocation {
        table: "external_effects".to_owned(),
        column: "result".to_owned(),
        row_id: checkpoint_key(run_id),
        owner: run_id.to_owned(),
    }
}

/// Take the run row lock under the lease (the update itself
/// changes nothing but the fence to its own value).
async fn lock_run_lease(
    tx: &mut PgConnection,
    run_id: &str,
    space_id: &str,
    lease_owner: &str,
    lease_fence: i32,
) -> Result<(), TurnError> {
    let locked = sqlx::query(
        r#"UPDATE runs SET "leaseFence" = $5
           WHERE id = $1 AND "spaceId" = $2 AND status = 'running'
             AND "leaseOwner" = $3 AND "leaseFence" = $4"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(lease_owner)
    .bind(lease_fence)
    .bind(lease_fence)
    .execute(&mut *tx)
    .await?;
    if locked.rows_affected() != 1 {
        return Err(TurnError::LeaseExpired);
    }
    Ok(())
}

fn parse_intro_effects(request: &Value) -> Result<Vec<IntroEffect>, TurnError> {
    let Some(object) = request.as_object() else {
        return Err(TurnError::InvalidRequest(
            "turn checkpoint request is not an object".to_owned(),
        ));
    };
    match object.get("introEffects") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = |key: &str| {
                    item.get(key)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            TurnError::InvalidRequest(format!(
                                "turn checkpoint intro effect lacks {key}"
                            ))
                        })
                };
                out.push(IntroEffect {
                    id: text("id")?,
                    kind: text("kind")?,
                    idempotency_key: text("idempotencyKey")?,
                });
            }
            Ok(out)
        }
        Some(_) => Err(TurnError::InvalidRequest(
            "turn checkpoint introEffects is not a list".to_owned(),
        )),
    }
}

fn open_checkpoint(
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    space_id: &str,
    blob: &str,
) -> Result<String, TurnError> {
    let Some(key_id) = ciphertext_key_id(blob) else {
        return Ok(blob.to_owned());
    };
    let Some(ring) = ring else {
        return Err(TurnError::EncryptionUnavailable);
    };
    let Some(key) = ring.key_by_id(key_id) else {
        return Err(TurnError::EncryptionUnavailable);
    };
    if key.space_id != space_id {
        return Err(TurnError::SpaceMismatch);
    }
    open_text(&key, &location_of(run_id), blob).map_err(|_| TurnError::Decrypt)
}

/// Load the saved turn and intro receipts for a run.
/// No row (or a null result) means no checkpoint; a sealed
/// text whose key belongs to another space is an error.
pub async fn load(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    space_id: &str,
) -> Result<TurnState, TurnError> {
    let row = sqlx::query(
        r#"SELECT result, request FROM external_effects
           WHERE "runId" = $1 AND "spaceId" = $2 AND kind = 'runtime_checkpoint'
             AND status = 'runtime_checkpoint' AND "idempotencyKey" = $3 LIMIT 1"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(checkpoint_key(run_id))
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(TurnState::default());
    };
    let request: Value = row.try_get("request")?;
    let intro_effects = parse_intro_effects(&request)?;
    let blob: Option<Value> = row.try_get("result")?;
    let checkpoint = match blob {
        Some(Value::String(text)) => Some(open_checkpoint(ring, run_id, space_id, &text)?),
        _ => None,
    };
    Ok(TurnState {
        checkpoint,
        intro_effects,
    })
}

/// Save the turn under the run's lease: one transaction
/// fences the run row, then upserts the reserved row. A
/// lost lease saves nothing.
pub async fn save(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    space_id: &str,
    lease_owner: &str,
    lease_fence: i32,
    blob: &str,
) -> Result<(), TurnError> {
    let result = match ring.and_then(|ring| ring.current_for_space(space_id)) {
        Some(key) => seal_text(&key, &location_of(run_id), blob),
        None => blob.to_owned(),
    };
    let mut tx = pool.begin().await?;
    lock_run_lease(&mut tx, run_id, space_id, lease_owner, lease_fence).await?;
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'runtime_checkpoint', $4, 'runtime_checkpoint', '{}'::jsonb, $5, now(), now())
           ON CONFLICT ("idempotencyKey") DO UPDATE
             SET result = EXCLUDED.result, "updatedAt" = now()"#,
    )
    .bind(crate::chat_blocks::new_id("eff"))
    .bind(space_id)
    .bind(run_id)
    .bind(checkpoint_key(run_id))
    .bind(Value::String(result))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Drop a running run's saved turn under its lease: the
/// row goes when `request` is `{}`, else only `result` is
/// nulled so the intro receipts survive.
pub async fn drop_turn(
    pool: &PgPool,
    run_id: &str,
    space_id: &str,
    lease_owner: &str,
    lease_fence: i32,
) -> Result<(), TurnError> {
    let mut tx = pool.begin().await?;
    lock_run_lease(&mut tx, run_id, space_id, lease_owner, lease_fence).await?;
    let removed = sqlx::query(
        r#"DELETE FROM external_effects
           WHERE "runId" = $1 AND "spaceId" = $2 AND kind = 'runtime_checkpoint'
             AND status = 'runtime_checkpoint' AND "idempotencyKey" = $3 AND request = '{}'::jsonb"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(checkpoint_key(run_id))
    .execute(&mut *tx)
    .await?;
    if removed.rows_affected() == 0 {
        sqlx::query(
            r#"UPDATE external_effects SET result = NULL, "updatedAt" = now()
               WHERE "runId" = $1 AND "spaceId" = $2 AND kind = 'runtime_checkpoint'
                 AND status = 'runtime_checkpoint' AND "idempotencyKey" = $3"#,
        )
        .bind(run_id)
        .bind(space_id)
        .bind(checkpoint_key(run_id))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Clear saved turns for finished runs, inside the caller's
/// transaction (after the terminal status write, whose
/// fence rejects later checkpoint writes).
pub async fn clear_in(tx: &mut PgConnection, run_ids: &[String]) -> Result<(), TurnError> {
    if run_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"DELETE FROM external_effects
           WHERE "runId" = ANY($1) AND kind = 'runtime_checkpoint' AND status = 'runtime_checkpoint'"#,
    )
    .bind(run_ids)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Snapshot the run's other effect receipts into the
/// checkpoint row's request before the run executes the
/// task (TS `retireIntroTurnCheckpoint`, used by TOOL-11).
pub async fn retire_in(
    tx: &mut PgConnection,
    run_id: &str,
    space_id: &str,
) -> Result<(), TurnError> {
    let rows = sqlx::query(
        r#"SELECT id, kind, "idempotencyKey" AS key FROM external_effects
           WHERE "runId" = $1 AND "spaceId" = $2 AND kind <> 'runtime_checkpoint'
           ORDER BY "createdAt", id"#,
    )
    .bind(run_id)
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    let key = checkpoint_key(run_id);
    if rows.is_empty() {
        sqlx::query(
            r#"DELETE FROM external_effects
               WHERE "runId" = $1 AND "spaceId" = $2 AND kind = 'runtime_checkpoint'
                 AND status = 'runtime_checkpoint' AND "idempotencyKey" = $3"#,
        )
        .bind(run_id)
        .bind(space_id)
        .bind(&key)
        .execute(&mut *tx)
        .await?;
        return Ok(());
    }
    let intro_effects: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<String, _>("id"),
                "kind": row.get::<String, _>("kind"),
                "idempotencyKey": row.get::<String, _>("key"),
            })
        })
        .collect();
    sqlx::query(
        r#"INSERT INTO external_effects
             (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'runtime_checkpoint', $4, 'runtime_checkpoint', $5, NULL, now(), now())
           ON CONFLICT ("idempotencyKey") DO UPDATE
             SET request = EXCLUDED.request, result = NULL, "updatedAt" = now()"#,
    )
    .bind(crate::chat_blocks::new_id("eff"))
    .bind(space_id)
    .bind(run_id)
    .bind(&key)
    .bind(json!({ "introEffects": intro_effects }))
    .execute(&mut *tx)
    .await?;
    Ok(())
}
