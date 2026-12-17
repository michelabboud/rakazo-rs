//! Browser egress consent records (ACC-15): the paired
//! computer's per-bot approval and its fences, saved, withdrawn
//! and cleared under the same locks and compare-and-swap as TS,
//! plus the run-permission read the tunnel relay authorizes
//! with and the run-route preparation (`route_for_run`).
//! TS sources: apps/api/src/auth/user-devices.ts (C1-C8),
//! apps/api/src/devices/app-user-devices.ts (authorize),
//! packages/adapters/src/computers/browser-egress-run.ts.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::paired_computer::PairedComputers;
use rakazo_adapters::paired_computer::egress_ticket::{
    BrowserEgressRoute, BrowserEgressTicket, Tickets,
};
use rakazo_contracts::browser_egress::{
    ActivationInput, approval_covers_host, approval_of, consent_revision, same_activation,
};
use rakazo_contracts::computers::{BrowserEgressApproval, BrowserEgressConsentProof};
use rakazo_contracts::devices::PAIRED_DEVICE_KIND_COMPUTER;

use crate::error::DbError;
use crate::system_tx::{Isolation, begin};

pub type Result<T> = std::result::Result<T, DbError>;

/// `ONLINE_PREPARE_TIMEOUT_MS` (T1).
const PREPARE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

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
        bytes[15]
    )
}

fn stored_value(row: &sqlx::postgres::PgRow, column: &str) -> Result<Option<Value>> {
    Ok(row.try_get::<Option<Value>, _>(column)?)
}

/// One bot under the consent scope (C1/C2 pre-reads).
pub struct ConsentBot {
    pub name: String,
    pub stored: Option<Value>,
}

/// The scope read behind the consent routes.
pub async fn consent_view(
    pool: &PgPool,
    user_id: &str,
    bot_id: &str,
) -> Result<Option<ConsentBot>> {
    let row = sqlx::query(
        r#"SELECT b.name AS name, b."browserEgress" AS stored FROM bots b
           WHERE b.id = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM computers c WHERE c.id = b."computerId"
                         AND c."userId" = $2 AND c.scope = 'dedicated')
             AND NOT EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."spaceId" = b."spaceId" AND sm."userId" <> $2)"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(ConsentBot {
            name: row.try_get("name")?,
            stored: stored_value(&row, "stored")?,
        })),
        None => Ok(None),
    }
}

/// What a save attempt decided (C6).
pub enum SaveOutcome {
    /// Stored (or already stored): the space whose change to signal.
    Saved(String),
    /// The revision moved under us (or a replay lost its race).
    Changed,
    /// The bot is not in scope any more.
    NotFound,
    /// The pairing is gone, or the caller went away.
    Unconfirmed,
}

async fn read_scoped_bot(
    tx: &mut sqlx::PgConnection,
    bot_id: &str,
    user_id: &str,
) -> Result<Option<(String, Option<Value>)>> {
    let row = sqlx::query(
        r#"SELECT b."spaceId" AS space, b."browserEgress" AS stored FROM bots b
           WHERE b.id = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM computers c WHERE c.id = b."computerId"
                         AND c."userId" = $2 AND c.scope = 'dedicated')
             AND NOT EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."spaceId" = b."spaceId" AND sm."userId" <> $2)"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    match row {
        Some(row) => Ok(Some((
            row.try_get::<String, _>("space")?,
            stored_value(&row, "stored")?,
        ))),
        None => Ok(None),
    }
}

/// C6: one transaction — share-lock the pairing, re-read the bot,
/// CAS-write the approval. `replay` is the pre-read already-saved
/// verdict; `aborted` is the request's gone-away check.
pub async fn save_consent(
    pool: &PgPool,
    device_id: &str,
    user_id: &str,
    bot_id: &str,
    activation: &ActivationInput,
    replay: bool,
    aborted: &(dyn Fn() -> bool + Sync),
) -> Result<SaveOutcome> {
    let mut tx = begin(
        pool,
        "save a browser egress approval",
        Isolation::ReadCommitted,
    )
    .await?;
    let pairing = sqlx::query_scalar::<_, String>(
        r#"SELECT id FROM user_devices
           WHERE id = $1 AND "userId" = $2 AND kind = $3 AND "revokedAt" IS NULL
           FOR SHARE"#,
    )
    .bind(device_id)
    .bind(user_id)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_optional(&mut *tx)
    .await?;
    if pairing.is_none() {
        return Ok(SaveOutcome::Unconfirmed);
    }
    let Some((space_id, stored)) = read_scoped_bot(&mut tx, bot_id, user_id).await? else {
        return Ok(SaveOutcome::NotFound);
    };
    let already = stored
        .as_ref()
        .and_then(approval_of)
        .is_some_and(|approval| same_activation(&approval, device_id, activation));
    if already {
        tx.commit().await?;
        return Ok(SaveOutcome::Saved(space_id));
    }
    let current_revision = stored.as_ref().map(consent_revision).unwrap_or_default();
    if replay || current_revision != activation.expected_revision {
        return Ok(SaveOutcome::Changed);
    }
    if aborted() {
        return Ok(SaveOutcome::Unconfirmed);
    }
    let approval = BrowserEgressApproval {
        settings: rakazo_contracts::computers::BrowserEgressSettings {
            device_id: rakazo_contracts::ids::Id::new(device_id)
                .map_err(|_| DbError::Message("device id".to_string()))?,
            hosts: activation.hosts.clone(),
        },
        revision: new_uuid(),
        consent: activation.consent(),
    };
    let new_value =
        serde_json::to_value(&approval).map_err(|error| DbError::Message(error.to_string()))?;
    let current_json = stored.clone();
    let updated = sqlx::query(
        r#"UPDATE bots b SET "browserEgress" = $3::jsonb
           FROM computers c
           WHERE b.id = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM computers c WHERE c.id = b."computerId"
                         AND c."userId" = $2 AND c.scope = 'dedicated')
             AND NOT EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."spaceId" = b."spaceId" AND sm."userId" <> $2)
             AND c.id = b."computerId" AND c."userId" = $2 AND c.scope = 'dedicated'
             AND b."browserEgress" IS NOT DISTINCT FROM $4::jsonb"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .bind(&new_value)
    .bind(current_json.as_ref())
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() > 0 {
        tx.commit().await?;
        return Ok(SaveOutcome::Saved(space_id));
    }
    let concurrent = read_scoped_bot(&mut tx, bot_id, user_id).await?;
    let outcome = match concurrent {
        Some((space_id, stored_now))
            if stored_now
                .as_ref()
                .and_then(approval_of)
                .is_some_and(|a| same_activation(&a, device_id, activation)) =>
        {
            SaveOutcome::Saved(space_id)
        }
        _ => SaveOutcome::Changed,
    };
    tx.commit().await?;
    Ok(outcome)
}

/// What a withdrawal decided (C8).
pub enum WithdrawOutcome {
    /// A fence was written into this space's bot.
    Written(String),
    /// Nothing matched; nothing written.
    Noop,
    /// No such bot for this person.
    Missing,
}

/// C8: fence future saves — bare revision when this exact
/// approval is withdrawn or none exists, else the approval with
/// a new `activationRevision`. Never signals on its own.
pub async fn withdraw_consent(
    pool: &PgPool,
    device_id: &str,
    user_id: &str,
    bot_id: &str,
    consent: &BrowserEgressConsentProof,
) -> Result<WithdrawOutcome> {
    let mut tx = begin(
        pool,
        "withdraw a browser approval",
        Isolation::ReadCommitted,
    )
    .await?;
    let row = sqlx::query(
        r#"SELECT "spaceId", "browserEgress" FROM bots
           WHERE id = $1 AND "userId" = $2 FOR UPDATE"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(WithdrawOutcome::Missing);
    };
    let space_id: String = row.try_get("spaceId")?;
    let stored = stored_value(&row, "browserEgress")?;
    let approval = stored.as_ref().and_then(approval_of);
    let withdrawn = approval.as_ref().is_some_and(|approval| {
        approval.settings.device_id.as_str() == device_id
            && approval.consent.expected_revision == consent.expected_revision
            && approval.consent.nonce == consent.nonce
    });
    let current_revision = stored.as_ref().map(consent_revision).unwrap_or_default();
    if !withdrawn && current_revision != consent.expected_revision {
        return Ok(WithdrawOutcome::Noop);
    }
    let new_value = match (&approval, withdrawn) {
        (Some(approval), false) => {
            let mut value = serde_json::to_value(approval)
                .map_err(|error| DbError::Message(error.to_string()))?;
            value["activationRevision"] = json!(new_uuid());
            value
        }
        _ => json!({ "revision": new_uuid() }),
    };
    sqlx::query(r#"UPDATE bots SET "browserEgress" = $3::jsonb WHERE id = $1 AND "userId" = $2"#)
        .bind(bot_id)
        .bind(user_id)
        .bind(&new_value)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(WithdrawOutcome::Written(space_id))
}

/// Whether a device id names this person's still-paired
/// computer (the device scope behind P1/C1).
pub async fn paired_computer_exists(pool: &PgPool, device_id: &str, user_id: &str) -> Result<bool> {
    let found = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (SELECT 1 FROM user_devices
                         WHERE id = $1 AND "userId" = $2 AND kind = $3
                           AND "revokedAt" IS NULL)"#,
    )
    .bind(device_id)
    .bind(user_id)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_one(pool)
    .await?;
    Ok(found)
}

/// P2's clear: a fresh bare revision row. Returns rows changed.
pub async fn clear_for_bot(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<u64> {
    let updated = sqlx::query(
        r#"UPDATE bots SET "browserEgress" = $4::jsonb
           WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .bind(user_id)
    .bind(json!({ "revision": new_uuid() }))
    .execute(pool)
    .await?;
    Ok(updated.rows_affected())
}

/// A bot as an actor sees it (P1/P2 `getBot`).
pub struct ActorBot {
    pub user_id: String,
    pub space_id: String,
    pub stored: Option<Value>,
    pub archived: bool,
}

/// The bot of the actor's space, when the actor is a member.
pub async fn bot_for_actor(
    pool: &PgPool,
    actor_space: &str,
    actor_user: &str,
    bot_id: &str,
) -> Result<Option<ActorBot>> {
    let row = sqlx::query(
        r#"SELECT b."userId" AS owner, b."spaceId" AS space, b."browserEgress" AS stored,
                  b."archivedAt" IS NOT NULL AS archived
           FROM bots b
           WHERE b.id = $1 AND b."spaceId" = $2
             AND EXISTS (SELECT 1 FROM space_members sm
                         WHERE sm."spaceId" = b."spaceId" AND sm."userId" = $3)"#,
    )
    .bind(bot_id)
    .bind(actor_space)
    .bind(actor_user)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(ActorBot {
            user_id: row.try_get("owner")?,
            space_id: row.try_get("space")?,
            stored: stored_value(&row, "stored")?,
            archived: row.try_get("archived")?,
        })),
        None => Ok(None),
    }
}

/// L3's run permission: the lease deadline (epoch ms) when the
/// grant matches a running leased run of this bot on this
/// space, routed to this device, over a still-paired computer,
/// with approval covering the host. All freshness compares run
/// on the database clock.
pub async fn run_permission(
    pool: &PgPool,
    grant: &BrowserEgressTicket,
    host: &str,
) -> Result<Option<i64>> {
    let row = sqlx::query(
        r#"SELECT (EXTRACT(EPOCH FROM r."leaseExpiresAt") * 1000)::bigint AS lease_ms,
                  b."browserEgress" AS stored
           FROM runs r
           JOIN bots b ON b.id = r."botId"
           JOIN computers c ON c.id = b."computerId"
           WHERE r.id = $1 AND r."botId" = $2 AND r."userId" = $3 AND r."spaceId" = $4
             AND r.trigger = ANY($5)
             AND r.status = 'running'
             AND r."leaseFence" = $6
             AND r."leaseExpiresAt" > clock_timestamp()
             AND r."browserEgressRoute" = 'desktop'
             AND r."browserEgressDeviceId" = $7
             AND b."archivedAt" IS NULL
             AND c."userId" = $3 AND c.scope = 'dedicated'
             AND NOT EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."spaceId" = b."spaceId" AND sm."userId" <> $3)
             AND EXISTS (SELECT 1 FROM user_devices d
                         WHERE d.id = $7 AND d."userId" = $3 AND d.kind = $8
                           AND d."revokedAt" IS NULL)"#,
    )
    .bind(&grant.run_id)
    .bind(&grant.bot_id)
    .bind(&grant.user_id)
    .bind(&grant.space_id)
    .bind([
        "chat_turn",
        "task_attempt",
        "routine_run",
        "follow_up",
        "board_card_run",
    ])
    .bind(grant.fence)
    .bind(&grant.device_id)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored = stored_value(&row, "stored")?;
    let Some(approval) = stored.as_ref().and_then(approval_of) else {
        return Ok(None);
    };
    if !approval_covers_host(&approval, &grant.device_id, &grant.revision, host) {
        return Ok(None);
    }
    Ok(Some(row.try_get("lease_ms")?))
}

/// T1 eligibility: the bot is in consent scope, and a follow-up
/// run's own source message is the person's.
async fn route_setting(
    pool: &PgPool,
    user_id: &str,
    bot_id: &str,
    run_id: &str,
    follow_up: bool,
) -> Result<Option<Value>> {
    if follow_up {
        let sourced = sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM runs r
                              JOIN messages m ON m.id = r."sourceMessageId"
                              WHERE r.id = $1 AND m.role = 'user'
                                AND m."authorUserId" = $2)"#,
        )
        .bind(run_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
        if !sourced {
            return Ok(None);
        }
    }
    let row = sqlx::query(
        r#"SELECT b."browserEgress" AS stored FROM bots b
           WHERE b.id = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM computers c WHERE c.id = b."computerId"
                         AND c."userId" = $2 AND c.scope = 'dedicated')
             AND NOT EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."spaceId" = b."spaceId" AND sm."userId" <> $2)"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(stored_value(&row, "stored")?),
        None => Ok(None),
    }
}

/// One run asking for a browser route (T1's `run`).
pub struct RouteRun {
    pub id: String,
    pub bot_id: String,
    pub user_id: String,
    pub space_id: String,
    pub fence: i64,
    pub follow_up: bool,
}

enum Preflight {
    Route(BrowserEgressRoute),
    Ineligible,
}

/// T1: prepares the route for one run — eligibility, the
/// computer still connected, its approval confirmed (three
/// seconds inside a two-second preparation), then a signed
/// browser ticket. Any failure is the one warning and no route.
pub async fn route_for_run(
    pool: &PgPool,
    computers: &PairedComputers,
    web_origin: &str,
    forward_secret_hex: &str,
    run: &RouteRun,
) -> Option<BrowserEgressRoute> {
    let origin = match rakazo_adapters::paired_computer::forward::validate_forward_origin(Some(
        web_origin,
    )) {
        Ok(Some(origin)) if origin.starts_with("https://") => origin,
        _ => return None,
    };
    let relay = format!(
        "wss://{}{}",
        origin.strip_prefix("https://").unwrap_or(&origin),
        rakazo_contracts::devices::BROWSER_EGRESS_BROWSER_PATH
    );
    let prepare = async {
        let stored = route_setting(pool, &run.user_id, &run.bot_id, &run.id, run.follow_up)
            .await
            .map_err(|error| error.to_string())?;
        let Some(stored) = stored else {
            return Ok::<Preflight, String>(Preflight::Ineligible);
        };
        let Some(approval) = approval_of(&stored) else {
            return Ok::<Preflight, String>(Preflight::Ineligible);
        };
        let device_id = approval.settings.device_id.as_str().to_string();
        let connected = computers.connected(&run.user_id, Some(&device_id)).await?;
        if connected.is_none() {
            return Ok::<Preflight, String>(Preflight::Ineligible);
        }
        if !computers
            .desktop_has_browser_approval(
                &run.user_id,
                &run.bot_id,
                &device_id,
                &approval.settings.hosts,
                &approval.consent,
            )
            .await
        {
            return Ok::<Preflight, String>(Preflight::Ineligible);
        }
        let ticket = Tickets::new(forward_secret_hex).browser(&BrowserEgressTicket {
            device_id: device_id.clone(),
            hosts: approval.settings.hosts.clone(),
            revision: approval.revision.clone(),
            consent: approval.consent.clone(),
            user_id: run.user_id.clone(),
            space_id: run.space_id.clone(),
            bot_id: run.bot_id.clone(),
            run_id: run.id.clone(),
            fence: run.fence,
        });
        Ok(Preflight::Route(BrowserEgressRoute {
            relay,
            hosts: approval.settings.hosts.clone(),
            ticket,
        }))
    };
    match tokio::time::timeout(PREPARE_TIMEOUT, prepare).await {
        Ok(Ok(Preflight::Route(route))) => Some(route),
        Ok(Ok(Preflight::Ineligible)) => None,
        Ok(Err(error)) => {
            tracing::warn!(%error, stage = "desktop approval", "browser_routing.preflight_failed");
            None
        }
        Err(_) => {
            tracing::warn!(
                stage = "desktop approval",
                "browser_routing.preflight_failed"
            );
            None
        }
    }
}
