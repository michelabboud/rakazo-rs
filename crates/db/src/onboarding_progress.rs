//! Getting-started checklist, its credit grant, and the signup
//! survey row (ACC-9 L1-L7, V2).
//! TS sources: apps/api/src/account/onboarding-checklist.ts,
//! packages/db/src/billing/onboarding-reward.ts (the grant — a
//! minimal mirror until BIL-2 lands the ledger: account upsert,
//! exclusive source, balance and lot writes; lot preparation and
//! balance sync are BIL-2's), apps/api/src/routes/onboarding.ts.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use rakazo_contracts::account::{
    OnboardingChecklist, OnboardingChecklistStep, OnboardingChecklistStepId,
};

use crate::error::DbError;
use crate::tenant::{Tenant, TenantError};

#[derive(Debug, thiserror::Error)]
pub enum ProgressError {
    #[error("tenant database operation failed")]
    Tenant(#[from] TenantError),
    #[error("onboarding progress storage failed: {0}")]
    Storage(#[from] DbError),
}

impl From<sqlx::Error> for ProgressError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

pub type Result<T> = std::result::Result<T, ProgressError>;

/// The four steps, in order (L2).
pub const STEP_IDS: [OnboardingChecklistStepId; 4] = [
    OnboardingChecklistStepId::FirstMessage,
    OnboardingChecklistStepId::ConnectApp,
    OnboardingChecklistStepId::CreateRoutine,
    OnboardingChecklistStepId::SecondBot,
];

/// 200 cents a step (L5).
pub const REWARD_CENTS: i64 = 200;

const MICROS_PER_CENT: i64 = 10_000;

fn step_wire(step: OnboardingChecklistStepId) -> &'static str {
    match step {
        OnboardingChecklistStepId::FirstMessage => "first_message",
        OnboardingChecklistStepId::ConnectApp => "connect_app",
        OnboardingChecklistStepId::CreateRoutine => "create_routine",
        OnboardingChecklistStepId::SecondBot => "second_bot",
    }
}

/// TS `onboardingRewardSource`.
pub fn onboarding_reward_source(user_id: &str, step: OnboardingChecklistStepId) -> String {
    format!("grant:onboarding:{user_id}:{}", step_wire(step))
}

/// TS `isOnboardingRewardBillingEligible`: access (trialing or
/// active), and not cancelling.
pub fn billing_eligible(status: Option<&str>, cancel_at_period_end: bool) -> bool {
    matches!(status, Some("trialing" | "active")) && !cancel_at_period_end
}

/// One checklist answer plus the steps this read granted (L6).
#[derive(Clone, Debug)]
pub struct Progress {
    pub checklist: OnboardingChecklist,
    pub granted: Vec<(OnboardingChecklistStepId, i64)>,
}

fn ineligible() -> Progress {
    Progress {
        checklist: OnboardingChecklist {
            eligible: false,
            credits_enabled: false,
            total_reward_cents: 0,
            earned_reward_cents: 0,
            steps: Vec::new(),
        },
        granted: Vec::new(),
    }
}

/// L1-L7: eligibility, step reads, credited carry-over, then grants
/// (each its own transaction, errors logged and stepped over).
pub async fn progress(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    billing_enabled: bool,
) -> Result<Progress> {
    let tenant = Tenant { space_id, user_id };
    let (mut tx, _membership) = tenant.read(pool).await?;
    let account: Option<(bool,)> = sqlx::query_as(
        r#"SELECT clock_timestamp() - "createdAt" <= interval '30 days'
           FROM "user" WHERE id = $1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let space: Option<(bool, Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT "isDefault", "createdByUserId", "organizationId"
           FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let eligible = account.is_some_and(|(in_window,)| in_window)
        && space.as_ref().is_some_and(|(is_default, created_by, _)| {
            *is_default && created_by.as_deref() == Some(user_id)
        });
    if !eligible {
        tx.commit().await?;
        return Ok(ineligible());
    }
    let organization_id = space.and_then(|(_, _, org)| org);
    let first_message: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM messages m
                         JOIN threads t ON t.id = m."threadId"
                         WHERE m.role = 'user' AND m."authorUserId" = $2
                           AND t."spaceId" = $1)"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let connect_app: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM connections
                         WHERE "spaceId" = $1 AND "userId" = $2 AND status = 'connected')"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let create_routine: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM routines WHERE "spaceId" = $1 AND "userId" = $2)"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    let bot_count: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM bots WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(space_id)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    let billing_row: Option<(Option<String>, bool)> = match &organization_id {
        Some(org) => {
            sqlx::query_as(
                r#"SELECT status, "cancelAtPeriodEnd" FROM billing_accounts
                   WHERE "organizationId" = $1"#,
            )
            .bind(org)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => None,
    };
    let credits_enabled = billing_enabled
        && organization_id.is_some()
        && billing_row
            .as_ref()
            .is_some_and(|(status, cancel)| billing_eligible(status.as_deref(), *cancel));
    let sources: Vec<String> = STEP_IDS
        .iter()
        .map(|step| onboarding_reward_source(user_id, *step))
        .collect();
    let credited: std::collections::HashSet<String> = if credits_enabled {
        let rows: Vec<String> =
            sqlx::query_scalar(r#"SELECT source FROM model_credit_entries WHERE source = ANY($1)"#)
                .bind(&sources)
                .fetch_all(&mut *tx)
                .await?;
        rows.into_iter().collect()
    } else {
        std::collections::HashSet::new()
    };
    tx.commit().await?;

    let done = [first_message, connect_app, create_routine, bot_count >= 2];
    let mut completed = [false; 4];
    for (index, step) in STEP_IDS.iter().enumerate() {
        completed[index] =
            done[index] || credited.contains(&onboarding_reward_source(user_id, *step));
    }

    let mut granted = Vec::new();
    if credits_enabled && let Some(organization_id) = &organization_id {
        for (index, step) in STEP_IDS.iter().enumerate() {
            if !completed[index] || credited.contains(&onboarding_reward_source(user_id, *step)) {
                continue;
            }
            match grant_onboarding_reward(pool, organization_id, user_id, *step, REWARD_CENTS).await
            {
                Ok(GrantOutcome::Granted) => granted.push((*step, REWARD_CENTS)),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "grant onboarding checklist reward failed"
                    );
                }
            }
        }
    }

    let steps: Vec<OnboardingChecklistStep> = STEP_IDS
        .iter()
        .enumerate()
        .map(|(index, step)| OnboardingChecklistStep {
            id: *step,
            completed: completed[index],
            reward_cents: if credits_enabled { REWARD_CENTS } else { 0 },
        })
        .collect();
    let total_reward_cents = steps.iter().map(|step| step.reward_cents).sum();
    let earned_reward_cents = steps
        .iter()
        .filter(|step| step.completed)
        .map(|step| step.reward_cents)
        .sum();
    Ok(Progress {
        checklist: OnboardingChecklist {
            eligible: true,
            credits_enabled,
            total_reward_cents,
            earned_reward_cents,
            steps,
        },
        granted,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantOutcome {
    Granted,
    AlreadyGranted,
    Ineligible,
}

/// TS `creditAccount`: the organization's credit wallet row exists.
async fn credit_account(pool: &PgPool, organization_id: &str) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt")
           VALUES ($1, now()) ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(organization_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// TS `grantOnboardingReward` (minimal mirror; BIL-2 owns the lot
/// preparation and balance sync): one exclusive ledger source per
/// user and step, the balance and its lot grow by the reward.
pub async fn grant_onboarding_reward(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    step: OnboardingChecklistStepId,
    reward_cents: i64,
) -> Result<GrantOutcome> {
    if reward_cents <= 0 {
        return Ok(GrantOutcome::Ineligible);
    }
    let source = onboarding_reward_source(user_id, step);
    credit_account(pool, organization_id).await?;
    let attempt = grant_once(pool, organization_id, user_id, &source, reward_cents).await;
    match attempt {
        Ok(outcome) => Ok(outcome),
        Err(ProgressError::Storage(DbError::Sqlx(error)))
            if error
                .as_database_error()
                .is_some_and(|db| db.code().as_deref() == Some("23505")) =>
        {
            Ok(GrantOutcome::AlreadyGranted)
        }
        Err(error) => Err(error),
    }
}

async fn grant_once(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    source: &str,
    reward_cents: i64,
) -> Result<GrantOutcome> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"SELECT "organizationId" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .execute(&mut *tx)
    .await?;
    let exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM model_credit_entries WHERE source = $1)"#,
    )
    .bind(source)
    .fetch_one(&mut *tx)
    .await?;
    if exists {
        tx.commit().await?;
        return Ok(GrantOutcome::AlreadyGranted);
    }
    sqlx::query(
        r#"SELECT "organizationId" FROM billing_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .execute(&mut *tx)
    .await?;
    let billing_row: Option<(Option<String>, bool)> = sqlx::query_as(
        r#"SELECT status, "cancelAtPeriodEnd" FROM billing_accounts
           WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    if !billing_row
        .as_ref()
        .is_some_and(|(status, cancel)| billing_eligible(status.as_deref(), *cancel))
    {
        tx.commit().await?;
        return Ok(GrantOutcome::Ineligible);
    }
    let amount_micros = reward_cents * MICROS_PER_CENT;
    sqlx::query(
        r#"INSERT INTO model_credit_entries (id, source, "organizationId", "userId", "amountMicros")
           VALUES ($1, $1, $2, $3, $4)"#,
    )
    .bind(source)
    .bind(organization_id)
    .bind(user_id)
    .bind(amount_micros)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = now()
           WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .bind(amount_micros)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO model_credit_lots (id, "organizationId", "amountMicros", "availableMicros")
           VALUES ($1, $2, $3, $3)"#,
    )
    .bind(source)
    .bind(organization_id)
    .bind(amount_micros)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(GrantOutcome::Granted)
}

/// The four survey answers as stored (V2).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurveyAnswers {
    pub reason: Option<String>,
    pub use_: Option<String>,
    pub team_size: Option<String>,
    pub source: Option<String>,
}

impl SurveyAnswers {
    pub fn skipped(&self) -> bool {
        self.reason.is_none()
            && self.use_.is_none()
            && self.team_size.is_none()
            && self.source.is_none()
    }
}

/// V2: upsert the answers on the account; a second save replaces
/// all four and keeps the first `createdAt`.
pub async fn save_survey(
    pool: &PgPool,
    user_id: &str,
    answers: &SurveyAnswers,
) -> Result<DateTime<Utc>> {
    let created_at: chrono::NaiveDateTime = sqlx::query_scalar(
        r#"INSERT INTO signup_surveys ("userId", reason, "use", "teamSize", source)
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT ("userId") DO UPDATE SET
             reason = EXCLUDED.reason,
             "use" = EXCLUDED."use",
             "teamSize" = EXCLUDED."teamSize",
             source = EXCLUDED.source
           RETURNING "createdAt""#,
    )
    .bind(user_id)
    .bind(&answers.reason)
    .bind(&answers.use_)
    .bind(&answers.team_size)
    .bind(&answers.source)
    .fetch_one(pool)
    .await?;
    Ok(created_at.and_utc())
}
