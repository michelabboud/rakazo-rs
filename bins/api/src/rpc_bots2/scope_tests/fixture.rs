use axum::{Extension, Router, body::Body, http::Request};
use rakazo_contracts::ids::Id;
use tower::ServiceExt;

use super::*;
use crate::pg_test_schema::with_schema;

pub(super) struct Fixture {
    pub(super) pool: PgPool,
    pub(super) store: Arc<PgBots2Store>,
    pub(super) creator: Actor,
    pub(super) member: Actor,
    pub(super) owner: Actor,
    pub(super) former: Actor,
    pub(super) outsider: Actor,
}

pub(super) fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: Id::new(user).unwrap(),
        space_id: Id::new(space).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

pub(super) async fn fixture(run: impl AsyncFnOnce(Fixture)) {
    with_schema(async |pool| {
        for space in ["workspace", "other-workspace"] {
            sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
                .bind(space)
                .execute(&pool)
                .await
                .unwrap();
        }
        for space in ["workspace", "other-workspace"] {
            sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $1, $1)"#)
                .bind(space)
                .execute(&pool)
                .await
                .unwrap();
        }
        let creator = actor("creator", "workspace");
        let member = actor("member", "workspace");
        let owner = actor("owner", "workspace");
        let former = actor("former", "workspace");
        let outsider = actor("outsider", "other-workspace");
        for (actor, role) in [
            (&creator, "member"), (&member, "member"), (&owner, "member, owner"),
            (&former, "member"), (&outsider, "owner"),
        ] {
            sqlx::query(r#"INSERT INTO "user" (id, name, email, "updatedAt")
                VALUES ($1, $1, $2, now())"#)
                .bind(actor.user_id.as_str())
                .bind(&actor.email)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, now())"#)
                .bind(format!("member-{}", actor.user_id.as_str()))
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .bind(role.split(',').next().unwrap().trim())
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
                VALUES ($1, $2, $2, $1, $3, now())"#)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(role)
                .execute(&pool)
                .await
                .unwrap();
        }
        let inner = Arc::new(PgStore::new(pool.clone()).with_content_ring(None));
        let mut store = PgBots2Store::new(inner).with_encryption_key(None);
        store.inbound_email_domain = Some("mail.example.test".into());
        store.admin_emails = vec![outsider.email.clone(), former.email.clone()];
        run(Fixture {
            pool, store: Arc::new(store), creator, member, owner, former, outsider,
        }).await;
    }).await;
}

impl Fixture {
    pub(super) async fn remove_membership(&self, actor: &Actor) {
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(super) async fn bot(&self, actor: &Actor, name: &str, mode: &str) -> Bot {
        self.store
            .inner
            .create_bot(
                actor,
                &serde_json::from_value(json!({
                    "name": name, "conversationMode": mode, "instructions": "Original instructions",
                }))
                .unwrap(),
            )
            .await
            .unwrap()
    }

    pub(super) async fn view(&self, actor: &Actor, id: &str) -> Bot {
        self.store.get_bot2(actor, id, false).await.unwrap()
    }

    pub(super) async fn message(&self, thread: &str, text: &str) {
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "searchTokens")
                        VALUES ($1, $1, 1, 'user', $2, '{}')"#,
        )
        .bind(thread)
        .bind(json!([{"kind": "text", "text": text}]))
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub(super) async fn unread(&self, actor: &Actor, thread: &str) {
        sqlx::query(
            r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "snoozedUntil")
                       VALUES ($1, $2, $3, TRUE, '2040-01-01T00:00:00Z')"#,
        )
        .bind(thread)
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub(super) async fn rpc(
        &self,
        actor: &Actor,
        procedure: &str,
        input: Value,
        status: StatusCode,
    ) -> Value {
        call(
            router_pg(self.store.clone()),
            actor,
            procedure,
            input,
            status,
        )
        .await
    }
}

pub(super) async fn call(
    router: Router,
    actor: &Actor,
    procedure: &str,
    input: Value,
    status: StatusCode,
) -> Value {
    let app = router.layer(Extension(ActorContext {
        actor: actor.clone(),
        session_id: None,
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }));
    let response = app
        .oneshot(
            Request::post(format!("/rpc/bots/{procedure}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({"json": input}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let actual = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        actual, status,
        "{procedure} for {} returned code {:?}",
        actor.user_id, value["code"]
    );
    if status.is_success() {
        value["json"].clone()
    } else {
        value
    }
}

#[track_caller]
pub(super) fn unknown<T>(result: Result<T, Bots2Err>) {
    assert!(matches!(result, Err(Bots2Err::Store(StoreError::NotFound))));
}
