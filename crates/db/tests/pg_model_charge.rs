//! BIL-3 acceptance: reserve, settle, receipt, usage
//! record, cap, media charge. Cases mirror
//! `model-credits.postgres.test.ts`,
//! `model-credit-cap.postgres.test.ts`, and
//! `media-charges` tests; after every case the BIL-2
//! invariant holds (balance = entry sum = journal sum).
//!
//! Gated like the other `*_postgres.rs` suites: `#[ignore]`d
//! until `TEST_DATABASE_URL` is set; each test migrates a
//! fresh throwaway database and drops it afterwards.

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};

use rakazo_db::billing::{
    CallAttribution, CreditPurchase, LedgerError, ReceiptUsage, UsageAttribution,
    UsageObservation, charge_media, close_credit_account, credit_account, expire_credits,
    media_charged_micros, model_credit_cap_status, reconcile_credit_purchase, record_usage,
    record_model_credit_receipt, reserve_model_credits, set_model_credit_cap, settle_model_credits,
    settle_model_credits_tx,
};
use rakazo_db::system_tx::{self, Isolation};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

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
        sqlx::query_scalar("SELECT 'model_charge_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'User', $1 || '@example.test', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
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
}

/// A top-up purchase grant (purchase ids are unique per
/// test section by construction).
async fn fund(pool: &PgPool, org: &str, purchase_id: &str, cents: i64) {
    reconcile_credit_purchase(
        pool,
        org,
        CreditPurchase::new(purchase_id, cents),
        before_renewal(),
        None,
    )
    .await
    .unwrap();
}

async fn fund_monthly(
    pool: &PgPool,
    org: &str,
    purchase_id: &str,
    cents: i64,
    expires: DateTime<Utc>,
) {
    reconcile_credit_purchase(
        pool,
        org,
        CreditPurchase::with_expiry(
            purchase_id,
            cents,
            &expires.format("%Y-%m-%dT%H:%M:%S.000Z").to_string(),
        ),
        before_renewal(),
        None,
    )
    .await
    .unwrap();
}

fn attribution(call_id: &str) -> CallAttribution {
    CallAttribution {
        call_id: Some(call_id.to_owned()),
        user_id: Some("user1".to_owned()),
        space_id: Some("space1".to_owned()),
        provider: Some("prov".to_owned()),
        model: Some("model1".to_owned()),
        ..Default::default()
    }
}

fn usage_event(call_id: &str, cost_usd: f64, cost_source: &str) -> UsageObservation {
    UsageObservation {
        call_id: Some(call_id.to_owned()),
        provider: "prov".to_owned(),
        model: "model1".to_owned(),
        input_tokens: Some(100),
        output_tokens: Some(50),
        cost_usd: Some(cost_usd),
        cost_source: Some(cost_source.to_owned()),
        ..Default::default()
    }
}

fn usage_attribution() -> UsageAttribution {
    UsageAttribution {
        space_id: "space1".to_owned(),
        user_id: "user1".to_owned(),
        ..Default::default()
    }
}

async fn entry_for_call(pool: &PgPool, call_id: &str) -> (bool, Option<String>, i64) {
    let row = sqlx::query(
        r#"SELECT pending, "reconciliationState", "amountMicros"
           FROM model_credit_entries WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (
        row.try_get("pending").unwrap(),
        row.try_get("reconciliationState").unwrap(),
        row.try_get("amountMicros").unwrap(),
    )
}

async fn journal_kind_count(pool: &PgPool, org: &str, kind: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM billing_audit_events \
         WHERE \"organizationId\" = $1 AND kind = $2",
    )
    .bind(org)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

// Acceptance 1 (R6): parallel holds cannot overspend.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_parallel_holds_cannot_overspend() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        let a1 = attribution("c1");
        let a2 = attribution("c2");
        let (a, b) = tokio::join!(
            reserve_model_credits(&pool, "org1", 7.0, &a1, before_renewal()),
            reserve_model_credits(&pool, "org1", 7.0, &a2, before_renewal()),
        );
        let outcomes = [a, b];
        assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1, "{outcomes:?}");
        assert!(matches!(
            outcomes.iter().find(|o| o.is_err()),
            Some(Err(LedgerError::CreditsExhausted))
        ));
        assert_eq!(balance(&pool, "org1").await, 3_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 2 (R4): one hold per callId under replay storm.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_same_call_id_grants_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        let mut workers = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            workers.push(tokio::spawn(async move {
                reserve_model_credits(&pool, "org1", 3.0, &attribution("c1"), before_renewal())
                    .await
            }));
        }
        let mut ids = Vec::new();
        for worker in workers {
            ids.push(worker.await.unwrap().unwrap());
        }
        assert!(ids.iter().all(|id| id == "c1"), "{ids:?}");
        let entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_entries WHERE \"callId\" = 'c1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(entries, 1);
        assert_eq!(balance(&pool, "org1").await, 7_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 3 (R4): replay mismatches refuse, named exactly.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_replay_mismatches_refused() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        seed_org(&pool, "org2", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        fund(&pool, "org2", "p2", 1000).await;
        let mut first = attribution("c1");
        first.usage = Some(json!({ "a": 1, "b": 2 }));
        reserve_model_credits(&pool, "org1", 4.0, &first, before_renewal())
            .await
            .unwrap();

        let other_org = reserve_model_credits(&pool, "org2", 4.0, &first, before_renewal()).await;
        assert!(matches!(other_org, Err(LedgerError::CallBelongsToAnotherAccount)));

        let mut other_user = attribution("c1");
        other_user.user_id = Some("user2".to_owned());
        assert!(matches!(
            reserve_model_credits(&pool, "org1", 4.0, &other_user, before_renewal()).await,
            Err(LedgerError::AttributionChanged)
        ));

        let mut other_model = attribution("c1");
        other_model.model = Some("model2".to_owned());
        assert!(matches!(
            reserve_model_credits(&pool, "org1", 4.0, &other_model, before_renewal()).await,
            Err(LedgerError::AttributionChanged)
        ));

        // Key order in the snapshot must not matter.
        let mut reordered = attribution("c1");
        reordered.usage = Some(json!({ "b": 2, "a": 1 }));
        assert_eq!(
            reserve_model_credits(&pool, "org1", 4.0, &reordered, before_renewal())
                .await
                .unwrap(),
            "c1"
        );

        let mut changed = attribution("c1");
        changed.usage = Some(json!({ "a": 1 }));
        assert!(matches!(
            reserve_model_credits(&pool, "org1", 4.0, &changed, before_renewal()).await,
            Err(LedgerError::FundingSnapshotChanged)
        ));

        assert_eq!(balance(&pool, "org1").await, 6_000_000);
        assert_eq!(balance(&pool, "org2").await, 10_000_000);
        assert_invariants(&pool, "org1").await;
        assert_invariants(&pool, "org2").await;
    })
    .await;
}

// Acceptance 4 (S1/S2): exact settle, double settle, NULL settle.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_settle_exact_and_idempotent() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        let call = reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            settle_model_credits(&pool, &call, Some(0.123456), before_renewal()),
            settle_model_credits(&pool, &call, Some(0.123456), before_renewal()),
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(balance(&pool, "org1").await, 9_876_544);

        let call2 =
            reserve_model_credits(&pool, "org1", 2.0, &attribution("c2"), before_renewal())
                .await
                .unwrap();
        settle_model_credits(&pool, &call2, None, before_renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 7_876_544, "NULL cost keeps the hold");
        assert!(entry_for_call(&pool, "c2").await.0, "still pending");
        settle_model_credits(&pool, &call2, Some(0.125), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 9_751_544);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 5 (R1/S1): price and cost validation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_price_and_cost_validation() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        for bad in [f64::NAN, 0.0, -1.0, 10_000.01] {
            let err = reserve_model_credits(&pool, "org1", bad, &attribution("cx"), before_renewal())
                .await
                .unwrap_err();
            assert!(matches!(err, LedgerError::Unpriced), "{bad}: {err:?}");
            assert_eq!(
                err.to_string(),
                rakazo_core::runs::run_error::MODEL_UNPRICED
            );
        }
        let call = reserve_model_credits(&pool, "org1", 2.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let err = settle_model_credits(&pool, &call, Some(-1.0), before_renewal())
            .await
            .unwrap_err();
        assert!(matches!(err, LedgerError::InvalidCost));
        assert_eq!(err.to_string(), "Invalid model cost");
        assert_eq!(balance(&pool, "org1").await, 8_000_000, "hold untouched");
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 6 (R6): the account mode is not checked here.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_byok_mode_can_reserve() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "byok").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 6.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let err = reserve_model_credits(&pool, "org1", 6.0, &attribution("c2"), before_renewal())
            .await
            .unwrap_err();
        assert!(matches!(err, LedgerError::CreditsExhausted));
        assert_eq!(
            err.to_string(),
            rakazo_core::runs::run_error::MODEL_CREDITS_EXHAUSTED
        );
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 7 (S3): over-spend correction after expiry.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_overspend_correction_after_expiry() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund_monthly(&pool, "org1", "p-monthly", 1000, renewal()).await;
        let call = reserve_model_credits(&pool, "org1", 8.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        settle_model_credits(&pool, &call, Some(12.0), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, -2_000_000);
        // Authoritative correction to 0 after the month ended.
        {
            let mut tx =
                system_tx::begin(&pool, "simulated authoritative settle", Isolation::ReadCommitted)
                    .await
                    .unwrap();
            settle_model_credits_tx(&mut tx, &call, Some(0.0), true, renewal())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        assert_eq!(balance(&pool, "org1").await, 0);
        let available: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(\"availableMicros\"), 0)::bigint FROM model_credit_lots \
             WHERE \"organizationId\" = 'org1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(available, 0);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 8 (S3/B1): settle after expiry charges the old month.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_settle_after_expiry_keeps_new_month() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund_monthly(&pool, "org1", "p-monthly", 1000, renewal()).await;
        let call = reserve_model_credits(&pool, "org1", 8.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        expire_credits(&pool, "org1", renewal()).await.unwrap();
        fund_monthly(&pool, "org1", "p-next", 1000, next_renewal()).await;
        settle_model_credits(&pool, &call, Some(3.0), renewal()).await.unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let next_available: i64 = sqlx::query_scalar(
            r#"SELECT "availableMicros" FROM model_credit_lots
               WHERE "organizationId" = 'org1' AND "expiresAt" = $1"#,
        )
        .bind(next_renewal().naive_utc())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next_available, 10_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 9 (S3): refund while the call is open.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_refund_while_call_open() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p-topup", 1000).await;
        let call = reserve_model_credits(&pool, "org1", 8.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        fund(&pool, "org1", "p-topup", 0).await;
        settle_model_credits(&pool, &call, Some(1.0), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, -1_000_000);
        fund(&pool, "org1", "p-second", 1000).await;
        let available: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(\"availableMicros\"), 0)::bigint FROM model_credit_lots \
             WHERE \"organizationId\" = 'org1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(available, 9_000_000);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 10: expiry racing a reservation refuses it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_expiry_races_reservation() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund_monthly(&pool, "org1", "p-monthly", 1000, renewal()).await;
        let attr = attribution("c1");
        let (expired, reserved) = tokio::join!(
            expire_credits(&pool, "org1", renewal()),
            reserve_model_credits(&pool, "org1", 1.0, &attr, renewal()),
        );
        expired.unwrap();
        assert!(matches!(reserved, Err(LedgerError::CreditsExhausted)));
        assert_eq!(balance(&pool, "org1").await, 0);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 11 (U1/U7): repeated usage settles once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_record_usage_twice_settles_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let event = usage_event("c1", 3.0, "provider-reported");
        let usage_attr = usage_attribution();
        let (a, b) = tokio::join!(
            record_usage(&pool, &event, &usage_attr, false, before_renewal()),
            record_usage(&pool, &event, &usage_attr, false, before_renewal()),
        );
        a.unwrap();
        b.unwrap();
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM usage_records WHERE \"callId\" = 'c1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(journal_kind_count(&pool, "org1", "usage").await, 1);
        assert_eq!(balance(&pool, "org1").await, 7_000_000);
        let (pending, state, _) = entry_for_call(&pool, "c1").await;
        assert!(!pending);
        assert_eq!(state.as_deref(), Some("complete"));
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 12 (U3): wrong attribution stores nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_record_usage_wrong_user_refused() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let mut wrong = usage_attribution();
        wrong.user_id = "user2".to_owned();
        let err = record_usage(
            &pool,
            &usage_event("c1", 3.0, "provider-reported"),
            &wrong,
            false,
            before_renewal(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LedgerError::UsageAttributionMismatch), "{err:?}");
        assert_eq!(
            err.to_string(),
            "Usage attribution does not match its credit reservation"
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM usage_records WHERE \"callId\" = 'c1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(journal_kind_count(&pool, "org1", "usage").await, 0);
        assert_eq!(balance(&pool, "org1").await, 6_000_000, "hold untouched");
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 13 (F2): a proven pre-generation stop frees the hold.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_receipt_provider_rejected_frees_hold() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        let call = reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let stop = ReceiptUsage {
            usage: json!({ "costUsd": 0, "usageSource": "provider-rejected" }),
            provider_request_id: Some("req_1".to_owned()),
            cost_usd: Some(0.0),
            usage_source: Some("provider-rejected".to_owned()),
        };
        record_model_credit_receipt(&pool, &call, Some(&stop), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let (pending, state, _) = entry_for_call(&pool, "c1").await;
        assert!(!pending);
        assert_eq!(state.as_deref(), Some("pending"));
        let stored: (Value, Option<String>) = sqlx::query_as(
            r#"SELECT usage, "providerRequestId" FROM model_credit_entries
               WHERE "callId" = 'c1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.0, stop.usage);
        assert_eq!(stored.1.as_deref(), Some("req_1"));

        // A second receipt changes nothing (no longer pending).
        let again = ReceiptUsage {
            usage: json!({ "costUsd": 0, "note": "second" }),
            provider_request_id: None,
            cost_usd: Some(0.0),
            usage_source: Some("provider-rejected".to_owned()),
        };
        record_model_credit_receipt(&pool, &call, Some(&again), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool, "org1").await, 10_000_000);
        let stored_after: Value = sqlx::query_scalar(
            "SELECT usage FROM model_credit_entries WHERE \"callId\" = 'c1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_after, stop.usage);
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 14 (U4/U6): estimate corrected by provider cost.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_estimate_then_provider_correction() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        record_usage(
            &pool,
            &usage_event("c1", 3.0, "estimated"),
            &usage_attribution(),
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, 7_000_000);
        record_usage(
            &pool,
            &usage_event("c1", 2.5, "provider-reported"),
            &usage_attribution(),
            true,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, 7_500_000);
        assert!(journal_kind_count(&pool, "org1", "usage").await >= 1);
        assert!(journal_kind_count(&pool, "org1", "usage_correction").await >= 1);
        assert!(journal_kind_count(&pool, "org1", "correction").await >= 1);
        // The first journal row still shows the estimate.
        let first_cost: String = sqlx::query_scalar(
            r#"SELECT details->>'costUsd' FROM billing_audit_events
               WHERE "organizationId" = 'org1' AND kind = 'usage'
               ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(first_cost, "3");
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 15 (U4/U5/U6): who wins depends on finality and source.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_cost_precedence_rules() {
    with_database(|pool| async move {
        // Real cost first: a reconciler fallback cannot replace it.
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        record_usage(
            &pool,
            &usage_event("c1", 3.0, "provider-reported"),
            &usage_attribution(),
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        record_usage(
            &pool,
            &usage_event("c1", 9.0, "reconciled-estimate"),
            &usage_attribution(),
            true,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, 7_000_000, "real cost stands");
        let source: String = sqlx::query_scalar(
            "SELECT \"costSource\" FROM usage_records WHERE \"callId\" = 'c1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(source, "provider-reported");
        assert_invariants(&pool, "org1").await;

        // Estimate first, fallback second: cost stays the
        // fallback's, source becomes reconciled-estimate, complete.
        seed_org(&pool, "org2", "credits").await;
        fund(&pool, "org2", "p2", 1000).await;
        reserve_model_credits(&pool, "org2", 4.0, &attribution("c2"), before_renewal())
            .await
            .unwrap();
        record_usage(
            &pool,
            &usage_event("c2", 3.0, "estimated"),
            &usage_attribution(),
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        record_usage(
            &pool,
            &usage_event("c2", 4.0, "reconciled-estimate"),
            &usage_attribution(),
            true,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org2").await, 7_000_000, "recorded cost stands");
        let kept: (f64, String) = sqlx::query_as(
            "SELECT \"costUsd\", \"costSource\" FROM usage_records WHERE \"callId\" = 'c2'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, (3.0, "reconciled-estimate".to_owned()));
        assert_eq!(entry_for_call(&pool, "c2").await.1.as_deref(), Some("complete"));
        assert_invariants(&pool, "org2").await;

        // Fallback first, real usage second: the real cost wins.
        seed_org(&pool, "org3", "credits").await;
        fund(&pool, "org3", "p3", 1000).await;
        reserve_model_credits(&pool, "org3", 4.0, &attribution("c3"), before_renewal())
            .await
            .unwrap();
        record_usage(
            &pool,
            &usage_event("c3", 3.0, "reconciled-estimate"),
            &usage_attribution(),
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        record_usage(
            &pool,
            &usage_event("c3", 2.5, "provider-reported"),
            &usage_attribution(),
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org3").await, 7_500_000);
        let kept: (f64, String) = sqlx::query_as(
            "SELECT \"costUsd\", \"costSource\" FROM usage_records WHERE \"callId\" = 'c3'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, (2.5, "provider-reported".to_owned()));
        assert_invariants(&pool, "org3").await;
    })
    .await;
}

// Acceptance 16 (U2): operator usage never touches the entry.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_operator_usage_leaves_entry() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();
        let mut operator = usage_attribution();
        operator.funding_source = Some("operator".to_owned());
        record_usage(
            &pool,
            &usage_event("c1", 3.0, "provider-reported"),
            &operator,
            false,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, 6_000_000, "hold intact");
        assert!(entry_for_call(&pool, "c1").await.0, "still pending");
        record_usage(
            &pool,
            &usage_event("c1", 9.0, "provider-reported"),
            &operator,
            true,
            before_renewal(),
        )
        .await
        .unwrap();
        assert_eq!(balance(&pool, "org1").await, 6_000_000, "entry still untouched");
        assert!(entry_for_call(&pool, "c1").await.0, "still pending");
        let cost: f64 = sqlx::query_scalar(
            "SELECT \"costUsd\" FROM usage_records \
             WHERE \"callId\" = 'c1' AND \"fundingSource\" = 'operator'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cost, 9.0, "operator row updated by reconcile");
        assert_invariants(&pool, "org1").await;
    })
    .await;
}

// Acceptance 17 (C1): the cap spans organizations and survives deletion.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_cap_spans_organizations() {
    with_database(|pool| async move {
        seed_user(&pool, "capuser").await;
        seed_org(&pool, "orgA", "credits").await;
        seed_org(&pool, "orgB", "credits").await;
        fund(&pool, "orgA", "pa", 1000).await;
        fund(&pool, "orgB", "pb", 1000).await;
        set_model_credit_cap(&pool, "capuser", Some(2_000_000))
            .await
            .unwrap();

        let capped = |call_id: &str| CallAttribution {
            user_id: Some("capuser".to_owned()),
            ..attribution(call_id)
        };
        let cap_a = capped("cap-a1");
        let cap_b = capped("cap-b1");
        let (a, b) = tokio::join!(
            reserve_model_credits(&pool, "orgA", 1.5, &cap_a, before_renewal()),
            reserve_model_credits(&pool, "orgB", 1.5, &cap_b, before_renewal()),
        );
        let outcomes = [a, b];
        assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1, "{outcomes:?}");
        let loser = outcomes.iter().find(|o| o.is_err()).unwrap();
        assert!(matches!(loser, Err(LedgerError::CapReached)), "{loser:?}");
        assert_eq!(
            loser.as_ref().unwrap_err().to_string(),
            rakazo_core::runs::run_error::MODEL_CREDIT_CAP_REACHED
        );
        // The unsettled hold already counts against the cap.
        let status = model_credit_cap_status(&pool, "capuser").await.unwrap();
        assert_eq!(status.committed_micros, 1_500_000);
        assert_eq!(status.remaining_micros, Some(500_000));

        // Deleting the winning organization does not free the cap.
        let a_won: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM model_credit_entries WHERE \"callId\" = 'cap-a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let (winner_org, survivor_org) = if a_won > 0 {
            ("orgA", "orgB")
        } else {
            ("orgB", "orgA")
        };
        {
            let mut tx = system_tx::begin(&pool, "close the credit account", Isolation::ReadCommitted)
                .await
                .unwrap();
            close_credit_account(&mut tx, winner_org).await.unwrap();
            tx.commit().await.unwrap();
        }
        let status = model_credit_cap_status(&pool, "capuser").await.unwrap();
        assert_eq!(status.committed_micros, 1_500_000, "journal survives deletion");

        // Baseline journal rows never count.
        sqlx::query(
            r#"INSERT INTO billing_audit_events (source, kind, "userId", "callId", "amountMicros", details)
               VALUES ('baseline:legacy', 'correction', 'capuser', 'baseline-call', -5000000, '{}'::jsonb)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let status = model_credit_cap_status(&pool, "capuser").await.unwrap();
        assert_eq!(status.committed_micros, 1_500_000, "baselines excluded");

        // Another user is unaffected.
        let uncapped = CallAttribution {
            user_id: Some("otheruser".to_owned()),
            ..attribution("cap-other")
        };
        seed_user(&pool, "otheruser").await;
        reserve_model_credits(&pool, survivor_org, 1.0, &uncapped, before_renewal())
            .await
            .unwrap();

        // Reaching the cap exactly passes; one micro more fails.
        seed_user(&pool, "exactuser").await;
        seed_org(&pool, "orgC", "credits").await;
        fund(&pool, "orgC", "pc", 1000).await;
        set_model_credit_cap(&pool, "exactuser", Some(2_000_000))
            .await
            .unwrap();
        let exact = CallAttribution {
            user_id: Some("exactuser".to_owned()),
            ..attribution("cap-exact")
        };
        reserve_model_credits(&pool, "orgC", 2.0, &exact, before_renewal())
            .await
            .unwrap();
        let over = CallAttribution {
            user_id: Some("exactuser".to_owned()),
            ..attribution("cap-over")
        };
        assert!(matches!(
            reserve_model_credits(&pool, "orgC", 0.000001, &over, before_renewal()).await,
            Err(LedgerError::CapReached)
        ));
        assert_invariants(&pool, survivor_org).await;
        assert_invariants(&pool, "orgC").await;
    })
    .await;
}

// Acceptance 18 (C2): cap validation and the exact journal details.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_cap_validation_and_journal() {
    with_database(|pool| async move {
        seed_user(&pool, "capuser").await;
        for bad in [Some(-1), Some(10_000_000_001)] {
            let err = set_model_credit_cap(&pool, "capuser", bad).await.unwrap_err();
            assert!(matches!(err, LedgerError::InvalidCap), "{err:?}");
            assert_eq!(err.to_string(), "Usage cap must be between $0 and $10,000");
        }
        let status = set_model_credit_cap(&pool, "capuser", Some(0)).await.unwrap();
        assert_eq!(status.cap_micros, Some(0));
        assert_eq!(status.remaining_micros, Some(0));
        let details: Value = sqlx::query_scalar(
            "SELECT details FROM billing_audit_events \
             WHERE kind = 'usage_cap_changed' AND \"userId\" = 'capuser'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            details,
            json!({ "previousMicros": null, "capMicros": "0", "by": "operator" })
        );
        set_model_credit_cap(&pool, "capuser", Some(5)).await.unwrap();
        let previous: Option<String> = sqlx::query_scalar(
            r#"SELECT details->>'previousMicros' FROM billing_audit_events
               WHERE kind = 'usage_cap_changed' AND "userId" = 'capuser'
               ORDER BY "createdAt" DESC LIMIT 1"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(previous.as_deref(), Some("0"));
    })
    .await;
}

// Acceptance 19 (M1): one charge per source, five ways at once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_media_once_per_source() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        let mut workers = Vec::new();
        for _ in 0..5 {
            let pool = pool.clone();
            workers.push(tokio::spawn(async move {
                let mut tx =
                    system_tx::begin(&pool, "charge media", Isolation::ReadCommitted).await.unwrap();
                charge_media(&mut tx, "org1", "img:job1", "image", 100).await.unwrap();
                tx.commit().await.unwrap();
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM media_charges WHERE source = 'img:job1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(
            media_charged_micros(&pool, "org1", day("2020-01-01")).await.unwrap(),
            100
        );
        // A repeat with a different amount changes nothing.
        let mut tx = system_tx::begin(&pool, "charge media", Isolation::ReadCommitted)
            .await
            .unwrap();
        charge_media(&mut tx, "org1", "img:job1", "image", 999).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            media_charged_micros(&pool, "org1", day("2020-01-01")).await.unwrap(),
            100
        );
    })
    .await;
}

// Acceptance 20: settling by id works from a fresh pool.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_charge_settle_after_restart() {
    with_database(|pool| async move {
        seed_org(&pool, "org1", "credits").await;
        fund(&pool, "org1", "p1", 1000).await;
        let call = reserve_model_credits(&pool, "org1", 4.0, &attribution("c1"), before_renewal())
            .await
            .unwrap();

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
        settle_model_credits(&pool2, &call, Some(1.5), before_renewal())
            .await
            .unwrap();
        assert_eq!(balance(&pool2, "org1").await, 8_500_000);
        pool2.close().await;
        assert_invariants(&pool, "org1").await;
    })
    .await;
}
