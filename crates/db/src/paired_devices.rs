//! Paired user devices (ACC-13): pairing, listing, bearer
//! authentication, session tying, revocation and the signed-out
//! release — the database half of the device routes. All times are
//! compared with the database clock. A computer stays paired only
//! while the sign-in that paired it lives; a device paired before
//! sessions were recorded (sessionId null) ends when the user has
//! no sign-in left.
//! TS sources: packages/adapters/src/computers/host/
//! user-device-gateway.ts (authenticate, list, bound, release),
//! packages/adapters/src/devices/registry/
//! paired-device-session-revocation.ts (revokeSignedOut),
//! apps/api/src/auth/user-devices.ts (pairUserDevice, revokeDevice,
//! endUserDeviceSession, revokeUserDevices), packages/db/src/
//! spaces/name-claims.ts (`lockOwner`).

use chrono::NaiveDateTime;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_contracts::devices::{
    PAIRED_DEVICE_KIND_COMPUTER, PAIRED_DEVICE_KIND_MOBILE, UserDeviceList, UserDeviceSummary,
    UserPhoneSummary,
};

use crate::error::DbError;
use crate::security_events::{Caller, SecurityEvent, record_in};
use crate::system_tx::{Isolation, begin};

pub type Result<T> = std::result::Result<T, DbError>;

/// `USER_DEVICE_LIMIT` (gateway): pairings of one kind per person.
pub const USER_DEVICE_LIMIT: i64 = 10;
/// `STALE_AFTER_MS` (gateway): a heartbeat older than this is gone.
pub const STALE_AFTER_MS: i64 = 75_000;

/// Who revoked a device (the stored `revokedBy` and the event's
/// `by`): the sign-in that ended, the device itself, or the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeBy {
    Session,
    Device,
    Owner,
}

impl RevokeBy {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Device => "device",
            Self::Owner => "owner",
        }
    }
}

/// One live device row, as the release and session-end paths see it.
#[derive(Clone, Debug)]
pub struct ReleaseDevice {
    pub id: String,
    pub session_id: Option<String>,
    pub kind: String,
}

/// The outcome of one pairing attempt (P10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairOutcome {
    Created { device_id: String },
    Reused { device_id: String },
    KeyTaken,
    Refused,
    SessionGone,
}

/// The outcome of one tie attempt (T1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TieOutcome {
    Tied,
    NotTied,
    SessionGone,
}

pub fn hash_device_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// TS `lockOwner(tx, userId, "user-devices")`.
pub async fn lock_owner(conn: &mut PgConnection, user_id: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("user-devices:{user_id}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn record(
    conn: &mut PgConnection,
    caller: &Caller,
    kind: &str,
    user_id: &str,
    metadata: Map<String, Value>,
) -> Result<()> {
    record_in(
        conn,
        &SecurityEvent {
            kind,
            user_id: Some(user_id),
            space_id: None,
            caller,
            metadata: &metadata,
        },
    )
    .await?;
    Ok(())
}

/// P9/P10: the pairing lock, the live-session check, the existing
/// row by token hash, the kind limit, then the insert. The
/// `device.paired` event lands in the same transaction.
#[allow(clippy::too_many_arguments)]
pub async fn pair(
    pool: &PgPool,
    caller: &Caller,
    user_id: &str,
    session_id: &str,
    name: &str,
    platform: &str,
    kind: &str,
    token_hash: &str,
) -> Result<PairOutcome> {
    let mut tx = begin(pool, "pair a user device", Isolation::ReadCommitted).await?;
    lock_owner(&mut tx, user_id).await?;
    let live: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "session"
                        WHERE id = $1 AND "userId" = $2 AND "expiresAt" > clock_timestamp())"#,
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        return Ok(PairOutcome::SessionGone);
    }
    let existing = sqlx::query(
        r#"SELECT id, "revokedAt", kind, "userId", "sessionId"
           FROM user_devices WHERE "tokenHash" = $1"#,
    )
    .bind(token_hash)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(row) = existing {
        let revoked_at: Option<NaiveDateTime> = row.try_get("revokedAt")?;
        let existing_kind: String = row.try_get("kind")?;
        if revoked_at.is_some() || existing_kind != kind {
            return Ok(PairOutcome::Refused);
        }
        let existing_user: String = row.try_get("userId")?;
        let existing_session: Option<String> = row.try_get("sessionId")?;
        if existing_user != user_id || existing_session.as_deref() != Some(session_id) {
            return Ok(PairOutcome::KeyTaken);
        }
        return Ok(PairOutcome::Reused {
            device_id: row.try_get("id")?,
        });
    }
    let active: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM user_devices
           WHERE "userId" = $1 AND "revokedAt" IS NULL AND kind = $2"#,
    )
    .bind(user_id)
    .bind(kind)
    .fetch_one(&mut *tx)
    .await?;
    if active >= USER_DEVICE_LIMIT {
        return Ok(PairOutcome::Refused);
    }
    let device_id: String = sqlx::query_scalar(
        r#"INSERT INTO user_devices (id, "userId", name, platform, "tokenHash", "sessionId", kind)
           VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id"#,
    )
    .bind(crate::chat_blocks::new_id("device"))
    .bind(user_id)
    .bind(name)
    .bind(platform)
    .bind(token_hash)
    .bind(session_id)
    .bind(kind)
    .fetch_one(&mut *tx)
    .await?;
    let mut metadata = Map::new();
    metadata.insert("deviceId".into(), Value::String(device_id.clone()));
    metadata.insert("platform".into(), Value::String(platform.to_string()));
    record(&mut tx, caller, "device.paired", user_id, metadata).await?;
    tx.commit().await?;
    Ok(PairOutcome::Created { device_id })
}

/// The bound computer (D5 bound_connection): the first fresh
/// connection by device creation, then device id.
pub async fn bound_connection(pool: &PgPool, user_id: &str) -> Result<Option<String>> {
    let bound: Option<String> = sqlx::query_scalar(
        r#"SELECT uc."deviceId"
           FROM user_device_connections uc
           INNER JOIN user_devices d ON d.id = uc."deviceId"
           WHERE d."userId" = $1 AND d.kind = $2 AND d."revokedAt" IS NULL
             AND uc."heartbeatAt" > clock_timestamp() - make_interval(secs => $3)
           ORDER BY d."createdAt" ASC, uc."deviceId" ASC
           LIMIT 1"#,
    )
    .bind(user_id)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .bind(STALE_AFTER_MS as f64 / 1000.0)
    .fetch_optional(pool)
    .await?;
    Ok(bound)
}

/// P4/P11 listing: computers newest first with connected and bound
/// flags, plus phones oldest first.
pub async fn list_devices(pool: &PgPool, user_id: &str) -> Result<UserDeviceList> {
    let rows = sqlx::query(
        r#"SELECT d.id, d.name, d.platform,
                  EXISTS (SELECT 1 FROM user_device_connections uc
                          WHERE uc."deviceId" = d.id
                            AND uc."heartbeatAt" > clock_timestamp() - make_interval(secs => $2)) AS connected
           FROM user_devices d
           WHERE d."userId" = $1 AND d."revokedAt" IS NULL AND d.kind = $3
           ORDER BY d."createdAt" DESC"#,
    )
    .bind(user_id)
    .bind(STALE_AFTER_MS as f64 / 1000.0)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_all(pool)
    .await?;
    let bound = bound_connection(pool, user_id).await?;
    let devices = rows
        .iter()
        .map(|row| {
            let id: String = row.try_get("id")?;
            let bound_flag = bound.as_deref() == Some(id.as_str());
            Ok(UserDeviceSummary {
                device_id: id,
                name: row.try_get("name")?,
                platform: Some(row.try_get::<String, _>("platform")?),
                connected: row.try_get("connected")?,
                bound: Some(bound_flag),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let phone_rows = sqlx::query(
        r#"SELECT id, name FROM user_devices
           WHERE "userId" = $1 AND "revokedAt" IS NULL AND kind = $2
           ORDER BY "createdAt" ASC"#,
    )
    .bind(user_id)
    .bind(PAIRED_DEVICE_KIND_MOBILE)
    .fetch_all(pool)
    .await?;
    let phones = phone_rows
        .iter()
        .map(|row| {
            Ok(UserPhoneSummary {
                device_id: row.try_get("id")?,
                name: row.try_get("name")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(UserDeviceList { devices, phones })
}

/// A computer authenticated by bearer credential (D5).
#[derive(Clone, Debug)]
pub struct AuthenticatedDevice {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub platform: String,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `Authorization: Bearer <64 lowercase hex>` exactly (D5).
fn bearer_token(header: Option<&str>) -> Option<&str> {
    let token = header?.strip_prefix("Bearer ")?;
    if token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(token)
    } else {
        None
    }
}

/// D5: authenticate a computer by its bearer credential. A revoked
/// device, or one whose sign-in ended (E4), is no credential.
pub async fn authenticate(
    pool: &PgPool,
    caller: &Caller,
    authorization: Option<&str>,
) -> Result<Option<AuthenticatedDevice>> {
    let Some(token) = bearer_token(authorization) else {
        return Ok(None);
    };
    let presented_hash = hash_device_token(token);
    let row = sqlx::query(
        r#"SELECT id, "userId", name, platform, kind, "revokedAt", "sessionId", "tokenHash"
           FROM user_devices WHERE "tokenHash" = $1"#,
    )
    .bind(&presented_hash)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_hash: String = row.try_get("tokenHash")?;
    if !constant_time_eq(stored_hash.as_bytes(), presented_hash.as_bytes()) {
        return Ok(None);
    }
    let kind: String = row.try_get("kind")?;
    if kind != PAIRED_DEVICE_KIND_COMPUTER {
        return Ok(None);
    }
    if row
        .try_get::<Option<NaiveDateTime>, _>("revokedAt")?
        .is_some()
    {
        return Ok(None);
    }
    let device = AuthenticatedDevice {
        id: row.try_get("id")?,
        user_id: row.try_get("userId")?,
        name: row.try_get("name")?,
        platform: row.try_get("platform")?,
    };
    let release = ReleaseDevice {
        id: device.id.clone(),
        session_id: row.try_get("sessionId")?,
        kind,
    };
    let revoked = revoke_signed_out(
        pool,
        caller,
        &device.user_id,
        std::slice::from_ref(&release),
    )
    .await?;
    if !revoked.is_empty() {
        return Ok(None);
    }
    Ok(Some(device))
}

/// Whether the device's sign-in still lives (E4): its own session,
/// or any session when it has none recorded — database clock.
async fn session_live(
    conn: &mut PgConnection,
    user_id: &str,
    session_id: Option<&str>,
) -> Result<bool> {
    match session_id {
        Some(id) => {
            let live: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM "session"
                                WHERE id = $1 AND "userId" = $2 AND "expiresAt" > clock_timestamp())"#,
            )
            .bind(id)
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
            Ok(live)
        }
        None => {
            let live: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM "session"
                                WHERE "userId" = $1 AND "expiresAt" > clock_timestamp())"#,
            )
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
            Ok(live)
        }
    }
}

/// E4: revoke the given devices whose sign-in has ended; events in
/// the same transaction. Returns the revoked device ids.
pub async fn revoke_signed_out(
    pool: &PgPool,
    caller: &Caller,
    user_id: &str,
    devices: &[ReleaseDevice],
) -> Result<Vec<String>> {
    if devices.is_empty() {
        return Ok(Vec::new());
    }
    let mut tx = begin(
        pool,
        "release a signed-out user's devices",
        Isolation::ReadCommitted,
    )
    .await?;
    // One live-session read per distinct recorded session.
    let mut live_by_session: std::collections::HashMap<Option<String>, bool> =
        std::collections::HashMap::new();
    for device in devices {
        let key = device.session_id.clone();
        match live_by_session.entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => {}
            std::collections::hash_map::Entry::Vacant(slot) => {
                let live = session_live(&mut tx, user_id, key.as_deref()).await?;
                slot.insert(live);
            }
        }
    }
    let mut revoked = Vec::new();
    for device in devices {
        if live_by_session[&device.session_id] {
            continue;
        }
        let updated = sqlx::query(
            r#"UPDATE user_devices SET "revokedAt" = clock_timestamp(), "revokedBy" = 'session'
               WHERE id = $1 AND "sessionId" IS NOT DISTINCT FROM $2 AND "revokedAt" IS NULL"#,
        )
        .bind(&device.id)
        .bind(&device.session_id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 1 {
            let mut metadata = Map::new();
            metadata.insert("deviceId".into(), Value::String(device.id.clone()));
            metadata.insert("by".into(), Value::String("session".into()));
            record(&mut tx, caller, "device.revoked", user_id, metadata).await?;
            revoked.push(device.id.clone());
        }
    }
    tx.commit().await?;
    Ok(revoked)
}

/// The user's live devices, for the release paths (P4).
pub async fn live_devices(pool: &PgPool, user_id: &str) -> Result<Vec<ReleaseDevice>> {
    let rows = sqlx::query(
        r#"SELECT id, "sessionId", kind FROM user_devices
           WHERE "userId" = $1 AND "revokedAt" IS NULL"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ReleaseDevice {
                id: row.try_get("id")?,
                session_id: row.try_get("sessionId")?,
                kind: row.try_get("kind")?,
            })
        })
        .collect()
}

/// R3, in the caller's transaction: the conditional revoke plus
/// its event. The session condition is three-way: no condition,
/// `sessionId IS NULL` (untied devices), or a recorded sign-in.
pub async fn revoke_on(
    conn: &mut PgConnection,
    caller: &Caller,
    device_id: &str,
    user_id: &str,
    by: RevokeBy,
    session_id: Option<Option<&str>>,
) -> Result<bool> {
    let updated = match session_id {
        Some(Some(session)) => {
            sqlx::query(
                r#"UPDATE user_devices SET "revokedAt" = clock_timestamp(), "revokedBy" = $4
                   WHERE id = $1 AND "userId" = $2 AND "sessionId" = $3 AND "revokedAt" IS NULL"#,
            )
            .bind(device_id)
            .bind(user_id)
            .bind(session)
            .bind(by.wire())
            .execute(&mut *conn)
            .await?
        }
        Some(None) => {
            sqlx::query(
                r#"UPDATE user_devices SET "revokedAt" = clock_timestamp(), "revokedBy" = $3
                   WHERE id = $1 AND "userId" = $2 AND "sessionId" IS NULL AND "revokedAt" IS NULL"#,
            )
            .bind(device_id)
            .bind(user_id)
            .bind(by.wire())
            .execute(&mut *conn)
            .await?
        }
        None => {
            sqlx::query(
                r#"UPDATE user_devices SET "revokedAt" = clock_timestamp(), "revokedBy" = $3
                   WHERE id = $1 AND "userId" = $2 AND "revokedAt" IS NULL"#,
            )
            .bind(device_id)
            .bind(user_id)
            .bind(by.wire())
            .execute(&mut *conn)
            .await?
        }
    };
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    let mut metadata = Map::new();
    metadata.insert("deviceId".into(), Value::String(device_id.to_string()));
    metadata.insert("by".into(), Value::String(by.wire().to_string()));
    record(conn, caller, "device.revoked", user_id, metadata).await?;
    Ok(true)
}

/// R3 as its own transaction (the route and hook paths).
pub async fn revoke(
    pool: &PgPool,
    caller: &Caller,
    device_id: &str,
    user_id: &str,
    by: RevokeBy,
    session_id: Option<Option<&str>>,
) -> Result<bool> {
    let mut tx = begin(pool, "revoke a user device", Isolation::ReadCommitted).await?;
    let revoked = revoke_on(&mut tx, caller, device_id, user_id, by, session_id).await?;
    tx.commit().await?;
    Ok(revoked)
}

/// T1: tie an untied computer to the sign-in, or revoke it by that
/// sign-in when the sign-in has since ended. One transaction.
pub async fn tie_session(
    pool: &PgPool,
    caller: &Caller,
    device_id: &str,
    user_id: &str,
    session_id: &str,
) -> Result<TieOutcome> {
    let mut tx = begin(
        pool,
        "tie a user device to its sign-in",
        Isolation::ReadCommitted,
    )
    .await?;
    let updated = sqlx::query(
        r#"UPDATE user_devices SET "sessionId" = $4
           WHERE id = $1 AND "userId" = $2 AND "revokedAt" IS NULL
             AND "sessionId" IS NULL AND kind = $3"#,
    )
    .bind(device_id)
    .bind(user_id)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(TieOutcome::NotTied);
    }
    let live: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "session"
                        WHERE id = $1 AND "expiresAt" > clock_timestamp())"#,
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        revoke_on(
            &mut tx,
            caller,
            device_id,
            user_id,
            RevokeBy::Session,
            Some(Some(session_id)),
        )
        .await?;
        tx.commit().await?;
        return Ok(TieOutcome::SessionGone);
    }
    let mut metadata = Map::new();
    metadata.insert("deviceId".into(), Value::String(device_id.to_string()));
    record(&mut tx, caller, "device.tied", user_id, metadata).await?;
    tx.commit().await?;
    Ok(TieOutcome::Tied)
}

/// Spaces whose bots route through this device (R3's signal
/// targets): bots of the user whose browserEgress names the device.
pub async fn browser_routing_spaces(
    pool: &PgPool,
    user_id: &str,
    device_id: &str,
) -> Result<Vec<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT "spaceId" FROM bots
           WHERE "userId" = $1 AND "browserEgress" @> jsonb_build_object('deviceId', $2::text)"#,
    )
    .bind(user_id)
    .bind(device_id)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// E1 collection, in the caller's transaction under the device
/// lock: devices tied to an ended sign-in, plus untied ones when
/// no sign-in is left (the ended rows still present in this
/// transaction do not count as living).
pub async fn sessions_ended_on(
    conn: &mut PgConnection,
    user_id: &str,
    ended_ids: &[String],
) -> Result<Vec<ReleaseDevice>> {
    lock_owner(conn, user_id).await?;
    let signed_in: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM "session"
                        WHERE "userId" = $1 AND "expiresAt" > clock_timestamp()
                          AND NOT (id = ANY($2::text[])))"#,
    )
    .bind(user_id)
    .bind(ended_ids)
    .fetch_one(&mut *conn)
    .await?;
    let rows = sqlx::query(
        r#"SELECT id, "sessionId", kind FROM user_devices
           WHERE "userId" = $1 AND "revokedAt" IS NULL
             AND ("sessionId" = ANY($2::text[]) OR ($3 = false AND "sessionId" IS NULL))"#,
    )
    .bind(user_id)
    .bind(ended_ids)
    .bind(signed_in)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ReleaseDevice {
                id: row.try_get("id")?,
                session_id: row.try_get("sessionId")?,
                kind: row.try_get("kind")?,
            })
        })
        .collect()
}

/// E2, in the caller's transaction under the device lock: move the
/// devices tied to the replaced sign-in onto the new one.
pub async fn session_replaced_on(
    conn: &mut PgConnection,
    user_id: &str,
    old_id: &str,
    new_id: &str,
) -> Result<()> {
    lock_owner(conn, user_id).await?;
    sqlx::query(
        r#"UPDATE user_devices SET "sessionId" = $3
           WHERE "userId" = $1 AND "sessionId" = $2 AND "revokedAt" IS NULL"#,
    )
    .bind(user_id)
    .bind(old_id)
    .bind(new_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// E5: revoke every live device of the user (account deletion).
/// One device's failure does not stop the others; returns the
/// revoked ids and the failures.
pub async fn revoke_all(
    pool: &PgPool,
    caller: &Caller,
    user_id: &str,
) -> (Vec<String>, Vec<String>) {
    let devices = match live_devices(pool, user_id).await {
        Ok(devices) => devices,
        Err(error) => return (Vec::new(), vec![error.to_string()]),
    };
    let mut revoked = Vec::new();
    let mut failures = Vec::new();
    for device in &devices {
        match revoke(pool, caller, &device.id, user_id, RevokeBy::Session, None).await {
            Ok(true) => revoked.push(device.id.clone()),
            Ok(false) => {}
            Err(error) => failures.push(error.to_string()),
        }
    }
    (revoked, failures)
}
