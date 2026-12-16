//! ORG-1 PostgreSQL acceptance: change signals, security/audit writers,
//! and the system transaction (docs/plans/muse/organizations/
//! ORG-1-change-signals-and-security-log.md, acceptance items 1-11).
//!
//! Gated like the other `*_postgres.rs` suites: every test is
//! `#[ignore]`d and runs only when `TEST_DATABASE_URL` is set (point it
//! at a disposable Postgres, e.g. the rakazo-pg18-test container); when
//! unset the suite passes as skipped. Each test migrates a fresh
//! throwaway database via `migrate_all` (the 0001 base) and drops it
//! after, pass or panic. NOTIFY is database-wide, so run with
//! `--test-threads=1` and collect by unique topic prefix. (The base
//! dump is schema-qualified for `public`/`rakazo_private`, so the old
//! throwaway-schema isolation no longer works; a dedicated database
//! per test replaces it.)
//!
//! Runnable today on the base schema: items 1, 2, 3, 4b, 5, 6, 7, 8a,
//! 9 (record-level substitute), 10, 11, and the system_tx begin branches.
//! The stub-function tests below pin the guard logic by replacing the
//! base dump's `public.app_rls_bypass()` inside the throwaway database
//! only.

use std::collections::BTreeSet;
use std::time::Duration;

use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record, record_in};
use rakazo_db::change_signals::{organization_now, roster};
use rakazo_db::migrate_all;
use rakazo_db::security_events::{Caller, SecurityEvent};
use rakazo_db::space_changes::{pages_scope, preferences_scope, publish, vault_scope};
use rakazo_db::system_tx::{Isolation, begin, is_conflict, lock_name};
use serde_json::{Map, Value};
use sqlx::{
    Acquire, AssertSqlSafe, PgPool, Row,
    postgres::{PgConnectOptions, PgListener, PgPoolOptions},
};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh migrated throwaway database,
/// dropping the database afterwards even when the body panics. The
/// exercise receives the database name as its second argument (unique
/// prefix for lock names, roles and run ids). Copied from
/// pg_row_decoding.rs, prefix `org_foundation_`, TimeZone pinned to UTC.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'org_foundation_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(4).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let check = tokio::spawn({
        let pool = pool.clone();
        let dbname = dbname.clone();
        async move {
            migrate_all(&pool).await.unwrap();
            exercise(pool, dbname).await;
        }
    })
    .await;
    pool.close().await;
    cleanup_public_rows(&admin, &dbname).await;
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

async fn cleanup_public_rows(admin: &PgPool, prefix: &str) {
    let (runs, jobs): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('public.rakazo_runs') IS NOT NULL, to_regclass('public.rakazo_jobs') IS NOT NULL",
    )
    .fetch_one(admin)
    .await
    .unwrap();
    if jobs {
        sqlx::query(
            "DELETE FROM public.rakazo_jobs WHERE starts_with(payload->>'runId', $1)
                OR starts_with(payload->>'outboundId', $2)",
        )
        .bind(format!("run-routine-{prefix}"))
        .bind(prefix)
        .execute(admin)
        .await
        .unwrap();
    }
    if runs {
        sqlx::query(
            "DELETE FROM public.rakazo_runs WHERE starts_with(run_id, $1) OR starts_with(run_id, $2)",
        )
        .bind(prefix)
        .bind(format!("run-routine-{prefix}"))
        .execute(admin)
        .await
        .unwrap();
    }
}

async fn seed_user(pool: &PgPool, id: &str, name: &str, email: &str) {
    sqlx::query("INSERT INTO \"user\" (id, name, email, \"updatedAt\") VALUES ($1, $2, $3, now())")
        .bind(id)
        .bind(name)
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
}

async fn seed_org(pool: &PgPool, id: &str, created: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, $2, $3, $4::timestamptz)",
    )
    .bind(id)
    .bind(format!("Org {id}"))
    .bind(id)
    .bind(created)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(
    pool: &PgPool,
    id: &str,
    org: &str,
    name: &str,
    is_default: bool,
    deleting_at: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO spaces (id, \"organizationId\", name, \"isDefault\", \"deletingAt\") \
         VALUES ($1, $2, $3, $4, $5::timestamptz)",
    )
    .bind(id)
    .bind(org)
    .bind(name)
    .bind(is_default)
    .bind(deleting_at)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, id: &str, org: &str, user: &str, role: &str, created: &str) {
    sqlx::query(
        "INSERT INTO member (id, \"organizationId\", \"userId\", role, \"createdAt\") \
         VALUES ($1, $2, $3, $4, $5::timestamptz)",
    )
    .bind(id)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(created)
    .execute(pool)
    .await
    .unwrap();
}

async fn connect_listener(pool: &PgPool) -> PgListener {
    let mut listener = PgListener::connect_with(pool).await.unwrap();
    listener.listen("rakazo_events").await.unwrap();
    listener
}

fn envelope(notification: &sqlx::postgres::PgNotification) -> (String, String, String) {
    let parsed: Value = serde_json::from_str(notification.payload()).unwrap();
    (
        parsed["topic"].as_str().unwrap().to_owned(),
        parsed["payload"].as_str().unwrap_or_default().to_owned(),
        notification.payload().to_owned(),
    )
}

/// Collect exactly `count` envelopes whose topic starts with `prefix`
/// (NOTIFY is database-wide, so other topics are skipped), within 5 s.
async fn collect_matching(
    listener: &mut PgListener,
    count: usize,
    prefix: &str,
) -> Vec<(String, String)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut found: Vec<(String, String)> = Vec::new();
    while found.len() < count {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let notification = tokio::time::timeout(remaining, listener.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out collecting {count} topics with prefix {prefix:?}; got {found:?}"
                )
            })
            .unwrap();
        let (topic, payload, _raw) = envelope(&notification);
        if topic.starts_with(prefix) {
            found.push((topic, payload));
        }
    }
    found
}

/// Collect every matching topic that arrives within `dur` (absence check).
async fn drain_matching(listener: &mut PgListener, prefix: &str, dur: Duration) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + dur;
    let mut topics = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, listener.recv()).await {
            Ok(Ok(notification)) => {
                let (topic, _payload, _raw) = envelope(&notification);
                if topic.starts_with(prefix) {
                    topics.push(topic);
                }
            }
            Ok(Err(error)) => panic!("listener recv: {error}"),
            Err(_) => break,
        }
    }
    topics
}

struct AuditRow {
    org: String,
    space_id: Option<String>,
    space_name: Option<String>,
    actor_type: String,
    actor_label: Option<String>,
    action: String,
    target_id: Option<String>,
    target_label: Option<String>,
    outcome: String,
    metadata: Value,
    created_text: String,
}

async fn audit_rows(pool: &PgPool) -> Vec<AuditRow> {
    let rows = sqlx::query(
        "SELECT \"organizationId\", \"spaceId\", \"spaceName\", \"actorType\", \"actorLabel\", \
         action, \"targetId\", \"targetLabel\", outcome, metadata, \
         \"createdAt\"::text AS created_text FROM audit_events",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|row| AuditRow {
            org: row.try_get("organizationId").unwrap(),
            space_id: row.try_get("spaceId").unwrap(),
            space_name: row.try_get("spaceName").unwrap(),
            actor_type: row.try_get("actorType").unwrap(),
            actor_label: row.try_get("actorLabel").unwrap(),
            action: row.try_get("action").unwrap(),
            target_id: row.try_get("targetId").unwrap(),
            target_label: row.try_get("targetLabel").unwrap(),
            outcome: row.try_get("outcome").unwrap(),
            metadata: row.try_get("metadata").unwrap(),
            created_text: row.try_get("created_text").unwrap(),
        })
        .collect()
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_events")
        .fetch_one(pool)
        .await
        .unwrap()
}

struct SecurityRow {
    id: String,
    kind: String,
    user_id: Option<String>,
    space_id: Option<String>,
    ip: Option<String>,
    metadata: Value,
}

async fn security_rows(pool: &PgPool) -> Vec<SecurityRow> {
    let rows = sqlx::query(
        "SELECT id, type, \"userId\", \"spaceId\", ip, metadata FROM security_events",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|row| SecurityRow {
            id: row.try_get("id").unwrap(),
            kind: row.try_get("type").unwrap(),
            user_id: row.try_get("userId").unwrap(),
            space_id: row.try_get("spaceId").unwrap(),
            ip: row.try_get("ip").unwrap(),
            metadata: row.try_get("metadata").unwrap(),
        })
        .collect()
}

fn meta(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

fn metadata_keys(row: &AuditRow) -> BTreeSet<String> {
    row.metadata
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}


fn bypass_key(pool: &PgPool) -> String {
    use sqlx::ConnectOptions as _;
    rakazo_db::row_security::rls_bypass_key(Some(pool.connect_options().to_url_lossy().as_str()))
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn roster_listen_wire_topics_empty_payload_no_dedup() {
    with_database(|pool, _schema| async move {
        let mut listener = connect_listener(&pool).await;
        roster(&pool, &["acc1-s1", "acc1-s2"], &["acc1-u1"]);
        let got = collect_matching(&mut listener, 3, "roster-").await;
        let mut topics: Vec<&str> = got.iter().map(|(topic, _)| topic.as_str()).collect();
        topics.sort_unstable();
        // Each topic retries on its own spawn (TS roster-changes), so
        // arrival order is not contractual; the multiset is.
        assert_eq!(
            topics,
            [
                "roster-space:acc1-s1",
                "roster-space:acc1-s2",
                "roster-user:acc1-u1"
            ]
        );
        assert!(got.iter().all(|(_, payload)| payload.is_empty()));

        // No dedup: the same space twice publishes twice.
        roster(&pool, &["acc1-s1", "acc1-s1"], &[]);
        let got = collect_matching(&mut listener, 2, "roster-space:acc1-s1").await;
        assert!(got
            .iter()
            .all(|(topic, payload)| topic == "roster-space:acc1-s1" && payload.is_empty()));
        let extra = drain_matching(&mut listener, "roster-", Duration::from_millis(500)).await;
        assert!(extra.is_empty(), "unexpected extra topics: {extra:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn organization_now_signals_non_guests_once() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-a", "2024-01-01T00:00:00Z").await;
        for (id, name) in [
            ("u-owner", "Owner"),
            ("u-admin", "Admin"),
            ("u-member", "Member"),
            ("u-guest", "Guest"),
            ("u-extra", "Extra"),
        ] {
            seed_user(&pool, id, name, &format!("{id}@example.invalid")).await;
        }
        seed_member(&pool, "m-owner", "org-a", "u-owner", "owner", "2024-01-01T00:00:00Z").await;
        seed_member(&pool, "m-admin", "org-a", "u-admin", "admin", "2024-01-01T00:01:00Z").await;
        seed_member(&pool, "m-member", "org-a", "u-member", "member", "2024-01-01T00:02:00Z").await;
        seed_member(&pool, "m-guest", "org-a", "u-guest", "guest", "2024-01-01T00:03:00Z").await;
        seed_member(&pool, "m-extra", "org-a", "u-extra", "member", "2024-01-01T00:04:00Z").await;

        let mut listener = connect_listener(&pool).await;
        organization_now(&pool, "org-a", &["u-extra"]).await;
        let got = collect_matching(&mut listener, 4, "organization-changes:").await;
        let mut topics: Vec<&str> = got.iter().map(|(topic, _)| topic.as_str()).collect();
        topics.sort_unstable();
        assert_eq!(
            topics,
            [
                "organization-changes:u-admin",
                "organization-changes:u-extra",
                "organization-changes:u-member",
                "organization-changes:u-owner",
            ],
            "u-extra signalled once despite also listing it; u-guest never"
        );
        assert!(got.iter().all(|(_, payload)| payload.is_empty()));
        let extra =
            drain_matching(&mut listener, "organization-changes:", Duration::from_secs(1)).await;
        assert!(extra.is_empty(), "unexpected extra topics: {extra:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn organization_now_guest_only_org_and_also_nonmember() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-gonly", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u-guest9", "Guest Nine", "u-guest9@example.invalid").await;
        seed_member(&pool, "m-g9", "org-gonly", "u-guest9", "guest", "2024-01-01T00:00:00Z").await;

        let mut listener = connect_listener(&pool).await;
        organization_now(&pool, "org-gonly", &[]).await;
        let extra =
            drain_matching(&mut listener, "organization-changes:", Duration::from_secs(1)).await;
        assert!(
            extra.is_empty(),
            "guest-only org must signal nobody, got {extra:?}"
        );

        // The also list is appended unfiltered (TS Set union): a removed
        // member with no member row is still signalled, the guest is not.
        organization_now(&pool, "org-gonly", &["u-removed9"]).await;
        let got = collect_matching(&mut listener, 1, "organization-changes:").await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "organization-changes:u-removed9");
        assert!(got[0].1.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn organization_now_rereads_membership_each_call() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-reread", "2024-01-01T00:00:00Z").await;
        for id in ["u-owner", "u-member", "u-new9"] {
            seed_user(&pool, id, id, &format!("{id}@example.invalid")).await;
        }
        seed_member(&pool, "mr-owner", "org-reread", "u-owner", "owner", "2024-01-01T00:00:00Z").await;
        seed_member(&pool, "mr-member", "org-reread", "u-member", "member", "2024-01-01T00:01:00Z").await;

        let mut listener = connect_listener(&pool).await;
        organization_now(&pool, "org-reread", &[]).await;
        let got = collect_matching(&mut listener, 2, "organization-changes:").await;
        let mut topics: Vec<&str> = got.iter().map(|(topic, _)| topic.as_str()).collect();
        topics.sort_unstable();
        assert_eq!(
            topics,
            ["organization-changes:u-member", "organization-changes:u-owner"]
        );

        seed_member(&pool, "mr-new", "org-reread", "u-new9", "member", "2024-01-02T00:00:00Z").await;
        sqlx::query("DELETE FROM member WHERE \"organizationId\" = $1 AND \"userId\" = $2")
            .bind("org-reread")
            .bind("u-member")
            .execute(&pool)
            .await
            .unwrap();

        organization_now(&pool, "org-reread", &[]).await;
        let got = collect_matching(&mut listener, 2, "organization-changes:").await;
        let mut topics: Vec<&str> = got.iter().map(|(topic, _)| topic.as_str()).collect();
        topics.sort_unstable();
        assert_eq!(
            topics,
            ["organization-changes:u-new9", "organization-changes:u-owner"],
            "second call re-reads membership: new member in, removed member out"
        );
        let extra =
            drain_matching(&mut listener, "organization-changes:", Duration::from_millis(700)).await;
        assert!(extra.is_empty(), "unexpected extra topics: {extra:?}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn vault_scope_publish_reaches_listener() {
    with_database(|pool, _schema| async move {
        let mut listener = connect_listener(&pool).await;
        publish(&pool, &vault_scope("acc3-u1"), SpaceChangeKind::Vault).await;
        publish(&pool, &pages_scope("acc3-u1"), SpaceChangeKind::Pages).await;
        publish(
            &pool,
            &preferences_scope("acc3-u1"),
            SpaceChangeKind::Preferences,
        )
        .await;
        publish(
            &pool,
            rakazo_db::space_changes::DEPLOYMENT_MODEL_SCOPE,
            SpaceChangeKind::DeploymentModel,
        )
        .await;
        let mut got = collect_matching(&mut listener, 4, "space-changes:").await;
        got.sort();
        assert_eq!(
            got,
            [
                (
                    "space-changes:deployment:model".to_string(),
                    "deploymentModel".to_string()
                ),
                (
                    "space-changes:pages:acc3-u1".to_string(),
                    "pages".to_string()
                ),
                (
                    "space-changes:preferences:acc3-u1".to_string(),
                    "preferences".to_string()
                ),
                (
                    "space-changes:vault:acc3-u1".to_string(),
                    "vault".to_string()
                ),
            ],
            "space-change payloads are the kind wire names, not empty (unlike roster)"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn security_record_writes_audit_for_full_member_and_skips_failed_signin() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-a", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u-member", "Member", "u-member@example.invalid").await;
        seed_space(&pool, "space-a-default", "org-a", "Space A", true, None).await;
        seed_member(&pool, "m-member", "org-a", "u-member", "member", "2024-01-01T00:02:00Z").await;

        let caller = Caller {
            ip: Some("203.0.113.7".into()),
            user_agent: Some("TestAgent/1.0".into()),
        };
        let metadata = meta(&[
            ("procedure", text("vault.put")),
            ("kind", text("vault_credential")),
            ("scope", text("space")),
            ("name", text("cred-1")),
        ]);
        let event = SecurityEvent::new("credential.changed", &caller, &metadata)
            .with_user_space(Some("u-member"), Some("space-a-default"));
        rakazo_db::security_events::record(&pool, &event).await;

        let security = security_rows(&pool).await;
        assert_eq!(security.len(), 1);
        assert_eq!(security[0].kind, "credential.changed");
        assert_eq!(security[0].user_id.as_deref(), Some("u-member"));
        assert_eq!(security[0].space_id.as_deref(), Some("space-a-default"));
        assert_eq!(security[0].ip.as_deref(), Some("203.0.113.7"));
        assert_eq!(security[0].metadata["name"], "cred-1");

        let audit = audit_rows(&pool).await;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].org, "org-a");
        assert_eq!(
            audit[0].actor_label.as_deref(),
            Some("u-member@example.invalid")
        );
        assert_eq!(audit[0].space_name.as_deref(), Some("Space A"));
        assert_eq!(audit[0].outcome, "success");
        assert_eq!(audit[0].target_label, None);

        let failed_meta = meta(&[("procedure", text("auth.sign_in"))]);
        let failed = SecurityEvent::new("auth.sign_in.failed", &caller, &failed_meta)
            .with_user_space(Some("u-member"), Some("space-a-default"));
        rakazo_db::security_events::record(&pool, &failed).await;

        let security = security_rows(&pool).await;
        assert_eq!(security.len(), 2);
        assert_eq!(
            security
                .iter()
                .filter(|row| row.kind == "auth.sign_in.failed")
                .count(),
            1
        );
        let audit = audit_rows(&pool).await;
        assert_eq!(audit.len(), 1, "a failed sign-in is never audited");
        assert!(audit.iter().all(|row| row.action != "auth.sign_in.failed"));
    })
    .await;
}

fn audit_event(
    action: &str,
    actor: AuditActor,
    space: Option<&str>,
    user: Option<&str>,
    org: Option<&str>,
    target: Option<AuditTarget>,
    metadata: Map<String, Value>,
) -> AuditEvent {
    let mut event = AuditEvent::new(action, actor);
    event.space_id = space.map(str::to_owned);
    event.user_id = user.map(str::to_owned);
    event.organization_id = org.map(str::to_owned);
    event.target = target;
    event.metadata = metadata;
    event
}

fn four_keys() -> BTreeSet<String> {
    ["kind", "procedure", "scope", "tool"]
        .iter()
        .map(|key| key.to_string())
        .collect()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn audit_destinations_no_space_and_explicit_org() {
    with_database(|pool, _schema| async move {
        for org in ["org-a", "org-b", "org-c"] {
            seed_org(&pool, org, "2024-01-01T00:00:00Z").await;
        }
        seed_user(&pool, "u-multi", "Multi", "u-multi@example.invalid").await;
        seed_member(&pool, "mm-1", "org-a", "u-multi", "owner", "2024-01-01T00:00:00Z").await;
        seed_member(&pool, "mm-2", "org-b", "u-multi", "member", "2024-01-02T00:00:00Z").await;
        seed_member(&pool, "mm-3", "org-c", "u-multi", "guest", "2024-01-03T00:00:00Z").await;

        let target =
            AuditTarget::new("user").with_id(Some("u-multi")).with_label(Some("Person Five"));
        let event = audit_event(
            "user.viewed",
            AuditActor::user("u-multi"),
            None,
            None,
            None,
            Some(target),
            meta(&[("probe", text("x"))]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        let mut orgs: Vec<&str> = rows.iter().map(|row| row.org.as_str()).collect();
        orgs.sort_unstable();
        assert_eq!(orgs, ["org-a", "org-b"], "one named row per non-guest org");
        assert_eq!(
            rows[0].actor_label.as_deref(),
            Some("u-multi@example.invalid")
        );
        assert_eq!(rows[0].target_label.as_deref(), Some("Person Five"));

        let mut explicit = event.clone();
        explicit.organization_id = Some("org-c".into());
        assert!(record(&pool, &explicit).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 3);
        let named = rows.iter().find(|row| row.org == "org-c").unwrap();
        assert_eq!(named.metadata["probe"], "x", "explicit-org row is not withheld");
        assert_eq!(named.target_label.as_deref(), Some("Person Five"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn guest_outsider_vault_row_is_withheld_without_label() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-a", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u-guest6", "Guest Six", "u-guest6@example.invalid").await;
        seed_space(&pool, "space-6", "org-a", "Space Six", false, None).await;
        seed_member(&pool, "m-g6", "org-a", "u-guest6", "guest", "2024-01-01T00:00:00Z").await;

        let target = AuditTarget::new("vault_credential")
            .with_id(Some("item-6"))
            .with_label(Some("Secret Vault Label"));
        let event = audit_event(
            "vault.use",
            AuditActor::bot("bot-6", "Bot Six"),
            Some("space-6"),
            Some("u-guest6"),
            None,
            Some(target),
            meta(&[
                ("procedure", text("vault.put")),
                ("kind", text("vault_credential")),
                ("scope", text("account")),
                ("tool", text("bot")),
                ("name", text("Secret Vault Label")),
                ("loginId", text("item-6")),
            ]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].org, "org-a");
        assert_eq!(
            metadata_keys(&rows[0]),
            four_keys(),
            "withheld row keeps only procedure/kind/scope/tool"
        );
        assert_eq!(rows[0].target_label, None, "withheld row names no target");
        assert_eq!(rows[0].space_name.as_deref(), Some("Space Six"));
        assert_eq!(rows[0].actor_label.as_deref(), Some("Bot Six"));

        let mut explicit = event.clone();
        explicit.organization_id = Some("org-a".into());
        assert!(record(&pool, &explicit).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 2);
        let named = rows
            .iter()
            .find(|row| row.target_label.is_some())
            .expect("explicit-org control row is named");
        assert_eq!(named.target_label.as_deref(), Some("Secret Vault Label"));
        assert_eq!(named.metadata["name"], "Secret Vault Label");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn user_own_account_item_without_personal_org_lands_withheld() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-a", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u-own6b", "Own", "u-own6b@example.invalid").await;
        seed_space(&pool, "space-6b", "org-a", "Space Six B", true, None).await;
        seed_member(&pool, "m-6b", "org-a", "u-own6b", "member", "2024-01-01T00:00:00Z").await;

        let target = AuditTarget::new("vault_credential")
            .with_id(Some("item-6b"))
            .with_label(Some("My Own Secret"));
        let event = audit_event(
            "vault.use",
            AuditActor::user("u-own6b"),
            Some("space-6b"),
            Some("u-own6b"),
            None,
            Some(target),
            meta(&[
                ("procedure", text("vault.put")),
                ("kind", text("vault_credential")),
                ("scope", text("account")),
                ("tool", text("reader")),
                ("name", text("My Own Secret")),
                ("loginId", text("item-6b")),
            ]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].org, "org-a");
        assert_eq!(metadata_keys(&rows[0]), four_keys());
        assert_eq!(rows[0].target_label, None);
        assert_eq!(
            rows[0].actor_label.as_deref(),
            Some("u-own6b@example.invalid"),
            "withholding drops the target label, not the actor label"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn audit_account_vault_own_action_oldest_owned_only() {
    with_database(|pool, _schema| async move {
        for org in ["org-space7", "org-dead7", "org-old7", "org-newer7"] {
            seed_org(&pool, org, "2024-01-01T00:00:00Z").await;
        }
        seed_user(&pool, "u-own7", "Own Seven", "u-own7@example.invalid").await;
        seed_space(&pool, "space-7", "org-space7", "Space Seven", true, None).await;
        seed_space(
            &pool,
            "space-dead7-default",
            "org-dead7",
            "Dead Space",
            true,
            Some("2026-01-01T00:00:00Z"),
        )
        .await;
        seed_space(&pool, "space-old7-default", "org-old7", "Old Space", true, None).await;
        seed_space(
            &pool,
            "space-newer7-default",
            "org-newer7",
            "Newer Space",
            true,
            None,
        )
        .await;
        seed_member(&pool, "m7-space", "org-space7", "u-own7", "member", "2026-01-04T00:00:00Z").await;
        seed_member(&pool, "m7-dead", "org-dead7", "u-own7", "owner", "2026-01-01T00:00:00Z").await;
        seed_member(&pool, "m7-old", "org-old7", "u-own7", "admin,owner", "2026-01-02T00:00:00Z").await;
        seed_member(&pool, "m7-newer", "org-newer7", "u-own7", "member,owner", "2026-01-03T00:00:00Z").await;

        let target = AuditTarget::new("vault_credential")
            .with_id(Some("item-7a"))
            .with_label(Some("Item Seven"));
        let event = audit_event(
            "vault.use",
            AuditActor::user("u-own7"),
            Some("space-7"),
            Some("u-own7"),
            None,
            Some(target),
            meta(&[
                ("scope", text("account")),
                ("procedure", text("vault.put")),
                ("kind", text("vault_credential")),
                ("name", text("Item Seven")),
            ]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 1, "own action lands only in the oldest owned org");
        assert_eq!(rows[0].org, "org-old7");
        assert_eq!(rows[0].target_label.as_deref(), Some("Item Seven"));
        assert_eq!(rows[0].space_name, None);
        assert_eq!(rows[0].space_id.as_deref(), Some("space-7"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn audit_account_vault_bot_for_guest_two_rows_shared_created_at() {
    with_database(|pool, _schema| async move {
        for org in ["org-space7b", "org-old7b", "org-newer7b"] {
            seed_org(&pool, org, "2024-01-01T00:00:00Z").await;
        }
        seed_user(&pool, "u-guest7", "Guest Seven", "u-guest7@example.invalid").await;
        seed_space(&pool, "space-7b", "org-space7b", "Space Seven B", true, None).await;
        seed_space(&pool, "space-old7b-default", "org-old7b", "Old Space", true, None).await;
        seed_space(
            &pool,
            "space-newer7b-default",
            "org-newer7b",
            "Newer Space",
            true,
            None,
        )
        .await;
        seed_member(&pool, "m7b-space", "org-space7b", "u-guest7", "guest", "2024-01-03T00:00:00Z").await;
        seed_member(&pool, "m7b-old", "org-old7b", "u-guest7", "owner", "2024-01-01T00:00:00Z").await;
        seed_member(&pool, "m7b-newer", "org-newer7b", "u-guest7", "owner", "2024-01-02T00:00:00Z").await;

        let target = AuditTarget::new("vault_credential")
            .with_id(Some("item-7b"))
            .with_label(Some("Secret Seven"));
        let event = audit_event(
            "vault.use",
            AuditActor::bot("bot-7", "Bot Seven"),
            Some("space-7b"),
            Some("u-guest7"),
            None,
            Some(target),
            meta(&[
                ("scope", text("account")),
                ("procedure", text("vault.put")),
                ("kind", text("vault_credential")),
                ("tool", text("shell")),
                ("name", text("Secret Seven")),
            ]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 2, "withheld space row plus oldest-owned row");

        let withheld = rows.iter().find(|row| row.org == "org-space7b").unwrap();
        assert_eq!(withheld.space_name.as_deref(), Some("Space Seven B"));
        assert_eq!(withheld.actor_type, "bot");
        assert_eq!(withheld.actor_label.as_deref(), Some("Bot Seven"));
        assert_eq!(metadata_keys(withheld), four_keys());
        assert_eq!(withheld.metadata["tool"], "shell");
        assert_eq!(withheld.target_label, None);

        let personal = rows.iter().find(|row| row.org == "org-old7b").unwrap();
        assert_eq!(personal.target_label.as_deref(), Some("Secret Seven"));
        assert_eq!(personal.space_name, None);
        assert_eq!(personal.metadata["name"], "Secret Seven");
        assert_eq!(
            withheld.created_text, personal.created_text,
            "both rows of one event share one timestamp"
        );
        assert!(rows.iter().all(|row| row.org != "org-newer7b"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn record_in_rollback_invisible_commit_visible() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org8-a", "2024-01-01T00:00:00Z").await;
        seed_org(&pool, "org8-b", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u8", "User Eight", "u8@example.invalid").await;
        seed_space(&pool, "space8", "org8-a", "Space Eight", true, None).await;
        seed_member(&pool, "m8-a", "org8-a", "u8", "member", "2024-01-01T00:00:00Z").await;
        seed_member(&pool, "m8-b", "org8-b", "u8", "member", "2024-01-02T00:00:00Z").await;

        let caller = Caller {
            ip: Some("198.51.100.9".into()),
            user_agent: Some("Agent8/1.0".into()),
        };
        let sec_meta = meta(&[("probe", text("sec8"))]);
        let sec_event = SecurityEvent::new("credential.deleted", &caller, &sec_meta)
            .with_user_space(Some("u8"), Some("space8"));

        let mut tx = begin(&pool, "record_in rollback probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        rakazo_db::security_events::record_in(&mut tx, &sec_event)
            .await
            .unwrap();
        let in_tx: i64 = sqlx::query_scalar("SELECT count(*) FROM security_events")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(in_tx, 1, "row visible inside its own transaction");
        tx.rollback().await.unwrap();
        assert_eq!(security_rows(&pool).await.len(), 0);

        let mut tx = begin(&pool, "record_in commit probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        rakazo_db::security_events::record_in(&mut tx, &sec_event)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows = security_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].id.starts_with("security_"));
        assert_eq!(rows[0].kind, "credential.deleted");
        assert_eq!(rows[0].metadata["probe"], "sec8");

        let target = AuditTarget::new("user")
            .with_id(Some("u8"))
            .with_label(Some("User Eight"));
        let event = audit_event(
            "user.viewed",
            AuditActor::user("u8"),
            None,
            None,
            None,
            Some(target),
            meta(&[("probe", text("audit8"))]),
        );
        let mut tx = begin(&pool, "audit record_in rollback probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        record_in(&mut tx, &bypass_key(&pool), &event).await.unwrap();
        let in_tx: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(in_tx, 2);
        tx.rollback().await.unwrap();
        assert_eq!(audit_count(&pool).await, 0);

        let mut tx = begin(&pool, "audit record_in commit probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        record_in(&mut tx, &bypass_key(&pool), &event).await.unwrap();
        tx.commit().await.unwrap();
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 2);
        let mut orgs: Vec<&str> = rows.iter().map(|row| row.org.as_str()).collect();
        orgs.sort_unstable();
        assert_eq!(orgs, ["org8-a", "org8-b"]);
        assert!(rows.iter().all(|row| {
            row.space_id.is_none()
                && row.target_id.as_deref() == Some("u8")
                && row.outcome == "success"
                && row.metadata["probe"] == "audit8"
        }));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn tool1_audit_rows_keep_their_shape_and_missing_space_drops() {
    with_database(|pool, _schema| async move {
        seed_org(&pool, "org-tool1", "2024-01-01T00:00:00Z").await;
        seed_user(&pool, "u-tool1", "Tool User", "u-tool1@example.invalid").await;
        seed_space(&pool, "sp-tool1", "org-tool1", "Tool Space", true, None).await;
        seed_member(&pool, "mt-1", "org-tool1", "u-tool1", "member", "2024-01-01T00:00:00Z").await;

        let target = AuditTarget::new("tool")
            .with_id(Some("web_search"))
            .with_label(Some("Web Search"));
        let event = audit_event(
            "tool.call",
            AuditActor::bot("helper-1", "Helper Bot"),
            Some("sp-tool1"),
            Some("u-tool1"),
            None,
            Some(target),
            meta(&[
                ("effectId", text("eff-1")),
                ("autoApproved", Value::Bool(true)),
            ]),
        );
        assert!(record(&pool, &event).await);
        let rows = audit_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].space_name.as_deref(), Some("Tool Space"));
        assert_eq!(rows[0].actor_type, "bot");
        assert_eq!(rows[0].actor_label.as_deref(), Some("Helper Bot"));
        assert_eq!(rows[0].target_id.as_deref(), Some("web_search"));
        assert_eq!(rows[0].target_label.as_deref(), Some("Web Search"));
        assert_eq!(rows[0].outcome, "success");
        assert_eq!(rows[0].metadata["effectId"], "eff-1");
        assert_eq!(rows[0].metadata["autoApproved"], true);

        let mut tx = begin(&pool, "tool1 rollback probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        record_in(&mut tx, &bypass_key(&pool), &event).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(audit_count(&pool).await, 1, "rolled-back record_in leaves no row");

        let mut missing = event.clone();
        missing.space_id = Some("sp-missing".into());
        assert!(!record(&pool, &missing).await, "a named-but-absent space drops the event");
        assert_eq!(audit_count(&pool).await, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn serializable_conflict_is_retryable_and_repeat_succeeds() {
    with_database(|pool, _schema| async move {
        sqlx::query(
            "CREATE TABLE org1_conflict_probe (id TEXT PRIMARY KEY, grp TEXT NOT NULL, v INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO org1_conflict_probe (id, grp, v) VALUES ('seed', 'g', 0)")
            .execute(&pool)
            .await
            .unwrap();

        let mut t1 = begin(&pool, "conflict probe t1", Isolation::Serializable)
            .await
            .unwrap();
        let mut t2 = begin(&pool, "conflict probe t2", Isolation::Serializable)
            .await
            .unwrap();
        for tx in [&mut t1, &mut t2] {
            let seen: Vec<i32> =
                sqlx::query_scalar("SELECT v FROM org1_conflict_probe WHERE grp = 'g'")
                    .fetch_all(&mut **tx)
                    .await
                    .unwrap();
            assert_eq!(seen, [0]);
        }
        let insert1 =
            sqlx::query("INSERT INTO org1_conflict_probe (id, grp, v) VALUES ('t1', 'g', 1)")
                .execute(&mut *t1)
                .await;
        let insert2 =
            sqlx::query("INSERT INTO org1_conflict_probe (id, grp, v) VALUES ('t2', 'g', 2)")
                .execute(&mut *t2)
                .await;
        t2.commit().await.unwrap();
        match insert1 {
            Err(error) => assert!(
                is_conflict(&error),
                "insert-time conflict must be retryable: {error:?}"
            ),
            Ok(_) => {
                let error = t1
                    .commit()
                    .await
                    .expect_err("second committer under SSI must conflict");
                assert!(
                    is_conflict(&error),
                    "commit-time conflict must be retryable: {error:?}"
                );
            }
        }
        assert!(insert2.is_ok(), "first committer inserts cleanly: {insert2:?}");

        // Manual whole-operation retry (X1 has no library runner yet):
        // a fresh Serializable attempt of the losing write succeeds.
        let mut retry = begin(&pool, "conflict probe retry", Isolation::Serializable)
            .await
            .unwrap();
        sqlx::query("INSERT INTO org1_conflict_probe (id, grp, v) VALUES ('t1', 'g', 1)")
            .execute(&mut *retry)
            .await
            .unwrap();
        retry.commit().await.unwrap();

        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM org1_conflict_probe ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(ids, ["seed", "t1", "t2"]);

        let dup = sqlx::query("INSERT INTO org1_conflict_probe (id, grp, v) VALUES ('seed', 'g', 9)")
            .execute(&pool)
            .await
            .unwrap_err();
        assert!(
            !is_conflict(&dup),
            "duplicate PK (23505) must not classify as a conflict: {dup:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lock_name_blocks_second_transaction_until_commit() {
    with_database(|pool, schema| async move {
        let name = format!("org-foundation-lock-{schema}");
        let mut holder = begin(&pool, "lock holder", Isolation::ReadCommitted)
            .await
            .unwrap();
        lock_name(&mut holder, &name).await.unwrap();

        let mut conn = pool.acquire().await.unwrap();
        let held: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))")
                .bind(&name)
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert!(!held, "try-lock fails while the holder transaction is open");

        let other: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))")
                .bind(format!("{name}-other"))
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert!(other, "a different lock name is not blocked");

        let mut waiter_conn = pool.acquire().await.unwrap();
        let mut waiter = waiter_conn.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout = '300ms'")
            .execute(&mut *waiter)
            .await
            .unwrap();
        let started = tokio::time::Instant::now();
        let blocked = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
                .bind(&name)
                .fetch_one(&mut *waiter),
        )
        .await;
        let error = match blocked {
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("blocking lock unexpectedly acquired"),
            Err(_) => panic!("blocking lock did not time out within 5 s"),
        };
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("55P03"),
            "lock timeout SQLSTATE: {error:?}"
        );
        drop(waiter);
        drop(waiter_conn);

        holder.commit().await.unwrap();
        let held: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1::text, 0))")
                .bind(&name)
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert!(held, "lock is free after the holder commits");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn system_tx_begin_proceeds_on_base_schema() {
    with_database(|pool, _schema| async move {
        let exists: bool =
            sqlx::query_scalar("SELECT to_regprocedure('app_rls_bypass()') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(exists, "premise: the 0001 base defines app_rls_bypass()");

        let mut tx = begin(&pool, "begin absent-function probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        let bypass: String = sqlx::query_scalar("SELECT current_setting('app.rls_bypass')")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(bypass, "on");
        let space: String = sqlx::query_scalar("SELECT current_setting('app.space_id')")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(space, "");
        let user: String = sqlx::query_scalar("SELECT current_setting('app.user_id')")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(user, "");
        let version: String =
            sqlx::query_scalar("SELECT current_setting('app.vault_access_version')")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(version, "1");
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(one, 1);
        tx.rollback().await.unwrap();

        // RLS enabled on audit_events: the superuser owner pool still
        // skips the proof (row security does not apply to it) and begin
        // proceeds.
        sqlx::query("ALTER TABLE audit_events ENABLE ROW LEVEL SECURITY")
            .execute(&pool)
            .await
            .unwrap();
        let tx = begin(&pool, "begin absent-function rls probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn system_tx_begin_applies_isolation_level_and_local_utc() {
    with_database(|pool, schema| async move {
        let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");

        // A serializable session default discriminates the ReadCommitted
        // override (the server default is already read committed).
        let serial_pool = PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET default_transaction_isolation TO 'serializable'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options.clone().database(&schema))
            .await
            .unwrap();
        let mut tx = begin(&serial_pool, "isolation rc probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        let level: String =
            sqlx::query_scalar("SELECT current_setting('transaction_isolation')")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(level, "read committed");
        tx.rollback().await.unwrap();
        serial_pool.close().await;

        let mut tx = begin(&pool, "isolation serializable probe", Isolation::Serializable)
            .await
            .unwrap();
        let level: String =
            sqlx::query_scalar("SELECT current_setting('transaction_isolation')")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(level, "serializable");
        tx.rollback().await.unwrap();

        // begin sets TIME ZONE only for its transaction (SET LOCAL).
        let tz_pool = PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET TIME ZONE 'Pacific/Auckland'")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options.database(&schema).options([("TimeZone", "UTC")]))
            .await
            .unwrap();
        let zone: String = sqlx::query_scalar("SHOW TimeZone")
            .fetch_one(&tz_pool)
            .await
            .unwrap();
        assert_eq!(zone, "Pacific/Auckland");
        let mut tx = begin(&tz_pool, "tz probe", Isolation::ReadCommitted)
            .await
            .unwrap();
        let zone: String = sqlx::query_scalar("SHOW TimeZone")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(zone, "UTC");
        tx.rollback().await.unwrap();
        let zone: String = sqlx::query_scalar("SHOW TimeZone")
            .fetch_one(&tz_pool)
            .await
            .unwrap();
        assert_eq!(zone, "Pacific/Auckland", "SET LOCAL ends with the transaction");
        tz_pool.close().await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn system_tx_begin_errors_when_bypass_function_returns_false() {
    with_database(|pool, schema| async move {
        // Constant stub replacing the base dump's function inside this
        // throwaway database only: the real TS body reads
        // rakazo_private.rls_bypass_keys.
        sqlx::query(
            "CREATE OR REPLACE FUNCTION app_rls_bypass() RETURNS boolean LANGUAGE sql STABLE AS $$SELECT false$$",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ALTER TABLE audit_events ENABLE ROW LEVEL SECURITY")
            .execute(&pool)
            .await
            .unwrap();
        let exists: bool =
            sqlx::query_scalar("SELECT to_regprocedure('app_rls_bypass()') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(exists, "premise: stub resolves");
        let proved: bool = sqlx::query_scalar("SELECT app_rls_bypass()")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!proved);

        // The proof branch only fires for a login row security actually
        // applies to: a restricted role. Superusers bypass RLS even with
        // FORCE ROW LEVEL SECURITY, so row_security_active is false for
        // the owner pool and begin would take the guarded skip instead.
        let role = format!(
            "rakazo_probe_{}",
            schema.trim_start_matches("org_foundation_")
        );
        sqlx::query(AssertSqlSafe(format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'probe-pw' NOSUPERUSER NOBYPASSRLS"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA public TO {role}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let restricted_options: PgConnectOptions = test_url()
            .parse::<PgConnectOptions>()
            .expect("parse TEST_DATABASE_URL")
            .username(&role)
            .password("probe-pw")
            .database(&schema);
        let restricted_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(restricted_options)
            .await
            .unwrap();

        match begin(&restricted_pool, "stub false probe", Isolation::ReadCommitted).await {
            Err(sqlx::Error::Configuration(message)) => {
                assert!(
                    message.to_string().contains("requires the database system context"),
                    "got: {message}"
                );
            }
            Err(error) => panic!("expected Configuration error, got {error:?}"),
            Ok(_) => panic!("begin unexpectedly succeeded with a false bypass proof"),
        }
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&restricted_pool)
            .await
            .unwrap();
        assert_eq!(one, 1, "pool still usable after a refused begin");
        restricted_pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "REVOKE ALL ON SCHEMA public FROM {role}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!("DROP ROLE {role}")))
            .execute(&pool)
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn system_tx_begin_proceeds_when_bypass_function_returns_true() {
    with_database(|pool, schema| async move {
        sqlx::query(
            "CREATE OR REPLACE FUNCTION app_rls_bypass() RETURNS boolean LANGUAGE sql STABLE AS $$SELECT true$$",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("ALTER TABLE audit_events ENABLE ROW LEVEL SECURITY")
            .execute(&pool)
            .await
            .unwrap();
        // Restricted login, as in the false-stub test: only a login row
        // security applies to takes the proof branch.
        let role = format!(
            "rakazo_probe_{}",
            schema.trim_start_matches("org_foundation_")
        );
        sqlx::query(AssertSqlSafe(format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'probe-pw' NOSUPERUSER NOBYPASSRLS"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA public TO {role}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let restricted_options: PgConnectOptions = test_url()
            .parse::<PgConnectOptions>()
            .expect("parse TEST_DATABASE_URL")
            .username(&role)
            .password("probe-pw")
            .database(&schema);
        let restricted_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(restricted_options)
            .await
            .unwrap();

        for (isolation, expected) in [
            (Isolation::ReadCommitted, "read committed"),
            (Isolation::Serializable, "serializable"),
        ] {
            let mut tx = begin(&restricted_pool, "stub true probe", isolation)
                .await
                .unwrap();
            let proved: bool = sqlx::query_scalar("SELECT app_rls_bypass()")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            assert!(proved);
            let level: String =
                sqlx::query_scalar("SELECT current_setting('transaction_isolation')")
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
            assert_eq!(level, expected);
            let zone: String = sqlx::query_scalar("SHOW TimeZone")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            assert_eq!(zone, "UTC");
            tx.rollback().await.unwrap();
        }
        restricted_pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "REVOKE ALL ON SCHEMA public FROM {role}"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!("DROP ROLE {role}")))
            .execute(&pool)
            .await
            .unwrap();
    })
    .await;
}
