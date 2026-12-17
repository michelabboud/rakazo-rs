//! ORG-3 gated PG acceptance: organization invitations
//! over Postgres (plan tests 1-14). Covers the create /
//! cancel / preview / accept procedures, the daily email
//! limits, and the invitation mail. Each test runs in its
//! own template database copy.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::{EmulatorEmail, SharedMailer};
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthMailQueue;
use rakazo_api::rpc_orgs_pg::{OrgsPgState, router_with_guard};
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

/// HMAC-SHA256 (key = hex HMAC-SHA256(secret, "organization-
/// invitation-recipient"), msg = "person@example.test") for
/// secret "test-secret", computed with openssl.
const RECIPIENT_PERSON: &str =
    "1450f77781a1cb8dcb693a2d404a7028c79dcb10677c895fb395290b1b8fa8f2";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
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

fn actor(user: &str, space: &str, email: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: email.into(),
        is_deployment_owner: false,
    }
}

fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>, mail: AuthMailQueue, sends_email: bool) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        let ctx = ActorContext {
            actor,
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        tokens.insert(token.to_owned(), ctx);
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(
        OrgsPgState::new(
            pool.clone(),
            "https://example.test".to_string(),
            mail,
            "test-secret".to_string(),
            sends_email,
        ),
        guard,
    )
}

fn emulator_queue() -> (Arc<EmulatorEmail>, AuthMailQueue) {
    let emu = Arc::new(EmulatorEmail::new());
    let shared: SharedMailer = emu.clone();
    (emu, AuthMailQueue::new(shared))
}

async fn post(
    app: &axum::Router,
    token: &str,
    space: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-rakazo-space-id", space)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).expect("body is JSON"),
    )
}

async fn create_invite(
    app: &axum::Router,
    token: &str,
    space: &str,
    org: &str,
    email: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        space,
        "/rpc/organizations/invitations/create",
        json!({ "organizationId": org, "email": email }),
    )
    .await
}

async fn preview_invite(
    app: &axum::Router,
    token: &str,
    space: &str,
    invitation: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        space,
        "/rpc/organizations/invitations/preview",
        json!({ "invitationId": invitation }),
    )
    .await
}

async fn accept_invite(
    app: &axum::Router,
    token: &str,
    space: &str,
    invitation: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        space,
        "/rpc/organizations/invitations/accept",
        json!({ "invitationId": invitation }),
    )
    .await
}

async fn cancel_invite(
    app: &axum::Router,
    token: &str,
    space: &str,
    org: &str,
    invitation: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        space,
        "/rpc/organizations/invitations/cancel",
        json!({ "organizationId": org, "invitationId": invitation }),
    )
    .await
}

async fn add_user(pool: &PgPool, user: &str, name: &str, email: &str, verified: bool) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(email)
    .bind(verified)
    .execute(pool)
    .await
    .unwrap();
}

/// An organization whose default space has the organization
/// id (the ORG-2 fixture convention), with the owner's
/// member and space-member rows.
async fn add_org(pool: &PgPool, tag: &str, owner: &str, org_name: &str) -> String {
    let run = nonce();
    let org = format!("org-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind(org_name)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("member-{org}"))
    .bind(&org)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
           VALUES ($1, $1, 'Default', true, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $2, $3, 'owner', now())"#,
    )
    .bind(format!("sm-{org}"))
    .bind(&org)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    org
}

/// A member row inserted after the default space exists
/// fires the trigger that joins them to it; remove that
/// row so fixtures start from TS's post-join shape.
async fn add_member(pool: &PgPool, org: &str, user: &str, role: &str) -> String {
    let member_id = format!("member-{org}-{user}");
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&member_id)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#,
    )
    .bind(&member_id)
    .execute(pool)
    .await
    .unwrap();
    member_id
}

async fn add_space_member(pool: &PgPool, org: &str, space: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn invitation_of(pool: &PgPool, org: &str, email: &str) -> Option<(String, String)> {
    sqlx::query_as(
        r#"SELECT id, status FROM invitation
           WHERE "organizationId" = $1 AND lower(email) = lower($2)
           ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(org)
    .bind(email)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn pending_invitation_id(pool: &PgPool, org: &str, email: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT id FROM invitation
           WHERE "organizationId" = $1 AND email = $2 AND status = 'pending'
           ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(org)
    .bind(email)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn security_sent_count(pool: &PgPool, user: Option<&str>, recipient: Option<&str>) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM security_events
           WHERE type = 'organization.invitation.sent'
             AND ($1::text IS NULL OR "userId" = $1)
             AND ($2::text IS NULL OR metadata ->> 'recipient' = $2)"#,
    )
    .bind(user)
    .bind(recipient)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn invitation_id_of(url: &Value) -> String {
    url["json"]["url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string()
}

/// Plan tests 1-2 (I10, I23-I26): the owner invites, the
/// second account previews and accepts: one member, one
/// own "Personal" space, no default-space row, the
/// invitation used, and after a remount the person sees
/// only their space in the organization.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_happy_path() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        let invitee = format!("invitee-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        add_user(&pool, &invitee, "Ivan Invitee", "person@example.test", true).await;
        let org = add_org(&pool, "happy", &owner, "Happy Org").await;
        // The invitee's own pre-join home, their actor space.
        let home = add_org(&pool, "home", &invitee, "Ivan Home").await;
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("invitee-tok", actor(&invitee, &home, "person@example.test")),
            ],
            queue,
            true,
        );

        let (status, created) =
            create_invite(&app, "owner-tok", &org, &org, "Person@Example.Test").await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(created["json"]["emailed"], true);
        let invitation_id = invitation_id_of(&created);
        assert_eq!(emu.sent_count(), 1);
        assert_eq!(
            invitation_of(&pool, &org, "person@example.test").await,
            Some((invitation_id.clone(), "pending".to_string()))
        );
        assert_eq!(
            security_sent_count(&pool, Some(&owner), Some(RECIPIENT_PERSON)).await,
            1
        );

        let (status, preview) =
            preview_invite(&app, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["json"]["organizationName"], "Happy Org");
        assert_eq!(preview["json"]["inviterName"], "Olivia Owner");

        let (status, accepted) =
            accept_invite(&app, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        let own_space = accepted["json"]["spaceId"].as_str().unwrap().to_string();
        assert_ne!(own_space, org);

        let member: (String, String) = sqlx::query_as(
            r#"SELECT id, role FROM member
               WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(member.1, "member");
        // The trigger's default-space row is gone (I24).
        let trigger_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE id = 'default-space-member:' || $1"#,
        )
        .bind(&member.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(trigger_rows, 0);
        let in_default: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(in_default, 0);
        // Their own space: "Personal", not default, owned.
        let space: (String, bool, Option<String>) = sqlx::query_as(
            r#"SELECT name, "isDefault", "createdByUserId" FROM spaces WHERE id = $1"#,
        )
        .bind(&own_space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(space, ("Personal".to_string(), false, Some(invitee.clone())));
        let membership: (String,) = sqlx::query_as(
            r#"SELECT role FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&own_space)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(membership.0, "owner");
        let memory_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM memory_documents
               WHERE "spaceId" = $1 AND "userId" = $2 AND path = 'MEMORY.md'"#,
        )
        .bind(&own_space)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(memory_rows, 1);
        let pref_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM notification_preferences
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&own_space)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pref_rows, 1);
        assert_eq!(
            invitation_of(&pool, &org, "person@example.test").await,
            Some((invitation_id.clone(), "accepted".to_string()))
        );

        // After a remount ("restart"), the organization
        // list shows them only their own space.
        let (_emu2, queue2) = emulator_queue();
        let app2 = mount(
            &pool,
            vec![("invitee-tok", actor(&invitee, &own_space, "person@example.test"))],
            queue2,
            true,
        );
        let (status, list) = post(
            &app2,
            "invitee-tok",
            &own_space,
            "/rpc/organizations/list",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let entries = list["json"]["organizations"].as_array().unwrap();
        let entry = entries
            .iter()
            .find(|e| e["id"].as_str() == Some(org.as_str()))
            .expect("joined organization is listed");
        assert_eq!(entry["spaceIds"], json!([own_space]));
    })
    .await;
}

/// Plan test 3 (I10, I16): a second invitation to the same
/// address replaces the first; the old link is dead.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_renewal_kills_old_link() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "renew", &owner, "Renew Org").await;
        let (_emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            false,
        );
        let (status, first) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let first_id = invitation_id_of(&first);
        let (status, second) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let second_id = invitation_id_of(&second);
        assert_ne!(first_id, second_id);
        let first_status: String = sqlx::query_scalar(
            r#"SELECT status FROM invitation WHERE id = $1"#,
        )
        .bind(&first_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(first_status, "canceled");
        assert_eq!(
            pending_invitation_id(&pool, &org, "person@example.test").await,
            Some(second_id)
        );

        // The old link previews as the one not-found answer.
        let invitee = format!("invitee-{}", nonce());
        add_user(&pool, &invitee, "Ivan", "person@example.test", true).await;
        let home = add_org(&pool, "home2", &invitee, "Ivan Home").await;
        let (_emu2, queue2) = emulator_queue();
        let app2 = mount(
            &pool,
            vec![("invitee-tok", actor(&invitee, &home, "person@example.test"))],
            queue2,
            false,
        );
        let (status, body) = preview_invite(&app2, "invitee-tok", &home, &first_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "NOT_FOUND");
        assert_eq!(body["message"], "This invitation is invalid or has expired");
    })
    .await;
}

/// Plan test 4 (I9): at most 50 pending unexpired
/// invitations per organization. The 51st address is
/// refused, an address among the 50 is renewed, and an
/// expired row stops counting.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_pending_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "limit", &owner, "Limit Org").await;
        let (_emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            false,
        );
        for i in 0..50 {
            let (status, body) = create_invite(
                &app,
                "owner-tok",
                &org,
                &org,
                &format!("guest{i}@example.test"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "invite {i}: {body}");
        }
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "extra@example.test").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Too many pending invitations; cancel some or wait for them to expire"
        );
        assert_eq!(invitation_of(&pool, &org, "extra@example.test").await, None);
        // An address among the 50 renews instead.
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "guest7@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Expire one pending row: a new address fits again.
        sqlx::query(
            r#"UPDATE invitation SET "expiresAt" = now() - interval '1 hour'
               WHERE id = (SELECT id FROM invitation
                           WHERE "organizationId" = $1 AND email = 'guest8@example.test'
                             AND status = 'pending')"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "extra@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    })
    .await;
}

/// Plan test 5 (I6, I8): three invitation emails to one
/// address across two organizations; the fourth call
/// returns the pending link unsent and writes nothing,
/// and with no pending invitation a new one is created
/// unsent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_recipient_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner_a = format!("owner-a-{}", nonce());
        let owner_b = format!("owner-b-{}", nonce());
        add_user(&pool, &owner_a, "Anna A", "anna@example.test", true).await;
        add_user(&pool, &owner_b, "Bob B", "bob@example.test", true).await;
        let org_a = add_org(&pool, "limita", &owner_a, "Org A").await;
        let org_b = add_org(&pool, "limitb", &owner_b, "Org B").await;
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![
                ("a-tok", actor(&owner_a, &org_a, "anna@example.test")),
                ("b-tok", actor(&owner_b, &org_b, "bob@example.test")),
            ],
            queue,
            true,
        );
        let email = "person@example.test";
        let (status, first) = create_invite(&app, "a-tok", &org_a, &org_a, email).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["json"]["emailed"], true);
        let (status, second) = create_invite(&app, "b-tok", &org_b, &org_b, email).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["json"]["emailed"], true);
        let b_first_id = invitation_id_of(&second);
        let (status, third) = create_invite(&app, "a-tok", &org_a, &org_a, email).await;
        assert_eq!(status, StatusCode::OK, "{third}");
        assert_eq!(third["json"]["emailed"], true);
        assert_eq!(security_sent_count(&pool, None, Some(RECIPIENT_PERSON)).await, 3);

        // Fourth call: the pending link comes back, unsent,
        // with nothing written.
        let (status, fourth) = create_invite(&app, "b-tok", &org_b, &org_b, email).await;
        assert_eq!(status, StatusCode::OK, "{fourth}");
        assert_eq!(fourth["json"]["emailed"], false);
        assert_eq!(invitation_id_of(&fourth), b_first_id);
        assert_eq!(security_sent_count(&pool, None, Some(RECIPIENT_PERSON)).await, 3);
        assert_eq!(emu.sent_count(), 3);

        // Without a pending invitation, a new one is
        // created and still not emailed.
        let (status, cancelled) =
            cancel_invite(&app, "b-tok", &org_b, &org_b, &b_first_id).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        let (status, fifth) = create_invite(&app, "b-tok", &org_b, &org_b, email).await;
        assert_eq!(status, StatusCode::OK, "{fifth}");
        assert_eq!(fifth["json"]["emailed"], false);
        assert_ne!(invitation_id_of(&fifth), b_first_id);
        assert_eq!(
            pending_invitation_id(&pool, &org_b, email).await,
            Some(invitation_id_of(&fifth))
        );
        assert_eq!(security_sent_count(&pool, None, Some(RECIPIENT_PERSON)).await, 3);
    })
    .await;
}

/// Plan test 6 (I7, I11): one inviter sends at most 50
/// invitation emails in 24 hours. The next is refused
/// with 429 and stores nothing; canceling does not reset
/// the count because the security rows outlive it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_inviter_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "sender", &owner, "Sender Org").await;
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            true,
        );
        for i in 0..50 {
            let (status, body) = create_invite(
                &app,
                "owner-tok",
                &org,
                &org,
                &format!("rcpt{i}@example.test"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "invite {i}: {body}");
            assert_eq!(body["json"]["emailed"], true, "invite {i}: {body}");
        }
        assert_eq!(emu.sent_count(), 50);
        assert_eq!(security_sent_count(&pool, Some(&owner), None).await, 50);

        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "rcpt51@example.test").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "TOO_MANY_REQUESTS");
        assert_eq!(
            body["message"],
            "Too many invitations today; try again tomorrow"
        );
        assert_eq!(invitation_of(&pool, &org, "rcpt51@example.test").await, None);
        assert_eq!(security_sent_count(&pool, Some(&owner), None).await, 50);

        // Canceling every pending invitation resets nothing.
        sqlx::query(
            r#"UPDATE invitation SET status = 'canceled'
               WHERE "organizationId" = $1 AND status = 'pending'"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "rcpt51@example.test").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(invitation_of(&pool, &org, "rcpt51@example.test").await, None);
    })
    .await;
}

/// Plan test 6 boundary (I6, I7): security rows older
/// than 24 hours do not count toward either daily limit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_old_security_rows_do_not_count() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "aged", &owner, "Aged Org").await;
        // 50 sends by this inviter and 3 to this address,
        // all 25 hours old (rows are append-only; the aged
        // history is inserted as it stood then).
        for i in 0..53 {
            let (user, recipient) = if i < 50 {
                (owner.clone(), format!("old{i}@example.test"))
            } else {
                ("someone-else".to_string(), RECIPIENT_PERSON.to_string())
            };
            sqlx::query(
                r#"INSERT INTO security_events (id, type, "userId", metadata, "createdAt")
                   VALUES ('sec-old-' || $1, 'organization.invitation.sent', $2,
                           jsonb_build_object('organizationId', 'gone', 'recipient', $3),
                           now() - interval '25 hours')"#,
            )
            .bind(i.to_string())
            .bind(&user)
            .bind(&recipient)
            .execute(&pool)
            .await
            .unwrap();
        }
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            true,
        );
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], true);
        assert_eq!(emu.sent_count(), 1);
        assert_eq!(security_sent_count(&pool, Some(&owner), None).await, 51);
    })
    .await;
}

/// Plan tests 7-8 (I5, I13): an unverified inviter stores
/// the invitation without email or a security row; a
/// failing provider answers emailed:false and the
/// invitation (and its counted send) stands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_unverified_inviter_and_provider_failure() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // Unverified inviter.
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Uma Unverified", "uma@example.test", false).await;
        let org = add_org(&pool, "unverified", &owner, "Unverified Org").await;
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "uma@example.test"))],
            queue,
            true,
        );
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], false);
        assert!(invitation_of(&pool, &org, "person@example.test").await.is_some());
        assert_eq!(security_sent_count(&pool, Some(&owner), None).await, 0);
        assert_eq!(emu.sent_count(), 0);

        // Provider failure on a verified inviter.
        let owner2 = format!("owner2-{}", nonce());
        add_user(&pool, &owner2, "Victor Verified", "victor@example.test", true).await;
        let org2 = add_org(&pool, "failing", &owner2, "Failing Org").await;
        let (emu2, queue2) = emulator_queue();
        emu2.fail_next_sends(1);
        let app2 = mount(
            &pool,
            vec![("owner-tok", actor(&owner2, &org2, "victor@example.test"))],
            queue2,
            true,
        );
        let (status, body) =
            create_invite(&app2, "owner-tok", &org2, &org2, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], false);
        assert!(invitation_of(&pool, &org2, "person@example.test").await.is_some());
        // The send was allowed and counted in the transaction;
        // the failed delivery after commit does not uncount it.
        assert_eq!(security_sent_count(&pool, Some(&owner2), None).await, 1);
    })
    .await;
}

/// Plan test 9 (I17-I19, I21): wrong account, unverified
/// account with and without a mail provider, a domain
/// allowlist added meanwhile, and an account being
/// deleted — exact codes and messages, and the
/// invitation stays pending through each refusal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_accept_gates() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "gates", &owner, "Gates Org").await;
        // The invitee starts unverified.
        let invitee = format!("invitee-{}", nonce());
        add_user(&pool, &invitee, "Ivan Invitee", "person@example.test", false).await;
        let home = add_org(&pool, "gatehome", &invitee, "Ivan Home").await;
        let stranger = format!("stranger-{}", nonce());
        add_user(&pool, &stranger, "Sue Stranger", "sue@example.test", true).await;
        let stranger_home = add_org(&pool, "strangerhome", &stranger, "Sue Home").await;

        let (_emu, queue) = emulator_queue();
        let app_off = mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("invitee-tok", actor(&invitee, &home, "person@example.test")),
                ("stranger-tok", actor(&stranger, &stranger_home, "sue@example.test")),
            ],
            queue,
            false,
        );
        let (status, created) =
            create_invite(&app_off, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let invitation_id = invitation_id_of(&created);

        // Wrong account: the mismatch answer, pending kept.
        let (status, body) = preview_invite(&app_off, "stranger-tok", &stranger_home, &invitation_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "INVITATION_EMAIL_MISMATCH");
        assert_eq!(
            body["message"],
            "Sign in with the email address this invitation was sent to"
        );
        let (status, body) = accept_invite(&app_off, "stranger-tok", &stranger_home, &invitation_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "INVITATION_EMAIL_MISMATCH");
        assert_eq!(
            pending_invitation_id(&pool, &org, "person@example.test").await,
            Some(invitation_id.clone())
        );

        // Unverified invitee with a mail provider: refused.
        let (_emu2, queue2) = emulator_queue();
        let app_on = mount(
            &pool,
            vec![("invitee-tok", actor(&invitee, &home, "person@example.test"))],
            queue2,
            true,
        );
        let (status, body) = preview_invite(&app_on, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_NOT_VERIFIED");
        assert_eq!(
            body["message"],
            "Verify your email address to accept this invitation"
        );

        // Without a mail provider the verified check is off.
        let (status, body) = preview_invite(&app_off, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A domain allowlist added meanwhile refuses the
        // invitee, in the invitee's words.
        sqlx::query(
            r#"UPDATE organization SET "allowedDomains" = ARRAY['other.test']
               WHERE id = $1"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = preview_invite(&app_off, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_DOMAIN_NOT_ALLOWED");
        assert_eq!(
            body["message"],
            "Your email domain is not allowed to join this organization"
        );
        sqlx::query(r#"UPDATE organization SET "allowedDomains" = ARRAY[]::text[] WHERE id = $1"#)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();

        // An account being deleted joins nothing.
        sqlx::query(
            r#"INSERT INTO leases (key, fence, "expiresAt")
               VALUES ($1, nextval('leases_fence_seq'), now() + interval '1 hour')"#,
        )
        .bind(format!("account-deletion:{invitee}"))
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = accept_invite(&app_off, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Your account is being deleted");
        assert_eq!(
            pending_invitation_id(&pool, &org, "person@example.test").await,
            Some(invitation_id.clone())
        );
        sqlx::query("DELETE FROM leases WHERE key = $1")
            .bind(format!("account-deletion:{invitee}"))
            .execute(&pool)
            .await
            .unwrap();

        // A deleting default space reads as the one
        // not-found answer at accept (I16's live check).
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = accept_invite(&app_off, "invitee-tok", &home, &invitation_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "This invitation is invalid or has expired");
        assert_eq!(
            pending_invitation_id(&pool, &org, "person@example.test").await,
            Some(invitation_id)
        );
    })
    .await;
}

/// Plan test 10 (I23, I25): a guest accepts: the role
/// changes, their spaces stay, and a new own space
/// comes. At 32 spaces of the organization they land in
/// the first of them instead.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_guest_accepts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "guestorg", &owner, "Guest Org").await;
        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test", true).await;
        let guest_home = add_org(&pool, "guesthome", &guest, "Gina Home").await;
        add_member(&pool, &org, &guest, "guest").await;
        // One shared space the guest already belongs to.
        let shared = format!("shared-{}", nonce());
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
               VALUES ($1, $2, 'Shared', now())"#,
        )
        .bind(&shared)
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        add_space_member(&pool, &org, &shared, &guest, "member").await;

        let (_emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("guest-tok", actor(&guest, &guest_home, "gina@example.test")),
            ],
            queue,
            false,
        );
        let (status, created) =
            create_invite(&app, "owner-tok", &org, &org, "gina@example.test").await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let (status, accepted) =
            accept_invite(&app, "guest-tok", &guest_home, &invitation_id_of(&created)).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        let own_space = accepted["json"]["spaceId"].as_str().unwrap().to_string();
        assert_ne!(own_space, shared);
        assert_ne!(own_space, org);
        let role: String = sqlx::query_scalar(
            r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&guest)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(role, "member");
        // The guest space stays, and the own space joins it.
        let spaces: Vec<String> = sqlx::query_scalar(
            r#"SELECT "spaceId" FROM space_members
               WHERE "organizationId" = $1 AND "userId" = $2 ORDER BY "spaceId""#,
        )
        .bind(&org)
        .bind(&guest)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(spaces.len(), 2);
        assert!(spaces.contains(&shared));
        assert!(spaces.contains(&own_space));

        // At the 32-space cap: land in the oldest space.
        let capped = format!("capped-{}", nonce());
        add_user(&pool, &capped, "Cleo Capped", "cleo@example.test", true).await;
        let capped_home = add_org(&pool, "cappedhome", &capped, "Cleo Home").await;
        add_member(&pool, &org, &capped, "guest").await;
        let mut first_space = String::new();
        for i in 0..32 {
            let space = format!("cap-{i}-{}", nonce());
            if i == 0 {
                first_space = space.clone();
            }
            // Oldest first: space 0 carries the earliest stamp.
            sqlx::query(
                r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
                   VALUES ($1, $2, $3, now() - make_interval(hours => $4))"#,
            )
            .bind(&space)
            .bind(&org)
            .bind(&space)
            .bind(200 - i)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO space_members
                     ("id", "spaceId", "organizationId", "userId", role, "createdAt")
                   VALUES ($1, $2, $3, $4, 'member',
                           now() - make_interval(hours => $5))"#,
            )
            .bind(format!("sm-{space}"))
            .bind(&space)
            .bind(&org)
            .bind(&capped)
            .bind(200 - i)
            .execute(&pool)
            .await
            .unwrap();
        }
        let (status, created) =
            create_invite(&app, "owner-tok", &org, &org, "cleo@example.test").await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let app_capped = mount(
            &pool,
            vec![("capped-tok", actor(&capped, &capped_home, "cleo@example.test"))],
            emulator_queue().1,
            false,
        );
        let (status, accepted) =
            accept_invite(&app_capped, "capped-tok", &capped_home, &invitation_id_of(&created)).await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(accepted["json"]["spaceId"], first_space);
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&capped)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 32);
        let role: String = sqlx::query_scalar(
            r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&capped)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(role, "member");
    })
    .await;
}

/// Plan test 11 (I22, I23): two accepts of the same
/// invitation at once: exactly one succeeds, one member
/// row, one own space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_concurrent_accept() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "race", &owner, "Race Org").await;
        let invitee = format!("invitee-{}", nonce());
        add_user(&pool, &invitee, "Ivan Invitee", "person@example.test", true).await;
        let home = add_org(&pool, "racehome", &invitee, "Ivan Home").await;
        let (_emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("invitee-tok", actor(&invitee, &home, "person@example.test")),
            ],
            queue,
            false,
        );
        let (status, created) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let invitation_id = invitation_id_of(&created);

        let app_a = app.clone();
        let home_a = home.clone();
        let invitation_id_a = invitation_id.clone();
        let first = tokio::spawn(async move {
            accept_invite(&app_a, "invitee-tok", &home_a, &invitation_id_a).await
        });
        let (status_b, _body_b) =
            accept_invite(&app, "invitee-tok", &home, &invitation_id).await;
        let (status_a, _body_a) = first.await.unwrap();
        let statuses = [status_a, status_b];
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            1,
            "exactly one accept wins: {statuses:?}"
        );
        let loser = statuses.iter().find(|s| **s != StatusCode::OK).unwrap();
        assert!(
            *loser == StatusCode::NOT_FOUND || *loser == StatusCode::CONFLICT,
            "the losing accept is refused: {statuses:?}"
        );
        let members: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM member
               WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(members, 1);
        let own_spaces: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM spaces
               WHERE "organizationId" = $1 AND "createdByUserId" = $2 AND name = 'Personal'"#,
        )
        .bind(&org)
        .bind(&invitee)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(own_spaces, 1);
        let status: String = sqlx::query_scalar(
            r#"SELECT status FROM invitation WHERE id = $1"#,
        )
        .bind(&invitation_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "accepted");
    })
    .await;
}

/// Plan test 13 (I2, I3, I15): who may create and cancel,
/// the already-member conflict by address, a guest's
/// invitability, cancel scoped to its organization, and
/// the signed-out refusal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_permissions() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "perms", &owner, "Perms Org").await;
        let org2_owner = format!("owner2-{}", nonce());
        add_user(&pool, &org2_owner, "Omar Other", "omar@example.test", true).await;
        let org2 = add_org(&pool, "perms2", &org2_owner, "Other Org").await;

        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test", true).await;
        let member_home = add_org(&pool, "memberhome", &member, "Mia Home").await;
        add_member(&pool, &org, &member, "member").await;

        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test", true).await;
        let guest_home = add_org(&pool, "guesthome2", &guest, "Gina Home").await;
        add_member(&pool, &org, &guest, "guest").await;

        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@example.test", true).await;
        let outsider_home = add_org(&pool, "outhome", &outsider, "Ollie Home").await;

        let (_emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("owner2-tok", actor(&org2_owner, &org2, "omar@example.test")),
                ("member-tok", actor(&member, &member_home, "mia@example.test")),
                ("guest-tok", actor(&guest, &guest_home, "gina@example.test")),
                ("outsider-tok", actor(&outsider, &outsider_home, "ollie@example.test")),
            ],
            queue,
            false,
        );

        // A plain member is refused as a manager (403);
        // a guest is not a member for these answers at
        // all, so it reads as not found, like an outsider.
        let (status, body) =
            create_invite(&app, "member-tok", &member_home, &org, "new@example.test").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["message"],
            "Only the organization's owner and admins can do that"
        );
        let (status, body) =
            cancel_invite(&app, "member-tok", &member_home, &org, "whatever").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) =
            create_invite(&app, "guest-tok", &guest_home, &org, "new@example.test").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Resource not found");
        let (status, body) =
            cancel_invite(&app, "guest-tok", &guest_home, &org, "whatever").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        // An outsider learns only that it is not found.
        let (status, body) =
            create_invite(&app, "outsider-tok", &outsider_home, &org, "new@example.test").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Resource not found");
        let (status, body) =
            cancel_invite(&app, "outsider-tok", &outsider_home, &org, "whatever").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Signed out: the guard refuses before anything runs.
        let (status, _body) = post(
            &app,
            "no-such-token",
            &org,
            "/rpc/organizations/invitations/create",
            json!({ "organizationId": org, "email": "new@example.test" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Already a non-guest member, by address in any case.
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "MIA@Example.Test").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "ALREADY_MEMBER");
        assert_eq!(body["message"], "They are already a member");
        // A guest can be invited.
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "gina@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Cancel scoped to its organization: another org's
        // manager gets ok:true and changes nothing.
        let (status, other) =
            create_invite(&app, "owner2-tok", &org2, &org2, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{other}");
        let other_id = invitation_id_of(&other);
        let (status, body) = cancel_invite(&app, "owner-tok", &org, &org, &other_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        assert_eq!(
            pending_invitation_id(&pool, &org2, "person@example.test").await,
            Some(other_id.clone())
        );
        // The real cancel lands, with the two-l audit action.
        let (status, body) = cancel_invite(&app, "owner2-tok", &org2, &org2, &other_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(pending_invitation_id(&pool, &org2, "person@example.test").await, None);
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
               WHERE action = 'organization.invitation.cancelled'
                 AND "targetId" = $1"#,
        )
        .bind(&other_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1);
    })
    .await;
}

/// Plan test 14 (I14): the invitation mail's subject,
/// text and link, with HTML escaping of inserted names.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_invitation_mail_content() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Evil <b>Boss</b>", "owner@example.test", true).await;
        let org = add_org(&pool, "mailorg", &owner, "Team <i>One</i>").await;
        let (emu, queue) = emulator_queue();
        let app = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            true,
        );
        let (status, body) =
            create_invite(&app, "owner-tok", &org, &org, "person@example.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], true);
        let sent = emu.sent();
        assert_eq!(sent.len(), 1);
        let mail = &sent[0];
        assert_eq!(mail.to, vec!["person@example.test".to_string()]);
        assert_eq!(
            mail.subject,
            "Evil <b>Boss</b> invited you to Team <i>One</i> on Rakazo"
        );
        let url = body["json"]["url"].as_str().unwrap();
        assert!(url.starts_with("https://example.test/join/"), "{url}");
        assert!(
            mail.text.contains("Evil <b>Boss</b> invited you to join Team <i>One</i> on Rakazo."),
            "{}",
            mail.text
        );
        assert!(mail.text.contains(url), "{}", mail.text);
        assert!(
            mail.text
                .contains("This invitation expires in 7 days. Sign in with this email address to accept it."),
            "{}",
            mail.text
        );
        let html = mail.html.as_deref().expect("html body");
        assert!(html.contains("&lt;b&gt;Boss&lt;/b&gt;"), "{html}");
        assert!(html.contains("&lt;i&gt;One&lt;/i&gt;"), "{html}");
        assert!(!html.contains("<b>Boss</b>"), "{html}");
        assert!(!html.contains("<i>One</i>"), "{html}");
        assert!(html.contains(&format!("href=\"{url}\"")), "{html}");
        assert!(html.contains("Join Team &lt;i&gt;One&lt;/i&gt;"), "{html}");
    })
    .await;
}
