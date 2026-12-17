//! BIL-2 acceptance: purchases, dispute holds, expiry,
//! lots, grants, and the invariant that balance, entries,
//! journal, and lots always agree. Cases mirror
//! `model-credits.postgres.test.ts` and
//! `model-credit-grant.postgres.test.ts`.
//!
//! Reserves and settles are BIL-3's surface, so spends
//! here run through the simulators below: they invoke the
//! real BIL-2 lot primitives and entry/balance writes
//! exactly as the TS functions do, minus the BIL-3 parts
//! (usage records, caps, media). When BIL-3 lands, the
//! simulators are replaced by calls to it.
//!
//! Gated like the other `*_postgres.rs` suites: `#[ignore]`d
//! until `TEST_DATABASE_URL` is set; each test migrates a
//! fresh throwaway database and drops it afterwards.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row};

use rakazo_db::billing::{
    CreditAllocation, CreditPurchase, LedgerError, ModelCreditGrant, OnboardingRewardGrant,
    allocate_credit_lots, allocated_micros, begin_purchase_read, claim_first_grant_spend,
    close_credit_account, credit_account, expire_credit_lots, expire_credits,
    give_back_credit_lots, grant_model_credit, grant_onboarding_reward,
    holds_unspent_credit_grant, monthly_credit_usage, prepare_credit_lots, read_allocations,
    reconcile_credit_purchase, sync_credit_purchases, sync_lot_balance,
    unexpired_credit_account,
};
use rakazo_db::system_tx::{self, Isolation};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh migrated throwaway
/// database, dropping it afterwards even on panic.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'credit_ledger_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(8).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

fn day(text: &str) -> DateTime<Utc> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}

fn before_renewal() -> DateTime<Utc> {
    day("2029-12-15")
}
fn renewal() -> DateTime<Utc> {
    day("2030-01-01")
}
fn next_renewal() -> DateTime<Utc> {
    day("2030-02-01")
}

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

async fn seed_org(pool: &PgPool, org: &str, mode: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
    credit_account(pool, org).await.unwrap();
    sqlx::query("UPDATE model_credit_accounts SET mode = $2 WHERE \"organizationId\" = $1")
        .bind(org)
        .bind(mode)
        .execute(pool)
        .await
        .unwrap();
}

async fn balance(pool: &PgPool, org: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn lots_sum(pool: &PgPool, org: &str, clause: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COALESCE(SUM(\"availableMicros\"), 0)::bigint FROM model_credit_lots \
         WHERE \"organizationId\" = $1 AND {clause}"
    )))
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The BIL-2 invariant (header): balance = entry sum =
/// journal sum, lots never negative, lots never hold more
/// than the funded balance.
async fn assert_invariants(pool: &PgPool, org: &str) {
    let bal = balance(pool, org).await;
    let entries_sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(\"amountMicros\"), 0)::bigint FROM model_credit_entries \
         WHERE \"organizationId\" = $1",
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(bal, entries_sum, "balance == entry sum");
    let journal_sum: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(\"amountMicros\"), 0)::bigint FROM billing_audit_events \
         WHERE \"organizationId\" = $1 AND source LIKE 'credit:%'",
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(bal, journal_sum, "balance == journal sum");
    let negative: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM model_credit_lots WHERE "organizationId" = $1
           AND ("availableMicros" < 0 OR "usedMicros" < 0 OR "expiredMicros" < 0)"#,
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(negative, 0, "no negative lot column");
    let available = lots_sum(pool, org, "\"availableMicros\" > 0").await;
    assert!(available <= bal.max(0), "lots {available} <= funded {bal}");
}

fn allocations_json(allocations: &[CreditAllocation]) -> Value {
    Value::Array(
        allocations
            .iter()
            .map(|a| {
                json!({
                    "lotId": a.lot_id,
                    "amountMicros": a.amount_micros.to_string(),
                })
            })
            .collect(),
    )
}

fn ceil_usd(usd: f64) -> i64 {
    (usd * 1_000_000.0).ceil() as i64
}

#[derive(Debug)]
enum SimError {
    Exhausted,
    #[allow(dead_code)]
    Ledger(LedgerError),
}

impl From<sqlx::Error> for SimError {
    fn from(error: sqlx::Error) -> Self {
        SimError::Ledger(error.into())
    }
}

impl From<LedgerError> for SimError {
    fn from(error: LedgerError) -> Self {
        SimError::Ledger(error)
    }
}

/// Test-local reserve (BIL-3's `reserveModelCredits` minus
/// caps/media): debit condition, allocate, pending entry.
async fn reserve_sim_conn(
    conn: &mut PgConnection,
    org: &str,
    usd: f64,
    now: DateTime<Utc>,
) -> Result<String, SimError> {
    let amount = ceil_usd(usd);
    let withheld = prepare_credit_lots(conn, org, now).await?;
    expire_credit_lots(conn, org, now).await?;
    let debited = sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" - $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1 AND "balanceMicros" >= $2 + $3"#,
    )
    .bind(org)
    .bind(amount)
    .bind(withheld)
    .execute(&mut *conn)
    .await?;
    if debited.rows_affected() != 1 {
        return Err(SimError::Exhausted);
    }
    let allocations = allocate_credit_lots(conn, org, amount, Some(now), None).await?;
    let call_id = format!("call-{}-{}", nonce(), amount);
    let funded = allocated_micros(&allocations)?;
    sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, "callId", source, "organizationId", "amountMicros", pending,
              allocations, "fundedMicros", "reconciliationState", "nextReconcileAt", "createdAt")
           VALUES ($1, $1, $2, $3, $4, true, $5, $6, 'pending', $7, $8)"#,
    )
    .bind(&call_id)
    .bind(format!("call:{call_id}"))
    .bind(org)
    .bind(-amount)
    .bind(allocations_json(&allocations))
    .bind(funded)
    .bind((now + chrono::Duration::minutes(5)).naive_utc())
    .bind(now.naive_utc())
    .execute(&mut *conn)
    .await?;
    Ok(call_id)
}

async fn reserve_sim(
    pool: &PgPool,
    org: &str,
    usd: f64,
    now: DateTime<Utc>,
) -> Result<String, SimError> {
    let mut tx = system_tx::begin(pool, "simulated reserve", Isolation::ReadCommitted)
        .await
        .unwrap();
    // The account lock the real reserve takes first.
    sqlx::query(
        r#"SELECT "organizationId" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(org)
    .execute(&mut *tx)
    .await
    .unwrap();
    let call = reserve_sim_conn(&mut tx, org, usd, now).await;
    match call {
        Ok(call) => {
            tx.commit().await.unwrap();
            Ok(call)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

struct CallRow {
    organization_id: String,
    amount_micros: i64,
    pending: bool,
    allocations: Option<Value>,
}

async fn fetch_call_row(
    conn: &mut PgConnection,
    call_id: &str,
) -> Result<Option<CallRow>, LedgerError> {
    let row = sqlx::query(
        r#"SELECT "organizationId", "amountMicros", pending, allocations
           FROM model_credit_entries WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| -> Result<CallRow, LedgerError> {
        Ok(CallRow {
            organization_id: row.try_get("organizationId")?,
            amount_micros: row.try_get("amountMicros")?,
            pending: row.try_get("pending")?,
            allocations: row.try_get("allocations")?,
        })
    })
    .transpose()
}

async fn settle_sim_conn(
    conn: &mut PgConnection,
    call_id: &str,
    cost_usd: Option<f64>,
    reconcile: bool,
    now: DateTime<Utc>,
) -> Result<Vec<CreditAllocation>, LedgerError> {
    let Some(cost) = cost_usd else {
        return Ok(Vec::new());
    };
    let Some(entry) = fetch_call_row(conn, call_id).await? else {
        return Ok(Vec::new());
    };
    let org = entry.organization_id.clone();
    sqlx::query(
        r#"SELECT "organizationId" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(&org)
    .execute(&mut *conn)
    .await?;
    sqlx::query(r#"SELECT id FROM model_credit_entries WHERE "callId" = $1 FOR UPDATE"#)
        .bind(call_id)
        .execute(&mut *conn)
        .await?;
    let withheld = prepare_credit_lots(conn, &org, now).await?;
    rakazo_db::billing::expire_credit_lots(conn, &org, now).await?;
    let Some(entry) = fetch_call_row(conn, call_id).await? else {
        return Ok(Vec::new());
    };
    if !entry.pending && !reconcile {
        return Ok(Vec::new());
    }
    let amount = -ceil_usd(cost);
    if !entry.pending && amount == entry.amount_micros {
        return Ok(Vec::new());
    }
    let mut allocations = read_allocations(call_id, entry.allocations.as_ref())?;
    let funded = allocated_micros(&allocations)?;
    // TS settleModelCreditsTx: difference = new − old.
    let difference = amount - entry.amount_micros;
    if difference > 0 {
        let unfunded = -entry.amount_micros - funded;
        let refund = difference - unfunded.max(0);
        if refund > 0 {
            allocations = give_back_credit_lots(conn, allocations, refund, now).await?;
        }
    } else if difference < 0 {
        allocations.extend(
            allocate_credit_lots(conn, &org, -difference, Some(now), None).await?,
        );
    }
    let funded = allocated_micros(&allocations)?;
    sqlx::query(
        r#"UPDATE model_credit_entries
           SET pending = false, "amountMicros" = $2, allocations = $3, "fundedMicros" = $4
           WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .bind(amount)
    .bind(allocations_json(&allocations))
    .bind(funded)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(&org)
    .bind(amount - entry.amount_micros)
    .execute(&mut *conn)
    .await?;
    sync_lot_balance(conn, &org, withheld, None).await?;
    Ok(allocations)
}

async fn settle_sim(
    pool: &PgPool,
    call_id: &str,
    cost_usd: Option<f64>,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let mut tx = system_tx::begin(pool, "simulated settle", Isolation::ReadCommitted)
        .await
        .unwrap();
    let outcome = settle_sim_conn(&mut tx, call_id, cost_usd, false, now).await;
    match outcome {
        Ok(_) => {
            tx.commit().await.unwrap();
            Ok(())
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// The previous release's write pattern (acceptance 16/17):
/// pending entry, allocations NULL, balance debited.
async fn old_release_reserve(
    pool: &PgPool,
    org: &str,
    usd: f64,
    now: DateTime<Utc>,
) -> String {
    let call_id = format!("call-old-{}", nonce());
    let mut tx = system_tx::begin(pool, "simulated old-release reserve", Isolation::ReadCommitted)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, "callId", source, "organizationId", "amountMicros", pending, "createdAt")
           VALUES ($1, $1, $2, $3, $4, true, $5)"#,
    )
    .bind(&call_id)
    .bind(format!("call:{call_id}"))
    .bind(org)
    .bind(-ceil_usd(usd))
    .bind(now.naive_utc())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" - $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .bind(ceil_usd(usd))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    call_id
}

async fn old_release_settle(pool: &PgPool, call_id: &str, usd: f64) {
    let mut tx = system_tx::begin(pool, "simulated old-release settle", Isolation::ReadCommitted)
        .await
        .unwrap();
    let old: i64 = sqlx::query_scalar(
        "SELECT \"amountMicros\" FROM model_credit_entries WHERE \"callId\" = $1",
    )
    .bind(call_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let org: String = sqlx::query_scalar(
        "SELECT \"organizationId\" FROM model_credit_entries WHERE \"callId\" = $1",
    )
    .bind(call_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let amount = -ceil_usd(usd);
    sqlx::query(
        "UPDATE model_credit_entries SET pending = false, \"amountMicros\" = $2 WHERE \"callId\" = $1",
    )
    .bind(call_id)
    .bind(amount)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(&org)
    .bind(amount - old)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// The TS `grant(name, cents, expiresAt?, now?)` helper:
/// reconcile one purchase id per name, so a later call
/// with the same name replays or refunds it.
async fn grant(
    pool: &PgPool,
    org: &str,
    name: &str,
    cents: i64,
    expires: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> i64 {
    let expires_text = expires.map(|dt| dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string());
    let purchase = match &expires_text {
        Some(text) => CreditPurchase::with_expiry(format!("p-{org}-{name}"), cents, text),
        None => CreditPurchase::new(format!("p-{org}-{name}"), cents),
    };
    reconcile_credit_purchase(pool, org, purchase, now, None)
        .await
        .unwrap()
}

async fn grant_monthly(pool: &PgPool, org: &str, cents: i64, expires: DateTime<Utc>) -> String {
    grant(pool, org, "monthly", cents, Some(expires), before_renewal()).await;
    format!("purchase:p-{org}-monthly")
}

async fn entry_amount(pool: &PgPool, source: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT \"amountMicros\" FROM model_credit_entries WHERE source = $1")
        .bind(source)
        .fetch_optional(pool)
        .await
        .unwrap()
}

// Acceptance 1: four at once, one grant.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_concurrent_same_purchase_grants_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let purchase = CreditPurchase::new("pi_1", 1000);
        let mut workers = Vec::new();
        for _ in 0..4 {
            let pool = pool.clone();
            let purchase = purchase.clone();
            workers.push(tokio::spawn(async move {
                reconcile_credit_purchase(&pool, "org1", purchase, before_renewal(), None)
                    .await
                    .unwrap()
            }));
        }
        let mut results = Vec::new();
        for worker in workers {
            results.push(worker.await.unwrap());
        }
        results.sort_unstable();
        assert_eq!(results, vec![0, 0, 0, 10_000_000]);
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_entries WHERE \"organizationId\" = 'org1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(entries, 1);
        let lots: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_lots WHERE \"organizationId\" = 'org1' \
             AND \"availableMicros\" > 0",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(lots, 1);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 2: a refund lowers the ceiling for good; an
// older read reporting the full amount does not restore it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_purchase_amount_changes() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let at = |cents: i64| CreditPurchase::new("pi_1", cents);
        reconcile_credit_purchase(&pool, "org1", at(2000), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 20_000_000);
        reconcile_credit_purchase(&pool, "org1", at(500), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 5_000_000);
        reconcile_credit_purchase(&pool, "org1", at(2000), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 5_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 3 (P2/P3/P10): overlapping reads.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_overlapping_purchase_reads() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let owned = |id: &str, cents: i64, disputed: Option<i64>| CreditPurchase {
            disputed_cents: disputed,
            ..CreditPurchase::new(id, cents)
        };

        // (a) a slow read that finishes after a newer dispute.
        assert!(sync_credit_purchases(&pool, "org1", vec![owned("pi_a", 1000, None)])
            .await
            .unwrap());
        let slow = begin_purchase_read(&pool, "org1").await.unwrap();
        sync_credit_purchases(&pool, "org1", vec![owned("pi_a", 1000, Some(1000))])
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 0);
        let granted = reconcile_credit_purchase(
            &pool,
            "org1",
            owned("pi_a", 1000, None),
            before_renewal(),
            Some(slow),
        )
        .await
        .unwrap();
        assert_eq!(granted, 0);
        assert_eq!(balance(&pool, "org1").await, 0);
        assert_invariants(&pool, "org1").await;

        // (b) an older read is skipped after a newer one
        // that changed nothing (its finish still retires).
        seed_org(&pool, "org2", "credits").await;
        sync_credit_purchases(&pool, "org2", vec![owned("pi_b", 1000, None)])
            .await
            .unwrap();
        let slow = begin_purchase_read(&pool, "org2").await.unwrap();
        sync_credit_purchases(&pool, "org2", vec![owned("pi_b", 1000, None)])
            .await
            .unwrap();
        let granted = reconcile_credit_purchase(
            &pool,
            "org2",
            owned("pi_b", 1000, Some(1000)),
            before_renewal(),
            Some(slow),
        )
        .await
        .unwrap();
        assert_eq!(granted, 0, "retired read adds nothing");
        assert_eq!(balance(&pool, "org2").await, 10_000_000);

        // (c) a purchase first seen disputed holds against
        // an older undisputed read.
        seed_org(&pool, "org3", "credits").await;
        let slow = begin_purchase_read(&pool, "org3").await.unwrap();
        sync_credit_purchases(&pool, "org3", vec![owned("pi_c", 1000, Some(1000))])
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org3").await, 0);
        let granted = reconcile_credit_purchase(
            &pool,
            "org3",
            owned("pi_c", 1000, None),
            before_renewal(),
            Some(slow),
        )
        .await
        .unwrap();
        assert_eq!(granted, 0);
        assert_eq!(balance(&pool, "org3").await, 0);

        // (d) one bad purchase stops its sync before the
        // finish step; the older read still lands after it.
        seed_org(&pool, "org4", "credits").await;
        sync_credit_purchases(&pool, "org4", vec![owned("pi_held", 1000, None)])
            .await
            .unwrap();
        let slow = begin_purchase_read(&pool, "org4").await.unwrap();
        let failed = sync_credit_purchases(
            &pool,
            "org4",
            vec![
                owned("pi_held", 1000, Some(1000)),
                owned("pi_bought", -1, None),
            ],
        )
        .await;
        assert!(matches!(failed, Err(LedgerError::InvalidPurchase)));
        assert_eq!(balance(&pool, "org4").await, 0, "held applied, finish skipped");
        for purchase in [owned("pi_held", 1000, None), owned("pi_bought", 500, None)] {
            reconcile_credit_purchase(&pool, "org4", purchase, before_renewal(), Some(slow))
                .await
                .unwrap();
        }
        assert_eq!(balance(&pool, "org4").await, 5_000_000);
        assert_invariants(&pool, "org4").await;

        // (e) only a first grant reports as added; credits
        // a won dispute returns do not.
        seed_org(&pool, "org5", "credits").await;
        assert!(sync_credit_purchases(&pool, "org5", vec![owned("pi_e", 1000, None)])
            .await
            .unwrap());
        sync_credit_purchases(&pool, "org5", vec![owned("pi_e", 1000, Some(1000))])
            .await
            .unwrap();
        assert!(!sync_credit_purchases(&pool, "org5", vec![owned("pi_e", 1000, None)])
            .await
            .unwrap());
        assert_eq!(balance(&pool, "org5").await, 10_000_000);
        assert_invariants(&pool, "org5").await;
    })
    .await;
}

// Acceptance 4: expiry and a purchase at once, and two
// expiries at once, each expire a lot once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_expiry_races() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant_monthly(&pool, "org1", 1000, renewal()).await;
        let purchase = CreditPurchase::new("pi_1", 2000);
        let (expired, bought) = tokio::join!(
            expire_credits(&pool, "org1", renewal()),
            reconcile_credit_purchase(
                &pool,
                "org1",
                purchase,
                next_renewal(),
                None
            )
        );
        expired.unwrap();
        bought.unwrap();
        assert_eq!(balance(&pool, "org1").await, 20_000_000);
        let expiry_entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_entries WHERE source LIKE 'expiry:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(expiry_entries, 1);
        assert_invariants(&pool, "org1").await;

        let (a, b) = tokio::join!(
            expire_credits(&pool, "org1", next_renewal()),
            expire_credits(&pool, "org1", next_renewal())
        );
        a.unwrap();
        b.unwrap();
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn seed_billing_org(
    pool: &PgPool,
    org: &str,
    user: &str,
    role: &str,
    status: Option<&str>,
    credit_cents: Option<i32>,
    cancelling: bool,
    mode: &str,
) {
    seed_org(pool, org, mode).await;
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Owner', $2, now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{org}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", status, "creditAmountCents",
              "cancelAtPeriodEnd", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now())
           ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(org)
    .bind(format!("cus-{org}"))
    .bind(status)
    .bind(credit_cents)
    .bind(cancelling)
    .execute(pool)
    .await
    .unwrap();
}

// Acceptance 5: grants under concurrency.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_grants_under_concurrency() {
    with_database(|pool| async move {
        seed_billing_org(&pool, "org1", "owner1", "owner", Some("active"), None, false, "byok")
            .await;
        let mut workers = Vec::new();
        for _ in 0..4 {
            let pool = pool.clone();
            workers.push(tokio::spawn(async move {
                grant_model_credit(&pool, "org1", "owner1", before_renewal())
                    .await
                    .unwrap()
            }));
        }
        let mut outcomes = Vec::new();
        for worker in workers {
            outcomes.push(worker.await.unwrap());
        }
        assert_eq!(
            outcomes.iter().filter(|o| **o == ModelCreditGrant::Granted).count(),
            1
        );
        assert_eq!(balance(&pool, "org1").await, 2_000_000);
        assert_invariants(&pool, "org1").await;

        // One owner across two organizations: the first
        // takes the grant; the second is ineligible.
        seed_billing_org(&pool, "org2", "owner2", "owner", Some("active"), None, false, "byok")
            .await;
        seed_billing_org(&pool, "org3", "owner2", "owner", Some("active"), None, false, "byok")
            .await;
        assert_eq!(
            grant_model_credit(&pool, "org2", "owner2", before_renewal())
                .await
                .unwrap(),
            ModelCreditGrant::Granted
        );
        assert_eq!(
            grant_model_credit(&pool, "org3", "owner2", before_renewal())
                .await
                .unwrap(),
            ModelCreditGrant::Ineligible
        );
        assert_eq!(balance(&pool, "org3").await, 0);

        // Onboarding twice at once for one user+step.
        let (a, b) = tokio::join!(
            grant_onboarding_reward(&pool, "org2", "owner2", "connect-calendar", 100, before_renewal()),
            grant_onboarding_reward(&pool, "org3", "owner2", "connect-calendar", 100, before_renewal())
        );
        let both = [a.unwrap(), b.unwrap()];
        assert_eq!(
            both.iter()
                .filter(|o| **o == OnboardingRewardGrant::Granted)
                .count(),
            1,
            "{both:?}"
        );
    })
    .await;
}

// Acceptance 6: the first-spend claim pays out once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_first_grant_spend_claim_once() {
    with_database(|pool| async move {
        seed_billing_org(&pool, "org1", "owner1", "owner", Some("active"), None, false, "byok")
            .await;
        grant_model_credit(&pool, "org1", "owner1", before_renewal())
            .await
            .unwrap();
        assert!(!claim_first_grant_spend(&pool, "org1").await.unwrap());
        let call = reserve_sim(&pool, "org1", 0.05, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(0.05), before_renewal()).await.unwrap();
        let (a, b) = tokio::join!(
            claim_first_grant_spend(&pool, "org1"),
            claim_first_grant_spend(&pool, "org1")
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b, "exactly one claim wins");
        assert!(!claim_first_grant_spend(&pool, "org1").await.unwrap());
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 7: holds, won disputes, and the refund ceiling.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_dispute_hold_and_refund_ceiling() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let purchase = |cents: i64, disputed: Option<i64>| CreditPurchase {
            disputed_cents: disputed,
            ..CreditPurchase::new("pi_1", cents)
        };
        reconcile_credit_purchase(&pool, "org1", purchase(2000, None), before_renewal(), None)
            .await
            .unwrap();
        reserve_sim(&pool, "org1", 15.0, before_renewal()).await.unwrap();
        reconcile_credit_purchase(
            &pool,
            "org1",
            purchase(2000, Some(2000)),
            before_renewal(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, -15_000_000);
        assert!(matches!(
            reserve_sim(&pool, "org1", 1.0, before_renewal()).await,
            Err(SimError::Exhausted)
        ));
        reconcile_credit_purchase(&pool, "org1", purchase(2000, None), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 5_000_000);
        reconcile_credit_purchase(&pool, "org1", purchase(1000, None), before_renewal(), None)
            .await
            .unwrap();
        reconcile_credit_purchase(&pool, "org1", purchase(2000, None), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, -5_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 8: lost disputes, first-seen disputed, zero.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_dispute_first_seen_and_lost() {
    with_database(|pool| async move {
        let purchase = |id: &str, cents: i64, disputed: Option<i64>| CreditPurchase {
            disputed_cents: disputed,
            ..CreditPurchase::new(id, cents)
        };
        // Lost stays gone.
        seed_org(&pool, "org1", "credits").await;
        for (cents, disputed) in [(1000, None), (1000, Some(1000)), (0, None), (1000, None)] {
            reconcile_credit_purchase(
                &pool,
                "org1",
                purchase("pi_1", cents, disputed),
                before_renewal(),
                None,
            )
            .await
            .unwrap();
        }
        assert_eq!(balance(&pool, "org1").await, 0);
        assert_invariants(&pool, "org1").await;

        // First seen disputed grants nothing until won.
        seed_org(&pool, "org2", "credits").await;
        reconcile_credit_purchase(
            &pool,
            "org2",
            purchase("pi_org2", 1000, Some(1000)),
            before_renewal(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org2").await, 0);
        reconcile_credit_purchase(&pool, "org2", purchase("pi_org2", 1000, None), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org2").await, 10_000_000);

        // Zero writes nothing.
        seed_org(&pool, "org3", "credits").await;
        reconcile_credit_purchase(&pool, "org3", purchase("pi_org3", 0, None), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(entry_amount(&pool, "purchase:pi_org3").await, None);
        reconcile_credit_purchase(&pool, "org3", purchase("pi_org3", 1000, None), before_renewal(), None)
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org3").await, 10_000_000);
        assert_invariants(&pool, "org3").await;
    })
    .await;
}

// Acceptance 9: winning after the month ended expires.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_won_dispute_after_period_ended() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let dispute = |cents: Option<i64>, now: DateTime<Utc>| {
            let mut purchase = CreditPurchase::with_expiry(
                "p-org1-monthly",
                1000,
                &renewal().format("%Y-%m-%dT%H:%M:%S.000Z").to_string(),
            );
            purchase.disputed_cents = cents;
            let pool = pool.clone();
            async move {
                reconcile_credit_purchase(&pool, "org1", purchase, now, None)
                    .await
                    .unwrap()
            }
        };
        grant_monthly(&pool, "org1", 1000, renewal()).await;
        let call = reserve_sim(&pool, "org1", 4.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(4.0), before_renewal()).await.unwrap();
        dispute(Some(1000), before_renewal()).await;
        assert_eq!(balance(&pool, "org1").await, -4_000_000);
        dispute(Some(0), next_renewal()).await;
        assert_eq!(balance(&pool, "org1").await, 0);
        let lot: (i64, i64, i64) = sqlx::query_as(
            r#"SELECT "usedMicros", "expiredMicros", "availableMicros"
               FROM model_credit_lots WHERE "organizationId" = 'org1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(lot, (4_000_000, 6_000_000, 0));
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 10: a month that repaid a top-up dispute
// gets its own expiry back, and the repayment is charged
// to the lots that covered the spend.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_repaid_disputes_return_to_their_lots() {
    with_database(|pool| async move {
        // January covered the spend; February repaid it.
        seed_org(&pool, "org1", "credits").await;
        let january = |disputed: Option<i64>, now: DateTime<Utc>, pool: PgPool| {
            let mut purchase = CreditPurchase::with_expiry(
                "p-january",
                1000,
                &renewal().format("%Y-%m-%dT%H:%M:%S.000Z").to_string(),
            );
            purchase.disputed_cents = disputed;
            async move { reconcile_credit_purchase(&pool, "org1", purchase, now, None).await.unwrap() }
        };
        january(None, before_renewal(), pool.clone()).await;
        grant(&pool, "org1", "february", 1000, Some(next_renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org1", 10.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(10.0), before_renewal()).await.unwrap();
        january(Some(1000), before_renewal(), pool.clone()).await;
        assert_eq!(balance(&pool, "org1").await, 0);
        january(Some(0), day("2030-01-15"), pool.clone()).await;
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let null_expiry: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM model_credit_lots
               WHERE "organizationId" = 'org1' AND "expiresAt" IS NULL"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(null_expiry, 0);
        let february_available: i64 = sqlx::query_scalar(
            r#"SELECT "availableMicros" FROM model_credit_lots
               WHERE "organizationId" = 'org1' AND "expiresAt" = $1"#,
        )
        .bind(next_renewal().naive_utc())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(february_available, 10_000_000);
        expire_credits(&pool, "org1", next_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 0);
        assert_invariants(&pool, "org1").await;

        // Top-up spent, dispute held, a fresh month repays.
        seed_org(&pool, "org2", "credits").await;
        let topup = |disputed: Option<i64>, pool: PgPool| {
            let mut purchase = CreditPurchase::new("p-topup", 1000);
            purchase.disputed_cents = disputed;
            async move {
                reconcile_credit_purchase(&pool, "org2", purchase, before_renewal(), None)
                    .await
                    .unwrap()
            }
        };
        topup(None, pool.clone()).await;
        let call = reserve_sim(&pool, "org2", 10.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(10.0), before_renewal()).await.unwrap();
        topup(Some(1000), pool.clone()).await;
        assert_eq!(balance(&pool, "org2").await, -10_000_000);
        grant(&pool, "org2", "monthly", 1000, Some(renewal()), before_renewal()).await;
        assert_eq!(balance(&pool, "org2").await, 0);
        topup(None, pool.clone()).await;
        assert_eq!(balance(&pool, "org2").await, 10_000_000);
        let lasting: i64 = lots_sum(&pool, "org2", "\"availableMicros\" > 0 AND \"expiresAt\" IS NULL")
            .await;
        assert_eq!(lasting, 0);
        expire_credits(&pool, "org2", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org2").await, 0);
        assert_invariants(&pool, "org2").await;
    })
    .await;
}

// Acceptance 11: both ways round two disputes, and the
// cleared repayment allocations.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_two_disputes_both_ways_and_cleared_allocations() {
    with_database(|pool| async move {
        for (won_first, won_last) in [("first", "second"), ("second", "first")] {
            let org = format!("org-{won_first}");
            seed_org(&pool, &org, "credits").await;
            let topup = |pool: PgPool, org: String, name: &str, disputed: Option<i64>| {
                let mut purchase = CreditPurchase::new(format!("p-{org}-{name}"), 1000);
                purchase.disputed_cents = disputed;
                async move {
                    reconcile_credit_purchase(&pool, &org, purchase, before_renewal(), None)
                        .await
                        .unwrap()
                }
            };
            topup(pool.clone(), org.clone(), "first", None).await;
            let call = reserve_sim(&pool, &org, 10.0, before_renewal()).await.unwrap();
            settle_sim(&pool, &call, Some(10.0), before_renewal()).await.unwrap();
            topup(pool.clone(), org.clone(), "first", Some(1000)).await;
            topup(pool.clone(), org.clone(), "second", None).await;
            assert_eq!(balance(&pool, &org).await, 0);
            topup(pool.clone(), org.clone(), "second", Some(1000)).await;
            grant(&pool, &org, "monthly", 1000, Some(renewal()), before_renewal()).await;
            assert_eq!(balance(&pool, &org).await, 0);
            topup(pool.clone(), org.clone(), won_first, None).await;
            assert_eq!(balance(&pool, &org).await, 10_000_000);
            topup(pool.clone(), org.clone(), won_last, None).await;
            assert_eq!(balance(&pool, &org).await, 20_000_000);
            let lasting = lots_sum(&pool, &org, "\"availableMicros\" > 0 AND \"expiresAt\" IS NULL")
                .await;
            assert_eq!(lasting, 10_000_000);
            expire_credits(&pool, &org, renewal()).await.unwrap();
            assert_eq!(balance(&pool, &org).await, 10_000_000);
            assert_invariants(&pool, &org).await;
        }

        seed_org(&pool, "org-clear", "credits").await;
        let topup = |disputed: Option<i64>, now: DateTime<Utc>, pool: PgPool| {
            let mut purchase = CreditPurchase::new("p-topup", 1000);
            purchase.disputed_cents = disputed;
            async move { reconcile_credit_purchase(&pool, "org-clear", purchase, now, None).await.unwrap() }
        };
        topup(None, before_renewal(), pool.clone()).await;
        let call = reserve_sim(&pool, "org-clear", 10.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(10.0), before_renewal()).await.unwrap();
        topup(Some(1000), before_renewal(), pool.clone()).await;
        grant(&pool, "org-clear", "monthly", 1000, Some(renewal()), before_renewal()).await;
        topup(None, before_renewal(), pool.clone()).await;
        let allocations: Value = sqlx::query_scalar(
            "SELECT allocations FROM model_credit_entries WHERE source = 'purchase:p-topup'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(allocations, json!([]));
        expire_credits(&pool, "org-clear", renewal()).await.unwrap();
        topup(Some(500), next_renewal(), pool.clone()).await;
        assert_eq!(balance(&pool, "org-clear").await, -5_000_000);
        topup(None, next_renewal(), pool.clone()).await;
        assert_eq!(balance(&pool, "org-clear").await, 0);
        assert_invariants(&pool, "org-clear").await;
    })
    .await;
}

// Acceptance 12: expiry edges.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_expiry_edges() {
    with_database(|pool| async move {
        // Non-expiring credits are untouched.
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org1", "topup", 1000, None, before_renewal()).await;
        expire_credits(&pool, "org1", next_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        assert_invariants(&pool, "org1").await;

        // Renewal does not accumulate or refill.
        seed_org(&pool, "org2", "credits").await;
        grant(&pool, "org2", "monthly", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org2", "topup", 2000, None, before_renewal()).await;
        expire_credits(&pool, "org2", renewal()).await.unwrap();
        grant(&pool, "org2", "monthly", 1000, Some(renewal()), renewal()).await;
        grant(&pool, "org2", "next", 2000, Some(next_renewal()), renewal()).await;
        assert_eq!(balance(&pool, "org2").await, 40_000_000);
        expire_credits(&pool, "org2", next_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org2").await, 20_000_000);
        assert_invariants(&pool, "org2").await;

        // Prorated upgrade expires with its period.
        seed_org(&pool, "org3", "credits").await;
        grant(&pool, "org3", "monthly", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org3", "upgrade", 500, Some(renewal()), before_renewal()).await;
        grant(&pool, "org3", "topup", 2000, None, before_renewal()).await;
        expire_credits(&pool, "org3", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org3").await, 20_000_000);
        assert_invariants(&pool, "org3").await;

        // A refunded expired hold is not revived, and the
        // new month is not charged for it.
        seed_org(&pool, "org4", "credits").await;
        grant(&pool, "org4", "monthly", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org4", "topup", 2000, None, before_renewal()).await;
        let call = reserve_sim(&pool, "org4", 8.0, before_renewal()).await.unwrap();
        expire_credits(&pool, "org4", renewal()).await.unwrap();
        grant(&pool, "org4", "next", 1000, Some(next_renewal()), renewal()).await;
        settle_sim(&pool, &call, Some(3.0), renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org4").await, 30_000_000);
        let next_available: i64 = sqlx::query_scalar(
            r#"SELECT "availableMicros" FROM model_credit_lots
               WHERE "organizationId" = 'org4' AND "expiresAt" = $1"#,
        )
        .bind(next_renewal().naive_utc())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next_available, 10_000_000);
        assert_invariants(&pool, "org4").await;

        // Cross-period refund: top-up holds return, the
        // monthly part expires.
        seed_org(&pool, "org5", "credits").await;
        grant(&pool, "org5", "monthly", 200, Some(renewal()), before_renewal()).await;
        grant(&pool, "org5", "topup", 1000, None, before_renewal()).await;
        let call = reserve_sim(&pool, "org5", 5.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(1.0), renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org5").await, 10_000_000);
        assert_invariants(&pool, "org5").await;

        // Expired amounts offset a refunded monthly payment.
        seed_org(&pool, "org6", "credits").await;
        grant(&pool, "org6", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org6", 3.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(2.0), before_renewal()).await.unwrap();
        expire_credits(&pool, "org6", renewal()).await.unwrap();
        grant(&pool, "org6", "monthly", 0, Some(renewal()), renewal()).await;
        assert_eq!(balance(&pool, "org6").await, -2_000_000);
        grant(&pool, "org6", "topup", 1000, None, renewal()).await;
        assert_eq!(balance(&pool, "org6").await, 8_000_000);
        expire_credits(&pool, "org6", next_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org6").await, 8_000_000);
        assert_invariants(&pool, "org6").await;

        // A refunded purchase with an outstanding
        // reservation mints nothing.
        seed_org(&pool, "org7", "credits").await;
        grant(&pool, "org7", "topup", 1000, None, before_renewal()).await;
        let call = reserve_sim(&pool, "org7", 8.0, before_renewal()).await.unwrap();
        grant(&pool, "org7", "topup", 0, None, before_renewal()).await;
        settle_sim(&pool, &call, Some(1.0), before_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org7").await, -1_000_000);
        grant(&pool, "org7", "second", 1000, None, before_renewal()).await;
        let total = lots_sum(&pool, "org7", "\"availableMicros\" > 0").await;
        assert_eq!(total, 9_000_000);
        assert_invariants(&pool, "org7").await;

        // Expiry and reservation racing: expired funds
        // cannot be spent either way.
        seed_org(&pool, "org8", "credits").await;
        grant(&pool, "org8", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let (expired, reserved) = tokio::join!(
            expire_credits(&pool, "org8", renewal()),
            reserve_sim(&pool, "org8", 1.0, renewal())
        );
        expired.unwrap();
        assert!(matches!(reserved, Err(SimError::Exhausted)));
        assert_eq!(balance(&pool, "org8").await, 0);

        // A late-delivered payment expires in its own read.
        seed_org(&pool, "org9", "credits").await;
        grant(&pool, "org9", "late", 1000, Some(renewal()), next_renewal()).await;
        assert_eq!(balance(&pool, "org9").await, 0);
        assert_invariants(&pool, "org9").await;

        // Authoritative correction after overdraft+expiry.
        seed_org(&pool, "org10", "credits").await;
        grant(&pool, "org10", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org10", 8.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(12.0), before_renewal()).await.unwrap();
        {
            let mut tx = system_tx::begin(&pool, "simulated authoritative settle", Isolation::ReadCommitted).await.unwrap();
            settle_sim_conn(&mut tx, &call, Some(0.0), true, renewal()).await.unwrap();
            tx.commit().await.unwrap();
        }
        assert_eq!(balance(&pool, "org10").await, 0);
        let total = lots_sum(&pool, "org10", "\"availableMicros\" > 0").await;
        assert_eq!(total, 0);
        assert_invariants(&pool, "org10").await;
    })
    .await;
}

// Acceptance 13: the service period never changes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_service_period_never_changes() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let replay = reconcile_credit_purchase(
            &pool,
            "org1",
            CreditPurchase::with_expiry(
                "p-org1-monthly",
                1000,
                &next_renewal().format("%Y-%m-%dT%H:%M:%S.000Z").to_string(),
            ),
            before_renewal(),
            None,
        )
        .await;
        assert!(matches!(replay, Err(LedgerError::ServicePeriodChanged)));
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 14 (L2): lapsed credits read as gone, unwritten.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_unexpired_balance_read() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "topup", 2000, None, before_renewal()).await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org1", 5.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(3.0), before_renewal()).await.unwrap();
        let read = unexpired_credit_account(&pool, "org1", renewal()).await.unwrap();
        assert_eq!(read.balance_micros, 20_000_000);
        assert_eq!(balance(&pool, "org1").await, 27_000_000);
        let expiry_entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_entries WHERE source LIKE 'expiry:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(expiry_entries, 0);
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, read.balance_micros);
        assert_invariants(&pool, "org1").await;

        // Spending outran the lots: the read still lands
        // where the expiry leaves the balance.
        seed_org(&pool, "org2", "credits").await;
        grant(&pool, "org2", "topup", 2000, None, before_renewal()).await;
        grant(&pool, "org2", "monthly", 1000, Some(renewal()), before_renewal()).await;
        sqlx::query(
            r#"UPDATE model_credit_accounts SET "balanceMicros" = "balanceMicros" - 5000000
               WHERE "organizationId" = 'org2'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let read = unexpired_credit_account(&pool, "org2", renewal()).await.unwrap();
        assert_eq!(read.balance_micros, 20_000_000);
        expire_credits(&pool, "org2", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org2").await, read.balance_micros);
    })
    .await;
}

// Acceptance 15 (L3): current-period metering.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_monthly_usage() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "topup", 2000, None, before_renewal()).await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org1", 5.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(3.0), before_renewal()).await.unwrap();
        let usage = monthly_credit_usage(&pool, "org1", before_renewal())
            .await
            .unwrap()
            .expect("current period");
        assert_eq!(usage.used_percent, 30.0);
        assert_eq!(usage.resets_at, renewal());
        assert_eq!(usage.extra_micros, 20_000_000);
        assert!(monthly_credit_usage(&pool, "org1", renewal())
            .await
            .unwrap()
            .is_none());

        seed_org(&pool, "org2", "credits").await;
        grant(&pool, "org2", "earlier", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org2", "current", 2000, Some(next_renewal()), before_renewal()).await;
        let call = reserve_sim(&pool, "org2", 12.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(12.0), before_renewal()).await.unwrap();
        let usage = monthly_credit_usage(&pool, "org2", before_renewal())
            .await
            .unwrap()
            .expect("current period");
        assert_eq!(usage.used_percent, 10.0);
        assert_eq!(usage.resets_at, next_renewal());
        assert_eq!(usage.extra_micros, 0);
    })
    .await;
}

// Acceptance 16 (S1b): previous-release reservations get
// their lots from what existed at their createdAt.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_old_release_reservation_retains_expiry() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        grant(&pool, "org1", "topup", 1000, None, before_renewal()).await;
        let call = old_release_reserve(&pool, "org1", 8.0, before_renewal()).await;
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(3.0), renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let funded: i64 = sqlx::query_scalar(
            "SELECT \"fundedMicros\" FROM model_credit_entries WHERE \"callId\" = $1",
        )
        .bind(&call)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(funded, 3_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 17 (S1c): funds the previous API returned
// after classification expire on the next pass.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_old_release_return_expires() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let call = old_release_reserve(&pool, "org1", 8.0, before_renewal()).await;
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        old_release_settle(&pool, &call, 3.0).await;
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 0);
        let funded: i64 = sqlx::query_scalar(
            "SELECT \"fundedMicros\" FROM model_credit_entries WHERE \"callId\" = $1",
        )
        .bind(&call)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(funded, 3_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 18 (S1a): one unreadable entry withholds
// only its own excess; everything else goes on.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_unreadable_allocations_withheld() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        let unreadable = reserve_sim(&pool, "org1", 8.0, before_renewal()).await.unwrap();
        sqlx::query(
            r#"UPDATE model_credit_entries
               SET pending = false, "amountMicros" = -3000000,
                   allocations = '[{"lotId":"lot-marker"}]'::jsonb
               WHERE "callId" = $1"#,
        )
        .bind(&unreadable)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"UPDATE model_credit_accounts
               SET "balanceMicros" = "balanceMicros" + 5000000
               WHERE "organizationId" = 'org1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        grant(&pool, "org1", "topup", 1000, None, before_renewal()).await;
        assert_eq!(balance(&pool, "org1").await, 17_000_000);
        let call = reserve_sim(&pool, "org1", 4.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(1.0), before_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 16_000_000);
        assert_eq!(lots_sum(&pool, "org1", "\"availableMicros\" > 0").await, 11_000_000);
        assert!(matches!(
            reserve_sim(&pool, "org1", 12.0, before_renewal()).await,
            Err(SimError::Exhausted)
        ));

        // The unreadable entry refuses a settle outright.
        {
            let mut tx = system_tx::begin(&pool, "simulated authoritative settle", Isolation::ReadCommitted)
                .await
                .unwrap();
            let outcome = settle_sim_conn(&mut tx, &unreadable, Some(0.0), true, renewal()).await;
            assert!(matches!(outcome, Err(LedgerError::UnreadableAllocations(_))), "{outcome:?}");
            tx.rollback().await.unwrap();
        }
        assert_eq!(balance(&pool, "org1").await, 16_000_000);
        let kept: (i64, i64) = sqlx::query_as(
            "SELECT \"amountMicros\", \"fundedMicros\" FROM model_credit_entries WHERE \"callId\" = $1",
        )
        .bind(&unreadable)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, (-3_000_000, 8_000_000));

        // Repair: with readable allocations the excess
        // expires normally.
        let monthly_lot: String = sqlx::query_scalar(
            r#"SELECT id FROM model_credit_lots
               WHERE "organizationId" = 'org1' AND "expiresAt" = $1"#,
        )
        .bind(renewal().naive_utc())
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE model_credit_entries SET allocations = $2::jsonb WHERE \"callId\" = $1",
        )
        .bind(&unreadable)
        .bind(json!([{ "lotId": monthly_lot, "amountMicros": "8000000" }]).to_string())
        .execute(&pool)
        .await
        .unwrap();
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let funded: i64 = sqlx::query_scalar(
            "SELECT \"fundedMicros\" FROM model_credit_entries WHERE \"callId\" = $1",
        )
        .bind(&unreadable)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(funded, 3_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 19 (C1): closing removes the money rows and
// leaves the journal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_close_removes_rows_keeps_journal() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "monthly", 1000, Some(renewal()), before_renewal()).await;
        reserve_sim(&pool, "org1", 3.0, before_renewal()).await.unwrap();
        let journal_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM billing_audit_events WHERE \"organizationId\" = 'org1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(journal_before > 0);

        let mut tx = system_tx::begin(&pool, "close the credit account", Isolation::ReadCommitted)
            .await
            .unwrap();
        close_credit_account(&mut tx, "org1").await.unwrap();
        tx.commit().await.unwrap();

        for table in [
            "model_credit_lots",
            "model_credit_entries",
            "model_credit_accounts",
        ] {
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE \"organizationId\" = 'org1'"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(count, 0, "{table} emptied");
        }
        let journal_after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM billing_audit_events WHERE \"organizationId\" = 'org1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(journal_after > journal_before, "the journal remains");
        let closed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM billing_audit_events \
             WHERE \"organizationId\" = 'org1' AND kind = 'account_closed'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(closed, 1);
    })
    .await;
}

// Acceptance 20: a new pool reads the same balance.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_new_pool_reads_same_balance() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        grant(&pool, "org1", "topup", 1000, None, before_renewal()).await;
        let call = reserve_sim(&pool, "org1", 4.0, before_renewal()).await.unwrap();
        settle_sim(&pool, &call, Some(3.0), before_renewal()).await.unwrap();

        let options: PgConnectOptions = test_url().parse().unwrap();
        let dbname = pool
            .connect_options()
            .get_database()
            .expect("pool database")
            .to_owned();
        let pool2 = PgPoolOptions::new()
            .connect_with(options.database(&dbname))
            .await
            .unwrap();
        let account = credit_account(&pool2, "org1").await.unwrap();
        assert_eq!(account.balance_micros, 7_000_000);
        pool2.close().await;
    })
    .await;
}

async fn granted_at(pool: &PgPool, user: &str) -> Option<DateTime<Utc>> {
    let row: Option<Option<chrono::NaiveDateTime>> =
        sqlx::query_scalar(r#"SELECT "modelCreditGrantedAt" FROM "user" WHERE id = $1"#)
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap();
    row.flatten().map(|t| t.and_utc())
}

// Grant eligibility (G3/G4), from the TS grant tests.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_grant_eligibility() {
    with_database(|pool| async move {
        // Monthly credits account: no grant.
        seed_billing_org(&pool, "org-mc", "owner-mc", "owner", Some("active"), Some(1000), false, "credits")
            .await;
        assert_eq!(
            grant_model_credit(&pool, "org-mc", "owner-mc", before_renewal()).await.unwrap(),
            ModelCreditGrant::Ineligible
        );
        assert!(granted_at(&pool, "owner-mc").await.is_none());

        // Ended, unpaid, and cancelling subscriptions.
        for (org, status, cancelling) in [
            ("org-ended", Some("canceled"), false),
            ("org-unpaid", Some("unpaid"), false),
            ("org-cancel", Some("active"), true),
        ] {
            let user = format!("owner-{org}");
            seed_billing_org(&pool, org, &user, "owner", status, None, cancelling, "byok").await;
            assert_eq!(
                grant_model_credit(&pool, org, &user, before_renewal()).await.unwrap(),
                ModelCreditGrant::Ineligible,
                "{org}"
            );
            assert!(granted_at(&pool, &user).await.is_none(), "{org}");
        }

        // Demoted member and missing billing row.
        seed_billing_org(&pool, "org-member", "member1", "member", Some("active"), None, false, "byok")
            .await;
        assert_eq!(
            grant_model_credit(&pool, "org-member", "member1", before_renewal()).await.unwrap(),
            ModelCreditGrant::Ineligible
        );
        seed_billing_org(&pool, "org-nobilling", "owner-nb", "owner", Some("active"), None, false, "byok")
            .await;
        sqlx::query("DELETE FROM billing_accounts WHERE \"organizationId\" = 'org-nobilling'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            grant_model_credit(&pool, "org-nobilling", "owner-nb", before_renewal()).await.unwrap(),
            ModelCreditGrant::Ineligible
        );

        // Happy path, then already-granted, then a later owner.
        seed_billing_org(&pool, "org-ok", "owner-ok", "owner", Some("active"), None, false, "byok")
            .await;
        assert_eq!(
            grant_model_credit(&pool, "org-ok", "owner-ok", before_renewal()).await.unwrap(),
            ModelCreditGrant::Granted
        );
        assert!(granted_at(&pool, "owner-ok").await.is_some());
        assert_eq!(
            grant_model_credit(&pool, "org-ok", "owner-ok", before_renewal()).await.unwrap(),
            ModelCreditGrant::AlreadyGranted
        );
        sqlx::query(
            r#"INSERT INTO "user" (id, name, email, "updatedAt")
               VALUES ('owner-later', 'Later', 'later@example.test', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
               VALUES ('member-later', 'org-ok', 'owner-later', 'owner', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            grant_model_credit(&pool, "org-ok", "owner-later", before_renewal()).await.unwrap(),
            ModelCreditGrant::Ineligible
        );
        assert_invariants(&pool, "org-ok").await;
    })
    .await;
}

// holds_unspent_credit_grant transitions (G5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_grant_holds_transitions() {
    with_database(|pool| async move {
        seed_billing_org(&pool, "org1", "owner1", "owner", Some("active"), None, false, "byok")
            .await;
        reconcile_credit_purchase(
            &pool,
            "org1",
            CreditPurchase::new("pi_1", 1000),
            before_renewal(),
            None,
        )
        .await
        .unwrap();
        assert!(!holds_unspent_credit_grant(&pool, "org1").await.unwrap());
        grant_model_credit(&pool, "org1", "owner1", before_renewal())
            .await
            .unwrap();
        assert!(holds_unspent_credit_grant(&pool, "org1").await.unwrap());
        sqlx::query(
            r#"UPDATE model_credit_lots SET "availableMicros" = 0, "usedMicros" = "amountMicros"
               WHERE id = 'grant:org1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(!holds_unspent_credit_grant(&pool, "org1").await.unwrap());
    })
    .await;
}

// Onboarding rewards (G6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_credit_onboarding_reward_cases() {
    with_database(|pool| async move {
        seed_billing_org(&pool, "org1", "user1", "member", Some("active"), None, false, "credits")
            .await;
        assert_eq!(
            grant_onboarding_reward(&pool, "org1", "user1", "connect-calendar", 0, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::Ineligible
        );
        assert_eq!(
            grant_onboarding_reward(&pool, "org1", "user1", "connect-calendar", -5, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::Ineligible
        );
        assert_eq!(
            grant_onboarding_reward(&pool, "org1", "user1", "connect-calendar", 100, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::Granted
        );
        assert_eq!(balance(&pool, "org1").await, 1_000_000);
        let entry_user: Option<String> = sqlx::query_scalar(
            "SELECT \"userId\" FROM model_credit_entries \
             WHERE source = 'grant:onboarding:user1:connect-calendar'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(entry_user.as_deref(), Some("user1"));
        let kind: String = sqlx::query_scalar(
            "SELECT kind FROM billing_audit_events \
             WHERE source = 'credit:grant:onboarding:user1:connect-calendar:0'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kind, "grant");
        assert_eq!(
            grant_onboarding_reward(&pool, "org1", "user1", "connect-calendar", 100, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::AlreadyGranted
        );
        assert_invariants(&pool, "org1").await;

        // A cancelled subscription earns nothing.
        seed_billing_org(&pool, "org2", "user2", "member", Some("canceled"), None, false, "credits")
            .await;
        assert_eq!(
            grant_onboarding_reward(&pool, "org2", "user2", "connect-calendar", 100, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::Ineligible
        );

        // The same user+step in another organization was
        // already granted.
        seed_billing_org(&pool, "org3", "user1", "member", Some("active"), None, false, "credits")
            .await;
        assert_eq!(
            grant_onboarding_reward(&pool, "org3", "user1", "connect-calendar", 100, before_renewal())
                .await
                .unwrap(),
            OnboardingRewardGrant::AlreadyGranted
        );
    })
    .await;
}
