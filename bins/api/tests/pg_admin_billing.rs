//! BIL-20 acceptance (tests 1-22): the operator
//! billing commands over Postgres and a scripted
//! Stripe transport — caps, allowance, access
//! grants, cancel, refund, backfill and requeue.
//! All #[ignore]d: run with TEST_DATABASE_URL set
//! and --ignored --test-threads=1.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use rakazo_adapters::billing::stripe_client::{
    HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
};
use rakazo_adapters::billing::{BillingProvider, StripeBillingConfig, StripeBillingProvider};
use rakazo_api::admin::AdminContext;
use rakazo_api::admin::{access, args, backfill, cancel, caps, refund};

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
        sqlx::query_scalar("SELECT 'admin_billing_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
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

async fn seed_user(pool: &PgPool, id: &str, email: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'Test User', $2, true, now())"#,
    )
    .bind(id)
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_org(pool: &PgPool, org: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, 'Org', $1, now())"#,
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(pool: &PgPool, space: &str, org: &str) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), false)"#,
    )
    .bind(space)
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_billing(
    pool: &PgPool,
    org: &str,
    customer: &str,
    byok_price_cents: Option<i32>,
    credit_amount_cents: Option<i32>,
    subscribed_at: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", "byokPriceCents", "creditAmountCents", "subscribedAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5::timestamptz, now())"#,
    )
    .bind(org)
    .bind(customer)
    .bind(byok_price_cents)
    .bind(credit_amount_cents)
    .bind(subscribed_at)
    .execute(pool)
    .await
    .unwrap();
}

fn admin_ctx(pool: PgPool, provider: Option<Arc<dyn BillingProvider>>) -> AdminContext {
    AdminContext {
        pool,
        database_url: String::new(),
        encryption_key: None,
        inbound_origin: None,
        api_url: Some("https://api.example.test".to_owned()),
        billing_provider: provider,
    }
}

/// A scripted Stripe transport: queued JSON answers
/// per "METHOD /path", empty lists for unscripted
/// list paths, every call recorded.
#[derive(Default)]
struct FakeStripe {
    queues: Mutex<HashMap<String, VecDeque<Value>>>,
    calls: Mutex<Vec<(String, String, Option<String>)>>,
}

impl FakeStripe {
    fn new() -> Self {
        Self::default()
    }

    fn script(&self, method: &str, path: &str, body: Value) {
        self.queues
            .lock()
            .unwrap()
            .entry(format!("{method} {path}"))
            .or_default()
            .push_back(body);
    }

    fn calls(&self) -> Vec<(String, String, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, method: &str, path_prefix: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p.starts_with(path_prefix))
            .count()
    }
}

const LIST_PATHS: [&str; 6] = [
    "/v1/invoices",
    "/v1/invoice_payments",
    "/v1/subscriptions",
    "/v1/checkout/sessions",
    "/v1/charges",
    "/v1/refunds",
];

impl HttpTransport for FakeStripe {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let url = reqwest::Url::parse(&request.url).expect("provider URL");
            let path = url.path().to_owned();
            let method = request.method.as_str().to_owned();
            self.calls
                .lock()
                .unwrap()
                .push((method.clone(), path.clone(), request.body.clone()));
            let key = format!("{method} {path}");
            let queued = self
                .queues
                .lock()
                .unwrap()
                .get_mut(&key)
                .and_then(VecDeque::pop_front);
            let (status, body) = match queued {
                Some(body) => (200u16, body),
                None if LIST_PATHS.iter().any(|prefix| path.starts_with(prefix)) => {
                    (200, json!({ "data": [], "has_more": false }))
                }
                None => (
                    404,
                    json!({ "error": { "type": "invalid_request_error", "code": "resource_missing", "message": "No such fixture" } }),
                ),
            };
            Ok(HttpResponse {
                status,
                headers: Vec::new(),
                body: serde_json::to_vec(&body).expect("body"),
                unreadable: false,
            })
        })
    }
}

fn stripe_provider(fake: Arc<FakeStripe>) -> Arc<dyn BillingProvider> {
    Arc::new(StripeBillingProvider::new(StripeBillingConfig {
        secret_key: "sk_test_fixture".to_owned(),
        webhook_secret: "whsec_fixture".to_owned(),
        price_id: Some("price_fixture".to_owned()),
        api_base: Some("https://api.stripe.com".to_owned()),
        transport: Some(fake),
        sleep: None,
        now: None,
    }))
}

fn subscription_wire(customer: &str, status: &str) -> Value {
    json!({
        "id": "sub_1",
        "customer": customer,
        "status": status,
        "created": 1_700_000_000,
        "cancel_at_period_end": false,
        "items": { "data": [{
            "id": "si_1",
            "price": {
                "id": "price_fixture",
                "unit_amount": 1200,
                "currency": "usd",
                "recurring": { "interval": "month", "interval_count": 1 }
            }
        }] }
    })
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

// Tests 1-3: credit-cap set/status/clear, exact-first
// resolution, amount forms.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn caps_set_status_clear() {
    let _url = test_url();
    with_database(|pool| async move {
        seed_user(&pool, "u1", "case@example.test").await;
        seed_user(&pool, "u2", "Case@Example.Test").await;
        seed_user(&pool, "u3", "UPPER@example.test").await;
        seed_user(&pool, "u4", "Upper@example.test").await;
        let ctx = admin_ctx(pool.clone(), None);

        // Exact stored form wins over the insensitive ambiguity.
        let set = caps::run_set(&ctx, "case@example.test", 100_500_000)
            .await
            .ok().expect("set cap");
        assert_eq!(
            set.result.text,
            "Model-credit cap for case@example.test is $100.500000 (committed $0.000000, remaining $100.500000)."
        );
        assert_eq!(set.result.json["capMicros"], "100500000");
        assert_eq!(set.result.json["committedMicros"], "0");
        assert_eq!(set.result.json["remainingMicros"], "100500000");
        assert!(!serde_json::to_string(&set.result.json).unwrap().contains('\n'));
        let stored: Option<i64> = sqlx::query_scalar(
            r#"SELECT "modelCreditCapMicros" FROM "user" WHERE id = 'u1'"#,
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(stored, Some(100_500_000));

        // Shouting case lowers to the same exact account.
        let status = caps::run_status(&ctx, "CASE@EXAMPLE.TEST")
            .await
            .ok().expect("status");
        assert_eq!(status.result.json["capMicros"], "100500000");

        // No exact stored form, two insensitive matches: refused.
        let refused = caps::run_status(&ctx, "upper@example.test").await;
        assert!(matches!(refused, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "No single account has that email"));

        // Zero and one microdollar.
        let zero = caps::run_set(&ctx, "case@example.test", 0).await.ok().expect("zero cap");
        assert!(zero.result.text.contains("is $0.000000"), "{}", zero.result.text);
        let micro = caps::run_set(&ctx, "case@example.test", 1).await.ok().expect("micro cap");
        assert!(micro.result.text.contains("is $0.000001"), "{}", micro.result.text);

        // Clear and status.
        let cleared = caps::run_clear(&ctx, "case@example.test").await.ok().expect("clear");
        assert_eq!(
            cleared.result.text,
            "Model-credit cap for case@example.test cleared (committed $0.000000)."
        );
        assert_eq!(cleared.result.json["capMicros"], Value::Null);
        let status = caps::run_status(&ctx, "case@example.test").await.ok().expect("status");
        assert_eq!(
            status.result.text,
            "No model-credit cap for case@example.test (committed $0.000000)."
        );

        // Amount forms (usage layer).
        let parse_set = |total: &str| args::parse(&argv(&["credit-cap", "set", "a@b.test", total]));
        assert!(parse_set("10000").is_some());
        assert!(parse_set("10000.000001").is_none());
        assert!(parse_set("1.1234567").is_none());
        assert!(parse_set("01").is_none());
        assert!(parse_set("0").is_some());
        assert!(parse_set("0.000001").is_some());
        assert!(parse_set("-1").is_none());
        assert!(parse_set("abc").is_none());
        match parse_set("12.5") {
            Some(invocation) => match invocation.command {
                args::Command::CreditCapSet { cap_micros, .. } => {
                    assert_eq!(cap_micros, 12_500_000);
                }
                other => panic!("unexpected {other:?}"),
            },
            None => panic!("12.5 must parse"),
        }
    })
    .await;
}

// Test 4: computer-allowance grant and status.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn computer_allowance_grant_and_status() {
    let _url = test_url();
    with_database(|pool| async move {
        seed_org(&pool, "org_allow").await;
        seed_space(&pool, "space_allow", "org_allow").await;
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt") VALUES ('default', true, now())
               ON CONFLICT (id) DO UPDATE SET "modelCreditsEnabled" = true, "updatedAt" = now()"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let ctx = admin_ctx(pool.clone(), None);

        let before = caps::run_allowance_status(&ctx, "space_allow")
            .await
            .ok().expect("status");
        assert_eq!(before.result.json["extraCents"], 0, "{}", before.result.text);

        let granted = caps::run_allowance_grant(&ctx, "space_allow", 2550)
            .await
            .ok().expect("grant");
        assert!(granted.result.text.starts_with("Granted $25.50 of extra computer allowance to org_allow: base $"), "{}", granted.result.text);
        assert_eq!(granted.result.json["extraCents"], 2550);
        let journal: i32 = sqlx::query_scalar(
            r#"SELECT "amountCents" FROM computer_allowance_grants WHERE "organizationId" = 'org_allow'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(journal, 2550);
        let audit: String = sqlx::query_scalar(
            r#"SELECT source FROM billing_audit_events
                WHERE kind = 'computer_allowance_granted' AND "organizationId" = 'org_allow'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(audit.starts_with("computer-allowance:"), "{audit}");

        let after = caps::run_allowance_status(&ctx, "space_allow")
            .await
            .ok().expect("status");
        assert_eq!(after.result.json["extraCents"], 2550, "{}", after.result.text);
        assert!(after.result.text.contains("extra $25.50"), "{}", after.result.text);

        // Unknown space and usage forms.
        let missing = caps::run_allowance_status(&ctx, "space_nope").await;
        assert!(matches!(missing, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "No space has the id space_nope"));
        let parse_grant = |extra: &str| {
            args::parse(&argv(&["computer-allowance", "grant", "space_allow", extra]))
        };
        assert!(parse_grant("0").is_none());
        assert!(parse_grant("1.005").is_none());
        assert!(parse_grant("10000.01").is_none());
        assert!(parse_grant("10000.00").is_some());
        assert!(parse_grant("25.5").is_some());
    })
    .await;
}

// Test 5: access grants applied, tiered, and saved.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn access_grant_applies_and_saves() {
    let _url = test_url();
    with_database(|pool| async move {
        // New user owning exactly one organization.
        seed_user(&pool, "new1", "new1@example.test").await;
        seed_org(&pool, "org_new1").await;
        seed_member(&pool, "org_new1", "new1", "owner").await;
        // Tiered grant on a second single-org user.
        seed_user(&pool, "new2", "new2@example.test").await;
        seed_org(&pool, "org_new2").await;
        seed_member(&pool, "org_new2", "new2", "owner").await;
        // Two owned organizations: the grant only saves.
        seed_user(&pool, "new3", "new3@example.test").await;
        seed_org(&pool, "org_new3a").await;
        seed_org(&pool, "org_new3b").await;
        seed_member(&pool, "org_new3a", "new3", "owner").await;
        seed_member(&pool, "org_new3b", "new3", "owner").await;
        let ctx = admin_ctx(pool.clone(), None);

        let standard = access::run(&ctx, "new1@example.test", 2, None).await.ok().expect("grant");
        assert!(standard.result.text.starts_with("Own-key plan free until "), "{}", standard.result.text);
        assert_eq!(standard.result.json["organizationId"], "org_new1");
        assert_eq!(standard.result.json["counting"], true, "{}", standard.result.text);
        let applied: (bool, Option<String>) = sqlx::query_as(
            r#"SELECT "appliedAt" IS NOT NULL, "organizationId" FROM access_grants WHERE email = 'new1@example.test'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(applied, (true, Some("org_new1".to_owned())));

        let tiered = access::run(
            &ctx,
            "new2@example.test",
            1,
            Some(rakazo_contracts::billing::ByokTier::Pro),
        )
        .await
        .ok().expect("tiered grant");
        assert!(tiered.result.text.starts_with("Own-key Pro plan free until "), "{}", tiered.result.text);
        assert_eq!(tiered.result.json["tier"], "pro");
        let tier_row: String = sqlx::query_scalar(
            r#"SELECT tier FROM free_byok_tiers WHERE "organizationId" = 'org_new2'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tier_row, "pro");

        let saved = access::run(&ctx, "new3@example.test", 3, None).await.ok().expect("saved grant");
        assert!(
            saved.result.text.contains("Own-key plan grant saved. It applies the next time the account's owner opens billing."),
            "{}",
            saved.result.text
        );
        assert_eq!(saved.result.json["organizationId"], Value::Null);
        let unapplied: bool =
            sqlx::query_scalar(r#"SELECT "appliedAt" IS NULL FROM access_grants WHERE email = 'new3@example.test'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(unapplied);

        // Usage forms.
        assert!(args::parse(&argv(&["access", "grant", "a@b.test", "0"])).is_none());
        assert!(args::parse(&argv(&["access", "grant", "a@b.test", "13"])).is_none());
        assert!(args::parse(&argv(&["access", "grant", "a@b.test", "x"])).is_none());
        assert!(args::parse(&argv(&["access", "grant", "a@b.test", "2", "gold"])).is_none());
        assert!(args::parse(&argv(&["access", "grant", "a@b.test", "2", "ultra"])).is_some());
    })
    .await;
}

// Test 6: billing cancel preview and confirm.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancel_preview_and_confirm() {
    let _url = test_url();
    with_database(|pool| async move {
        seed_user(&pool, "cu1", "cancel@example.test").await;
        seed_org(&pool, "org_cancel").await;
        seed_member(&pool, "org_cancel", "cu1", "owner").await;
        seed_billing(&pool, "org_cancel", "cus_1", None, Some(1200), None).await;
        seed_user(&pool, "cu2", "two@example.test").await;
        seed_org(&pool, "org_two_a").await;
        seed_org(&pool, "org_two_b").await;
        seed_member(&pool, "org_two_a", "cu2", "owner").await;
        seed_member(&pool, "org_two_b", "cu2", "owner").await;
        seed_billing(&pool, "org_two_a", "cus_a", None, Some(1200), None).await;
        seed_billing(&pool, "org_two_b", "cus_b", None, Some(1200), None).await;

        let fake = Arc::new(FakeStripe::new());
        fake.script(
            "GET",
            "/v1/subscriptions",
            json!({ "data": [subscription_wire("cus_1", "active")], "has_more": false }),
        );
        let ctx = admin_ctx(pool.clone(), Some(stripe_provider(fake.clone())));

        // Preview names the status and changes nothing.
        let preview = cancel::run(&ctx, "cancel@example.test", None, false)
            .await
            .ok()
            .expect("preview");
        assert_eq!(
            preview.result.text,
            "Organization org_cancel. Subscription status: active. Add --confirm to end subscriptions and expire open checkouts immediately."
        );
        assert_eq!(preview.result.json["subscriptionStatus"], "active");
        assert_eq!(fake.count("DELETE", "/v1/subscriptions"), 0);

        // Refusals.
        let refused = cancel::run(&ctx, "cancel@example.test", Some("org_other"), false).await;
        assert!(matches!(refused, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "This account does not own that billing organization"));
        let choose = cancel::run(&ctx, "two@example.test", None, false).await;
        assert!(matches!(choose, Err(rakazo_api::admin::AdminError::Refused(text)) if text.starts_with("Choose an organization ID: ")));
        let bare = admin_ctx(pool.clone(), None);
        let unconfigured = cancel::run(&bare, "cancel@example.test", None, false).await;
        assert!(matches!(unconfigured, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "Billing is not configured"));

        // Confirm: cancel at the provider, audit both steps.
        fake.script(
            "GET",
            "/v1/subscriptions",
            json!({ "data": [subscription_wire("cus_1", "active")], "has_more": false }),
        );
        fake.script("DELETE", "/v1/subscriptions/sub_1", json!({}));
        fake.script(
            "GET",
            "/v1/subscriptions",
            json!({ "data": [subscription_wire("cus_1", "canceled")], "has_more": false }),
        );
        let done = cancel::run(&ctx, "cancel@example.test", None, true)
            .await
            .ok()
            .expect("confirm");
        assert_eq!(done.result.text, "Subscriptions ended and open checkouts expired.");
        assert_eq!(fake.count("DELETE", "/v1/subscriptions/sub_1"), 1);
        let audits: Vec<String> = sqlx::query_scalar(
            r#"SELECT action FROM audit_events WHERE "organizationId" = 'org_cancel' ORDER BY "createdAt""#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(audits.iter().any(|a| a == "billing.subscriptions.cancel_requested"), "{audits:?}");
        assert!(audits.iter().any(|a| a == "billing.subscriptions.canceled"), "{audits:?}");
    })
    .await;
}

fn invoice_wire() -> Value {
    json!({
        "id": "in_1",
        "number": "INV-1001",
        "customer": "cus_1",
        "currency": "usd",
        "amount_paid": 1000,
        "created": 1768435200
    })
}

fn payment_wire() -> Value {
    json!({
        "id": "ictp_1",
        "invoice": "in_1",
        "currency": "usd",
        "amount_paid": 1000,
        "payment": { "payment_intent": "pi_1" }
    })
}

fn intent_wire(amount_refunded: i64) -> Value {
    json!({ "latest_charge": {
        "id": "ch_1",
        "customer": "cus_1",
        "amount": 1000,
        "amount_refunded": amount_refunded,
        "currency": "usd",
        "paid": true,
        "captured": true,
        "disputed": false,
        "payment_method_details": { "type": "card" }
    } })
}

fn page(rows: Vec<Value>) -> Value {
    json!({ "data": rows, "has_more": false })
}

async fn seed_refund_org(pool: &PgPool) {
    seed_user(pool, "ru1", "refund@example.test").await;
    seed_org(pool, "org_refund").await;
    seed_member(pool, "org_refund", "ru1", "owner").await;
    seed_billing(pool, "org_refund", "cus_1", None, Some(1200), None).await;
    sqlx::query(
        r#"INSERT INTO model_credit_accounts
             ("organizationId", mode, "balanceMicros", "updatedAt")
           VALUES ('org_refund', 'credits', 10000000, now())"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, source, "organizationId", "amountMicros", "createdAt")
           VALUES ('entry_cs1', 'purchase:cs_1', 'org_refund', 10000000, '2026-01-15 00:00:00')"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO model_credit_lots
             (id, "organizationId", "amountMicros", "availableMicros", "usedMicros", "expiredMicros", "expiresAt")
           VALUES ('entry_cs1', 'org_refund', 10000000, 9680000, 320000, 0, '2030-01-01 00:00:00')"#,
    )
    .execute(pool)
    .await
    .unwrap();
}

fn script_refund_round(fake: &FakeStripe, amount_refunded: i64) {
    fake.script("GET", "/v1/invoices", page(vec![invoice_wire()]));
    fake.script("GET", "/v1/invoice_payments", page(vec![payment_wire()]));
    fake.script(
        "GET",
        "/v1/payment_intents/pi_1",
        intent_wire(amount_refunded),
    );
    fake.script(
        "GET",
        "/v1/checkout/sessions",
        page(vec![json!({ "id": "cs_1", "mode": "payment" })]),
    );
}

// Tests 7-8: refund preview math, confirm, and the
// idempotent repeat (acceptance 14's numbers).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refund_preview_confirm_repeat() {
    let _url = test_url();
    with_database(|pool| async move {
        seed_refund_org(&pool).await;
        let fake = Arc::new(FakeStripe::new());
        let ctx = admin_ctx(pool.clone(), Some(stripe_provider(fake.clone())));

        script_refund_round(&fake, 0);
        let preview = match refund::run(&ctx, "refund@example.test", Some("INV-1001"), false, false).await {
            Ok(outcome) => outcome,
            Err(rakazo_api::admin::AdminError::Refused(text)) => panic!("preview refused: {text}"),
            Err(rakazo_api::admin::AdminError::Other(text)) => panic!("preview failed: {text}"),
        };
        assert!(preview.result.text.contains("Invoice INV-1001 (in_1) for organization org_refund, $10.00, dated 2026-01-15."), "{}", preview.result.text);
        assert!(preview.result.text.contains("Credits: $10.00 from this invoice, $0.32 of them used, balance $10.00."), "{}", preview.result.text);
        assert!(preview.result.text.contains("Refund $9.68 and keep $0.32 for the credits used."), "{}", preview.result.text);
        assert!(preview.result.text.contains("The balance after the refund is $0.32."), "{}", preview.result.text);
        assert!(preview.result.text.contains("Add --confirm to refund it, or --full to refund the whole charge."), "{}", preview.result.text);
        assert_eq!(preview.result.json["refundMinor"], 968);
        assert_eq!(preview.result.json["keptMinor"], 32);
        assert_eq!(preview.result.json["balanceAfterRefund"], 0.32);
        assert_eq!(preview.result.json["credits"]["fromInvoice"], 10.0);
        assert_eq!(preview.result.json["credits"]["used"], 0.32);

        // Confirm sends one marked refund. The run previews
        // first, then re-reads under the lease: two rounds.
        script_refund_round(&fake, 0);
        script_refund_round(&fake, 0);
        fake.script(
            "POST",
            "/v1/refunds",
            json!({ "id": "re_1", "amount": 968, "status": "succeeded", "metadata": { "rakazo_operator_refund": "1" } }),
        );
        let done = match refund::run(&ctx, "refund@example.test", Some("INV-1001"), false, true).await {
            Ok(outcome) => outcome,
            Err(rakazo_api::admin::AdminError::Refused(text)) => panic!("confirm refused: {text}"),
            Err(rakazo_api::admin::AdminError::Other(text)) => panic!("confirm failed: {text}"),
        };
        assert!(done.result.text.contains("Refund of $9.68 succeeded."), "{}", done.result.text);
        assert_eq!(fake.count("POST", "/v1/refunds"), 1);
        let post_body = fake
            .calls()
            .into_iter()
            .find(|(method, _path, _)| method == "POST")
            .and_then(|(_, _, body)| body)
            .unwrap_or_default();
        assert!(post_body.contains("amount=968"), "{post_body}");
        assert!(post_body.contains("rakazo_operator_refund"), "{post_body}");
        let audits: Vec<String> = sqlx::query_scalar(
            r#"SELECT action FROM audit_events WHERE "organizationId" = 'org_refund' ORDER BY "createdAt""#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(audits.iter().any(|a| a == "billing.invoice.refund_requested"), "{audits:?}");
        assert!(audits.iter().any(|a| a == "billing.invoice.refund_result"), "{audits:?}");

        // The repeat passes the existing refund through;
        // nothing is sent again.
        script_refund_round(&fake, 968);
        script_refund_round(&fake, 968);
        for _ in 0..2 {
            fake.script(
                "GET",
                "/v1/refunds",
                page(vec![json!({ "id": "re_1", "amount": 968, "status": "succeeded", "metadata": { "rakazo_operator_refund": "1" } })]),
            );
        }
        let again = refund::run(&ctx, "refund@example.test", Some("INV-1001"), false, true)
            .await
            .ok()
            .expect("repeat confirm");
        assert!(again.result.text.contains("Refund of $9.68 succeeded."), "{}", again.result.text);
        assert_eq!(fake.count("POST", "/v1/refunds"), 1, "no second refund sent");

        // --full against the partial refund conflicts.
        script_refund_round(&fake, 968);
        script_refund_round(&fake, 968);
        for _ in 0..2 {
            fake.script(
                "GET",
                "/v1/refunds",
                page(vec![json!({ "id": "re_1", "amount": 968, "status": "succeeded", "metadata": { "rakazo_operator_refund": "1" } })]),
            );
        }
        let conflict = refund::run(&ctx, "refund@example.test", Some("INV-1001"), true, true).await;
        match conflict {
            Err(rakazo_api::admin::AdminError::Other(text))
            | Err(rakazo_api::admin::AdminError::Refused(text)) => {
                assert!(text.contains("previous refund"), "{text}");
            }
            Ok(_) => panic!("expected conflict"),
        }
        assert_eq!(fake.count("POST", "/v1/refunds"), 1);
    })
    .await;
}

// Test 9: refund preview refusals.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refund_preview_refusals() {
    let _url = test_url();
    with_database(|pool| async move {
        seed_refund_org(&pool).await;
        let fake = Arc::new(FakeStripe::new());
        let ctx = admin_ctx(pool.clone(), Some(stripe_provider(fake.clone())));

        fake.script("GET", "/v1/invoices", page(vec![invoice_wire()]));
        let unknown = refund::run(&ctx, "refund@example.test", Some("INV-9999"), false, false).await;
        assert!(matches!(unknown, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "No single paid invoice matches that number or id for this account"));

        seed_user(&pool, "ru2", "empty@example.test").await;
        seed_org(&pool, "org_empty").await;
        seed_member(&pool, "org_empty", "ru2", "owner").await;
        seed_billing(&pool, "org_empty", "cus_2", None, Some(1200), None).await;
        fake.script("GET", "/v1/invoices", page(vec![]));
        let none = refund::run(&ctx, "empty@example.test", None, false, false).await;
        assert!(matches!(none, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "This account has no paid invoices"));

        // Usage: --confirm without an invoice.
        assert!(args::parse(&argv(&["billing", "refund", "a@b.test", "--confirm"])).is_none());
        assert!(args::parse(&argv(&["billing", "refund", "a@b.test", "in_1", "extra"])).is_none());
    })
    .await;
}

// Tests 10-11: analytics backfill and model-credit
// requeue.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn backfill_and_requeue() {
    let _url = test_url();
    with_database(|pool| async move {
        rakazo_db::PgJobQueue::new(pool.clone()).migrate().await.unwrap();
        // Three billing accounts: two owned, one ownerless.
        seed_user(&pool, "bu1", "back1@example.test").await;
        seed_org(&pool, "org_back1").await;
        seed_member(&pool, "org_back1", "bu1", "owner").await;
        seed_billing(&pool, "org_back1", "cus_b1", None, Some(1200), None).await;
        seed_org(&pool, "org_back2").await;
        seed_billing(&pool, "org_back2", "cus_b2", None, Some(1200), None).await;
        seed_user(&pool, "bu3", "back3@example.test").await;
        seed_org(&pool, "org_back3").await;
        seed_member(&pool, "org_back3", "bu3", "owner").await;
        seed_billing(&pool, "org_back3", "cus_b3", None, Some(1200), None).await;

        let ctx = admin_ctx(pool.clone(), None);
        let dry = backfill::run_analytics(&ctx, true).await.ok().expect("dry backfill");
        assert_eq!(
            dry.result.text,
            "Would set the billing customer id for 2 of 3 billing accounts; 1 have no owner."
        );
        assert_eq!(dry.result.json["accounts"], 3);
        assert_eq!(dry.result.json["set"], 2);
        assert_eq!(dry.result.json["withoutOwner"], 1);

        // Unconfigured analytics refuses a real run; dry still counts.
        unsafe {
            std::env::remove_var("ANALYTICS_PROVIDER");
            std::env::remove_var("ANALYTICS_KEY");
            std::env::remove_var("ANALYTICS_PSEUDONYM_SECRET");
        }
        let refused = backfill::run_analytics(&ctx, false).await;
        assert!(matches!(refused, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "Product analytics is not configured"));
        unsafe { std::env::set_var("ANALYTICS_PROVIDER", "emulator") };
        let live = backfill::run_analytics(&ctx, false).await.ok().expect("live backfill");
        assert_eq!(
            live.result.text,
            "Set the billing customer id for 2 of 3 billing accounts; 1 have no owner."
        );
        unsafe { std::env::remove_var("ANALYTICS_PROVIDER") };

        // Requeue: one in-window plan, one too old, one connected.
        seed_user(&pool, "rq1", "requeue@example.test").await;
        seed_org(&pool, "org_rq").await;
        seed_member(&pool, "org_rq", "rq1", "owner").await;
        seed_billing(&pool, "org_rq", "cus_rq", Some(1500), None, Some("2030-06-01T00:00:00Z")).await;
        seed_org(&pool, "org_old").await;
        seed_billing(&pool, "org_old", "cus_old", Some(1500), None, Some("2020-01-01T00:00:00Z")).await;
        seed_org(&pool, "org_conn").await;
        seed_billing(&pool, "org_conn", "cus_conn", Some(1500), None, Some("2030-06-01T00:00:00Z")).await;
        sqlx::query(
            r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt") VALUES ('org_conn', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO organization_model_connections (id, "organizationId", provider, "modelId", label, "secretId", ciphertext, "createdAt")
               VALUES ('mc_1', 'org_conn', 'openai', 'gpt-5', 'Key', 'sec_1', 'sealed', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        // Without deployment copy the command refuses.
        unsafe { std::env::remove_var("EMAIL_COPY_DIR") };
        let after = chrono::DateTime::parse_from_rfc3339("2029-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let nocopy = backfill::run_requeue(&ctx, after, None, true).await;
        assert!(matches!(nocopy, Err(rakazo_api::admin::AdminError::Refused(text)) if text == "This deployment has no copy for the model-credit email"));

        // With copy: dry counts, live queues one job.
        let dir = std::env::temp_dir().join(format!("rakazo-rq-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let texts: serde_json::Map<String, Value> = [
            ("subject", "A credit to try a model"),
            ("intro", "Your plan includes a one-time credit."),
            ("button", "Try a model"),
            ("connect", "Connect your own model"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect();
        let mut root = serde_json::Map::new();
        for locale in rakazo_adapters::email::locale::EMAIL_LOCALES {
            root.insert(locale.to_string(), Value::Object(texts.clone()));
        }
        std::fs::write(dir.join("model-credit.json"), Value::Object(root).to_string()).unwrap();
        unsafe { std::env::set_var("EMAIL_COPY_DIR", &dir) };

        let dry = backfill::run_requeue(&ctx, after, None, true).await.ok().expect("dry requeue");
        assert_eq!(dry.result.json["plans"], 1);
        assert_eq!(dry.result.json["queued"], 1);
        assert!(dry.result.text.starts_with("Would queue the model credit for 1 of 1 own-key plans started since 2029-01-01T00:00:00.000Z."), "{}", dry.result.text);

        let before_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        let live = backfill::run_requeue(&ctx, after, None, false).await.ok().expect("live requeue");
        assert!(live.result.text.starts_with("Queued the model credit for 1 of 1 own-key plans"), "{}", live.result.text);
        let after_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after_jobs, before_jobs + 1, "one lifecycle job queued");

        unsafe { std::env::remove_var("EMAIL_COPY_DIR") };
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await;
}

// Test 12: usage errors exit 2 before any settings
// or database; a refusal over a real database exits 1.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn usage_and_refusal_exit_codes() {
    let _url = test_url();
    unsafe { std::env::remove_var("DATABASE_URL") };
    assert_eq!(
        rakazo_api::admin::run(argv(&["credit-cap", "set", "a@b.test", "1.1234567"])).await,
        std::process::ExitCode::from(2)
    );
    assert_eq!(
        rakazo_api::admin::run(argv(&["billing", "refund", "a@b.test", "--confirm"])).await,
        std::process::ExitCode::from(2)
    );
    assert_eq!(
        rakazo_api::admin::run(argv(&["nonsense"])).await,
        std::process::ExitCode::from(2)
    );

    unsafe { std::env::set_var("DATABASE_URL", test_url()) };
    assert_eq!(
        rakazo_api::admin::run(argv(&["credit-cap", "status", "nobody@nowhere.test"])).await,
        std::process::ExitCode::from(1)
    );
    unsafe { std::env::remove_var("DATABASE_URL") };
}
