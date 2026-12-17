//! Computer size choices (BIL-10, C2–C8): what each
//! plan allows, the account/space settings a person
//! sees, and saving them. TS roots:
//! `packages/db/src/billing/sandbox-allowance.ts`
//! (`allowedComputerSizes`, `effectiveComputerSize`,
//! `chosenComputerSize`, `planComputerStart`) and
//! `apps/api/src/billing/computer-usage.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_contracts::billing::{
    computer_size_text, computer_sizes_up_to, parse_computer_size, byok_tier_terms,
};
use rakazo_contracts::computers::ComputerSize;

use super::access::active_free_tier;
use super::allowance::{PlanInputs, byok_tier_of, plan_inputs};
use super::AccountError;

/// The kinds whose computers can be sized (TS
/// `sandboxKindsWhere(sizedUsage)`).
pub fn sized_kinds() -> Vec<String> {
    rakazo_adapters::computer_providers::computer_providers()
        .into_iter()
        .filter(|definition| definition.capabilities.sized_usage == Some(true))
        .map(|definition| definition.kind.to_owned())
        .collect()
}

/// C2: the sizes an organization's plan lets its
/// computers run at, smallest first.
pub(crate) fn allowed_computer_sizes(inputs: &PlanInputs, now: DateTime<Utc>) -> Vec<ComputerSize> {
    let tier = active_free_tier(
        inputs.mode.as_deref(),
        &inputs.free_tiers,
        inputs.status.as_deref(),
        now,
    )
    .map(|(held, _)| held)
    .or_else(|| {
        byok_tier_of(
            inputs.mode.as_deref(),
            inputs.status.as_deref(),
            inputs.byok_tier_text.as_deref(),
            inputs.byok_price_cents,
        )
    });
    let max = tier
        .and_then(|held| parse_computer_size(&byok_tier_terms(held).computer_size))
        .unwrap_or(ComputerSize::Standard);
    computer_sizes_up_to(max)
}

/// C2: the sizes one organization's plan allows.
pub async fn allowed_sizes_for_organization(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<ComputerSize>, AccountError> {
    let inputs = plan_inputs(pool, organization_id).await?;
    Ok(allowed_computer_sizes(&inputs, now))
}

/// C2: a stored size the plan no longer allows runs at
/// the largest size it does allow; unknown stored text
/// reads as Standard first.
pub fn effective_computer_size(stored: &str, allowed: &[ComputerSize]) -> ComputerSize {
    let size = parse_computer_size(stored).unwrap_or(ComputerSize::Standard);
    if allowed.contains(&size) {
        size
    } else {
        allowed.last().copied().unwrap_or(ComputerSize::Standard)
    }
}

/// C3: the size a computer is set to, before plan
/// limits: its own when not Standard, else its Space's,
/// else its owner's.
pub fn chosen_computer_size(
    computer_size: &str,
    space_size: Option<&str>,
    owner_size: Option<&str>,
) -> String {
    if computer_size != "standard" {
        return computer_size.to_owned();
    }
    space_size
        .or(owner_size)
        .unwrap_or("standard")
        .to_owned()
}

/// The largest size one of these computers kept for
/// itself (anything but Standard), which still wins
/// where it applies (C6).
fn largest_kept(sizes: &[String]) -> Option<ComputerSize> {
    [ComputerSize::Xlarge, ComputerSize::Large, ComputerSize::Standard]
        .into_iter()
        .find(|size| {
            *size != ComputerSize::Standard
                && sizes.iter().any(|held| held == computer_size_text(*size))
        })
}

/// A saved account or Space size as shown (C6): a kept
/// size reads as unchosen (`savedSize: null` side).
pub struct SizeSetting {
    pub saved_size: Option<ComputerSize>,
    pub size: Option<ComputerSize>,
    pub available: Vec<ComputerSize>,
}

fn size_setting(
    saved: Option<ComputerSize>,
    kept: Option<ComputerSize>,
    available: Vec<ComputerSize>,
) -> SizeSetting {
    let shown = kept.or(saved);
    SizeSetting {
        saved_size: if kept.is_some() { None } else { saved },
        size: shown.map(|size| effective_computer_size(computer_size_text(size), &available)),
        available,
    }
}

/// A stored choice; text no longer offered reads as
/// never chosen (C6, with the TS warning log).
fn stored_choice(stored: Option<&str>) -> Option<ComputerSize> {
    let stored = stored?;
    let size = parse_computer_size(stored);
    if size.is_none() {
        tracing::warn!(stored, "unknown saved computer size");
    }
    size
}

struct CoveredComputer {
    size: String,
    organization_id: String,
    space_size: Option<String>,
}

/// The sized computers the person's bots run in Spaces
/// they still belong to (C5).
async fn account_computer_rows(
    conn: &mut PgConnection,
    user_id: &str,
    kinds: &[String],
) -> Result<Vec<CoveredComputer>, AccountError> {
    let rows = sqlx::query(
        r#"SELECT c.size, s."organizationId", s."computerSize" AS "spaceSize"
             FROM computers c
             JOIN spaces s ON s.id = c."spaceId"
             JOIN space_members m ON m."spaceId" = s.id AND m."userId" = $1
            WHERE c."userId" = $1 AND c.kind = ANY($2)"#,
    )
    .bind(user_id)
    .bind(kinds)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(CoveredComputer {
            size: row.try_get("size")?,
            organization_id: row.try_get("organizationId")?,
            space_size: row.try_get("spaceSize")?,
        });
    }
    Ok(out)
}

/// C5/C6: the account's size setting; `None` where the
/// account has no sized computer. The account always
/// shows a size, Standard when none was chosen.
pub async fn read_account_computer_size(
    pool: &PgPool,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<SizeSetting>, AccountError> {
    let user_row = sqlx::query(r#"SELECT "computerSize" FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    let Some(user_row) = user_row else {
        return Ok(None);
    };
    let user_size: Option<String> = user_row.try_get("computerSize")?;
    let kinds = sized_kinds();
    let mut conn = pool.acquire().await?;
    let computers = account_computer_rows(&mut conn, user_id, &kinds).await?;
    drop(conn);
    if computers.is_empty() {
        return Ok(None);
    }
    let mut organization_ids: Vec<String> = Vec::new();
    for computer in &computers {
        if !organization_ids.contains(&computer.organization_id) {
            organization_ids.push(computer.organization_id.clone());
        }
    }
    // Plans allow every size up to their largest, so
    // the longest list holds all the others.
    let mut available = vec![ComputerSize::Standard];
    for organization_id in &organization_ids {
        let inputs = plan_inputs(pool, organization_id).await?;
        let sizes = allowed_computer_sizes(&inputs, now);
        if sizes.len() > available.len() {
            available = sizes;
        }
    }
    let kept_sizes: Vec<String> = computers
        .iter()
        .filter(|computer| computer.space_size.is_none())
        .map(|computer| computer.size.clone())
        .collect();
    let setting = size_setting(stored_choice(user_size.as_deref()), largest_kept(&kept_sizes), available.clone());
    let size = setting
        .size
        .unwrap_or_else(|| effective_computer_size("standard", &available));
    Ok(Some(SizeSetting {
        size: Some(size),
        ..setting
    }))
}

/// C5/C6: one Space's size setting; `None` where the
/// Space is not the organization's or has no sized
/// computer.
pub async fn read_space_computer_size(
    pool: &PgPool,
    organization_id: &str,
    space_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<SizeSetting>, AccountError> {
    let inputs = plan_inputs(pool, organization_id).await?;
    let available = allowed_computer_sizes(&inputs, now);
    let space_row = sqlx::query(
        r#"SELECT "computerSize" FROM spaces WHERE id = $1 AND "organizationId" = $2"#,
    )
    .bind(space_id)
    .bind(organization_id)
    .fetch_optional(pool)
    .await?;
    let Some(space_row) = space_row else {
        return Ok(None);
    };
    let space_size: Option<String> = space_row.try_get("computerSize")?;
    let kinds = sized_kinds();
    let rows = sqlx::query(
        r#"SELECT size FROM computers WHERE "spaceId" = $1 AND kind = ANY($2)"#,
    )
    .bind(space_id)
    .bind(&kinds)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let sizes: Vec<String> = rows
        .iter()
        .map(|row| row.try_get::<String, _>("size"))
        .collect::<Result<_, _>>()?;
    Ok(Some(size_setting(
        stored_choice(space_size.as_deref()),
        largest_kept(&sizes),
        available,
    )))
}

/// C7: save the account's size and reset the covered
/// computers of Spaces without a size to Standard, in
/// one transaction. Returns the organizations concerned.
pub async fn save_account_computer_size(
    pool: &PgPool,
    user_id: &str,
    size: ComputerSize,
    now: DateTime<Utc>,
) -> Result<Vec<String>, AccountError> {
    let current = read_account_computer_size(pool, user_id, now).await?;
    let Some(current) = current else {
        return Err(AccountError::Message("No computer to size".to_owned()));
    };
    if !current.available.contains(&size) {
        return Err(AccountError::Message(
            "Your plan does not include this computer size".to_owned(),
        ));
    }
    let kinds = sized_kinds();
    let mut tx = pool.begin().await?;
    sqlx::query(r#"UPDATE "user" SET "computerSize" = $2 WHERE id = $1"#)
        .bind(user_id)
        .bind(computer_size_text(size))
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"UPDATE computers c SET size = 'standard'
             FROM spaces s
            WHERE c."spaceId" = s.id AND s."computerSize" IS NULL
              AND c."userId" = $1 AND c.kind = ANY($2)
              AND EXISTS (SELECT 1 FROM space_members m
                           WHERE m."spaceId" = s.id AND m."userId" = $1)"#,
    )
    .bind(user_id)
    .bind(&kinds)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut conn = pool.acquire().await?;
    let computers = account_computer_rows(&mut conn, user_id, &kinds).await?;
    let mut organization_ids: Vec<String> = Vec::new();
    for computer in &computers {
        if !organization_ids.contains(&computer.organization_id) {
            organization_ids.push(computer.organization_id.clone());
        }
    }
    Ok(organization_ids)
}

/// C8: save the Space's size (null clears it) and reset
/// its sized computers to Standard, in one transaction.
pub async fn save_space_computer_size(
    pool: &PgPool,
    organization_id: &str,
    space_id: &str,
    size: Option<ComputerSize>,
    now: DateTime<Utc>,
) -> Result<(), AccountError> {
    if let Some(size) = size {
        let inputs = plan_inputs(pool, organization_id).await?;
        if !allowed_computer_sizes(&inputs, now).contains(&size) {
            return Err(AccountError::Message(
                "Your plan does not include this computer size".to_owned(),
            ));
        }
    }
    let kinds = sized_kinds();
    let mut tx = pool.begin().await?;
    let updated = sqlx::query(
        r#"UPDATE spaces SET "computerSize" = $3
            WHERE id = $1 AND "organizationId" = $2"#,
    )
    .bind(space_id)
    .bind(organization_id)
    .bind(size.map(computer_size_text))
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AccountError::Message("Space not found".to_owned()));
    }
    sqlx::query(
        r#"UPDATE computers SET size = 'standard'
            WHERE "spaceId" = $1 AND kind = ANY($2)"#,
    )
    .bind(space_id)
    .bind(&kinds)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
