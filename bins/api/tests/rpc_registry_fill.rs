//! Round-trip tests for the store-backed registry fill: create/save
//! through one procedure, read the effect back through its sibling
//! list/get/export procedure, all against the shared in-memory
//! stores (`FillStore` + the BTS `InMemoryStore`).

use std::{collections::HashMap, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use rakazo_api::{
    auth_guard::{ActorContext, ActorResolver, SignedInGuard},
    rpc_registry_fill::{
        CallStatus, FillState, FillStore, ReviewCommentRecord, router_with_guard_state,
    },
    store::InMemoryStore,
};
use rakazo_contracts::{
    artifacts::{CalendarEntry, CalendarEntrySource, CalendarEntryStatus},
    bots::{BotSection, CreateBotInput},
    bots_credentials::ProviderCatalogItem,
    bots_template::ReviewBotTemplateShareInput,
    ids::{Actor, Id, IsoDate},
    skills::{SkillPlaybook, TaughtSkill, TaughtSkillStatus, TeachRecording},
    threads::ThreadMessage,
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn actor(user_id: &str, space_id: &str) -> Actor {
    Actor {
        user_id: Id::new(user_id).unwrap(),
        space_id: Id::new(space_id).unwrap(),
        email: format!("{user_id}@example.com"),
        is_deployment_owner: false,
    }
}

struct Harness {
    app: Router,
    bts: Arc<InMemoryStore>,
    fill: Arc<FillStore>,
    me: Actor,
}

fn harness() -> Harness {
    let bts = Arc::new(InMemoryStore::new());
    let fill = Arc::new(FillStore::new());
    let me = actor("user_1", "space_1");
    let other = actor("user_2", "space_1");
    let mut tokens = HashMap::new();
    for (token, who, session) in [("tok1", &me, "session_1"), ("tok2", &other, "session_2")] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who.clone(),
                session_id: Some(session.into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let state = FillState {
        bts: bts.clone(),
        fill: fill.clone(),
        updater: rakazo_api::updater_client::UpdaterClient::default(),
        release_freshness: Arc::new(rakazo_api::release_freshness::ReleaseFreshnessService::default()),
        skill_directory: Arc::new(rakazo_api::skill_directory::SkillDirectoryService::default()),
        auth: None,
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::default()),
        plugin_marketplace: test_marketplace(),
    };
    let app = router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );
    Harness { app, bts, fill, me }
}

fn test_marketplace() -> Arc<rakazo_adapters::plugin_marketplace::PluginMarketplaceService> {
    // No network in unit scope: a reader that 404s everything, exercised
    // through the real service with curated packs still merging.
    struct NoNetwork;
    impl rakazo_adapters::plugin_preview::PluginTextReader for NoNetwork {
        fn read<'a>(
            &'a self,
            _url: String,
            _max_bytes: usize,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>,
        > {
            Box::pin(async { Err("HTTP 404".to_string()) })
        }
    }
    Arc::new(
        rakazo_adapters::plugin_marketplace::PluginMarketplaceService::new(Arc::new(NoNetwork)),
    )
}

async fn call(app: &Router, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn make_bot(h: &Harness, name: &str) -> String {
    let bot = h
        .bts
        .create_bot(
            &h.me,
            &CreateBotInput {
                name: name.into(),
                ..CreateBotInput::default()
            },
        )
        .expect("create bot");
    bot.id.to_string()
}

#[tokio::test]
async fn agent_and_bot_secrets_round_trip_through_one_vault() {
    let h = harness();
    let bot_id = make_bot(&h, "Vault Bot");

    // agentSecrets.put -> list shows the command variable.
    let (status, body) = call(
        &h.app,
        "/rpc/agentSecrets/put",
        Some("tok1"),
        json!({ "json": { "name": "MY_KEY", "value": "s3cret" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["name"], "MY_KEY");
    assert_eq!(body["json"]["id"], "my_key");

    let (status, body) = call(
        &h.app,
        "/rpc/agentSecrets/list",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"].as_array().unwrap().len(), 1);

    // The same vault row reads back through botSecrets for a real bot.
    let (status, body) = call(
        &h.app,
        "/rpc/botSecrets/list",
        Some("tok1"),
        json!({ "json": { "botId": bot_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = body["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["my_key"]);

    // botSecrets.put with a typed destination, then remove.
    let (status, body) = call(
        &h.app,
        "/rpc/botSecrets/put",
        Some("tok1"),
        json!({ "json": {
            "botId": bot_id,
            "destination": { "name": "api-token", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "tok-value"
        } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["name"], "api-token");
    assert_eq!(body["json"]["origin"], "https://api.example.com");

    // Unknown bot is the TS getBot gate (typed 404).
    let (status, _) = call(
        &h.app,
        "/rpc/botSecrets/list",
        Some("tok1"),
        json!({ "json": { "botId": "bot_missing" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = call(
        &h.app,
        "/rpc/botSecrets/remove",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "name": "api-token" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["removed"], true);

    let (status, body) = call(
        &h.app,
        "/rpc/agentSecrets/remove",
        Some("tok1"),
        json!({ "json": { "id": "my_key" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = call(
        &h.app,
        "/rpc/agentSecrets/list",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"].as_array().unwrap().len(), 0);

    // Invalid agent secret name is a typed 400.
    let (status, _) = call(
        &h.app,
        "/rpc/agentSecrets/put",
        Some("tok1"),
        json!({ "json": { "name": "lower", "value": "x" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sections_templates_and_sharing_read_the_bts_store() {
    let h = harness();
    let bot_id = make_bot(&h, "Template Bot");
    h.bts.seed_section(
        "space_1",
        BotSection {
            id: "section_a".into(),
            name: "Work".into(),
            position: 2,
            created_at: "2026-12-01T00:00:00.000Z".into(),
            updated_at: "2026-12-01T00:00:00.000Z".into(),
        },
    );
    h.bts.seed_section(
        "space_1",
        BotSection {
            id: "section_b".into(),
            name: "Home".into(),
            position: 1,
            created_at: "2026-12-02T00:00:00.000Z".into(),
            updated_at: "2026-12-02T00:00:00.000Z".into(),
        },
    );

    let (status, body) = call(
        &h.app,
        "/rpc/botSections/list",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["section_b", "section_a"]);

    // templateSharing on a real bot carries a fingerprint.
    let (status, body) = call(
        &h.app,
        "/rpc/bots/templateSharing",
        Some("tok1"),
        json!({ "json": { "botId": bot_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body["json"]["fingerprint"].as_str().unwrap().is_empty());
    assert_eq!(body["json"]["listed"], false);

    // Approve a share through the BTS store, then bots.templates lists it.
    let share = h
        .bts
        .share_template(&h.me, &bot_id, "A helper")
        .expect("share template");
    h.bts
        .review_template_share(&ReviewBotTemplateShareInput::Approve { id: share.id })
        .expect("approve share");

    let (status, body) = call(
        &h.app,
        "/rpc/bots/templates",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["json"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["community"], true);
    assert_eq!(listed[0]["botId"], Value::Null);

    let (status, body) = call(
        &h.app,
        "/rpc/bots/templateSharing",
        Some("tok1"),
        json!({ "json": { "botId": bot_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"]["listed"], true);
}

#[tokio::test]
async fn export_markdown_renders_seeded_thread_messages() {
    let h = harness();
    let bot_id = make_bot(&h, "Ada Helper");
    h.bts
        .seed_bot_message(&h.me, &bot_id, "Hello from the bot")
        .expect("seed message");

    let (status, body) = call(
        &h.app,
        "/rpc/threads/exportMarkdown",
        Some("tok1"),
        json!({ "json": { "botId": bot_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["fileName"], "ada-helper-chat.md");
    let markdown = body["json"]["markdown"].as_str().unwrap();
    assert!(markdown.contains("Ada Helper"), "{markdown}");
    assert!(markdown.contains("Hello from the bot"), "{markdown}");

    // Unknown bot -> typed 404 from the BTS resolver.
    let (status, _) = call(
        &h.app,
        "/rpc/threads/exportMarkdown",
        Some("tok1"),
        json!({ "json": { "botId": "bot_missing" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn credential_providers_connect_save_login_disconnect_round_trip() {
    let h = harness();
    h.fill
        .seed_provider_origins("user_1", &["https://provider.example"]);

    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/connect",
        Some("tok1"),
        json!({ "json": { "label": "Provider", "origin": "https://provider.example" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let connection_id = body["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(body["json"]["paired"], false);
    assert_eq!(body["json"]["allowed"], true);

    h.fill.seed_provider_catalog(
        &connection_id,
        Some("2026-12-10T00:00:00.000Z".into()),
        vec![ProviderCatalogItem {
            id: "item_1".into(),
            title: "Example login".into(),
            urls: vec!["https://app.example/login".into()],
            fields: vec![],
            revision: 1,
            code: None,
        }],
    );

    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/status",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["available"], true);
    assert_eq!(body["json"]["connections"].as_array().unwrap().len(), 1);

    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/saveLogin",
        Some("tok1"),
        json!({ "json": {
            "connectionId": connection_id,
            "itemId": "item_1",
            "site": "https://app.example/login",
            "title": "My login"
        } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["name"], "my-login");
    assert_eq!(body["json"]["site"], "https://app.example");
    assert_eq!(body["json"]["itemId"], "item_1");

    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/logins",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"].as_array().unwrap().len(), 1);

    // Relabel through the existing-login path.
    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/saveLogin",
        Some("tok1"),
        json!({ "json": { "name": "my-login", "title": "Renamed", "note": "n" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["title"], "Renamed");

    // Sync refuses while unpaired (TS message).
    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/sync",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Pair this provider first"),
        "{body}"
    );

    // Disconnect forgets the connection and its logins.
    let (status, _) = call(
        &h.app,
        "/rpc/credentialProviders/disconnect",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/logins",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"].as_array().unwrap().len(), 0);

    // A user with no named provider: status unavailable, connect 404.
    let (status, body) = call(
        &h.app,
        "/rpc/credentialProviders/status",
        Some("tok2"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"]["available"], false);
}

#[tokio::test]
async fn devices_grant_mutates_the_paired_phones_grants() {
    let h = harness();
    h.fill
        .seed_paired_phone("phone-token-1", "user_1", "session_1", "android");

    let (status, body) = call(
        &h.app,
        "/rpc/devices/grant",
        Some("tok1"),
        json!({ "json": { "deviceToken": "phone-token-1", "action": "app_usage.today", "granted": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["paired"], true);
    assert_eq!(body["json"]["grants"], json!(["app_usage.today"]));

    let (status, body) = call(
        &h.app,
        "/rpc/devices/grant",
        Some("tok1"),
        json!({ "json": { "deviceToken": "phone-token-1", "action": "app_usage.today", "granted": false } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"]["grants"], json!([]));

    // Unknown token proves nothing (TS NOT_PAIRED), wrong session too.
    let (status, body) = call(
        &h.app,
        "/rpc/devices/grant",
        Some("tok1"),
        json!({ "json": { "deviceToken": "nope", "action": "app_usage.today", "granted": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"]["paired"], false);
}

#[tokio::test]
async fn taught_skill_append_snapshot_remove_round_trip() {
    let h = harness();
    let skill = TaughtSkill {
        id: Id::new("skill_1").unwrap(),
        bot_id: Id::new("bot_1").unwrap(),
        name: String::new(),
        goal: "Teach me".into(),
        status: TaughtSkillStatus::Recording,
        playbook: SkillPlaybook {
            when_to_use: String::new(),
            inputs: vec![],
            steps: vec![],
            how_to_check: String::new(),
            what_to_return: String::new(),
            approval_boundaries: String::new(),
            failure_handling: String::new(),
        },
        recording: TeachRecording {
            events: vec![],
            snapshots: vec![],
            control_lease_id: None,
        },
        started_at: None,
        expires_at: None,
        stopped_at: None,
        created_at: "2026-12-11T00:00:00.000Z".into(),
        updated_at: "2026-12-11T00:00:00.000Z".into(),
    };
    h.fill.seed_taught_skill("space_1", "user_1", skill);

    let (status, body) = call(
        &h.app,
        "/rpc/skills/appendEvent",
        Some("tok1"),
        json!({ "json": {
            "skillId": "skill_1",
            "event": { "at": "2026-12-11T00:01:00.000Z", "kind": "pointer", "summary": "Clicked Save" }
        } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["json"]["recording"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (status, body) = call(
        &h.app,
        "/rpc/skills/snapshot",
        Some("tok1"),
        json!({ "json": { "skillId": "skill_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshots = body["json"]["recording"]["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["summary"], "Clicked Save");

    // Another user cannot append to someone else's recording.
    let (status, _) = call(
        &h.app,
        "/rpc/skills/appendEvent",
        Some("tok2"),
        json!({ "json": {
            "skillId": "skill_1",
            "event": { "at": "2026-12-11T00:02:00.000Z", "kind": "key", "key": "a" }
        } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(
        &h.app,
        "/rpc/skills/remove",
        Some("tok1"),
        json!({ "json": { "skillId": "skill_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &h.app,
        "/rpc/skills/snapshot",
        Some("tok1"),
        json!({ "json": { "skillId": "skill_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn calendar_range_filters_seeded_entries_and_cancelled() {
    let h = harness();
    let entry = |id: &str, starts: &str, status: CalendarEntryStatus| CalendarEntry {
        id: id.into(),
        source: CalendarEntrySource::Collection,
        title: format!("Entry {id}"),
        starts_at: IsoDate::new(starts).unwrap(),
        ends_at: None,
        all_day: true,
        status: Some(status),
        notes: None,
        editable: true,
        collection_id: None,
        record_id: None,
        routine_id: None,
        bot_id: None,
        meeting_session_id: None,
    };
    h.fill.seed_calendar_entry(
        "space_1",
        entry(
            "cal_1",
            "2026-12-05T00:00:00.000Z",
            CalendarEntryStatus::Planned,
        ),
    );
    h.fill.seed_calendar_entry(
        "space_1",
        entry(
            "cal_2",
            "2026-12-06T00:00:00.000Z",
            CalendarEntryStatus::Cancelled,
        ),
    );
    h.fill.seed_calendar_entry(
        "space_1",
        entry(
            "cal_3",
            "2027-02-01T00:00:00.000Z",
            CalendarEntryStatus::Planned,
        ),
    );

    let (status, body) = call(
        &h.app,
        "/rpc/calendar/range",
        Some("tok1"),
        json!({ "json": { "from": "2026-12-01", "to": "2026-12-31" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["cal_1"]);

    let (status, body) = call(
        &h.app,
        "/rpc/calendar/range",
        Some("tok1"),
        json!({ "json": { "from": "2026-12-01", "to": "2026-12-31", "includeCancelled": true } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn page_reviews_list_comments_and_draft_read_seeded_rows() {
    let h = harness();
    h.fill.seed_review_page(
        "page_review_1",
        "Weekly Report",
        "user_2",
        "space_1",
        &["user_1"],
    );
    h.fill
        .seed_review_page("page_owned_1", "Mine", "user_1", "space_1", &[]);
    h.fill.seed_review_comment(
        "page_review_1",
        ReviewCommentRecord {
            id: "comment_1".into(),
            author_id: "user_2".into(),
            author_name: Some("Owner".into()),
            version: 1,
            section: "Intro".into(),
            section_occurrence: None,
            body: "Please fix this".into(),
            created_at: "2026-12-10T00:00:00.000Z".into(),
            resolved_at: None,
        },
    );
    h.fill.seed_review_draft(
        "page_review_1",
        "req_1",
        "export default () => null;".into(),
        Default::default(),
        true,
    );

    // List shows granted pages only (TS listPageReviews where-clause).
    let (status, body) = call(
        &h.app,
        "/rpc/pageReviews/list",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["json"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["page_review_1"]);

    let (status, body) = call(
        &h.app,
        "/rpc/pageReviews/comments",
        Some("tok1"),
        json!({ "json": { "pageId": "page_review_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["json"]["items"][0]["body"], "Please fix this");
    assert_eq!(body["json"]["items"][0]["mine"], false);

    // Draft is owner-only (TS readPageReview ownerOnly).
    let (status, _) = call(
        &h.app,
        "/rpc/pageReviews/draft",
        Some("tok1"),
        json!({ "json": { "pageId": "page_review_1", "requestId": "req_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The owner (tok2 = user_2) reads the draft.
    let (status, body) = call(
        &h.app,
        "/rpc/pageReviews/draft",
        Some("tok2"),
        json!({ "json": { "pageId": "page_review_1", "requestId": "req_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["json"]["code"]
            .as_str()
            .unwrap()
            .contains("export default")
    );
}

#[tokio::test]
async fn connections_begin_for_organization_gates_and_dedupes_names() {
    let h = harness();
    // No managed organization -> TS FORBIDDEN message.
    let (status, body) = call(
        &h.app,
        "/rpc/connections/beginForOrganization",
        Some("tok1"),
        json!({ "json": { "provider": "github", "displayName": "Main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("Only organization owners and admins")
    );

    h.fill.seed_connection_org("user_1", "org_1");
    let (status, body) = call(
        &h.app,
        "/rpc/connections/beginForOrganization",
        Some("tok1"),
        json!({ "json": { "provider": "github", "displayName": "Main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["json"]["connectionId"]
            .as_str()
            .unwrap()
            .starts_with("connection_")
    );

    let (status, _) = call(
        &h.app,
        "/rpc/connections/beginForOrganization",
        Some("tok1"),
        json!({ "json": { "provider": "github", "displayName": "Main" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn mcp_assignments_replace_validates_bot_and_servers() {
    let h = harness();
    let bot_id = make_bot(&h, "Assign Bot");
    h.fill.seed_mcp_server("space_1", "user_1", "server_1");

    let (status, body) = call(
        &h.app,
        "/rpc/mcp/assignments/replace",
        Some("tok1"),
        json!({ "json": {
            "botId": bot_id,
            "assignments": [{ "serverId": "server_1", "allowedTools": ["search"] }]
        } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["json"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["allowAllTools"], true);
    assert_eq!(rows[0]["allowedTools"], json!(["search"]));

    // Unknown server id -> TS IsolationError (404).
    let (status, _) = call(
        &h.app,
        "/rpc/mcp/assignments/replace",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "assignments": [{ "serverId": "server_missing" }] } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Replacing with empty clears the assignments.
    let (status, body) = call(
        &h.app,
        "/rpc/mcp/assignments/replace",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "assignments": [] } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["json"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn call_answer_settlements_follow_ts_conflict_rules() {
    let h = harness();
    let bot_id = make_bot(&h, "Call Bot");
    let call_id = "11111111-2222-4333-8444-555555555555";
    let answer_key = "22222222-3333-4444-8555-666666666666";

    h.fill
        .seed_call(&bot_id, "user_1", call_id, CallStatus::Ringing, None, false);
    let (status, _) = call(
        &h.app,
        "/rpc/threads/declineCall",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "callId": call_id, "outcome": "declined" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Second decline: no longer ringing -> 409.
    let (status, body) = call(
        &h.app,
        "/rpc/threads/declineCall",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "callId": call_id, "outcome": "declined" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("no longer ringing")
    );

    // Answered call: wrong key conflicts, right key confirms, and a
    // release after confirmation settles nothing (still ok).
    let call2 = "33333333-4444-4555-8666-777777777777";
    h.fill.seed_call(
        &bot_id,
        "user_1",
        call2,
        CallStatus::Answered,
        Some(answer_key.into()),
        false,
    );
    let (status, _) = call(
        &h.app,
        "/rpc/threads/confirmCallAnswer",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "callId": call2, "answerKey": "99999999-8888-4777-8666-555555555555" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = call(
        &h.app,
        "/rpc/threads/confirmCallAnswer",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "callId": call2, "answerKey": answer_key } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Replay with the same key still confirms (TS idempotent branch).
    let (status, _) = call(
        &h.app,
        "/rpc/threads/confirmCallAnswer",
        Some("tok1"),
        json!({ "json": { "botId": bot_id, "callId": call2, "answerKey": answer_key } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn external_asks_returns_only_waiting_ask_messages() {
    let h = harness();
    let waiting: ThreadMessage = serde_json::from_value(json!({
        "id": "msg_ask_1",
        "threadId": "thread_ext_1",
        "seq": 1,
        "role": "bot",
        "blocks": [{ "kind": "ask", "text": "Which file?", "status": "pending" }],
        "createdAt": "2026-12-11T00:00:00.000Z"
    }))
    .expect("waiting ask message");
    let answered: ThreadMessage = serde_json::from_value(json!({
        "id": "msg_done_1",
        "threadId": "thread_ext_1",
        "seq": 2,
        "role": "bot",
        "blocks": [{ "kind": "ask", "text": "Done?", "status": "answered" }],
        "createdAt": "2026-12-11T00:01:00.000Z"
    }))
    .expect("answered ask message");
    h.fill.seed_external_conversation(
        "ext_conv_1",
        "space_1",
        "user_1",
        "Team chat",
        vec![waiting, answered],
    );

    let (status, body) = call(
        &h.app,
        "/rpc/externalConversations/asks",
        Some("tok1"),
        json!({ "json": { "externalConversationId": "ext_conv_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["title"], "Team chat");
    let messages = body["json"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], "msg_ask_1");

    // Another member cannot read the linking member's asks.
    let (status, _) = call(
        &h.app,
        "/rpc/externalConversations/asks",
        Some("tok2"),
        json!({ "json": { "externalConversationId": "ext_conv_1" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn honest_refusals_for_unwired_and_forbidden_procedures() {
    let h = harness();

    // TS FORBIDDEN stubs.
    for path in ["/rpc/deployment/get", "/rpc/security/events"] {
        let (status, body) = call(&h.app, path, Some("tok1"), json!({ "json": {} })).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
    let (status, _) = call(
        &h.app,
        "/rpc/integrationSetup/save",
        Some("tok1"),
        json!({ "json": { "provider": "github" } }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // integrationSetup.get mirrors the TS handler shape.
    let (status, body) = call(
        &h.app,
        "/rpc/integrationSetup/get",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["needsSetup"], false);
    assert_eq!(body["json"]["canConfigure"], false);
    assert!(
        body["json"]["webUrl"]
            .as_str()
            .unwrap()
            .ends_with("/integrations/setup")
    );

    // marketplace.catalog is wired: curated packs always merge; registry
    // availability depends on outbound GitHub access, so only the curated
    // entry and the response shape are asserted here.
    let (status, body) = call(
        &h.app,
        "/rpc/marketplace/catalog",
        Some("tok1"),
        json!({ "json": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["json"]["entries"].is_array());
    assert!(body["json"]["unavailableRegistries"].is_array());
    assert!(body["json"]["skippedEntries"].is_number());
    let curated_present = body["json"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["id"] == "rakazo:last30days");
    assert!(curated_present, "curated pack missing: {body}");

    // A query matching nothing filters curated packs out too.
    let (status, body) = call(
        &h.app,
        "/rpc/marketplace/catalog",
        Some("tok1"),
        json!({ "json": { "query": "zzzz-no-match-zzzz" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["entries"].as_array().unwrap().len(), 0);

    // capabilities.pluginPreview is wired to the bounded GitHub preview:
    // a non-HTTPS source refuses before any fetch with the TS BAD_REQUEST.
    let (status, body) = call(
        &h.app,
        "/rpc/capabilities/pluginPreview",
        Some("tok1"),
        json!({ "json": { "source": "http://github.com/example/plugin" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["message"],
        "Could not preview a supported plugin from this repository"
    );

    // meetings.ask: seeded transcript exists -> answers dep missing (503);
    // unknown meeting -> 404 before that.
    let (status, body) = call(
        &h.app,
        "/rpc/meetings/ask",
        Some("tok1"),
        json!({ "json": { "id": "meeting_fixture_ready", "question": "What was decided?" } }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let (status, _) = call(
        &h.app,
        "/rpc/meetings/ask",
        Some("tok1"),
        json!({ "json": { "id": "meeting_missing", "question": "?" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // updater.* require admin (TS requireAdmin): the fixture actor is
    // not an admin, so all three refuse before any sidecar contact.
    for path in ["/rpc/updater/status", "/rpc/updater/check", "/rpc/updater/apply"] {
        let (status, body) = call(&h.app, path, Some("tok1"), json!({ "json": {} })).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
    }
}

/// Minimal stub updater sidecar: serves capability/state/plan/apply
/// JSON by path and records every request line + body.
async fn spawn_sidecar(
    supported: bool,
) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let seen = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&buf).into_owned();
                seen.lock().unwrap().push(request.clone());
                let body = if request.starts_with("GET /state") {
                    format!(
                        "{{\"running\":false,\"currentTag\":\"sha-old\",\"previousTag\":\"sha-older\",\"lastRun\":null,\"capabilities\":{{\"mainChannel\":true,\"asyncApply\":{supported}}}}}"
                    )
                } else if request.starts_with("POST /plan") {
                    "{\"upToDate\":false,\"currentTag\":\"sha-old\",\"targetTag\":\"sha-new\",\"targetCommit\":\"abc123\",\"reason\":\"Latest main build: abc123.\"}".to_string()
                } else if request.starts_with("POST /apply") {
                    "{\"started\":true}".to_string()
                } else {
                    "{}".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.ok();
                socket.flush().await.ok();
            });
        }
    });
    (port, seen)
}

fn updater_harness(client: rakazo_api::updater_client::UpdaterClient) -> Harness {
    let bts = Arc::new(InMemoryStore::new());
    bts.seed_admin_emails(&["user_1@example.com"]);
    let fill = Arc::new(FillStore::new());
    let me = actor("user_1", "space_1");
    let other = actor("user_2", "space_1");
    let mut tokens = HashMap::new();
    for (token, who, session) in [("tok1", &me, "session_1"), (("tok2"), &other, "session_2")] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who.clone(),
                session_id: Some(session.into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let state = rakazo_api::rpc_registry_fill::FillState {
        bts: Arc::clone(&bts),
        fill: Arc::clone(&fill),
        updater: client,
        release_freshness: Arc::new(
            rakazo_api::release_freshness::ReleaseFreshnessService::disabled(),
        ),
        skill_directory: Arc::new(
            rakazo_api::skill_directory::SkillDirectoryService::default(),
        ),
        auth: None,
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::canned()),
        plugin_marketplace: test_marketplace(),
    };
    let app = rakazo_api::rpc_registry_fill::router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );
    Harness { app, bts, fill, me }
}

#[tokio::test]
async fn updater_admin_flow_against_stub_sidecar() {
    let (port, seen) = spawn_sidecar(true).await;
    let client = rakazo_api::updater_client::UpdaterClient::with_endpoint(
        &format!("http://127.0.0.1:{port}"),
        "sidecar-token",
        Some("rev123".to_string()),
    );
    let h = updater_harness(client);

    // Non-admin refuses before any sidecar contact.
    let (status, body) = call(&h.app, "/rpc/updater/check", Some("tok2"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = call(&h.app, "/rpc/updater/status", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["available"], true);
    assert_eq!(body["json"]["currentTag"], "sha-old");
    assert_eq!(body["json"]["revision"], "rev123");

    let (status, body) = call(&h.app, "/rpc/updater/check", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["upToDate"], false);
    assert_eq!(body["json"]["targetTag"], "sha-new");
    assert_eq!(body["json"]["targetCommit"], "abc123");

    let (status, body) = call(&h.app, "/rpc/updater/apply", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["started"], true);

    let seen = seen.lock().unwrap();
    let applies = seen.iter().filter(|r| r.starts_with("POST /apply")).count();
    assert_eq!(applies, 1, "exactly one sidecar apply action: {seen:?}");
    assert!(
        seen.iter()
            .any(|r| r.to_lowercase().contains("authorization: bearer sidecar-token")),
        "sidecar token presented: {seen:?}"
    );
    assert!(
        seen.iter().any(|r| r.contains("https://github.com/elie222/rakazo") && r.contains("\"channel\":\"main\"")),
        "fixed official main request posted: {seen:?}"
    );
}

#[tokio::test]
async fn release_freshness_admin_behind_notice_over_http() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Canned GitHub stub: newest stable published 2026-01-15; the
    // running commit was authored 2026-01-01 (14 whole days behind).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = if request.contains("/releases/latest") {
                    "{\"tag_name\":\"v1.2.3\",\"published_at\":\"2026-01-15T00:00:00Z\"}"
                } else {
                    "{\"committer\":{\"date\":\"2026-01-01T00:00:00Z\"}}"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.ok();
                socket.flush().await.ok();
            });
        }
    });

    let service = rakazo_api::release_freshness::ReleaseFreshnessService::new(
        format!("http://127.0.0.1:{port}"),
        Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        Arc::new(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        }),
    );
    let bts = Arc::new(InMemoryStore::new());
    bts.seed_admin_emails(&["user_1@example.com"]);
    let fill = Arc::new(FillStore::new());
    let me = actor("user_1", "space_1");
    let other = actor("user_2", "space_1");
    let mut tokens = HashMap::new();
    for (token, who, session) in [("tok1", &me, "session_1"), ("tok2", &other, "session_2")] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who.clone(),
                session_id: Some(session.into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let state = rakazo_api::rpc_registry_fill::FillState {
        bts: Arc::clone(&bts),
        fill: Arc::clone(&fill),
        updater: rakazo_api::updater_client::UpdaterClient::from_getters(&|_| None, None),
        release_freshness: Arc::new(service),
        skill_directory: Arc::new(
            rakazo_api::skill_directory::SkillDirectoryService::default(),
        ),
        auth: None,
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::canned()),
        plugin_marketplace: test_marketplace(),
    };
    let app = rakazo_api::rpc_registry_fill::router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );

    let (status, body) = call(&app, "/rpc/releaseFreshness", Some("tok2"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(&app, "/rpc/releaseFreshness", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["latestRelease"], "v1.2.3");
    assert_eq!(body["json"]["daysBehind"], 14);
}

#[tokio::test]
async fn skill_directory_search_over_stub_http() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let _ = n;
                let body = "{\"skills\":[{\"id\":\"s1\",\"name\":\"Git Helper\",\"source\":\"Octo/Git-Tools\",\"installs\":7}]}";
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.ok();
                socket.flush().await.ok();
            });
        }
    });

    let bts = Arc::new(InMemoryStore::new());
    let fill = Arc::new(FillStore::new());
    let state = rakazo_api::rpc_registry_fill::FillState {
        bts,
        fill,
        updater: rakazo_api::updater_client::UpdaterClient::from_getters(&|_| None, None),
        release_freshness: Arc::new(
            rakazo_api::release_freshness::ReleaseFreshnessService::disabled(),
        ),
        skill_directory: Arc::new(
            rakazo_api::skill_directory::SkillDirectoryService::with_base_url(format!(
                "http://127.0.0.1:{port}/api/search"
            )),
        ),
        auth: None,
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::canned()),
        plugin_marketplace: test_marketplace(),
    };
    let mut tokens = HashMap::new();
    tokens.insert(
        "tok1".to_owned(),
        ActorContext {
            actor: actor("user_1", "space_1"),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        },
    );
    let app = rakazo_api::rpc_registry_fill::router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );

    let (status, body) = call(
        &app,
        "/rpc/marketplace/skillDirectorySearch",
        Some("tok1"),
        json!({ "json": { "query": "git" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["results"][0]["name"], "Git Helper");
    assert_eq!(body["json"]["results"][0]["source"], "https://github.com/octo/git-tools");
    assert_eq!(body["json"]["results"][0]["installs"], 7);

    // Schema bounds: 1-char trimmed query is a 400 before any lookup.
    let (status, body) = call(
        &app,
        "/rpc/marketplace/skillDirectorySearch",
        Some("tok1"),
        json!({ "json": { "query": "g" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn updater_unsupported_and_outage_mapping() {
    // Unsupported capabilities: status degrades unavailable, check 400s.
    let (port, _seen) = spawn_sidecar(false).await;
    let client = rakazo_api::updater_client::UpdaterClient::with_endpoint(
        &format!("http://127.0.0.1:{port}"),
        "sidecar-token",
        None,
    );
    let h = updater_harness(client);
    let (status, body) = call(&h.app, "/rpc/updater/status", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["available"], false);
    let (status, body) = call(&h.app, "/rpc/updater/check", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("Update the updater sidecar")),
        "{body}"
    );

    // Outage: status degrades, check/apply answer 503.
    let client = rakazo_api::updater_client::UpdaterClient::with_endpoint(
        "http://127.0.0.1:9",
        "sidecar-token",
        None,
    );
    let h = updater_harness(client);
    let (status, body) = call(&h.app, "/rpc/updater/status", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["available"], false);
    for path in ["/rpc/updater/check", "/rpc/updater/apply"] {
        let (status, body) = call(&h.app, path, Some("tok1"), json!({ "json": {} })).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
    }

    // Unconfigured: status unavailable, check 400 "not enabled".
    let client = rakazo_api::updater_client::UpdaterClient::from_getters(&|_| None, None);
    let h = updater_harness(client);
    let (status, body) = call(&h.app, "/rpc/updater/check", Some("tok1"), json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|m| m.contains("not enabled")),
        "{body}"
    );
}

#[tokio::test]
async fn credential_pairing_requires_confirmation_and_persists_key() {
    let auth = Arc::new(rakazo_api::auth_routes::AuthStore::new_in_memory());
    let bts = Arc::new(InMemoryStore::new());
    let fill = Arc::new(FillStore::new());
    fill.seed_provider_origins("user_1", &["https://vault.example.com"]);
    let state = rakazo_api::rpc_registry_fill::FillState {
        bts: Arc::clone(&bts),
        fill: Arc::clone(&fill),
        updater: rakazo_api::updater_client::UpdaterClient::from_getters(&|_| None, None),
        release_freshness: Arc::new(
            rakazo_api::release_freshness::ReleaseFreshnessService::disabled(),
        ),
        skill_directory: Arc::new(
            rakazo_api::skill_directory::SkillDirectoryService::default(),
        ),
        auth: Some(Arc::clone(&auth)),
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::canned()),
        plugin_marketplace: test_marketplace(),
    };
    let mut tokens = HashMap::new();
    tokens.insert(
        "tok1".to_owned(),
        ActorContext {
            actor: actor("user_1", "space_1"),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        },
    );
    let app = rakazo_api::rpc_registry_fill::router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );

    // Connect an unpaired provider connection.
    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/connect",
        Some("tok1"),
        json!({ "json": { "label": "Vault", "origin": "https://vault.example.com" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let connection_id = body["json"]["id"].as_str().expect("connection id").to_owned();
    assert_eq!(body["json"]["paired"], false);

    // Unconfirmed session: pairing refuses 403 before minting.
    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/createPairing",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "IDENTITY_CONFIRMATION_REQUIRED", "{body}");

    // Fresh confirmation proof for this session + user.
    let now = chrono::Utc::now().timestamp_millis();
    auth.create_verification(
        &rakazo_auth::identity_confirmation_key("session_1"),
        "user_1",
        now + 300_000,
        now,
    )
    .await
    .unwrap();

    // Unknown connection still 404s after confirmation.
    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/createPairing",
        Some("tok1"),
        json!({ "json": { "connectionId": "conn_missing" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/createPairing",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pairing = body["json"]["pairing"].as_str().expect("pairing string");
    let prefix = format!("ecp1.{connection_id}.user_1.");
    assert!(pairing.starts_with(&prefix), "{pairing}");
    let key_segment = &pairing[prefix.len()..];
    assert_eq!(key_segment.len(), 43, "32-byte base64url key, no pad: {pairing}");

    // Sync now sees the persisted pairing.
    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/sync",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["json"]["paired"], true);

    // Security event recorded without the key material.
    let events = fill.security_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "credential.changed");
    assert_eq!(events[0]["metadata"]["connectionId"], connection_id);
    assert!(
        !serde_json::to_string(&events).unwrap().contains(key_segment),
        "pairing key never lands in audit rows"
    );

    // Disconnect is final: pairing afterwards 404s (no resurrection).
    let (status, _) = call(
        &app,
        "/rpc/credentialProviders/disconnect",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(
        &app,
        "/rpc/credentialProviders/createPairing",
        Some("tok1"),
        json!({ "json": { "connectionId": connection_id } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn meetings_ask_answers_over_shared_store() {
    let bts = Arc::new(InMemoryStore::new());
    let fill = Arc::new(
        FillStore::new().with_meetings_store(Arc::new(
            rakazo_api::rpc_meetings2::Meetings2Store::new_seeded(),
        )),
    );
    let state = rakazo_api::rpc_registry_fill::FillState {
        bts: Arc::clone(&bts),
        fill: Arc::clone(&fill),
        updater: rakazo_api::updater_client::UpdaterClient::from_getters(&|_| None, None),
        release_freshness: Arc::new(
            rakazo_api::release_freshness::ReleaseFreshnessService::disabled(),
        ),
        skill_directory: Arc::new(
            rakazo_api::skill_directory::SkillDirectoryService::default(),
        ),
        auth: None,
        meeting_answers: Arc::new(rakazo_api::meeting_answers::MeetingAnswers::canned()),
        plugin_marketplace: test_marketplace(),
    };
    let mut tokens = HashMap::new();
    tokens.insert(
        "tok1".to_owned(),
        ActorContext {
            actor: actor("user_1", "space_1"),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        },
    );
    let app = rakazo_api::rpc_registry_fill::router_with_guard_state(
        state,
        SignedInGuard::new(ActorResolver::static_map(tokens)),
    );

    // Ready seeded meeting with a transcript -> canned offline answer.
    let (status, body) = call(
        &app,
        "/rpc/meetings/ask",
        Some("tok1"),
        json!({ "json": { "id": "meeting_fixture_ready", "question": "when is the launch draft due?" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["json"]["answer"].as_str().is_some_and(|a| a.contains("Friday")),
        "{body}"
    );

    // Unknown meeting -> TS 404 surface.
    let (status, body) = call(
        &app,
        "/rpc/meetings/ask",
        Some("tok1"),
        json!({ "json": { "id": "meeting_missing", "question": "q?" } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Empty question -> 400 before any lookup.
    let (status, body) = call(
        &app,
        "/rpc/meetings/ask",
        Some("tok1"),
        json!({ "json": { "id": "meeting_fixture_ready", "question": "  " } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
