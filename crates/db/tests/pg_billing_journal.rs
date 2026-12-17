//! BIL-1 verification: the billing journal, revision and
//! attribution triggers, lot checks, partial indexes and
//! `leases_fence_seq` in the real base schema
//! (docs/plans/muse/billing/BIL-1-journal-database-rules.md,
//! J1–J12). No application code runs here — TS writes the
//! journal from PostgreSQL triggers, and this suite proves
//! every database invariant before BIL-2/BIL-3 build on it.
//!
//! Gated like the other `*_postgres.rs` suites: every test
//! is `#[ignore]`d and runs only when `TEST_DATABASE_URL` is
//! set. Each test migrates a fresh throwaway database via
//! `migrate_all` (the 0001 base) and drops it afterwards,
//! pass or panic.

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool, Row};
use serde_json::Value;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh migrated throwaway
/// database, dropping it afterwards even when the body
/// panics (the `pg_org_foundation.rs` pattern).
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
        sqlx::query_scalar("SELECT 'billing_journal_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_org(pool: &PgPool, org: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt")
           VALUES ($1, now())"#,
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Test User', $1 || '@example.test', now())"#,
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(pool: &PgPool, space: &str, org: &str) {
    sqlx::query("INSERT INTO spaces (id, \"organizationId\", name) VALUES ($1, $2, 'Space')")
        .bind(space)
        .bind(org)
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_entry(
    pool: &PgPool,
    id: &str,
    org: &str,
    source: &str,
    amount: i64,
    pending: bool,
) {
    sqlx::query(
        r#"INSERT INTO model_credit_entries (id, "organizationId", source, "amountMicros", pending)
           VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(id)
    .bind(org)
    .bind(source)
    .bind(amount)
    .bind(pending)
    .execute(pool)
    .await
    .unwrap();
}

struct JournalRow {
    source: String,
    kind: String,
    organization_id: Option<String>,
    amount_micros: i64,
    details: Value,
    id: String,
}

async fn journal_for(pool: &PgPool, source_prefix: &str) -> Vec<JournalRow> {
    sqlx::query(
        r#"SELECT id, source, kind, "organizationId", "amountMicros", details
           FROM billing_audit_events WHERE source LIKE $1 ORDER BY source"#,
    )
    .bind(format!("{source_prefix}%"))
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| JournalRow {
        id: row.try_get("id").unwrap(),
        source: row.try_get("source").unwrap(),
        kind: row.try_get("kind").unwrap(),
        organization_id: row.try_get("organizationId").unwrap(),
        amount_micros: row.try_get("amountMicros").unwrap(),
        details: row.try_get("details").unwrap(),
    })
    .collect()
}

fn err_text(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(db) => db.message().to_owned(),
        other => other.to_string(),
    }
}

// Acceptance 1: the triggers, J11's partial indexes, and
// the fence sequence exist after the base schema.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_triggers_indexes_and_sequence_exist() {
    with_database(|pool| async move {
        let triggers: Vec<String> = sqlx::query_scalar(
            "SELECT trigger_name FROM information_schema.triggers \
             WHERE event_object_table IN ('billing_audit_events', 'model_credit_entries', \
             'model_credit_lots', 'usage_records', 'model_credit_accounts')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for expected in [
            "billing_audit_no_mutation",
            "credit_audit_revision",
            "credit_audit_write",
            "credit_identity_immutable",
            "credit_audit_account_closed",
            "lot_audit_revision",
            "lot_audit_write",
            "usage_audit_revision",
            "usage_audit_write",
        ] {
            assert!(triggers.iter().any(|name| name == expected), "{expected}");
        }

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname FROM pg_indexes WHERE schemaname = 'public'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for expected in [
            "model_credit_lots_due_idx",
            "model_credit_entries_unallocated_idx",
            "model_credit_entries_released_idx",
            "model_credit_entries_purchases_idx",
            "model_credit_lots_available_idx",
            "billing_audit_events_user_credit_amount_idx",
        ] {
            assert!(indexes.iter().any(|name| name == expected), "{expected}");
        }

        let seq_type: String = sqlx::query_scalar(
            "SELECT data_type FROM information_schema.sequences \
             WHERE sequence_name = 'leases_fence_seq'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(seq_type, "bigint");

        // J1: the journal id defaults to a generated uuid.
        seed_org(&pool, "org1").await;
        insert_entry(&pool, "e-default", "org1", "src:default", 5, false).await;
        let rows = journal_for(&pool, "credit:e-default:").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id.len(), 36, "uuid-default id: {}", rows[0].id);
    })
    .await;
}

// Acceptance 2 + 3 (J3, J4, J5): a pending reservation
// settles; the journal carries deltas and both row images.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_reservation_then_settlement() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        insert_entry(&pool, "e1", "org1", "hold:1", -2_000_000, true).await;

        let rows = journal_for(&pool, "credit:e1:").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, "credit:e1:0");
        assert_eq!(rows[0].kind, "reservation");
        assert_eq!(rows[0].amount_micros, -2_000_000);
        assert_eq!(rows[0].organization_id.as_deref(), Some("org1"));
        assert!(rows[0].details["previous"].is_null());
        assert_eq!(rows[0].details["entry"]["amountMicros"], -2_000_000i64);
        assert_eq!(rows[0].details["entry"]["pending"], true);

        sqlx::query(
            "UPDATE model_credit_entries SET pending = false, \"amountMicros\" = -250000 \
             WHERE id = 'e1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let revision: i32 =
            sqlx::query_scalar("SELECT \"auditRevision\" FROM model_credit_entries WHERE id = 'e1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(revision, 1, "J3: update bumps the revision");

        let rows = journal_for(&pool, "credit:e1:").await;
        assert_eq!(rows.len(), 2);
        let settled = &rows[1];
        assert_eq!(settled.source, "credit:e1:1");
        assert_eq!(settled.kind, "settlement");
        assert_eq!(settled.amount_micros, 1_750_000);
        assert_eq!(settled.details["previous"]["amountMicros"], -2_000_000i64);
        assert_eq!(settled.details["entry"]["amountMicros"], -250_000i64);
    })
    .await;
}

// Acceptance 4 (J5): one case per remaining kind.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_journal_kinds() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        let kind_of = |rows: &[JournalRow]| rows.last().map(|row| row.kind.clone());

        // grant: insert, source grant:, not pending.
        insert_entry(&pool, "g1", "org1", "grant:trial", 500, false).await;
        assert_eq!(kind_of(&journal_for(&pool, "credit:g1:").await).as_deref(), Some("grant"));

        // purchase: insert, not pending, any other source.
        insert_entry(&pool, "p1", "org1", "checkout:1", 700, false).await;
        assert_eq!(kind_of(&journal_for(&pool, "credit:p1:").await).as_deref(), Some("purchase"));

        // refund: purchase: source with a negative delta.
        insert_entry(&pool, "p2", "org1", "purchase:9", 1000, false).await;
        sqlx::query("UPDATE model_credit_entries SET \"amountMicros\" = 400 WHERE id = 'p2'")
            .execute(&pool)
            .await
            .unwrap();
        let rows = journal_for(&pool, "credit:p2:").await;
        assert_eq!(kind_of(&rows).as_deref(), Some("refund"));
        assert_eq!(rows.last().unwrap().amount_micros, -600);

        // correction: a non-zero delta that is none of the above.
        insert_entry(&pool, "c1", "org1", "adjust:1", 100, false).await;
        sqlx::query("UPDATE model_credit_entries SET \"amountMicros\" = 130 WHERE id = 'c1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(kind_of(&journal_for(&pool, "credit:c1:").await).as_deref(), Some("correction"));

        // receipt: only the usage payload changed.
        sqlx::query("UPDATE model_credit_entries SET usage = '{\"inputTokens\": 3}' WHERE id = 'c1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(kind_of(&journal_for(&pool, "credit:c1:").await).as_deref(), Some("receipt"));

        // provider_request: only the provider request id
        // appears (NULL -> value is allowed by J9).
        sqlx::query("UPDATE model_credit_entries SET \"providerRequestId\" = 'req-1' WHERE id = 'c1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(kind_of(&journal_for(&pool, "credit:c1:").await).as_deref(), Some("provider_request"));

        // reconciliation: anything else (here a statement
        // that even tries to set the revision itself —
        // J3 overwrites it with old + 1).
        sqlx::query("UPDATE model_credit_entries SET \"reconciliationState\" = 'checked', \"auditRevision\" = 99 WHERE id = 'c1'")
            .execute(&pool)
            .await
            .unwrap();
        let rows = journal_for(&pool, "credit:c1:").await;
        assert_eq!(kind_of(&rows).as_deref(), Some("reconciliation"));
        assert_eq!(rows.last().unwrap().source, "credit:c1:4");
        let revision: i32 =
            sqlx::query_scalar("SELECT \"auditRevision\" FROM model_credit_entries WHERE id = 'c1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(revision, 4, "J3: the trigger owns auditRevision");
    })
    .await;
}

// Acceptance 5: the journal sum equals the entry sum after
// twenty mixed writes from four connections at once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_journal_sum_matches_entries_under_concurrency() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        let mut workers = Vec::new();
        for worker in 0..4 {
            let pool = pool.clone();
            workers.push(tokio::spawn(async move {
                let mut conn = pool.acquire().await.unwrap();
                for step in 0..3 {
                    let id = format!("w{worker}-e{step}");
                    sqlx::query(
                        r#"INSERT INTO model_credit_entries (id, "organizationId", source, "amountMicros", pending)
                           VALUES ($1, 'org1', $2, $3, false)"#,
                    )
                    .bind(&id)
                    .bind(format!("src:{id}"))
                    .bind(100 * (worker + 1) + step)
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                }
                for step in 0..2 {
                    let id = format!("w{worker}-e{step}");
                    sqlx::query(
                        "UPDATE model_credit_entries SET \"amountMicros\" = \"amountMicros\" + 7 \
                         WHERE id = $1",
                    )
                    .bind(&id)
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                }
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }

        let journal_sum: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(\"amountMicros\"), 0)::bigint FROM billing_audit_events \
             WHERE \"organizationId\" = 'org1' AND source LIKE 'credit:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let entries_sum: i64 =
            sqlx::query_scalar("SELECT COALESCE(SUM(\"amountMicros\"), 0)::bigint FROM model_credit_entries")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(journal_sum, entries_sum);
        let entry_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM model_credit_entries")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(entry_count, 12);
    })
    .await;
}

async fn insert_usage(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    call_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO usage_records (id, "spaceId", "userId", provider, model, "callId")
           VALUES ($1, $2, $3, 'anthropic', 'claude-test', $4)"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(call_id)
    .execute(pool)
    .await
    .unwrap();
}

// Acceptance 6 (J6): usage rows journal with the ledger
// entry's organization when the callId matches, else the
// space's organization.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_usage_journal_organization_resolution() {
    with_database(|pool| async move {
        seed_org(&pool, "org-a").await;
        seed_org(&pool, "org-b").await;
        seed_user(&pool, "u1").await;
        seed_space(&pool, "sp-b", "org-b").await;
        // A ledger entry in org-a carrying call-1.
        sqlx::query(
            r#"INSERT INTO model_credit_entries (id, "organizationId", source, "amountMicros", "callId")
               VALUES ('e-call', 'org-a', 'src:call', -10, 'call-1')"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        insert_usage(&pool, "r1", "sp-b", "u1", Some("call-1")).await;
        let rows = journal_for(&pool, "usage:r1:").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "usage");
        assert_eq!(rows[0].amount_micros, 0);
        assert_eq!(rows[0].organization_id.as_deref(), Some("org-a"));
        assert_eq!(rows[0].details["callId"], "call-1");
        assert_eq!(rows[0].details["provider"], "anthropic");

        sqlx::query("UPDATE usage_records SET \"inputTokens\" = 42 WHERE id = 'r1'")
            .execute(&pool)
            .await
            .unwrap();
        let rows = journal_for(&pool, "usage:r1:").await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].source, "usage:r1:1");
        assert_eq!(rows[1].kind, "usage_correction");
        assert_eq!(rows[1].organization_id.as_deref(), Some("org-a"));

        // No matching entry: the space's organization wins.
        insert_usage(&pool, "r2", "sp-b", "u1", Some("call-other")).await;
        let rows = journal_for(&pool, "usage:r2:").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].organization_id.as_deref(), Some("org-b"));
    })
    .await;
}

// Acceptance 7 (J2): the journal is append-only.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_journal_is_append_only() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        insert_entry(&pool, "e1", "org1", "src:1", 5, false).await;

        for statement in [
            "UPDATE billing_audit_events SET kind = 'x'",
            "DELETE FROM billing_audit_events",
            "TRUNCATE billing_audit_events",
        ] {
            let error = sqlx::query(statement)
                .execute(&pool)
                .await
                .expect_err(statement);
            assert_eq!(
                err_text(&error),
                "Billing audit events are append-only",
                "{statement}"
            );
        }
        let rows = journal_for(&pool, "credit:e1:").await;
        assert_eq!(rows.len(), 1, "the journal row survived all three attempts");
    })
    .await;
}

// Acceptance 8 (J9): attribution is immutable, except
// setting providerRequestId from NULL.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_attribution_is_immutable() {
    with_database(|pool| async move {
        seed_org(&pool, "org-a").await;
        seed_org(&pool, "org-b").await;
        seed_user(&pool, "u1").await;
        seed_user(&pool, "u2").await;
        seed_space(&pool, "sp1", "org-a").await;
        seed_space(&pool, "sp2", "org-a").await;
        sqlx::query(
            r#"INSERT INTO model_credit_entries
                 (id, "organizationId", source, "amountMicros", "callId", "userId", "spaceId", provider, model)
               VALUES ('e1', 'org-a', 'src:1', 100, 'call-1', 'u1', 'sp1', 'anthropic', 'claude-test')"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        for assignment in [
            r#""organizationId" = 'org-b'"#,
            r#""callId" = 'call-2'"#,
            r#""userId" = 'u2'"#,
            r#""spaceId" = 'sp2'"#,
            "provider = 'openai'",
            "model = 'gpt-test'",
            "source = 'src:2'",
        ] {
            let error = sqlx::query(AssertSqlSafe(format!(
                "UPDATE model_credit_entries SET {assignment} WHERE id = 'e1'"
            )))
            .execute(&pool)
            .await
            .expect_err(assignment);
            assert_eq!(err_text(&error), "Credit attribution is immutable", "{assignment}");
        }

        // NULL -> value passes; value -> other value and
        // value -> NULL both fail.
        sqlx::query("UPDATE model_credit_entries SET \"providerRequestId\" = 'req-1' WHERE id = 'e1'")
            .execute(&pool)
            .await
            .unwrap();
        for assignment in [
            "\"providerRequestId\" = 'req-2'",
            "\"providerRequestId\" = NULL",
        ] {
            let error = sqlx::query(AssertSqlSafe(format!(
                "UPDATE model_credit_entries SET {assignment} WHERE id = 'e1'"
            )))
            .execute(&pool)
            .await
            .expect_err(assignment);
            assert_eq!(err_text(&error), "Credit attribution is immutable", "{assignment}");
        }
    })
    .await;
}

// Acceptance 9 (J8, J10): lot checks and the expiry journal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_lots_check_and_expire() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        for column in ["availableMicros", "usedMicros", "expiredMicros"] {
            let values = match column {
                "availableMicros" => ("-1000", "0", "0"),
                "usedMicros" => ("1000", "-1", "0"),
                _ => ("1000", "0", "-1"),
            };
            let error = sqlx::query(
                r#"INSERT INTO model_credit_lots
                     (id, "organizationId", "amountMicros", "availableMicros", "usedMicros", "expiredMicros")
                   VALUES ('lot-neg', 'org1', 1000, $1, $2, $3)"#,
            )
            .bind(values.0.parse::<i64>().unwrap())
            .bind(values.1.parse::<i64>().unwrap())
            .bind(values.2.parse::<i64>().unwrap())
            .execute(&pool)
            .await
            .expect_err(column);
            assert!(err_text(&error).contains("check"), "{column}: {}", err_text(&error));
        }

        sqlx::query(
            r#"INSERT INTO model_credit_lots (id, "organizationId", "amountMicros", "availableMicros")
               VALUES ('lot1', 'org1', 1000, 1000)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE model_credit_lots SET \"usedMicros\" = 10, \"availableMicros\" = 990 WHERE id = 'lot1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE model_credit_lots SET \"expiredMicros\" = 990, \"availableMicros\" = 0 WHERE id = 'lot1'")
            .execute(&pool)
            .await
            .unwrap();
        let rows = journal_for(&pool, "lot:lot1:").await;
        let kinds: Vec<&str> = rows.iter().map(|row| row.kind.as_str()).collect();
        assert_eq!(kinds, ["credit_allocation", "credit_allocation", "credits_expired"]);
        assert!(rows.iter().all(|row| row.amount_micros == 0));
        assert_eq!(rows[2].organization_id.as_deref(), Some("org1"));
    })
    .await;
}

// Acceptance 10 (J7): deleting the credit account journals
// account_closed with the old account as details.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_account_close_journals() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        sqlx::query("DELETE FROM organization WHERE id = 'org1'")
            .execute(&pool)
            .await
            .unwrap();
        let rows: Vec<(String, String, Value)> = sqlx::query(
            "SELECT source, kind, details FROM billing_audit_events WHERE kind = 'account_closed'",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get("source").unwrap(),
                row.try_get("kind").unwrap(),
                row.try_get("details").unwrap(),
            )
        })
        .collect();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.starts_with("closed:"), "{}", rows[0].0);
        assert_eq!(rows[0].2["organizationId"], "org1");
    })
    .await;
}

// Acceptance 11: a rolled-back ledger change leaves no
// journal row (the triggers run in the statement's own
// transaction).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_rollback_leaves_no_journal_row() {
    with_database(|pool| async move {
        seed_org(&pool, "org1").await;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            r#"INSERT INTO model_credit_entries (id, "organizationId", source, "amountMicros")
               VALUES ('e-rollback', 'org1', 'src:rollback', 42)"#,
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();

        let rows = journal_for(&pool, "credit:e-rollback:").await;
        assert!(rows.is_empty());
        let entries: i64 =
            sqlx::query_scalar("SELECT count(*) FROM model_credit_entries WHERE id = 'e-rollback'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(entries, 0);
    })
    .await;
}

// Acceptance 12 (J12): fences from the sequence never repeat.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_billing_lease_fences_never_repeat() {
    with_database(|pool| async move {
        let mut handles = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            handles.push(tokio::spawn(async move {
                let mut conn = pool.acquire().await.unwrap();
                sqlx::query_scalar::<_, i64>("SELECT nextval('leases_fence_seq')")
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap()
            }));
        }
        let mut fences = Vec::new();
        for handle in handles {
            fences.push(handle.await.unwrap());
        }
        fences.sort_unstable();
        let unique: std::collections::HashSet<i64> = fences.iter().copied().collect();
        assert_eq!(unique.len(), 8, "eight different fences: {fences:?}");
        assert!(fences.windows(2).all(|pair| pair[0] < pair[1]));
    })
    .await;
}
