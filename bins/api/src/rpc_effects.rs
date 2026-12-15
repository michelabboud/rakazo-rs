//! TS sources: ~/projects/rakazo/apps/api/src/bots/roster-procedures.ts,
//! ~/projects/rakazo/apps/api/src/spaces/space-change-procedures.ts,
//! ~/projects/rakazo/apps/api/src/auth/security-audit.ts, and the
//! after-success order in ~/projects/rakazo/apps/api/src/routes/context.ts.
//!
//! What a successful procedure call signals and records, in TS order:
//! the security event first (awaited), then the roster signal, then the
//! space-change signals — each fire-and-forget after its write. A failed
//! call sends nothing; the security write itself never fails the answer.
//! Until ACC-1 mounts it, nothing calls `after_success`; tests exercise
//! its helper functions.

use axum::http::{header, HeaderMap};
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::security_events::{Caller, SecurityEvent};

use crate::client_ip::ClientIp;

/// The request caller for security recording: the client address from
/// the client-ip layer (never a header read by hand) and the raw
/// user-agent header. Truncation happens at record time.
#[allow(dead_code)] // called by call_events.rs (ACC-1)
pub(crate) fn caller(headers: &HeaderMap, client_ip: Option<ClientIp>) -> Caller {
    Caller {
        ip: client_ip.and_then(|client| client.0).map(|addr| addr.to_string()),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.as_object()?.get(key)?.as_str()
}

fn ids(values: Vec<Option<&str>>) -> Vec<String> {
    values.into_iter().flatten().map(str::to_owned).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RosterScope {
    ActorSpace,
    ActorOnly,
    NamedSpace,
    SpaceMembers,
    OrgMembersRemove,
    InviteAccept,
}

/// The roster signal one procedure sends on success (S5 and S6).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RosterChange {
    pub(crate) space_ids: Vec<String>,
    pub(crate) user_ids: Vec<String>,
}

/// TS order: 27 actor-space, 7 actor-only (one interleaved below), then
/// the seven S6 scopes taking ids from input or output.
const ROSTER: &[(&str, RosterScope)] = &[
    ("bots.create", RosterScope::ActorSpace),
    ("botAvatars.createDesigner", RosterScope::ActorSpace),
    ("bots.importCreate", RosterScope::ActorSpace),
    ("bots.importMany", RosterScope::ActorSpace),
    ("bots.importGroups", RosterScope::ActorSpace),
    ("bots.createFromTemplate", RosterScope::ActorSpace),
    ("bots.duplicate", RosterScope::ActorSpace),
    ("bots.reorder", RosterScope::ActorSpace),
    ("bots.update", RosterScope::ActorSpace),
    ("bots.restoreInstructions", RosterScope::ActorSpace),
    ("bots.setComputer", RosterScope::ActorSpace),
    ("bots.archive", RosterScope::ActorSpace),
    ("bots.restore", RosterScope::ActorSpace),
    ("bots.remove", RosterScope::ActorSpace),
    ("bots.rotateWebhookSecret", RosterScope::ActorSpace),
    ("bots.ensureWebhookSecret", RosterScope::ActorSpace),
    ("onboarding.firstBot", RosterScope::ActorSpace),
    ("groups.create", RosterScope::ActorSpace),
    ("groups.duplicate", RosterScope::ActorSpace),
    ("groups.update", RosterScope::ActorSpace),
    ("groups.archive", RosterScope::ActorSpace),
    ("groups.restore", RosterScope::ActorSpace),
    ("groups.remove", RosterScope::ActorSpace),
    ("botSections.create", RosterScope::ActorSpace),
    ("botSections.update", RosterScope::ActorSpace),
    ("botSections.remove", RosterScope::ActorSpace),
    ("externalConversations.updatePolicy", RosterScope::ActorSpace),
    ("organizations.create", RosterScope::ActorOnly),
    ("organizations.remove", RosterScope::ActorOnly),
    ("threads.markRead", RosterScope::ActorOnly),
    ("threads.markUnread", RosterScope::ActorOnly),
    ("threads.snooze", RosterScope::ActorOnly),
    ("spaces.create", RosterScope::ActorOnly),
    ("spaces.rename", RosterScope::NamedSpace),
    ("spaces.remove", RosterScope::NamedSpace),
    ("spaces.members.leave", RosterScope::NamedSpace),
    ("spaces.members.add", RosterScope::SpaceMembers),
    ("organizations.members.remove", RosterScope::OrgMembersRemove),
    ("organizations.invitations.accept", RosterScope::ActorOnly),
    ("spaces.members.remove", RosterScope::SpaceMembers),
    ("spaces.invites.accept", RosterScope::InviteAccept),
];

pub(crate) fn roster_change_for(
    procedure: &str,
    actor: &Actor,
    input: &Value,
    output: &Value,
) -> Option<RosterChange> {
    let scope = ROSTER
        .iter()
        .find(|(name, _)| *name == procedure)
        .map(|(_, scope)| *scope)?;
    let actor_user = actor.user_id.as_str();
    let actor_space = actor.space_id.as_str();
    let change = match scope {
        RosterScope::ActorSpace => RosterChange {
            space_ids: vec![actor_space.to_owned()],
            user_ids: Vec::new(),
        },
        RosterScope::ActorOnly => RosterChange {
            space_ids: Vec::new(),
            user_ids: vec![actor_user.to_owned()],
        },
        RosterScope::NamedSpace => RosterChange {
            space_ids: ids(vec![field(input, "spaceId")]),
            user_ids: vec![actor_user.to_owned()],
        },
        RosterScope::SpaceMembers => RosterChange {
            space_ids: ids(vec![field(input, "spaceId")]),
            user_ids: ids(vec![Some(actor_user), field(input, "userId")]),
        },
        RosterScope::OrgMembersRemove => RosterChange {
            space_ids: Vec::new(),
            user_ids: ids(vec![Some(actor_user), field(input, "userId")]),
        },
        RosterScope::InviteAccept => RosterChange {
            space_ids: ids(vec![field(output, "spaceId")]),
            user_ids: vec![actor_user.to_owned()],
        },
    };
    Some(change)
}

/// Space-change kinds a procedure signals on the actor's space (S7).
/// Only `bots.restore` and `bots.remove` emit two kinds, in this order.
const SPACE_CHANGES: &[(&str, &[SpaceChangeKind])] = &[
    ("artifacts.create", &[SpaceChangeKind::Artifacts]),
    ("artifacts.markUp", &[SpaceChangeKind::Artifacts]),
    ("artifacts.remove", &[SpaceChangeKind::Artifacts]),
    ("routines.create", &[SpaceChangeKind::Routines]),
    ("routines.update", &[SpaceChangeKind::Routines]),
    ("routines.remove", &[SpaceChangeKind::Routines]),
    ("routines.testRun", &[SpaceChangeKind::Runs]),
    ("threads.sendWithRoutines", &[SpaceChangeKind::Runs]),
    ("threads.react", &[SpaceChangeKind::Runs]),
    ("threads.setPin", &[SpaceChangeKind::MessagePins]),
    ("threads.clear", &[SpaceChangeKind::MessagePins]),
    ("threads.endCall", &[SpaceChangeKind::Runs]),
    ("threads.followUp", &[SpaceChangeKind::Runs]),
    ("skills.testRun", &[SpaceChangeKind::Runs]),
    (
        "bots.restore",
        &[SpaceChangeKind::Runs, SpaceChangeKind::Routines],
    ),
    (
        "bots.remove",
        &[SpaceChangeKind::Runs, SpaceChangeKind::Routines],
    ),
];

pub(crate) fn space_changes_for(procedure: &str) -> &'static [SpaceChangeKind] {
    SPACE_CHANGES
        .iter()
        .find(|(name, _)| *name == procedure)
        .map(|(_, kinds)| *kinds)
        .unwrap_or(&[])
}

struct AuditedProcedure {
    procedure: &'static str,
    event_type: &'static str,
    kind: Option<&'static str>,
    fields: &'static [&'static str],
}

/// The ORG-1 share of TS `AUDITED_PROCEDURES` (A12). The other 39
/// entries belong to ACC-1 and are added there.
const AUDITED_A12: &[AuditedProcedure] = &[
    AuditedProcedure {
        procedure: "organizations.vault.signIn",
        event_type: "credential.changed",
        kind: Some("organization_login_session"),
        fields: &["loginId"],
    },
    AuditedProcedure {
        procedure: "organizations.vault.revokeSession",
        event_type: "credential.deleted",
        kind: Some("organization_login_session"),
        fields: &["loginId"],
    },
    AuditedProcedure {
        procedure: "organizations.vault.remove",
        event_type: "credential.deleted",
        kind: Some("organization_login_session"),
        fields: &["loginId"],
    },
    AuditedProcedure {
        procedure: "vault.put",
        event_type: "credential.changed",
        kind: Some("vault_credential"),
        fields: &["scope", "destination.name"],
    },
    AuditedProcedure {
        procedure: "vault.remove",
        event_type: "credential.deleted",
        kind: Some("vault_credential"),
        fields: &["scope", "name"],
    },
    AuditedProcedure {
        procedure: "botSecrets.put",
        event_type: "credential.changed",
        kind: Some("bot_secret"),
        fields: &["botId", "destination.name"],
    },
    AuditedProcedure {
        procedure: "botSecrets.remove",
        event_type: "credential.deleted",
        kind: Some("bot_secret"),
        fields: &["botId", "name"],
    },
    AuditedProcedure {
        procedure: "agentSecrets.put",
        event_type: "credential.changed",
        kind: Some("agent_secret"),
        fields: &[],
    },
    AuditedProcedure {
        procedure: "agentSecrets.remove",
        event_type: "credential.deleted",
        kind: Some("agent_secret"),
        fields: &["id"],
    },
    AuditedProcedure {
        procedure: "spaceSettings.setOverride",
        event_type: "approval.policy.changed",
        kind: None,
        fields: &["setting", "enabled"],
    },
];

/// The parts of a security event this module decides; `after_success`
/// fills in the caller and the actor's ids.
pub(crate) struct SecurityDraft {
    pub(crate) event_type: &'static str,
    pub(crate) metadata: Map<String, Value>,
}

/// Build the security event for a procedure call, if the procedure is
/// audited here. Metadata: the procedure name first, the kind second
/// when the entry has one, then each declared input field by dotted
/// path (only string, boolean or null values, under the last path
/// segment). An answer carrying `removed: false` records nothing (A13).
pub(crate) fn security_event_for(
    procedure: &str,
    input: &Value,
    output: &Value,
) -> Option<SecurityDraft> {
    let entry = AUDITED_A12.iter().find(|e| e.procedure == procedure)?;
    let removed_false = output
        .as_object()
        .and_then(|object| object.get("removed"))
        .is_some_and(|value| *value == Value::Bool(false));
    if removed_false {
        return None;
    }
    let mut metadata = Map::new();
    metadata.insert(
        "procedure".to_owned(),
        Value::String(procedure.to_owned()),
    );
    if let Some(kind) = entry.kind {
        metadata.insert("kind".to_owned(), Value::String(kind.to_owned()));
    }
    for field_path in entry.fields {
        let mut current: Option<&Value> = Some(input);
        for part in field_path.split('.') {
            current = current
                .and_then(Value::as_object)
                .and_then(|object| object.get(part));
        }
        if let Some(value) = current {
            match value {
                Value::String(_) | Value::Bool(_) | Value::Null => {
                    let key = field_path.rsplit('.').next().unwrap_or(field_path);
                    metadata.insert(key.to_owned(), value.clone());
                }
                _ => {}
            }
        }
    }
    Some(SecurityDraft {
        event_type: entry.event_type,
        metadata,
    })
}

/// Run the after-success effects of one procedure call, in TS order:
/// security event (awaited, never failing the answer), roster signal,
/// space signals. Called by ACC-1's call-events mount on success only.
#[allow(dead_code)] // called by call_events.rs (ACC-1)
pub(crate) async fn after_success(
    pool: &PgPool,
    caller: &Caller,
    actor: &Actor,
    procedure: &str,
    input: &Value,
    output: &Value,
) {
    if let Some(draft) = security_event_for(procedure, input, output) {
        let event = SecurityEvent {
            kind: draft.event_type,
            user_id: Some(actor.user_id.as_str()),
            space_id: Some(actor.space_id.as_str()),
            caller,
            metadata: &draft.metadata,
        };
        rakazo_db::security_events::record(pool, &event).await;
    }
    if let Some(change) = roster_change_for(procedure, actor, input, output) {
        let spaces: Vec<&str> = change.space_ids.iter().map(String::as_str).collect();
        let users: Vec<&str> = change.user_ids.iter().map(String::as_str).collect();
        rakazo_db::change_signals::roster(pool, &spaces, &users);
    }
    for kind in space_changes_for(procedure) {
        let pool = pool.clone();
        let scope = actor.space_id.as_str().to_owned();
        let kind = *kind;
        tokio::spawn(async move {
            rakazo_db::space_changes::publish(&pool, &scope, kind).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use tower::ServiceExt;

    use rakazo_contracts::ids::Id;

    fn actor() -> Actor {
        Actor {
            user_id: Id::new("actor_u").unwrap(),
            space_id: Id::new("actor_s").unwrap(),
            email: "actor@example.com".into(),
            is_deployment_owner: false,
        }
    }

    #[test]
    fn roster_table_has_41_unique_entries() {
        assert_eq!(ROSTER.len(), 41);
        let names: HashSet<&str> = ROSTER.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), 41);
        let count = |scope: RosterScope| {
            ROSTER.iter().filter(|(_, s)| *s == scope).count()
        };
        assert_eq!(count(RosterScope::ActorSpace), 27);
        assert_eq!(count(RosterScope::ActorOnly), 7);
        assert_eq!(count(RosterScope::NamedSpace), 3);
        assert_eq!(count(RosterScope::SpaceMembers), 2);
        assert_eq!(count(RosterScope::OrgMembersRemove), 1);
        assert_eq!(count(RosterScope::InviteAccept), 1);
    }

    #[test]
    fn space_table_has_16_entries_and_18_signals() {
        assert_eq!(SPACE_CHANGES.len(), 16);
        let signals: usize = SPACE_CHANGES.iter().map(|(_, kinds)| kinds.len()).sum();
        assert_eq!(signals, 18);
        let names: HashSet<&str> = SPACE_CHANGES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), 16);
        assert_eq!(space_changes_for("bots.restore").len(), 2);
        assert!(space_changes_for("nope.missing").is_empty());
    }

    #[test]
    fn s6_takes_ids_from_the_right_place() {
        let actor = actor();
        let decoy_in = json!({"spaceId": "in_space", "userId": "target_u"});
        let rename = roster_change_for("spaces.rename", &actor, &decoy_in, &json!({})).unwrap();
        assert_eq!(rename.space_ids, ["in_space"]);
        assert_eq!(rename.user_ids, ["actor_u"]);

        let add = roster_change_for("spaces.members.add", &actor, &decoy_in, &json!({})).unwrap();
        assert_eq!(add.space_ids, ["in_space"]);
        assert_eq!(add.user_ids, ["actor_u", "target_u"]);

        let org_remove = roster_change_for(
            "organizations.members.remove",
            &actor,
            &decoy_in,
            &json!({}),
        )
        .unwrap();
        assert!(org_remove.space_ids.is_empty());
        assert_eq!(org_remove.user_ids, ["actor_u", "target_u"]);

        let accept = roster_change_for(
            "spaces.invites.accept",
            &actor,
            &json!({"token": "t", "spaceId": "in_space"}),
            &json!({"spaceId": "out_space"}),
        )
        .unwrap();
        assert_eq!(accept.space_ids, ["out_space"]);
        assert_eq!(accept.user_ids, ["actor_u"]);

        let numeric = roster_change_for(
            "spaces.rename",
            &actor,
            &json!({"spaceId": 42}),
            &json!({}),
        )
        .unwrap();
        assert!(numeric.space_ids.is_empty());
        assert_eq!(numeric.user_ids, ["actor_u"]);
    }

    #[test]
    fn actor_scopes_ignore_input_ids() {
        let actor = actor();
        let input = json!({"spaceId": "in_space", "userId": "target_u"});
        let created = roster_change_for("bots.create", &actor, &input, &json!({})).unwrap();
        assert_eq!(created.space_ids, ["actor_s"]);
        assert!(created.user_ids.is_empty());
        let read = roster_change_for("threads.markRead", &actor, &input, &json!({})).unwrap();
        assert!(read.space_ids.is_empty());
        assert_eq!(read.user_ids, ["actor_u"]);
    }

    #[test]
    fn unknown_procedure_produces_nothing() {
        let actor = actor();
        for name in ["nope.missing", "bots/create", "bots.Create"] {
            assert!(roster_change_for(name, &actor, &json!({}), &json!({})).is_none(), "{name}");
            assert!(space_changes_for(name).is_empty(), "{name}");
            assert!(security_event_for(name, &json!({}), &json!({})).is_none(), "{name}");
        }
    }

    #[test]
    fn a12_table_has_10_unique_entries_without_webhook_rotation() {
        assert_eq!(AUDITED_A12.len(), 10);
        let names: HashSet<&str> = AUDITED_A12.iter().map(|e| e.procedure).collect();
        assert_eq!(names.len(), 10);
        assert!(!names.contains("bots.rotateWebhookSecret"));
    }

    #[test]
    fn a12_metadata_shapes() {
        let draft = security_event_for(
            "vault.put",
            &json!({"scope": "space", "destination": {"name": "cred", "value": "SECRET"}}),
            &json!({}),
        )
        .unwrap();
        assert_eq!(draft.event_type, "credential.changed");
        assert_eq!(
            draft.metadata,
            json!({
                "procedure": "vault.put",
                "kind": "vault_credential",
                "scope": "space",
                "name": "cred",
            })
            .as_object()
            .unwrap()
            .clone()
        );

        let put = security_event_for("agentSecrets.put", &json!({"id": "x"}), &json!({})).unwrap();
        assert_eq!(put.metadata.len(), 2);

        let setting = security_event_for(
            "spaceSettings.setOverride",
            &json!({"setting": "fast", "enabled": true}),
            &json!({}),
        )
        .unwrap();
        assert!(!setting.metadata.contains_key("kind"));
        assert_eq!(setting.metadata.get("enabled"), Some(&Value::Bool(true)));

        let filtered = security_event_for(
            "botSecrets.put",
            &json!({"botId": 42, "destination": {"name": "cred"}}),
            &json!({}),
        )
        .unwrap();
        assert!(!filtered.metadata.contains_key("botId"));
        assert_eq!(filtered.metadata.get("name").and_then(Value::as_str), Some("cred"));
    }

    #[test]
    fn a13_removed_false_records_no_security_event() {
        let input = json!({"scope": "space", "name": "cred"});
        assert!(security_event_for("vault.remove", &input, &json!({"removed": false})).is_none());
        for output in [
            json!({"removed": true}),
            json!({}),
            json!({"removed": 0}),
            json!({"removed": "false"}),
            Value::Null,
        ] {
            assert!(
                security_event_for("vault.remove", &input, &output).is_some(),
                "{output}"
            );
        }
        let actor = actor();
        let roster = roster_change_for("bots.remove", &actor, &json!({}), &json!({"removed": false}));
        assert!(roster.is_some());
    }

    #[test]
    fn caller_extracts_ip_and_user_agent() {
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, "TestAgent/1.0".parse().unwrap());
        let with_ip = caller(
            &headers,
            Some(ClientIp(Some("127.0.0.1".parse().unwrap()))),
        );
        assert_eq!(with_ip.ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(with_ip.user_agent.as_deref(), Some("TestAgent/1.0"));

        let bare = caller(&HeaderMap::new(), None);
        assert_eq!(bare.ip, None);
        assert_eq!(bare.user_agent, None);
    }

    #[tokio::test]
    async fn every_table_name_resolves_in_router() {
        let app = crate::app::router(crate::app::AppState::without_database());
        let sentinel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/nope/missing")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"json": {}}).to_string()))
                    .unwrap(),
            )
            .await
            .expect("router oneshot");
        assert_eq!(sentinel.status(), StatusCode::NOT_FOUND);

        let mut names: Vec<&str> = ROSTER.iter().map(|(name, _)| *name).collect();
        names.extend(SPACE_CHANGES.iter().map(|(name, _)| *name));
        names.extend(AUDITED_A12.iter().map(|entry| entry.procedure));
        let unique: HashSet<&str> = names.iter().copied().collect();
        let mut gaps: Vec<String> = Vec::new();
        for name in unique {
            let uri = format!("/rpc/{}", name.replace('.', "/"));
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(&uri)
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"json": {}}).to_string()))
                        .unwrap(),
                )
                .await
                .expect("router oneshot");
            if response.status() == StatusCode::NOT_FOUND {
                gaps.push(name.to_owned());
            }
        }
        assert!(gaps.is_empty(), "unresolved (404) table names: {}", gaps.join(", "));
    }

    async fn pg_seed_effects_user(pool: &sqlx::PgPool) {
        sqlx::query(
            "INSERT INTO organization (id, name, slug, \"createdAt\") \
             VALUES ('org-a', 'Org A', 'org-a', '2024-01-01T00:00:00Z'::timestamptz)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO \"user\" (id, name, email, \"updatedAt\") \
             VALUES ('u-member', 'Member', 'u-member@example.invalid', now())",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO spaces (id, \"organizationId\", name, \"isDefault\") \
             VALUES ('space-a-default', 'org-a', 'Space A', true)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO member (id, \"organizationId\", \"userId\", role, \"createdAt\") \
             VALUES ('m-member', 'org-a', 'u-member', 'member', '2024-01-01T00:02:00Z'::timestamptz)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn pg_count(pool: &sqlx::PgPool, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {table}"
        )))
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn pg_wait_count(pool: &sqlx::PgPool, table: &str, want: i64) {
        for _ in 0..100 {
            if pg_count(pool, table).await == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            pg_count(pool, table).await,
            want,
            "timed out waiting for {table} rows"
        );
    }

    fn pg_actor() -> Actor {
        Actor {
            user_id: Id::new("u-member").unwrap(),
            space_id: Id::new("space-a-default").unwrap(),
            email: "u-member@example.invalid".into(),
            is_deployment_owner: false,
        }
    }

    fn pg_caller() -> Caller {
        Caller {
            ip: Some("203.0.113.7".into()),
            user_agent: Some("TestAgent/1.0".into()),
        }
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_after_success_writes_security_and_audit_rows() {
        crate::pg_test_schema::with_schema(async |pool| {
            pg_seed_effects_user(&pool).await;
            after_success(
                &pool,
                &pg_caller(),
                &pg_actor(),
                "vault.put",
                &json!({"scope": "space", "spaceId": "space-a-default", "destination": {"name": "cred-1", "value": "SECRET"}}),
                &json!({}),
            )
            .await;
            pg_wait_count(&pool, "security_events", 1).await;
            pg_wait_count(&pool, "audit_events", 1).await;

            let security: (String, serde_json::Value) =
                sqlx::query_as("SELECT type, metadata FROM security_events")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(security.0, "credential.changed");
            assert_eq!(security.1["name"], "cred-1");
            assert!(
                !security.1.to_string().contains("SECRET"),
                "destination value never reaches metadata: {}",
                security.1
            );

            let audit: (String, Option<String>) =
                sqlx::query_as("SELECT \"organizationId\", \"actorLabel\" FROM audit_events")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(audit.0, "org-a");
            assert_eq!(audit.1.as_deref(), Some("u-member@example.invalid"));
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_after_success_removed_false_skips_security_but_sends_roster() {
        crate::pg_test_schema::with_schema(async |pool| {
            pg_seed_effects_user(&pool).await;
            let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
                .await
                .unwrap();
            listener.listen("rakazo_events").await.unwrap();

            // A13: removed=false suppresses the security event entirely.
            after_success(
                &pool,
                &pg_caller(),
                &pg_actor(),
                "vault.remove",
                &json!({"scope": "space", "spaceId": "space-a-default", "name": "cred-1"}),
                &json!({"removed": false}),
            )
            .await;
            // Roster is not suppressed by removed=false: bots.remove is
            // the ActorSpace roster carrier, and input ids are ignored.
            after_success(
                &pool,
                &pg_caller(),
                &pg_actor(),
                "bots.remove",
                &json!({"spaceId": "decoy-space", "userId": "decoy-user"}),
                &json!({"removed": false}),
            )
            .await;

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut got_roster = false;
            while !got_roster {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting for roster topic");
                let notification = tokio::time::timeout(remaining, listener.recv())
                    .await
                    .expect("roster timeout")
                    .unwrap();
                let parsed: serde_json::Value =
                    serde_json::from_str(notification.payload()).unwrap();
                if parsed["topic"].as_str() == Some("roster-space:space-a-default") {
                    assert_eq!(parsed["payload"].as_str(), Some(""));
                    got_roster = true;
                }
            }
            // The roster arrives after the awaited security decision, so
            // the zero counts below are settled, not racy.
            assert_eq!(pg_count(&pool, "security_events").await, 0);
            assert_eq!(pg_count(&pool, "audit_events").await, 0);
        })
        .await;
    }
}
