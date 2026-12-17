//! Registry completeness: every procedure in the TS oRPC contract must
//! resolve in the Rust router (non-404). Inventory extracted from the 17
//! contract files imported by
//! `~/projects/rakazo/packages/contracts/src/rpc/app-contract.ts:6-22`
//! (`oc.*` definitions), plus the two nested sub-contracts it reaches:
//! `credentialProviders` (`bots/bots-rpc.ts:311` ->
//! `bots/external-credentials.ts:169`) and `organizations/vault`
//! (`spaces/spaces-rpc.ts:72` -> `integrations/organization-vault.ts:37`).
//! Fresh count: 494 procedures (404 two-segment, 83 three-segment,
//! 5 one-segment, 2 four-segment). `docs/wave7-contract-gaps.md` counted
//! 487 because it missed the 7 `credentialProviders/*` procedures.
//!
//! Class: `CLIENT` = called by web/mobile (the 388-row table in
//! `docs/wave7-contract-gaps.md`); `OTHER` = the remaining 106
//! (desktop/CLI/worker/server-internal surface, not in that table).
//!
//! Each procedure is POSTed through the merged app router
//! (`../src/app.rs`) with a `{"json":{}}` envelope and no actor: typed
//! validation/auth errors (400/401/409/422...) prove the registry resolves
//! the path; only a 404 (`NOT_FOUND` gap or unmatched route) fails.

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
    routing::post,
};
use rakazo_api::{
    app::AppState,
    auth_guard::{AUTH_SESSION_EXEMPT_PREFIX, NON_RPC_SESSION_EXEMPTIONS, session_exemption},
};
use serde_json::json;
use tower::ServiceExt;

/// (RpcPath under `/rpc/`, class) for all 494 contract procedures.
const PROCEDURES: &[(&str, &str)] = &[
    ("accessGrants/codes", "CLIENT"),
    ("accessGrants/create", "CLIENT"),
    ("accessGrants/list", "CLIENT"),
    ("accessGrants/revoke", "CLIENT"),
    ("agentSecrets/list", "OTHER"),
    ("agentSecrets/put", "OTHER"),
    ("agentSecrets/remove", "OTHER"),
    ("agentSkills/create", "CLIENT"),
    ("agentSkills/get", "CLIENT"),
    ("agentSkills/list", "CLIENT"),
    ("agentSkills/remove", "CLIENT"),
    ("agentSkills/update", "CLIENT"),
    ("aiConsent/allow", "CLIENT"),
    ("aiConsent/decline", "CLIENT"),
    ("aiConsent/revoke", "OTHER"),
    ("aiConsent/status", "CLIENT"),
    ("analytics/modelSignInStep", "CLIENT"),
    ("analytics/screen", "CLIENT"),
    ("apiKeys/create", "CLIENT"),
    ("apiKeys/list", "CLIENT"),
    ("apiKeys/revoke", "CLIENT"),
    ("apiKeys/settingsPage", "OTHER"),
    ("approvalRules/effective", "CLIENT"),
    ("approvalRules/list", "CLIENT"),
    ("approvalRules/remove", "CLIENT"),
    ("approvalRules/set", "CLIENT"),
    ("artifacts/create", "CLIENT"),
    ("artifacts/get", "CLIENT"),
    ("artifacts/getById", "CLIENT"),
    ("artifacts/list", "OTHER"),
    ("artifacts/listSpace", "CLIENT"),
    ("artifacts/listVersions", "CLIENT"),
    ("artifacts/markUp", "CLIENT"),
    ("artifacts/remove", "CLIENT"),
    ("audit/events", "CLIENT"),
    ("autoReview/get", "CLIENT"),
    ("autoReview/set", "CLIENT"),
    ("availability/chooseForSpace", "CLIENT"),
    ("availability/items", "CLIENT"),
    ("availability/set", "CLIENT"),
    ("billing/changeTier", "CLIENT"),
    ("billing/checkout", "CLIENT"),
    ("billing/claimReferral", "OTHER"),
    ("billing/computerUsage", "OTHER"),
    ("billing/endTrial", "CLIENT"),
    ("billing/portal", "CLIENT"),
    ("billing/purchaseCredits", "CLIENT"),
    ("billing/redeemCreditCode", "CLIENT"),
    ("billing/refresh", "OTHER"),
    ("billing/renewTrial", "CLIENT"),
    ("billing/selectFunding", "CLIENT"),
    ("billing/setMonthlyCredits", "CLIENT"),
    ("billing/status", "CLIENT"),
    ("billing/switchToYearly", "CLIENT"),
    ("boards/get", "OTHER"),
    ("boards/list", "OTHER"),
    ("boards/rename", "OTHER"),
    ("bootstrap", "CLIENT"),
    ("botAvatars/createDesigner", "CLIENT"),
    ("botAvatars/generation", "CLIENT"),
    ("botSecrets/list", "OTHER"),
    ("botSecrets/put", "OTHER"),
    ("botSecrets/remove", "OTHER"),
    ("botSections/create", "CLIENT"),
    ("botSections/list", "OTHER"),
    ("botSections/remove", "CLIENT"),
    ("botSections/update", "CLIENT"),
    ("bots/archive", "CLIENT"),
    ("bots/browserEgress", "CLIENT"),
    ("bots/claimEmailAddress", "CLIENT"),
    ("bots/clearBrowserEgress", "CLIENT"),
    ("bots/create", "CLIENT"),
    ("bots/createFromTemplate", "CLIENT"),
    ("bots/duplicate", "CLIENT"),
    ("bots/emailAddress", "CLIENT"),
    ("bots/emailAddresses", "CLIENT"),
    ("bots/ensureWebhookSecret", "CLIENT"),
    ("bots/get", "CLIENT"),
    ("bots/importCreate", "CLIENT"),
    ("bots/importGroups", "CLIENT"),
    ("bots/importMany", "CLIENT"),
    ("bots/importPreview", "CLIENT"),
    ("bots/importSetupState", "OTHER"),
    ("bots/list", "CLIENT"),
    ("bots/listArchived", "CLIENT"),
    ("bots/remove", "CLIENT"),
    ("bots/removePreview", "CLIENT"),
    ("bots/reorder", "CLIENT"),
    ("bots/restore", "CLIENT"),
    ("bots/restoreInstructions", "CLIENT"),
    ("bots/revealWebhookSecret", "CLIENT"),
    ("bots/reviewTemplateShare", "CLIENT"),
    ("bots/rotateWebhookSecret", "CLIENT"),
    ("bots/setComputer", "CLIENT"),
    ("bots/shareTemplate", "CLIENT"),
    ("bots/templateShares", "CLIENT"),
    ("bots/templateSharing", "OTHER"),
    ("bots/templates", "OTHER"),
    ("bots/unshareTemplate", "CLIENT"),
    ("bots/update", "CLIENT"),
    ("calendar/createEntry", "CLIENT"),
    ("calendar/deleteEntry", "CLIENT"),
    ("calendar/range", "OTHER"),
    ("calendar/updateEntry", "CLIENT"),
    ("capabilities/catalogSearch", "CLIENT"),
    ("capabilities/deviceFlow/begin", "CLIENT"),
    ("capabilities/deviceFlow/poll", "CLIENT"),
    ("capabilities/install", "CLIENT"),
    ("capabilities/list", "CLIENT"),
    ("capabilities/pluginParts", "CLIENT"),
    ("capabilities/pluginPreview", "OTHER"),
    ("capabilities/remove", "CLIENT"),
    ("capabilities/sourcePresets", "CLIENT"),
    ("cloudComputers/size/get", "CLIENT"),
    ("cloudComputers/size/set", "CLIENT"),
    ("collections/archive", "CLIENT"),
    ("collections/create", "CLIENT"),
    ("collections/get", "OTHER"),
    ("collections/list", "OTHER"),
    ("collections/records/activities", "CLIENT"),
    ("collections/records/archive", "CLIENT"),
    ("collections/records/list", "CLIENT"),
    ("collections/records/relations", "CLIENT"),
    ("collections/records/save", "CLIENT"),
    ("collections/update", "OTHER"),
    ("computer/boot", "CLIENT"),
    ("computer/commands", "OTHER"),
    ("computer/dismissDiskWarning", "CLIENT"),
    ("computer/dismissUpdate", "CLIENT"),
    ("computer/downloadFile", "OTHER"),
    ("computer/files", "OTHER"),
    ("computer/heartbeat", "CLIENT"),
    ("computer/homeVersions", "CLIENT"),
    ("computer/input", "CLIENT"),
    ("computer/preview", "CLIENT"),
    ("computer/readFile", "OTHER"),
    ("computer/recover", "CLIENT"),
    ("computer/release", "CLIENT"),
    ("computer/releaseInterrupted", "OTHER"),
    ("computer/reset", "CLIENT"),
    ("computer/restoreHomeVersion", "CLIENT"),
    ("computer/screenUrl", "CLIENT"),
    ("computer/status", "CLIENT"),
    ("computer/stop", "OTHER"),
    ("computer/takeover", "CLIENT"),
    ("computer/terminalUrl", "OTHER"),
    ("computer/update", "OTHER"),
    ("computer/updates", "CLIENT"),
    ("computer/uploadFile", "OTHER"),
    ("computerProvider/account/get", "OTHER"),
    ("computerProvider/account/signIn/begin", "CLIENT"),
    ("computerProvider/account/signIn/complete", "CLIENT"),
    ("computerProvider/account/update", "OTHER"),
    ("computerProvider/get", "OTHER"),
    ("computerProvider/update", "OTHER"),
    ("connections/begin", "CLIENT"),
    ("connections/beginForOrganization", "OTHER"),
    ("connections/catalog", "CLIENT"),
    ("connections/complete", "CLIENT"),
    ("connections/list", "CLIENT"),
    ("connections/reconnectOrganization", "CLIENT"),
    ("connections/rename", "CLIENT"),
    ("connections/revoke", "CLIENT"),
    ("connections/tools", "CLIENT"),
    ("credentialProviders/connect", "OTHER"),
    ("credentialProviders/createPairing", "OTHER"),
    ("credentialProviders/disconnect", "OTHER"),
    ("credentialProviders/logins", "OTHER"),
    ("credentialProviders/saveLogin", "OTHER"),
    ("credentialProviders/status", "OTHER"),
    ("credentialProviders/sync", "OTHER"),
    ("deployment/get", "OTHER"),
    ("deployment/update", "OTHER"),
    ("devices/claim", "CLIENT"),
    ("devices/grant", "OTHER"),
    ("devices/phone", "CLIENT"),
    ("devices/result", "CLIENT"),
    ("export/accountPage", "OTHER"),
    ("export/accountToken", "CLIENT"),
    ("export/bot", "CLIENT"),
    ("externalConversations/answer", "CLIENT"),
    ("externalConversations/asks", "OTHER"),
    ("externalConversations/botChoices", "CLIENT"),
    ("externalConversations/updatePolicy", "CLIENT"),
    ("groups/archive", "CLIENT"),
    ("groups/create", "CLIENT"),
    ("groups/duplicate", "CLIENT"),
    ("groups/get", "OTHER"),
    ("groups/list", "CLIENT"),
    ("groups/listArchived", "CLIENT"),
    ("groups/remove", "CLIENT"),
    ("groups/restore", "CLIENT"),
    ("groups/update", "CLIENT"),
    ("health", "CLIENT"),
    ("integrationSetup/get", "OTHER"),
    ("integrationSetup/save", "OTHER"),
    ("links/favicon", "CLIENT"),
    ("mail/labels/create", "CLIENT"),
    ("mail/labels/delete", "CLIENT"),
    ("mail/labels/list", "OTHER"),
    ("mail/labels/setOnThread", "CLIENT"),
    ("mail/mailboxes", "CLIENT"),
    ("mail/send", "CLIENT"),
    ("mail/setThreadState", "CLIENT"),
    ("mail/thread", "CLIENT"),
    ("mail/threads", "OTHER"),
    ("marketplace/catalog", "OTHER"),
    ("marketplace/review", "CLIENT"),
    ("marketplace/skillDirectorySearch", "OTHER"),
    ("marketplace/submissionCounts", "CLIENT"),
    ("marketplace/submissions", "CLIENT"),
    ("mcp/assignments/all", "CLIENT"),
    ("mcp/assignments/approve", "CLIENT"),
    ("mcp/assignments/dismiss", "CLIENT"),
    ("mcp/assignments/list", "CLIENT"),
    ("mcp/assignments/replace", "OTHER"),
    ("mcp/defaultClients/get", "CLIENT"),
    ("mcp/defaultClients/remove", "CLIENT"),
    ("mcp/defaultClients/save", "CLIENT"),
    ("mcp/oauth/begin", "CLIENT"),
    ("mcp/oauth/complete", "CLIENT"),
    ("mcp/oauth/disconnect", "CLIENT"),
    ("mcp/servers/addAccount", "CLIENT"),
    ("mcp/servers/agents", "CLIENT"),
    ("mcp/servers/connect", "CLIENT"),
    ("mcp/servers/create", "CLIENT"),
    ("mcp/servers/createForBots", "CLIENT"),
    ("mcp/servers/createForOrganization", "CLIENT"),
    ("mcp/servers/list", "CLIENT"),
    ("mcp/servers/remove", "CLIENT"),
    ("mcp/servers/save", "CLIENT"),
    ("mcp/servers/test", "CLIENT"),
    ("mcp/servers/tools", "CLIENT"),
    ("mcp/servers/update", "CLIENT"),
    ("mcpClients/disconnect", "CLIENT"),
    ("mcpClients/list", "CLIENT"),
    ("mcpConsent", "CLIENT"),
    ("me", "CLIENT"),
    ("meetingCalendar/begin", "CLIENT"),
    ("meetingCalendar/complete", "CLIENT"),
    ("meetingCalendar/disconnect", "CLIENT"),
    ("meetingCalendar/removeSeries", "CLIENT"),
    ("meetingCalendar/select", "CLIENT"),
    ("meetingCalendar/skip", "CLIENT"),
    ("meetingCalendar/status", "CLIENT"),
    ("meetingCalendar/upcoming", "CLIENT"),
    ("meetings/ask", "OTHER"),
    ("meetings/deleteTranscript", "CLIENT"),
    ("meetings/join", "CLIENT"),
    ("meetings/leave", "CLIENT"),
    ("meetings/list", "CLIENT"),
    ("meetings/shareTranscript", "CLIENT"),
    ("meetings/transcript", "CLIENT"),
    ("memory/budget", "CLIENT"),
    ("memory/connectProvider", "CLIENT"),
    ("memory/disconnectProvider", "CLIENT"),
    ("memory/exportMarkdown", "OTHER"),
    ("memory/list", "CLIENT"),
    ("memory/providerConfig", "CLIENT"),
    ("memory/providers", "CLIENT"),
    ("memory/remove", "CLIENT"),
    ("memory/reviewSuggestion", "CLIENT"),
    ("memory/setDefaultScope", "CLIENT"),
    ("memory/suggestions", "CLIENT"),
    ("memory/update", "CLIENT"),
    ("memory/updateProvider", "CLIENT"),
    ("messaging/channels/leave", "CLIENT"),
    ("messaging/channels/list", "CLIENT"),
    ("messaging/channels/respond", "CLIENT"),
    ("messaging/connections/list", "CLIENT"),
    ("messaging/connections/respond", "CLIENT"),
    ("messaging/connections/revoke", "CLIENT"),
    ("messaging/identities/setBot", "OTHER"),
    ("messaging/identities/unlink", "CLIENT"),
    ("messaging/installations/complete", "CLIENT"),
    ("messaging/installations/list", "CLIENT"),
    ("messaging/installations/remove", "CLIENT"),
    ("messaging/installations/setBot", "CLIENT"),
    ("messaging/installations/start", "CLIENT"),
    ("messaging/link/start", "CLIENT"),
    ("messaging/status", "CLIENT"),
    ("models/backups", "OTHER"),
    ("models/beginOAuth", "CLIENT"),
    ("models/cancelOAuth", "CLIENT"),
    ("models/completeOAuth", "CLIENT"),
    ("models/connect", "CLIENT"),
    ("models/credentials", "CLIENT"),
    ("models/deployment/get", "CLIENT"),
    ("models/deployment/update", "CLIENT"),
    ("models/disconnect", "CLIENT"),
    ("models/disconnectPreview", "CLIENT"),
    ("models/finishOAuth", "CLIENT"),
    ("models/forRole", "CLIENT"),
    ("models/list", "CLIENT"),
    ("models/media", "CLIENT"),
    ("models/organizationConnections/available", "OTHER"),
    ("models/organizationConnections/create", "OTHER"),
    ("models/organizationConnections/list", "OTHER"),
    ("models/organizationConnections/remove", "OTHER"),
    ("models/organizationConnections/select", "CLIENT"),
    ("models/probeCatalog", "OTHER"),
    ("models/probeCli", "CLIENT"),
    ("models/probeOpenAiCompatible", "CLIENT"),
    ("models/rename", "CLIENT"),
    ("models/replaceFallback", "OTHER"),
    ("models/role", "CLIENT"),
    ("models/saveModelSettings", "CLIENT"),
    ("models/setBackups", "OTHER"),
    ("models/setDefault", "OTHER"),
    ("models/setMedia", "CLIENT"),
    ("models/setRole", "CLIENT"),
    ("models/submitOAuthCode", "CLIENT"),
    ("notifications/declineIncomingCall", "CLIENT"),
    ("notifications/followWorkActivity", "CLIENT"),
    ("notifications/registerCallPush", "CLIENT"),
    ("notifications/registerPush", "CLIENT"),
    ("notifications/registerWorkActivityStarts", "CLIENT"),
    ("notifications/subscribe", "CLIENT"),
    ("notifications/subscribeCalls", "CLIENT"),
    ("notifications/unregisterPush", "OTHER"),
    ("onboarding/appConnected", "CLIENT"),
    ("onboarding/checklist", "OTHER"),
    ("onboarding/choose", "CLIENT"),
    ("onboarding/dismissFocus", "CLIENT"),
    ("onboarding/firstBot", "CLIENT"),
    ("onboarding/promptFocus", "CLIENT"),
    ("onboarding/signupSurvey", "CLIENT"),
    ("onboarding/start", "CLIENT"),
    ("organizations/create", "CLIENT"),
    ("organizations/invitations/accept", "CLIENT"),
    ("organizations/invitations/cancel", "CLIENT"),
    ("organizations/invitations/create", "CLIENT"),
    ("organizations/invitations/preview", "OTHER"),
    ("organizations/list", "CLIENT"),
    ("organizations/members/addAllowedDomain", "CLIENT"),
    ("organizations/members/list", "CLIENT"),
    ("organizations/members/remove", "CLIENT"),
    ("organizations/members/removeAllowedDomain", "CLIENT"),
    ("organizations/members/setRole", "CLIENT"),
    ("organizations/remove", "CLIENT"),
    ("organizations/rename", "CLIENT"),
    ("organizations/vault/create", "CLIENT"),
    ("organizations/vault/list", "OTHER"),
    ("organizations/vault/remove", "CLIENT"),
    ("organizations/vault/revokeSession", "CLIENT"),
    ("organizations/vault/setAgents", "CLIENT"),
    ("organizations/vault/settings", "CLIENT"),
    ("organizations/vault/signIn", "CLIENT"),
    ("pageApps/install", "CLIENT"),
    ("pageApps/remove", "OTHER"),
    ("pageReviews/askRevision", "CLIENT"),
    ("pageReviews/comment", "CLIENT"),
    ("pageReviews/comments", "OTHER"),
    ("pageReviews/draft", "OTHER"),
    ("pageReviews/get", "CLIENT"),
    ("pageReviews/grant", "CLIENT"),
    ("pageReviews/grants", "CLIENT"),
    ("pageReviews/image", "CLIENT"),
    ("pageReviews/list", "OTHER"),
    ("pageReviews/publish", "CLIENT"),
    ("pageReviews/resolve", "CLIENT"),
    ("pageReviews/revoke", "CLIENT"),
    ("pageReviews/saveState", "CLIENT"),
    ("pages/ask", "CLIENT"),
    ("pages/followSource", "CLIENT"),
    ("pages/get", "CLIENT"),
    ("pages/list", "CLIENT"),
    ("pages/pin", "CLIENT"),
    ("pages/readSource", "CLIENT"),
    ("pages/remove", "CLIENT"),
    ("pages/rename", "CLIENT"),
    ("pages/setVisibility", "CLIENT"),
    ("paymentWallet/connect", "OTHER"),
    ("paymentWallet/disconnect", "OTHER"),
    ("paymentWallet/status", "CLIENT"),
    ("phoneCalls/end", "CLIENT"),
    ("phoneCalls/say", "CLIENT"),
    ("phoneCalls/transcript", "CLIENT"),
    ("pins/list", "OTHER"),
    ("pins/pin", "CLIENT"),
    ("pins/reorder", "OTHER"),
    ("pins/unpin", "CLIENT"),
    ("preferences/adoptTimezone", "CLIENT"),
    ("preferences/update", "CLIENT"),
    ("releaseFreshness", "OTHER"),
    ("routines/create", "CLIENT"),
    ("routines/history", "OTHER"),
    ("routines/list", "CLIENT"),
    ("routines/listForMentions", "CLIENT"),
    ("routines/mcpEventServers", "OTHER"),
    ("routines/mcpEventTypes", "OTHER"),
    ("routines/remove", "CLIENT"),
    ("routines/stopRun", "OTHER"),
    ("routines/testRun", "CLIENT"),
    ("routines/update", "CLIENT"),
    ("runs/list", "CLIENT"),
    ("scratchpad/create", "CLIENT"),
    ("scratchpad/list", "CLIENT"),
    ("scratchpad/remove", "CLIENT"),
    ("scratchpad/update", "CLIENT"),
    ("search/query", "CLIENT"),
    ("security/events", "OTHER"),
    ("skills/appendEvent", "OTHER"),
    ("skills/get", "OTHER"),
    ("skills/list", "CLIENT"),
    ("skills/remove", "OTHER"),
    ("skills/save", "CLIENT"),
    ("skills/snapshot", "OTHER"),
    ("skills/start", "CLIENT"),
    ("skills/stop", "CLIENT"),
    ("skills/testRun", "CLIENT"),
    ("skills/updateDraft", "CLIENT"),
    ("spacePolicy/get", "CLIENT"),
    ("spacePolicy/save", "CLIENT"),
    ("spaceSettings/overrides", "CLIENT"),
    ("spaceSettings/setOverride", "CLIENT"),
    ("spaces/create", "CLIENT"),
    ("spaces/invites/accept", "CLIENT"),
    ("spaces/invites/cancel", "CLIENT"),
    ("spaces/invites/create", "CLIENT"),
    ("spaces/invites/preview", "OTHER"),
    ("spaces/list", "CLIENT"),
    ("spaces/members/add", "CLIENT"),
    ("spaces/members/leave", "CLIENT"),
    ("spaces/members/list", "CLIENT"),
    ("spaces/members/remove", "CLIENT"),
    ("spaces/remove", "CLIENT"),
    ("spaces/rename", "CLIENT"),
    ("spendingLimit/get", "CLIENT"),
    ("spendingLimit/payments", "OTHER"),
    ("spendingLimit/set", "CLIENT"),
    ("threads/answer", "CLIENT"),
    ("threads/answerCall", "CLIENT"),
    ("threads/answerToolQuestion", "CLIENT"),
    ("threads/clear", "CLIENT"),
    ("threads/confirmCallAnswer", "OTHER"),
    ("threads/declineCall", "OTHER"),
    ("threads/endCall", "CLIENT"),
    ("threads/exportMarkdown", "OTHER"),
    ("threads/followUp", "CLIENT"),
    ("threads/get", "CLIENT"),
    ("threads/head", "CLIENT"),
    ("threads/markRead", "CLIENT"),
    ("threads/markUnread", "CLIENT"),
    ("threads/messages", "CLIENT"),
    ("threads/nativeCalendarClaim", "CLIENT"),
    ("threads/nativeCalendarPending", "CLIENT"),
    ("threads/nativeCalendarResult", "CLIENT"),
    ("threads/pins", "CLIENT"),
    ("threads/react", "CLIENT"),
    ("threads/releaseCallAnswer", "OTHER"),
    ("threads/retry", "CLIENT"),
    ("threads/send", "CLIENT"),
    ("threads/sendWithRoutines", "CLIENT"),
    ("threads/setPin", "CLIENT"),
    ("threads/skipImage", "CLIENT"),
    ("threads/snooze", "CLIENT"),
    ("threads/stop", "CLIENT"),
    ("threads/stopHelper", "CLIENT"),
    ("threads/subscribe", "CLIENT"),
    ("tickets/comment", "CLIENT"),
    ("tickets/comments", "CLIENT"),
    ("tickets/create", "CLIENT"),
    ("tickets/get", "OTHER"),
    ("tickets/list", "CLIENT"),
    ("tickets/move", "OTHER"),
    ("tickets/update", "CLIENT"),
    ("trustedLinkSites/list", "CLIENT"),
    ("trustedLinkSites/remove", "CLIENT"),
    ("trustedLinkSites/trust", "CLIENT"),
    ("updater/apply", "OTHER"),
    ("updater/check", "OTHER"),
    ("updater/status", "OTHER"),
    ("usage/breakdown", "OTHER"),
    ("usage/limits", "CLIENT"),
    ("usage/list", "OTHER"),
    ("usage/summary", "CLIENT"),
    ("vault/activity", "CLIENT"),
    ("vault/bots", "OTHER"),
    ("vault/import", "CLIENT"),
    ("vault/list", "CLIENT"),
    ("vault/put", "CLIENT"),
    ("vault/remove", "CLIENT"),
    ("vault/reveal", "CLIENT"),
    ("voice/catalog", "CLIENT"),
    ("voice/connect", "CLIENT"),
    ("voice/credentials", "CLIENT"),
    ("voice/disconnect", "CLIENT"),
    ("voice/models", "CLIENT"),
    ("voice/prepare", "CLIENT"),
    ("voice/setSpeechModel", "CLIENT"),
    ("voice/setVoice", "CLIENT"),
    ("voice/status", "CLIENT"),
    ("voice/voices", "CLIENT"),
];

#[test]
fn inventory_counts_and_uniqueness() {
    let client = PROCEDURES.iter().filter(|(_, c)| *c == "CLIENT").count();
    let other = PROCEDURES.iter().filter(|(_, c)| *c == "OTHER").count();
    assert_eq!(client, 388, "client-called count (wave7 doc table)");
    assert_eq!(other, 106, "non-client count (494 total - 388 client)");
    assert_eq!(PROCEDURES.len(), 494);
    let mut paths: Vec<&str> = PROCEDURES.iter().map(|(p, _)| *p).collect();
    paths.sort_unstable();
    paths.dedup();
    assert_eq!(paths.len(), PROCEDURES.len(), "duplicate procedure paths");
}

#[tokio::test]
async fn every_contract_procedure_resolves_non_404() {
    let app = rakazo_api::app::router(AppState::without_database());
    let mut gaps: Vec<String> = Vec::new();
    for &(path, class) in PROCEDURES {
        let uri = format!("/rpc/{path}");
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "json": {} }).to_string()))
                    .unwrap(),
            )
            .await
            .expect("router oneshot");
        // Status only: streaming procedures (threads/subscribe,
        // pages/ask, ...) must not be awaited to completion.
        if response.status() == StatusCode::NOT_FOUND {
            gaps.push(format!("{path} ({class})"));
        }
    }
    assert!(
        gaps.is_empty(),
        "unresolved (404) contract procedures ({}): {}",
        gaps.len(),
        gaps.join(", ")
    );
}

#[tokio::test]
async fn served_rpc_requires_session_before_parsing() {
    // Additional Rust procedures outside the TypeScript contract inventory.
    let rust_procedures = [
        "bots/delete",
        "routines/pause",
        "routines/resume",
        "runs/cancel",
        "runs/get",
        "runs/history",
        "spaces/get",
    ];
    let app = rakazo_api::app::live_router(AppState::without_database());
    let mut failures = Vec::new();
    let mut public_procedures = Vec::new();
    for (method, path) in PROCEDURES
        .iter()
        .map(|&(path, _)| (Method::POST, path))
        .chain(rust_procedures.into_iter().map(|path| (Method::POST, path)))
        .chain([(Method::GET, "threads/subscribe")])
    {
        let uri = format!("/rpc/{path}");
        if session_exemption(&method, &uri).is_some() {
            public_procedures.push((method, path));
            continue;
        }
        if let Err(failure) = check_session_required(&app, &method, &uri).await {
            failures.push(failure);
        }
    }
    assert_eq!(
        public_procedures,
        [(Method::POST, "health")],
        "TypeScript exposes only the health RPC before sign-in"
    );
    assert!(
        failures.is_empty(),
        "{} session regressions:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

async fn check_session_required(app: &Router, method: &Method, uri: &str) -> Result<(), String> {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .expect("router oneshot");
    let status = response.status();
    if status != StatusCode::UNAUTHORIZED {
        return Err(format!("{method} {uri} returned {}", status.as_u16()));
    }
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .map_err(|_| format!("{method} {uri} has an unreadable authentication envelope"))?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("{method} {uri} has an invalid authentication envelope"))?;
    if body["json"]["code"] != "UNAUTHORIZED" || body["json"]["status"] != 401 {
        return Err(format!(
            "{method} {uri} returned the wrong authentication envelope"
        ));
    }
    Ok(())
}

#[tokio::test]
async fn registry_check_detects_a_router_merged_after_the_guard() {
    let app = rakazo_api::app::live_router(AppState::without_database());
    let path = "/rpc/registry-test/example";
    check_session_required(&app, &Method::POST, path)
        .await
        .unwrap();

    let late_router = Router::new().route(path, post(|| async { StatusCode::NO_CONTENT }));
    let app = app.merge(late_router);
    assert_eq!(
        check_session_required(&app, &Method::POST, path).await,
        Err(format!("POST {path} returned 204")),
    );
}

#[test]
fn non_rpc_session_exemptions_match_the_inventory() {
    let mut observed: Vec<_> = NON_RPC_SESSION_EXEMPTIONS
        .iter()
        .flat_map(|&(methods, paths, _)| {
            methods
                .iter()
                .flat_map(move |&method| paths.iter().map(move |&path| (method, path)))
        })
        .collect();
    let mut expected = [
        ("GET", "/health"),
        ("HEAD", "/health"),
        ("GET", "/ready"),
        ("HEAD", "/ready"),
        ("GET", "/api/auth/callback/{id}"),
        ("HEAD", "/api/auth/callback/{id}"),
        ("POST", "/api/auth/callback/{id}"),
        ("GET", "/api/v1/openapi.json"),
        ("HEAD", "/api/v1/openapi.json"),
        ("GET", "/api/v1/models"),
        ("HEAD", "/api/v1/models"),
        ("GET", "/api/v1/tasks/{id}"),
        ("HEAD", "/api/v1/tasks/{id}"),
        ("GET", "/api/v1/tasks/{id}/events"),
        ("HEAD", "/api/v1/tasks/{id}/events"),
        ("POST", "/api/v1/chat/completions"),
        ("POST", "/api/v1/tasks"),
        ("POST", "/api/v1/tasks/{id}/messages"),
        ("GET", "/api/monitoring/config"),
        ("HEAD", "/api/monitoring/config"),
        ("POST", "/api/monitoring/tunnel"),
        // Device routes (ACC-13 pair/list/revoke, ACC-14 connect
        // and internal forwarding, ACC-15 consent and tunnels):
        // each authenticates its own credential or ticket.
        ("DELETE", "/api/devices/browser-egress/bots/{botId}"),
        ("DELETE", "/api/devices/self"),
        ("DELETE", "/api/devices/{deviceId}"),
        ("GET", "/api/audit-events/export"),
        ("HEAD", "/api/audit-events/export"),
        ("GET", "/api/devices"),
        ("HEAD", "/api/devices"),
        ("GET", "/api/devices/browser-egress"),
        ("GET", "/api/devices/browser-egress/bots/{botId}"),
        ("GET", "/api/devices/browser-egress/join"),
        ("GET", "/api/devices/connect"),
        ("HEAD", "/api/devices/connect"),
        ("GET", "/internal/user-devices/browser-egress"),
        ("POST", "/api/devices/browser-egress/bots/{botId}"),
        ("POST", "/api/devices/pair"),
        ("POST", "/api/devices/self/session"),
        ("POST", "/internal/user-devices/disconnect"),
        ("POST", "/internal/user-devices/request"),
    ];
    observed.sort_unstable();
    expected.sort_unstable();
    assert_eq!(observed, expected);
    for (method, path) in expected {
        assert!(
            session_exemption(&method.parse().unwrap(), path).is_some(),
            "{method} {path}"
        );
    }
    assert_eq!(AUTH_SESSION_EXEMPT_PREFIX, "/api/auth/");
    for (method, path) in [
        (Method::GET, "/api/auth/capabilities"),
        (Method::POST, "/api/auth/sign-up/email"),
        (Method::PATCH, "/api/auth/scim/v2/{*rest}"),
        (Method::GET, "/api/auth/{*rest}"),
    ] {
        assert!(
            session_exemption(&method, path).is_some(),
            "{method} {path}"
        );
    }
}

#[test]
fn session_exemptions_require_the_exact_method_and_route_pattern() {
    for (method, path) in [
        (Method::POST, "/rpc/%68ealth"),
        (Method::POST, "/rpc/Health"),
        (Method::POST, "/RPC/health"),
        (Method::POST, "/rpc//health"),
        (Method::POST, "/rpc/health/"),
        (Method::GET, "/rpc/health"),
        (Method::HEAD, "/rpc/health"),
        (Method::POST, "/health"),
        (Method::POST, "/ready"),
        (Method::GET, "/%68ealth"),
        (Method::GET, "/Health"),
        (Method::GET, "//health"),
        (Method::GET, "/health/"),
        (Method::GET, "/API/auth/capabilities"),
        (Method::GET, "/api/%61uth/capabilities"),
        (Method::GET, "/api//auth/capabilities"),
        (Method::GET, "/api/auth"),
        (Method::GET, "/api/authentication/capabilities"),
        (Method::GET, "/api/v1/tasks/task-id"),
        (Method::POST, "/api/v1/tasks/{id}"),
        (Method::GET, "/api/v1/chat/completions"),
        (Method::GET, "/api/v1/openapi.json/"),
        (Method::GET, "/api/monitoring/tunnel"),
        (Method::POST, "/api/monitoring/config"),
    ] {
        assert_eq!(session_exemption(&method, path), None, "{method} {path}");
    }
}

#[tokio::test]
async fn wrong_method_cannot_use_the_health_exemption() {
    let response = rakazo_api::app::live_router(AppState::without_database())
        .oneshot(Request::get("/rpc/health").body(Body::empty()).unwrap())
        .await
        .expect("router oneshot");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_procedure_still_404() {
    let app = rakazo_api::app::router(AppState::without_database());
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/nope/missing")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "json": {} }).to_string()))
                .unwrap(),
        )
        .await
        .expect("router oneshot");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
