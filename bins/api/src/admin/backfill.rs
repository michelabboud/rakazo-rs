//! `billing analytics-backfill` and `billing
//! model-credit-requeue` (BIL-20, Y1/Y2): set the
//! billing customer id on each owner's analytics
//! person, and requeue the day-one model-credit
//! email for a signup window. TS sources:
//! `apps/api/src/cli/admin/billing-analytics-backfill.ts`
//! and `.../model-credit-requeue.ts`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::json;

use rakazo_adapters::email::EmailCopyId;
use rakazo_adapters::email::copy::EmailCopy;
use rakazo_adapters::product_events::ProductEvents;
use rakazo_contracts::account::LifecycleEmailKind;
use rakazo_db::PgJobQueue;
use rakazo_db::billing::owners::organization_owner_id;

use crate::lifecycle_mail::LifecycleScheduler;

use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

const PAGE_SIZE: i64 = 200;

/// `billing analytics-backfill [--dry-run]` (Y1):
/// set each billing account's customer id on its
/// owner's analytics person, page by page. Setting
/// the same value again changes nothing, so it can
/// be rerun.
pub async fn run_analytics(ctx: &AdminContext, dry_run: bool) -> Result<AdminOutcome, AdminError> {
    let analytics = ProductEvents::from_env(|name| std::env::var(name).ok());
    if !dry_run && !analytics.is_enabled() {
        return Err(AdminError::Refused(
            "Product analytics is not configured".to_owned(),
        ));
    }
    let mut accounts = 0i64;
    let mut set = 0i64;
    let mut after: Option<String> = None;
    loop {
        let page: Vec<(String, String)> = sqlx::query_as(
            r#"SELECT "organizationId", "customerId" FROM billing_accounts
                WHERE ($1::text IS NULL OR "organizationId" > $1)
                ORDER BY "organizationId" ASC LIMIT $2"#,
        )
        .bind(after.clone())
        .bind(PAGE_SIZE)
        .fetch_all(&ctx.pool)
        .await
        .map_err(|error| ctx.other(&error))?;
        for (organization_id, customer_id) in &page {
            accounts += 1;
            let owner = organization_owner_id(&ctx.pool, organization_id)
                .await
                .map_err(|error| ctx.other(&error))?;
            let Some(owner) = owner else {
                continue;
            };
            set += 1;
            if !dry_run {
                let mut properties = serde_json::Map::new();
                properties.insert("billingCustomerId".to_owned(), json!(customer_id));
                analytics.set_person_properties(&owner, properties);
            }
        }
        if !dry_run {
            analytics.flush().await;
        }
        if (page.len() as i64) < PAGE_SIZE {
            break;
        }
        after = page
            .last()
            .map(|(organization_id, _)| organization_id.clone());
    }
    let without_owner = accounts - set;
    Ok(AdminOutcome {
        result: AdminResult {
            text: format!(
                "{} the billing customer id for {set} of {accounts} billing accounts; {without_owner} have no owner.",
                if dry_run { "Would set" } else { "Set" }
            ),
            json: json!({
                "dryRun": dry_run,
                "accounts": accounts,
                "set": set,
                "withoutOwner": without_owner,
            }),
        },
        then_error: None,
    })
}

/// `billing model-credit-requeue <started-after>
/// [<started-before>] [--dry-run]` (Y2): queue the
/// day-one model credit, due now, for own-key plans
/// that started in the window.
pub async fn run_requeue(
    ctx: &AdminContext,
    started_after: DateTime<Utc>,
    started_before: Option<DateTime<Utc>>,
    dry_run: bool,
) -> Result<AdminOutcome, AdminError> {
    let copy = EmailCopy::from_env();
    if !copy.available(EmailCopyId::ModelCredit) {
        return Err(AdminError::Refused(
            "This deployment has no copy for the model-credit email".to_owned(),
        ));
    }
    let plans: Vec<String> = sqlx::query_scalar(
        r#"SELECT b."organizationId" FROM billing_accounts b
            WHERE b."subscribedAt" >= $1
              AND ($2::timestamptz IS NULL OR b."subscribedAt" < $2)
              AND b."byokPriceCents" IS NOT NULL
              AND b."creditAmountCents" IS NULL
              AND NOT EXISTS (
                  SELECT 1 FROM organization_model_connections mc
                   WHERE mc."organizationId" = b."organizationId")"#,
    )
    .bind(started_after)
    .bind(started_before)
    .fetch_all(&ctx.pool)
    .await
    .map_err(|error| ctx.other(&error))?;

    let scheduler = (!dry_run).then(|| {
        LifecycleScheduler::new(
            vec![LifecycleEmailKind::ModelCredit],
            ctx.pool.clone(),
            PgJobQueue::new(ctx.pool.clone()),
            Arc::new(EmailCopy::from_env()),
            ctx.api_url.clone().unwrap_or_default(),
            std::env::var("AUTH_URL").unwrap_or_default(),
            std::env::var("BETTER_AUTH_SECRET").unwrap_or_default(),
        )
    });
    let due_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let mut queued = 0i64;
    for organization_id in &plans {
        let owner = organization_owner_id(&ctx.pool, organization_id)
            .await
            .map_err(|error| ctx.other(&error))?;
        let Some(owner) = owner else {
            continue;
        };
        queued += 1;
        if let Some(scheduler) = &scheduler {
            scheduler
                .schedule(
                    LifecycleEmailKind::ModelCredit,
                    organization_id,
                    &owner,
                    due_at_ms,
                )
                .await
                .map_err(AdminError::Other)?;
        }
    }
    let total = plans.len() as i64;
    let iso = |instant: DateTime<Utc>| instant.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let window = match started_before {
        Some(before) => format!(
            " started since {} and before {}.",
            iso(started_after),
            iso(before)
        ),
        None => format!(" started since {}.", iso(started_after)),
    };
    Ok(AdminOutcome {
        result: AdminResult {
            text: format!(
                "{} the model credit for {queued} of {total} own-key plans{window}",
                if dry_run { "Would queue" } else { "Queued" }
            ),
            json: json!({ "dryRun": dry_run, "plans": total, "queued": queued }),
        },
        then_error: None,
    })
}
