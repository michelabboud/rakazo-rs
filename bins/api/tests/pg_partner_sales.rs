//! BIL-9 acceptance (partner sales): P1–P7 reporting
//! and withdrawals against a recording program and a
//! stub provider, ported from
//! `partner-sales.postgres.test.ts`. Gated like the
//! other `pg_*` suites.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::partner_program::{
    PartnerFuture, PartnerProgram, PartnerSale, RefundOutcome,
};
use rakazo_adapters::billing::{
    BillingCreditPurchase, BillingDescriptor, BillingError, BillingFuture, BillingPlanPayment,
    BillingPrice, BillingProvider, BillingSubscriptionSnapshot, WebhookOutcome,
};
use rakazo_api::billing_pg::partner_sales::PartnerSales;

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
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'partner_sales_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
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
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

/// A referred owner's organization: the owner user and
/// member created together, optionally with a partner
/// click and a role, optionally joined late.
async fn organization(
    pool: &PgPool,
    name: &str,
    partner_click: Option<&str>,
    role: &str,
    joined_after_ms: i64,
) -> String {
    let org = format!("partner-{name}");
    let user = org.clone();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt", "signupPartnerClickId")
           VALUES ($1, $1, $1 || '@example.test', now(), $2)"#,
    )
    .bind(&user)
    .bind(partner_click)
    .execute(pool)
    .await
    .unwrap();
    let created = Utc::now();
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, $2)",
    )
    .bind(&org)
    .bind(created.naive_utc())
    .execute(pool)
    .await
    .unwrap();
    let joined = created + chrono::Duration::milliseconds(joined_after_ms);
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(&org)
    .bind(&org)
    .bind(&user)
    .bind(role)
    .bind(joined.naive_utc())
    .execute(pool)
    .await
    .unwrap();
    org
}

fn paid(invoice: &str, amount_cents: i64, reversed: bool, created_at: DateTime<Utc>) -> BillingPlanPayment {
    BillingPlanPayment {
        invoice_id: invoice.to_owned(),
        amount_cents,
        currency: "usd".to_owned(),
        reversed,
        created_at,
    }
}

/// A provider whose plan payments the test scripts.
struct StubProvider {
    inner: Arc<BillingEmulator>,
    payments: Arc<Mutex<Vec<BillingPlanPayment>>>,
    list_error: Arc<Mutex<Option<BillingError>>>,
    since_calls: Arc<Mutex<Vec<DateTime<Utc>>>>,
}

impl StubProvider {
    fn new() -> Self {
        StubProvider {
            inner: Arc::new(BillingEmulator::new(BillingEmulatorOptions::default())),
            payments: Arc::new(Mutex::new(Vec::new())),
            list_error: Arc::new(Mutex::new(None)),
            since_calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn set_payments(&self, payments: Vec<BillingPlanPayment>) {
        *self.payments.lock().unwrap() = payments;
    }
}

impl BillingProvider for StubProvider {
    fn describe(&self) -> BillingDescriptor {
        self.inner.describe()
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        self.inner.get_price()
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        self.inner.get_customer_subscription(customer_id)
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        self.inner.list_credit_purchases(customer_id)
    }

    fn list_plan_payments<'a>(
        &'a self,
        _customer_id: String,
        since: DateTime<Utc>,
    ) -> BillingFuture<'a, Vec<BillingPlanPayment>> {
        self.since_calls.lock().unwrap().push(since);
        if let Some(error) = self.list_error.lock().unwrap().take() {
            return Box::pin(async move { Err(error) });
        }
        let payments = self.payments.lock().unwrap().clone();
        Box::pin(async move { Ok(payments) })
    }

    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome {
        self.inner.parse_webhook(raw_body, signature_header)
    }

    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        self.inner.customer_for_payment(payment_id)
    }
}

#[derive(Default)]
struct FakeProgram {
    track_calls: Mutex<Vec<PartnerSale>>,
    refund_calls: Mutex<Vec<String>>,
    track_failures: AtomicUsize,
    track_refused_invoice: Mutex<Option<String>>,
    refund_failures: AtomicUsize,
    refund_outcomes: Mutex<Vec<RefundOutcome>>,
    /// A rival report run inside the next trackSale
    /// (the refund-while-sending case).
    rival_report: Mutex<Option<Arc<(PartnerSales, String, String)>>>,
}

impl FakeProgram {
    fn track_count(&self) -> usize {
        self.track_calls.lock().unwrap().len()
    }

    fn refund_count(&self) -> usize {
        self.refund_calls.lock().unwrap().len()
    }
}

impl PartnerProgram for FakeProgram {
    fn track_sale<'a>(&'a self, sale: PartnerSale) -> PartnerFuture<'a, ()> {
        Box::pin(async move {
            self.track_calls.lock().unwrap().push(sale.clone());
            let rival = self.rival_report.lock().unwrap().take();
            if let Some(rival) = rival {
                let (rival_sales, customer_id, org) = &*rival;
                rival_sales
                    .report(customer_id, Some(org))
                    .await
                    .map_err(|_error| {
                        rakazo_adapters::billing::partner_program::PartnerProgramError::InvalidResponse
                    })?;
            }
            if self
                .track_refused_invoice
                .lock()
                .unwrap()
                .as_deref()
                == Some(sale.invoice_id.as_str())
            {
                return Err(rakazo_adapters::billing::partner_program::PartnerProgramError::Http {
                    method: "POST".to_owned(),
                    path: "/track/sale".to_owned(),
                    status: 503,
                });
            }
            if self.track_failures.load(Ordering::SeqCst) > 0 {
                self.track_failures.fetch_sub(1, Ordering::SeqCst);
                return Err(rakazo_adapters::billing::partner_program::PartnerProgramError::Http {
                    method: "POST".to_owned(),
                    path: "/track/sale".to_owned(),
                    status: 503,
                });
            }
            Ok(())
        })
    }

    fn refund_sale<'a>(&'a self, invoice_id: String) -> PartnerFuture<'a, RefundOutcome> {
        Box::pin(async move {
            self.refund_calls.lock().unwrap().push(invoice_id);
            if self.refund_failures.load(Ordering::SeqCst) > 0 {
                self.refund_failures.fetch_sub(1, Ordering::SeqCst);
                return Err(rakazo_adapters::billing::partner_program::PartnerProgramError::Http {
                    method: "PATCH".to_owned(),
                    path: "/commissions/x".to_owned(),
                    status: 503,
                });
            }
            let mut outcomes = self.refund_outcomes.lock().unwrap();
            Ok(outcomes.pop().unwrap_or(RefundOutcome::Withdrawn))
        })
    }
}

fn make_sales(
    pool: &PgPool,
    provider: &Arc<StubProvider>,
    program: &Arc<FakeProgram>,
) -> PartnerSales {
    let provider_dyn: Arc<dyn BillingProvider> = provider.clone();
    let program_dyn: Arc<dyn PartnerProgram> = program.clone();
    PartnerSales::new(pool.clone(), Some(provider_dyn), Some(program_dyn))
}

// Reports each payment once; a zero-amount payment is
// skipped; renewals report too.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reports_each_payment_once() {
    with_database(|pool| async move {
        let org = organization(&pool, "referred", Some("click_1"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        let payment = paid("in_first", 1500, false, Utc::now());
        provider.set_payments(vec![
            payment.clone(),
            paid("in_trial", 0, false, Utc::now()),
        ]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_referred", Some(&org)).await.unwrap();
        sales.report("cus_referred", Some(&org)).await.unwrap();
        assert_eq!(program.track_count(), 1);
        let sent = program.track_calls.lock().unwrap()[0].clone();
        assert_eq!(
            sent,
            PartnerSale {
                customer_id: org.clone(),
                invoice_id: payment.invoice_id.clone(),
                amount_cents: 1500,
                currency: "usd".to_owned(),
            }
        );
        provider.set_payments(vec![
            payment.clone(),
            paid("in_renewal", 1500, false, Utc::now()),
        ]);
        sales.report("cus_referred", Some(&org)).await.unwrap();
        assert_eq!(program.track_count(), 2);
    })
    .await;
}

// A refunded payment withdraws once and is never
// reported afterwards.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn withdraws_refunded_once() {
    with_database(|pool| async move {
        let org = organization(&pool, "refunded", Some("click_2"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![
            paid("in_kept", 1500, false, Utc::now()),
            paid("in_reversed_early", 1500, true, Utc::now()),
        ]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_refunded", Some(&org)).await.unwrap();
        assert_eq!(program.track_count(), 1);
        provider.set_payments(vec![
            paid("in_kept", 1500, true, Utc::now()),
            paid("in_reversed_early", 1500, true, Utc::now()),
        ]);
        sales.report("cus_refunded", Some(&org)).await.unwrap();
        sales.report("cus_refunded", Some(&org)).await.unwrap();
        assert_eq!(program.refund_count(), 1);
        assert_eq!(program.refund_calls.lock().unwrap()[0], "in_kept");
    })
    .await;
}

// Refunds withdraw even after the organization (and
// its founder) is deleted; the read-back reaches the
// invoice's own creation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn withdraws_after_deletion() {
    with_database(|pool| async move {
        let org = organization(&pool, "deleted", Some("click_4"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        let created = DateTime::from_timestamp_millis(
            (Utc::now() - chrono::Duration::days(90)).timestamp_millis(),
        )
        .unwrap();
        provider.set_payments(vec![paid("in_before_deletion", 1500, false, created)]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_deleted", Some(&org)).await.unwrap();
        sqlx::query(r#"DELETE FROM "member" WHERE "organizationId" = $1"#)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"DELETE FROM organization WHERE id = $1"#)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();
        provider.set_payments(vec![paid("in_before_deletion", 1500, true, created)]);
        sales.report("cus_deleted", None).await.unwrap();
        assert_eq!(program.refund_count(), 1);
        let since_calls = provider.since_calls.lock().unwrap();
        assert_eq!(since_calls.len(), 2);
        assert_eq!(
            since_calls[1].timestamp_millis(),
            created.timestamp_millis(),
            "reads back to the invoice creation"
        );
    })
    .await;
}

// A founder with other roles counts; an owner who
// joined five minutes later does not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn founder_window() {
    with_database(|pool| async move {
        let founded = organization(&pool, "founder", Some("click_5"), "admin, owner", 0).await;
        let joined = organization(&pool, "promoted", Some("click_8"), "owner", 5 * 60_000).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_founder", 1500, false, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_founder", Some(&founded)).await.unwrap();
        sales.report("cus_promoted", Some(&joined)).await.unwrap();
        assert_eq!(program.track_count(), 1);
        assert_eq!(program.track_calls.lock().unwrap()[0].customer_id, founded);
    })
    .await;
}

// A not-yet-created earning retries (and fails the
// run) within a day, then succeeds.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn early_refund_retries() {
    with_database(|pool| async move {
        let org = organization(&pool, "early-refund", Some("click_9"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_early_refund", 1500, false, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_early_refund", Some(&org)).await.unwrap();
        provider.set_payments(vec![paid("in_early_refund", 1500, true, Utc::now())]);
        program
            .refund_outcomes
            .lock()
            .unwrap()
            .push(RefundOutcome::NotFound);
        let failed = sales.report("cus_early_refund", Some(&org)).await;
        assert!(failed.is_err(), "{failed:?}");
        sales.report("cus_early_refund", Some(&org)).await.unwrap();
        sales.report("cus_early_refund", Some(&org)).await.unwrap();
        assert_eq!(program.refund_count(), 2);
    })
    .await;
}

// A withdrawal failure fails the run but other
// payments still report.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn withdrawal_failure_still_reports() {
    with_database(|pool| async move {
        let org = organization(&pool, "withdrawal-down", Some("click_10"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_to_refund", 1500, false, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_withdrawal_down", Some(&org)).await.unwrap();
        provider.set_payments(vec![
            paid("in_to_refund", 1500, true, Utc::now()),
            paid("in_renewal_meanwhile", 1500, false, Utc::now()),
        ]);
        program.refund_failures.store(1, Ordering::SeqCst);
        let failed = sales.report("cus_withdrawal_down", Some(&org)).await;
        assert!(failed.is_err(), "{failed:?}");
        let sent = program.track_calls.lock().unwrap();
        assert_eq!(sent.last().unwrap().invoice_id, "in_renewal_meanwhile");
    })
    .await;
}

// An already-paid commission stops being withdrawn
// and is logged for hand recovery.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn already_paid_stops() {
    with_database(|pool| async move {
        let org = organization(&pool, "paid-out", Some("click_11"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_paid_out", 1500, false, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_paid_out", Some(&org)).await.unwrap();
        provider.set_payments(vec![paid("in_paid_out", 1500, true, Utc::now())]);
        program
            .refund_outcomes
            .lock()
            .unwrap()
            .push(RefundOutcome::AlreadyPaid);
        sales.report("cus_paid_out", Some(&org)).await.unwrap();
        sales.report("cus_paid_out", Some(&org)).await.unwrap();
        assert_eq!(program.refund_count(), 1);
    })
    .await;
}

// A sale whose confirmation was lost (send failed but
// the program took it) stays withdrawable; a sale
// refused outright retries next run.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unconfirmed_and_refused_sales() {
    with_database(|pool| async move {
        // Unconfirmed: send fails once, refund later.
        let org = organization(&pool, "unconfirmed", Some("click_12"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_unconfirmed", 1500, false, Utc::now())]);
        program.track_failures.store(1, Ordering::SeqCst);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_unconfirmed", Some(&org)).await.unwrap();
        provider.set_payments(vec![paid("in_unconfirmed", 1500, true, Utc::now())]);
        sales.report("cus_unconfirmed", Some(&org)).await.unwrap();
        assert_eq!(program.refund_count(), 1);

        // Refused: next run sends again.
        let org2 = organization(&pool, "retried", Some("click_3"), "owner", 0).await;
        let program2 = Arc::new(FakeProgram::default());
        program2.track_failures.store(1, Ordering::SeqCst);
        provider.set_payments(vec![paid("in_retried", 1500, false, Utc::now())]);
        let sales2 = make_sales(&pool, &provider, &program2);
        sales2.report("cus_retried", Some(&org2)).await.unwrap();
        sales2.report("cus_retried", Some(&org2)).await.unwrap();
        assert_eq!(program2.track_count(), 2);

        // Refused sale does not block other withdrawals.
        let org3 = organization(&pool, "stuck", Some("click_6"), "owner", 0).await;
        let program3 = Arc::new(FakeProgram::default());
        provider.set_payments(vec![
            paid("in_refused", 1500, false, Utc::now()),
            paid("in_kept_stuck", 1500, false, Utc::now()),
        ]);
        *program3.track_refused_invoice.lock().unwrap() = Some("in_refused".to_owned());
        let sales3 = make_sales(&pool, &provider, &program3);
        sales3.report("cus_stuck", Some(&org3)).await.unwrap();
        provider.set_payments(vec![
            paid("in_refused", 1500, false, Utc::now()),
            paid("in_kept_stuck", 1500, true, Utc::now()),
        ]);
        sales3.report("cus_stuck", Some(&org3)).await.unwrap();
        assert_eq!(
            program3.refund_calls.lock().unwrap().as_slice(),
            ["in_kept_stuck".to_owned()]
        );
    })
    .await;
}

// Missing earnings days later keep being looked for,
// confirmed or not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_earnings_keep_retrying() {
    with_database(|pool| async move {
        let org = organization(&pool, "missing-earnings", Some("click_13"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_missing_earnings", 1500, false, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_missing_earnings", Some(&org)).await.unwrap();
        let two_days_ago = Utc::now() - chrono::Duration::days(2);
        sqlx::query(
            r#"UPDATE partner_sales SET "createdAt" = $2, "reportedAt" = $2 WHERE "invoiceId" = 'in_missing_earnings'"#,
        )
        .bind(two_days_ago.naive_utc())
        .bind(two_days_ago.naive_utc())
        .execute(&pool)
        .await
        .unwrap();
        provider.set_payments(vec![paid("in_missing_earnings", 1500, true, Utc::now())]);
        program
            .refund_outcomes
            .lock()
            .unwrap()
            .extend([RefundOutcome::NotFound, RefundOutcome::NotFound]);
        sales.report("cus_missing_earnings", Some(&org)).await.unwrap();
        sales.report("cus_missing_earnings", Some(&org)).await.unwrap();
        assert_eq!(program.refund_count(), 2);

        // Never-confirmed sale: createdAt anchor, same.
        let org2 = organization(&pool, "never-confirmed", Some("click_15"), "owner", 0).await;
        let program2 = Arc::new(FakeProgram::default());
        program2.track_failures.store(1, Ordering::SeqCst);
        provider.set_payments(vec![paid("in_never_confirmed", 1500, false, Utc::now())]);
        let sales2 = make_sales(&pool, &provider, &program2);
        sales2.report("cus_never_confirmed", Some(&org2)).await.unwrap();
        sqlx::query(
            r#"UPDATE partner_sales SET "createdAt" = $1 WHERE "invoiceId" = 'in_never_confirmed'"#,
        )
        .bind(two_days_ago.naive_utc())
        .execute(&pool)
        .await
        .unwrap();
        provider.set_payments(vec![paid("in_never_confirmed", 1500, true, Utc::now())]);
        program2
            .refund_outcomes
            .lock()
            .unwrap()
            .extend([RefundOutcome::NotFound, RefundOutcome::NotFound]);
        sales2.report("cus_never_confirmed", Some(&org2)).await.unwrap();
        sales2.report("cus_never_confirmed", Some(&org2)).await.unwrap();
        assert_eq!(program2.refund_count(), 2);
    })
    .await;
}

// A sale first seen reversed is recorded withdrawn
// and never sent afterwards; a gone customer and a
// non-partner owner are left alone.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn withdrawn_first_and_leaves_alone() {
    with_database(|pool| async move {
        let org = organization(&pool, "refunded-first", Some("click_16"), "owner", 0).await;
        let provider = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        provider.set_payments(vec![paid("in_refunded_first", 1500, true, Utc::now())]);
        let sales = make_sales(&pool, &provider, &program);
        sales.report("cus_refunded_first", Some(&org)).await.unwrap();
        provider.set_payments(vec![paid("in_refunded_first", 1500, false, Utc::now())]);
        sales.report("cus_refunded_first", Some(&org)).await.unwrap();
        assert_eq!(program.track_count(), 0);

        // Gone customer: CustomerNotFound is acceptance.
        let org2 = organization(&pool, "gone", Some("click_14"), "owner", 0).await;
        *provider.list_error.lock().unwrap() = Some(BillingError::CustomerNotFound);
        sales.report("cus_gone", Some(&org2)).await.unwrap();

        // No partner click: nothing is even listed.
        let org3 = organization(&pool, "direct", None, "owner", 0).await;
        provider.set_payments(vec![paid("in_direct", 1500, false, Utc::now())]);
        let before = provider.since_calls.lock().unwrap().len();
        sales.report("cus_direct", Some(&org3)).await.unwrap();
        assert_eq!(provider.since_calls.lock().unwrap().len(), before);
        assert_eq!(program.track_count(), 0);
    })
    .await;
}

// A sale refunded while it was being sent is
// withdrawn by the rival delivery before the send
// even returns.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refunded_while_sending() {
    with_database(|pool| async move {
        let org = organization(&pool, "refund-first", Some("click_17"), "owner", 0).await;
        let provider_a = Arc::new(StubProvider::new());
        let provider_b = Arc::new(StubProvider::new());
        let program = Arc::new(FakeProgram::default());
        let payment = paid("in_refund_first", 1500, false, Utc::now());
        provider_a.set_payments(vec![payment.clone()]);
        provider_b.set_payments(vec![paid("in_refund_first", 1500, true, Utc::now())]);
        let refunding = make_sales(&pool, &provider_b, &program);
        *program.rival_report.lock().unwrap() = Some(Arc::new((
            refunding,
            "cus_refund_first".to_owned(),
            org.clone(),
        )));
        let reporting = make_sales(&pool, &provider_a, &program);
        reporting
            .report("cus_refund_first", Some(&org))
            .await
            .unwrap();
        assert_eq!(
            program.refund_calls.lock().unwrap().as_slice(),
            ["in_refund_first".to_owned()]
        );
    })
    .await;
}
