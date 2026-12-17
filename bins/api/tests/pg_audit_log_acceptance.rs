//! ACC-2 gated PG acceptance: the audit log read, the export route
//! and its refusals (Q1-Q9, X1-X5).

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-audit-log-secret-32charsxx";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
];

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

/// SAFETY: gated tests own the process env and run one at a time.
unsafe fn clear_env() {
    for key in ["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"] {
        unsafe { std::env::remove_var(key) };
    }
}

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: None,
        paired_computers: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

/// (user_id, cookie header, bearer token)
async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Audit User"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    (
        user_id.clone(),
        format!("better-auth.session_token={token}"),
        token,
    )
}

async fn space_of(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("sign-up space")
}

async fn org_of(pool: &PgPool, space_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_one(pool)
        .await
        .expect("space org")
}

async fn add_member(pool: &PgPool, user_id: &str, org: &str, space: &str, role: &str, run: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("member-{user_id}-{run}"))
    .bind(org)
    .bind(user_id)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("sm-{user_id}-{run}"))
    .bind(space)
    .bind(org)
    .bind(user_id)
    .bind(if role == "guest" { "guest" } else { "member" })
    .execute(pool)
    .await
    .unwrap();
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: Option<&str>,
    space: Option<&str>,
    procedure: &str,
    input: Value,
) -> reqwest::Response {
    let mut req = client
        .post(format!("{base}/rpc/{procedure}"))
        .json(&json!({"json": input}));
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    if let Some(space) = space {
        req = req.header("x-rakazo-space-id", space);
    }
    req.send().await.unwrap()
}

async fn rpc_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> Value {
    let res = rpc(client, base, Some(cookie), Some(space), procedure, input).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()["json"].clone()
}

#[allow(clippy::too_many_arguments)]
async fn seed_event(
    pool: &PgPool,
    id: &str,
    org: &str,
    space: Option<&str>,
    actor_id: Option<&str>,
    action: &str,
    actor_type: &str,
    outcome: &str,
    metadata: Value,
    created_at: &str,
) {
    sqlx::query(
        r#"INSERT INTO audit_events
             (id, "organizationId", "spaceId", "actorType", "actorId", action, outcome, metadata, "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::timestamp)"#,
    )
    .bind(id)
    .bind(org)
    .bind(space)
    .bind(actor_type)
    .bind(actor_id)
    .bind(action)
    .bind(outcome)
    .bind(metadata)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

fn event_ids(page: &Value) -> Vec<String> {
    page["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|event| event["id"].as_str().unwrap().to_owned())
        .collect()
}

async fn exported_count(pool: &PgPool, org: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM audit_events WHERE "organizationId" = $1 AND action = 'audit_log.exported'"#,
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Acceptance 1 (Q2-Q4): who may read. Owner and admin see the whole
/// organization; a member only their own events, even when asking
/// for another actor; a guest is refused 403; a former member has
/// no actor at all (401, the signed-out answer).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_access_matrix() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, owner_cookie, _) =
            signup(&client, &base, &format!("audit-owner-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let (member, member_cookie, _) =
            signup(&client, &base, &format!("audit-member-{run}@example.com")).await;
        let (admin, admin_cookie, _) =
            signup(&client, &base, &format!("audit-admin-{run}@example.com")).await;
        let (guest, guest_cookie, _) =
            signup(&client, &base, &format!("audit-guest-{run}@example.com")).await;
        add_member(&pool, &member, &org, &space, "member", &run).await;
        add_member(&pool, &admin, &org, &space, "admin", &run).await;
        add_member(&pool, &guest, &org, &space, "guest", &run).await;
        // A second space in the same organization, and a foreign org.
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name)
               VALUES ('space-audit-2', $1, 'Second') ON CONFLICT DO NOTHING"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "organization" (id, slug, name, "createdAt")
               VALUES ('org-audit-other', 'org-audit-other', 'Other', now())
               ON CONFLICT DO NOTHING"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, org_id, space_id, actor) in [
            ("ev-owner", org.clone(), Some(space.clone()), owner.clone()),
            (
                "ev-member",
                org.clone(),
                Some(space.clone()),
                member.clone(),
            ),
            ("ev-admin", org.clone(), Some(space.clone()), admin.clone()),
            (
                "ev-space2",
                org.clone(),
                Some("space-audit-2".to_owned()),
                owner.clone(),
            ),
            (
                "ev-other",
                "org-audit-other".to_owned(),
                None,
                owner.clone(),
            ),
        ] {
            seed_event(
                &pool,
                id,
                &org_id,
                space_id.as_deref(),
                Some(&actor),
                "tool.call",
                "user",
                "success",
                json!({}),
                "2026-01-01 00:00:00",
            )
            .await;
        }
        let page = rpc_ok(
            &client,
            &base,
            &owner_cookie,
            &space,
            "audit/events",
            json!({}),
        )
        .await;
        let mut ids = event_ids(&page);
        ids.sort();
        assert_eq!(ids, vec!["ev-admin", "ev-member", "ev-owner", "ev-space2"]);
        let page = rpc_ok(
            &client,
            &base,
            &admin_cookie,
            &space,
            "audit/events",
            json!({}),
        )
        .await;
        assert_eq!(event_ids(&page).len(), 4, "admin sees everyone's");
        let page = rpc_ok(
            &client,
            &base,
            &member_cookie,
            &space,
            "audit/events",
            json!({}),
        )
        .await;
        assert_eq!(event_ids(&page), vec!["ev-member"]);
        let page = rpc_ok(
            &client,
            &base,
            &member_cookie,
            &space,
            "audit/events",
            json!({"actorId": owner}),
        )
        .await;
        assert_eq!(
            event_ids(&page),
            vec!["ev-member"],
            "asked-for actor is replaced"
        );
        let res = rpc(
            &client,
            &base,
            Some(&guest_cookie),
            Some(&space),
            "audit/events",
            json!({}),
        )
        .await;
        assert_eq!(res.status(), 403, "guest refused");
        // Former member: membership gone, the guard finds no actor.
        sqlx::query(r#"DELETE FROM space_members WHERE "userId" = $1 AND "spaceId" = $2"#)
            .bind(&member)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
        let res = rpc(
            &client,
            &base,
            Some(&member_cookie),
            Some(&space),
            "audit/events",
            json!({}),
        )
        .await;
        assert_eq!(
            res.status(),
            401,
            "former member is signed out for the space"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 2 (Q6, Q7): three events sharing one timestamp page
/// without skips or repeats; a foreign cursor answers empty.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_pagination() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie, _) =
            signup(&client, &base, &format!("audit-page-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        // evt-01..07 oldest to newest; 04/05/06 share one timestamp.
        let times = [
            "2026-02-01 10:00:00",
            "2026-02-01 10:01:00",
            "2026-02-01 10:02:00",
            "2026-02-01 10:03:00",
            "2026-02-01 10:03:00",
            "2026-02-01 10:03:00",
            "2026-02-01 10:04:00",
        ];
        for (index, at) in times.iter().enumerate() {
            seed_event(
                &pool,
                &format!("evt-{:02}", index + 1),
                &org,
                Some(&space),
                Some(&owner),
                "tool.call",
                "user",
                "success",
                json!({}),
                at,
            )
            .await;
        }
        sqlx::query(
            r#"INSERT INTO "organization" (id, slug, name, "createdAt")
               VALUES ('org-page-other', 'org-page-other', 'Other', now())
               ON CONFLICT DO NOTHING"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_event(
            &pool,
            "evt-foreign",
            "org-page-other",
            None,
            Some(&owner),
            "tool.call",
            "user",
            "success",
            json!({}),
            "2026-02-01 10:00:00",
        )
        .await;
        let expected = vec![
            "evt-07", "evt-06", "evt-05", "evt-04", "evt-03", "evt-02", "evt-01",
        ];
        let mut got: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut input = json!({"limit": 2});
            if let Some(cursor) = &cursor {
                input["cursor"] = json!(cursor);
            }
            let page = rpc_ok(&client, &base, &cookie, &space, "audit/events", input).await;
            got.extend(event_ids(&page));
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(got, expected);
        for foreign in ["evt-foreign", "evt-unknown"] {
            let page = rpc_ok(
                &client,
                &base,
                &cookie,
                &space,
                "audit/events",
                json!({"cursor": foreign}),
            )
            .await;
            assert_eq!(
                event_ids(&page),
                Vec::<String>::new(),
                "foreign cursor {foreign}"
            );
            assert!(page["nextCursor"].is_null());
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 3 (Q1, Q4): the date borders and the validation
/// refusals.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_filters_and_validation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie, _) =
            signup(&client, &base, &format!("audit-filter-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name)
               VALUES ('space-audit-f2', $1, 'Second') ON CONFLICT DO NOTHING"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        seed_event(
            &pool,
            "f-a1",
            &org,
            Some(&space),
            Some(&owner),
            "alpha",
            "user",
            "success",
            json!({}),
            "2026-03-01 10:00:00",
        )
        .await;
        seed_event(
            &pool,
            "f-a2",
            &org,
            Some(&space),
            Some(&owner),
            "beta",
            "user",
            "success",
            json!({}),
            "2026-03-01 11:00:00",
        )
        .await;
        seed_event(
            &pool,
            "f-a3",
            &org,
            Some("space-audit-f2"),
            Some(&owner),
            "alpha",
            "user",
            "success",
            json!({}),
            "2026-03-01 12:00:00",
        )
        .await;
        let ids = |page: &Value| {
            let mut ids = event_ids(page);
            ids.sort();
            ids
        };
        let page = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "audit/events",
            json!({"from": "2026-03-01T11:00:00Z"}),
        )
        .await;
        assert_eq!(ids(&page), vec!["f-a2", "f-a3"], "from is inclusive");
        let page = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "audit/events",
            json!({"to": "2026-03-01T11:00:00Z"}),
        )
        .await;
        assert_eq!(ids(&page), vec!["f-a1"], "to is exclusive");
        let page = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "audit/events",
            json!({"from": "2026-03-01T12:00:00+02:00"}),
        )
        .await;
        assert_eq!(
            ids(&page),
            vec!["f-a1", "f-a2", "f-a3"],
            "offset converts to UTC"
        );
        let page = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "audit/events",
            json!({"action": "alpha"}),
        )
        .await;
        assert_eq!(ids(&page), vec!["f-a1", "f-a3"]);
        let page = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "audit/events",
            json!({"spaceId": "space-audit-f2"}),
        )
        .await;
        assert_eq!(ids(&page), vec!["f-a3"]);
        for input in [
            json!({"limit": 0}),
            json!({"limit": 501}),
            json!({"limit": 1.5}),
            json!({"from": "2026-03-01T10:00:00"}),
            json!({"from": "2026-03-01"}),
            json!({"action": "x".repeat(129)}),
            json!({"cursor": "x".repeat(129)}),
        ] {
            let res = rpc(
                &client,
                &base,
                Some(&cookie),
                Some(&space),
                "audit/events",
                input,
            )
            .await;
            assert_eq!(res.status(), 400, "validation refusal");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 4 (Q8, Q9): unknown enum values fall back and
/// non-scalar metadata values are dropped.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_dto_shaping() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie, _) =
            signup(&client, &base, &format!("audit-dto-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        seed_event(
            &pool,
            "dto-1",
            &org,
            Some(&space),
            Some(&owner),
            "tool.call",
            "wibble",
            "meltdown",
            json!({"keep": "x", "n": 3, "b": true, "z": null, "arr": [1, 2], "obj": {"a": 1}}),
            "2026-01-05 06:07:08.123",
        )
        .await;
        let page = rpc_ok(&client, &base, &cookie, &space, "audit/events", json!({})).await;
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event["actorType"], "system");
        assert_eq!(event["outcome"], "success");
        assert_eq!(event["createdAt"], "2026-01-05T06:07:08.123Z");
        let metadata = event["metadata"].as_object().unwrap();
        let mut keys: Vec<&str> = metadata.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, vec!["b", "keep", "n", "z"]);
        assert_eq!(event["metadata"]["keep"], "x");
        assert_eq!(event["metadata"]["n"], 3);
        // All 18 fields present, null where empty.
        assert_eq!(event.as_object().unwrap().len(), 18);
        assert!(event["targetId"].is_null());
        assert!(event["runId"].is_null());
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

async fn export_get(
    client: &reqwest::Client,
    base: &str,
    headers: &[(&str, &str)],
    query: &str,
) -> reqwest::Response {
    let mut req = client.get(format!("{base}/api/audit-events/export{query}"));
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    req.send().await.unwrap()
}

/// Acceptance 5 (X1, X4, X5): a bearer export streams every row
/// (1,200 seeded plus the export event itself, recorded first),
/// paged at 500 internally; a member exports only their own rows.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_export_stream() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, _cookie, token) =
            signup(&client, &base, &format!("audit-export-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        sqlx::query(
            r#"INSERT INTO audit_events
                 (id, "organizationId", "spaceId", "actorType", "actorId", action, outcome, metadata, "createdAt")
               SELECT 'exp-' || lpad(g::text, 4, '0'), $1, $2, 'user', $3, 'tool.call', 'success', '{}'::jsonb,
                      now() - (1200 - g) * interval '1 second'
               FROM generate_series(1, 1200) AS g"#,
        )
        .bind(&org)
        .bind(&space)
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        let bearer = format!("Bearer {token}");
        let res = export_get(
            &client,
            &base,
            &[("authorization", &bearer), ("x-rakazo-space-id", &space)],
            "",
        )
        .await;
        assert_eq!(res.status(), 200, "export over bearer");
        assert_eq!(res.headers()["cache-control"], "no-store");
        assert_eq!(res.headers()["content-type"], "application/x-ndjson");
        let today = chrono::Utc::now().format("%Y-%m-%d");
        assert_eq!(
            res.headers()["content-disposition"],
            format!("attachment; filename=\"rakazo-audit-log-{today}.jsonl\"")
        );
        let body = res.text().await.unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 1201, "1200 seeded + the export event");
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["action"], "audit_log.exported", "export recorded first, newest");
        let last: Value = serde_json::from_str(lines[lines.len() - 1]).unwrap();
        assert!(first["createdAt"].as_str().unwrap() >= last["createdAt"].as_str().unwrap());
        for line in &lines[1..] {
            let event: Value = serde_json::from_str(line).unwrap();
            assert_eq!(event.as_object().unwrap().len(), 18);
        }
        assert_eq!(exported_count(&pool, &org).await, 1);
        // A member's export contains only their own rows.
        let (member, member_cookie, _) =
            signup(&client, &base, &format!("audit-export-m-{run}@example.com")).await;
        add_member(&pool, &member, &org, &space, "member", &run).await;
        seed_event(&pool, "mine-1", &org, Some(&space), Some(&member), "tool.call", "user", "success", json!({}), "2026-01-06 00:00:00").await;
        let res = export_get(
            &client,
            &base,
            &[("cookie", &member_cookie), ("x-rakazo-space-id", &space)],
            "",
        )
        .await;
        assert_eq!(res.status(), 200, "member export");
        let body = res.text().await.unwrap();
        let lines: Vec<Value> = body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert!(!lines.is_empty());
        assert!(
            lines.iter().all(|event| event["actorId"] == member),
            "member sees only own rows"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}

/// Acceptance 6 (X2, X3): cookie refusals happen before any session
/// read or audit event; signed-out 401; bad filter 400.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_audit_export_refusals() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (owner, cookie, _) =
            signup(&client, &base, &format!("audit-refuse-{run}@example.com")).await;
        let space = space_of(&pool, &owner).await;
        let org = org_of(&pool, &space).await;
        let before = exported_count(&pool, &org).await;
        #[allow(clippy::type_complexity)]
        let cases: Vec<(Vec<(&str, &str)>, &str, u16, &str)> = vec![
            (vec![("cookie", &cookie)], "", 403, "Forbidden"),
            (
                vec![
                    ("cookie", &cookie),
                    ("x-rakazo-space-id", &space),
                    ("origin", "https://evil.example"),
                ],
                "",
                403,
                "Forbidden",
            ),
            (
                vec![
                    ("cookie", &cookie),
                    ("x-rakazo-space-id", &space),
                    ("sec-fetch-site", "cross-site"),
                ],
                "",
                403,
                "Forbidden",
            ),
            (vec![], "", 401, "Unauthorized"),
            (
                vec![("cookie", &cookie), ("x-rakazo-space-id", &space)],
                "?from=2026-01-01",
                400,
                "Invalid filter",
            ),
        ];
        for (headers, query, status, text) in &cases {
            let res = export_get(&client, &base, headers, query).await;
            assert_eq!(res.status().as_u16(), *status, "export refusal {query}");
            assert_eq!(res.headers()["cache-control"], "no-store");
            assert_eq!(res.text().await.unwrap(), *text);
        }
        assert_eq!(
            exported_count(&pool, &org).await,
            before,
            "no export event recorded"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env() };
}
