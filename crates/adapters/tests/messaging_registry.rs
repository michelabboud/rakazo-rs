//! MSG-1 registry acceptance cases 1–7 (plan
//! `docs/plans/muse/messaging/MSG-1-platform-registry.md`), with
//! cases 4, 5 and 6 written to Ari's pass conditions, plus the
//! settings behaviors (pause, rotation, malformed rows, delayed
//! lookups) exercised against an in-memory
//! `MessagingConnections` fake. Persistence-backed cases 8–10 live
//! in `crates/db/tests/messaging_connections_postgres.rs`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rakazo_adapters::messaging_registry::{
    MessagingRegistry, PlatformInfo, RegistryError, ResolvedPlatform, SLACK_INSTALL_CALLBACK_PATH,
    provider_of_thread_id, to_adapter_thread_id, to_provider_thread_id,
};
use rakazo_adapters::messaging_rest::{
    MessagingEnvironment, MessagingMountOptions, PlatformConfig, SLACK_DESCRIPTOR,
};
use rakazo_adapters::messaging_settings::{DeploymentMessagingSettings, LoadedDeployment};
use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingConnectionsError, MessagingConnectionsFuture,
    MessagingInstallationRecord, MessagingInstallationSummary, ProviderConfigRecord,
};

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Every platform's required variables set to valid values.
fn full_env() -> BTreeMap<String, String> {
    env_map(&[
        ("SENDBLUE_API_KEY_ID", "sb-key-id"),
        ("SENDBLUE_API_SECRET", "sb-api-secret"),
        ("SENDBLUE_SIGNING_SECRET", "sb-signing"),
        ("SENDBLUE_PHONE_NUMBER", "+15550001111"),
        ("SLACK_BOT_TOKEN", "xoxb-env-token"),
        ("SLACK_SIGNING_SECRET", "slack-env-signing"),
        ("TEAMS_APP_ID", "teams-app-id"),
        ("TEAMS_APP_PASSWORD", "teams-password"),
        ("TEAMS_APP_TENANT_ID", "teams-tenant"),
        ("WHATSAPP_ACCESS_TOKEN", "wa-token"),
        ("WHATSAPP_PHONE_NUMBER_ID", "12345"),
        ("WHATSAPP_APP_SECRET", "wa-secret"),
        ("WHATSAPP_VERIFY_TOKEN", "wa-verify"),
        ("TELEGRAM_BOT_TOKEN", "tg-default-token"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "tg-default-secret"),
        ("LARK_APP_ID", "lark-app"),
        ("LARK_APP_SECRET", "lark-secret"),
        ("LARK_VERIFICATION_TOKEN", "lark-vtoken"),
        ("LINQ_API_KEY", "linq-key"),
        ("LINQ_SIGNING_SECRET", "linq-signing"),
        ("LINQ_PHONE_NUMBER", "+15552223333"),
        ("LINQ_WHATSAPP_API_KEY", "lw-key"),
        ("LINQ_WHATSAPP_SIGNING_SECRET", "whsec_dGVzdA=="),
        ("LINQ_WHATSAPP_PHONE_NUMBER", "+37250000001"),
        ("LINQ_WHATSAPP_ALLOWED_MARKETS", "EEA"),
        ("PHOTON_PROJECT_ID", "photon-proj"),
        ("PHOTON_PROJECT_SECRET", "photon-secret"),
    ])
}

#[derive(Clone)]
struct FakeRow {
    marker: String,
    plaintext: String,
}

struct FakeStore {
    configs: Mutex<HashMap<String, FakeRow>>,
    fail_open: Mutex<HashSet<String>>,
    installations: Mutex<HashMap<String, MessagingInstallationRecord>>,
    lookups: AtomicUsize,
    delay_next: Mutex<Option<Duration>>,
    delayed: AtomicBool,
}

impl FakeStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            configs: Mutex::new(HashMap::new()),
            fail_open: Mutex::new(HashSet::new()),
            installations: Mutex::new(HashMap::new()),
            lookups: AtomicUsize::new(0),
            delay_next: Mutex::new(None),
            delayed: AtomicBool::new(false),
        })
    }

    fn set_config(&self, provider: &str, marker: &str, plaintext: &str) {
        self.configs.lock().unwrap().insert(
            provider.to_owned(),
            FakeRow {
                marker: marker.to_owned(),
                plaintext: plaintext.to_owned(),
            },
        );
    }

    fn remove_config(&self, provider: &str) {
        self.configs.lock().unwrap().remove(provider);
    }

    fn set_fail_open(&self, provider: &str, fail: bool) {
        let mut set = self.fail_open.lock().unwrap();
        if fail {
            set.insert(provider.to_owned());
        } else {
            set.remove(provider);
        }
    }

    fn add_installation(&self, record: MessagingInstallationRecord) {
        self.installations
            .lock()
            .unwrap()
            .insert(record.id.clone(), record);
    }
}

fn scoped(
    record: &MessagingInstallationRecord,
    provider: &str,
    space_id: Option<&str>,
) -> Option<MessagingInstallationRecord> {
    if record.provider != provider {
        return None;
    }
    if let Some(space) = space_id
        && record.space_id != space
    {
        return None;
    }
    Some(MessagingInstallationRecord {
        id: record.id.clone(),
        provider: record.provider.clone(),
        workspace_id: record.workspace_id.clone(),
        workspace_name: record.workspace_name.clone(),
        space_id: record.space_id.clone(),
        user_id: record.user_id.clone(),
        bot_id: record.bot_id.clone(),
        credential: record.credential.clone(),
        ciphertext_digest: record.ciphertext_digest.clone(),
    })
}

impl MessagingConnections for FakeStore {
    fn provider_config<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Option<ProviderConfigRecord>> {
        Box::pin(async move {
            let row = self.configs.lock().unwrap().get(provider).cloned();
            let delay = self.delay_next.lock().unwrap().take();
            if let Some(delay) = delay {
                self.delayed.store(true, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
            }
            if self.fail_open.lock().unwrap().contains(provider) {
                return Err(MessagingConnectionsError::Unreadable);
            }
            Ok(row.map(|r| ProviderConfigRecord {
                plaintext: r.plaintext,
                ciphertext_digest: format!("digest:{}", r.marker),
            }))
        })
    }

    fn installation_by_id<'a>(
        &'a self,
        id: &'a str,
        provider: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            let found = self.installations.lock().unwrap().get(id).cloned();
            Ok(found.as_ref().and_then(|r| scoped(r, provider, space_id)))
        })
    }

    fn installation_by_workspace<'a>(
        &'a self,
        provider: &'a str,
        workspace_id: &'a str,
        space_id: Option<&'a str>,
    ) -> MessagingConnectionsFuture<'a, Option<MessagingInstallationRecord>> {
        Box::pin(async move {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            let found = self
                .installations
                .lock()
                .unwrap()
                .values()
                .find(|r| r.workspace_id == workspace_id)
                .cloned();
            Ok(found.as_ref().and_then(|r| scoped(r, provider, space_id)))
        })
    }

    fn installations<'a>(
        &'a self,
        provider: &'a str,
    ) -> MessagingConnectionsFuture<'a, Vec<MessagingInstallationSummary>> {
        Box::pin(async move {
            let mut out: Vec<MessagingInstallationSummary> = self
                .installations
                .lock()
                .unwrap()
                .values()
                .filter(|r| r.provider == provider)
                .map(|r| MessagingInstallationSummary {
                    id: r.id.clone(),
                    provider: r.provider.clone(),
                    workspace_id: r.workspace_id.clone(),
                    workspace_name: r.workspace_name.clone(),
                    space_id: r.space_id.clone(),
                    user_id: r.user_id.clone(),
                    bot_id: r.bot_id.clone(),
                })
                .collect();
            out.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(out)
        })
    }
}

fn registry(
    source: &BTreeMap<String, String>,
    store: Arc<FakeStore>,
) -> Result<MessagingRegistry, RegistryError> {
    MessagingRegistry::new(
        source,
        MessagingMountOptions::default(),
        store as Arc<dyn MessagingConnections>,
    )
}

fn linq_json(enabled: bool, phone: &str, api_key: &str) -> String {
    format!(
        r#"{{"provider":"linq","enabled":{enabled},"apiKey":"{api_key}","signingSecret":"linq-row-signing","phoneNumber":"{phone}"}}"#
    )
}

#[tokio::test]
async fn env_mounts_require_every_required_variable_in_mount_order() {
    let store = FakeStore::new();
    let reg = registry(&full_env(), store.clone()).unwrap();
    let listed: Vec<String> = reg
        .platforms()
        .await
        .iter()
        .map(|p| p.provider.clone())
        .collect();
    assert_eq!(
        listed,
        [
            "sendblue",
            "slack",
            "teams",
            "whatsapp",
            "telegram",
            "lark",
            "linq",
            "linq-whatsapp",
            "photon"
        ]
    );

    // Blank out one required variable per platform: it unmounts.
    for (provider, var) in [
        ("sendblue", "SENDBLUE_API_SECRET"),
        ("slack", "SLACK_BOT_TOKEN"),
        ("teams", "TEAMS_APP_PASSWORD"),
        ("whatsapp", "WHATSAPP_APP_SECRET"),
        ("telegram", "TELEGRAM_BOT_TOKEN"),
        ("lark", "LARK_APP_SECRET"),
        ("linq", "LINQ_API_KEY"),
        ("linq-whatsapp", "LINQ_WHATSAPP_API_KEY"),
        ("photon", "PHOTON_PROJECT_SECRET"),
    ] {
        let mut source = full_env();
        source.remove(var);
        let reg = registry(&source, store.clone()).unwrap();
        let listed: Vec<String> = reg
            .platforms()
            .await
            .iter()
            .map(|p| p.provider.clone())
            .collect();
        assert!(
            !listed.iter().any(|p| p == provider),
            "{provider} mounted without {var}: {listed:?}"
        );
    }
}

#[tokio::test]
async fn named_telegram_bot_reusing_default_token_is_skipped() {
    let mut source = full_env();
    source.insert("TELEGRAM_BOT_TOKEN_WORK".into(), "tg-default-token".into());
    source.insert(
        "TELEGRAM_WEBHOOK_SECRET_TOKEN_WORK".into(),
        "tg-work-secret".into(),
    );
    source.insert("TELEGRAM_BOT_TOKEN_OPS".into(), "tg-ops-token".into());
    source.insert(
        "TELEGRAM_WEBHOOK_SECRET_TOKEN_OPS".into(),
        "tg-ops-secret".into(),
    );
    let reg = registry(&source, FakeStore::new()).unwrap();
    let listed = providers_list(&reg).await;
    assert!(listed.iter().any(|p| p == "telegram"), "{listed:?}");
    assert!(listed.iter().any(|p| p == "telegram-ops"), "{listed:?}");
    assert!(
        !listed.iter().any(|p| p == "telegram-work"),
        "duplicate token mounted: {listed:?}"
    );
}

async fn providers_list(reg: &MessagingRegistry) -> Vec<String> {
    reg.platforms()
        .await
        .iter()
        .map(|p| p.provider.clone())
        .collect()
}

#[tokio::test]
async fn invalid_telegram_groups_and_lark_domain_stop_construction() {
    let mut source = full_env();
    source.insert("TELEGRAM_GROUPS".into(), "maybe".into());
    match registry(&source, FakeStore::new()) {
        Err(error) => assert_eq!(error.to_string(), "TELEGRAM_GROUPS must be on or off"),
        Ok(_) => panic!("TELEGRAM_GROUPS=maybe mounted"),
    }

    let mut source = full_env();
    source.insert("LARK_DOMAIN".into(), "procore".into());
    match registry(&source, FakeStore::new()) {
        Err(error) => assert_eq!(error.to_string(), "LARK_DOMAIN must be feishu or lark"),
        Ok(_) => panic!("LARK_DOMAIN=procore mounted"),
    }
}

#[tokio::test]
async fn slack_workspace_mode_all_sixteen_combinations() {
    let vars = [
        "SLACK_CLIENT_ID",
        "SLACK_CLIENT_SECRET",
        "SLACK_SIGNING_SECRET",
        "API_URL",
    ];
    let values = ["cid", "csecret", "ssigning", "https://api.example.test"];
    for mask in 0u8..16 {
        let mut source = BTreeMap::new();
        for (i, var) in vars.iter().enumerate() {
            if mask & (1 << i) != 0 {
                source.insert(var.to_string(), values[i].to_string());
            }
        }
        let has_id = mask & 1 != 0;
        let has_secret = mask & 2 != 0;
        let complete = mask == 0b1111;
        let off = !has_id && !has_secret;
        let result = registry(&source, FakeStore::new());
        if complete {
            let reg = result.unwrap_or_else(|e| panic!("mask {mask:04b}: {e}"));
            let mode = reg
                .slack_workspace()
                .expect("all four settings enable workspace mode");
            assert_eq!(mode.client_id, "cid");
            assert_eq!(
                mode.redirect_uri,
                format!("https://api.example.test{SLACK_INSTALL_CALLBACK_PATH}")
            );
        } else if off {
            let reg = result.unwrap_or_else(|e| panic!("mask {mask:04b}: {e}"));
            assert!(reg.slack_workspace().is_none(), "mask {mask:04b} enabled");
        } else {
            match result {
                Err(error) => assert_eq!(
                    error.to_string(),
                    "Slack workspace installs require client ID, client secret, signing secret and API_URL",
                    "mask {mask:04b}"
                ),
                Ok(_) => panic!("mask {mask:04b} mounted"),
            }
        }
    }

    // Whitespace-only counts as unset.
    let source = env_map(&[
        ("SLACK_CLIENT_ID", "   "),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("SLACK_SIGNING_SECRET", "ssigning"),
        ("API_URL", "https://api.example.test"),
    ]);
    match registry(&source, FakeStore::new()) {
        Err(error) => assert_eq!(
            error.to_string(),
            "Slack workspace installs require client ID, client secret, signing secret and API_URL"
        ),
        Ok(_) => panic!("whitespace client id treated as set"),
    }
}

#[tokio::test]
async fn workspace_mode_lists_slack_once_last_without_address_or_env_mount() {
    let mut source = full_env();
    source.insert("SLACK_CLIENT_ID".into(), "cid".into());
    source.insert("SLACK_CLIENT_SECRET".into(), "csecret".into());
    source.insert("API_URL".into(), "https://api.example.test".into());
    // full_env already carries SLACK_BOT_TOKEN + SLACK_SIGNING_SECRET.
    let store = FakeStore::new();
    let reg = registry(&source, store).unwrap();

    let listed = reg.platforms().await;
    let slack: Vec<&PlatformInfo> = listed.iter().filter(|p| p.provider == "slack").collect();
    assert_eq!(slack.len(), 1, "slack listed {:?} times", slack.len());
    assert_eq!(listed.last().unwrap().provider, "slack");
    assert_eq!(slack[0].capabilities, SLACK_DESCRIPTOR.capabilities);
    assert_eq!(slack[0].address, None);
    assert!(
        !reg.addresses().await.contains_key("slack"),
        "workspace slack must have no address"
    );
    assert!(matches!(
        reg.platform("slack").await.unwrap(),
        ResolvedPlatform::SlackWorkspace(_)
    ));
}

fn fake_installation(id: &str, credential: &str) -> MessagingInstallationRecord {
    MessagingInstallationRecord {
        id: id.into(),
        provider: "slack".into(),
        workspace_id: "T1".into(),
        workspace_name: "Workspace".into(),
        space_id: "space-1".into(),
        user_id: "user-1".into(),
        bot_id: "bot-1".into(),
        credential: credential.into(),
        ciphertext_digest: format!("digest:{id}"),
    }
}

/// Definite `{:?}` and `{:#?}` dumps of every surface a credential
/// could ride out on.
fn dump_all(env: &MessagingEnvironment) -> Vec<String> {
    vec![
        format!("{env:?}"),
        format!("{env:#?}"),
        format!("{:?}", env.telegram_bots),
        format!("{:?}", env.photon_projects),
    ]
}

#[tokio::test]
async fn debug_output_holds_no_supplied_credential_values() {
    let source = env_map(&[
        ("API_URL", "https://api.example.test"),
        ("SENDBLUE_API_KEY_ID", "SENT-SB-KEYID"),
        ("SENDBLUE_API_SECRET", "SENT-SB-SECRET"),
        ("SENDBLUE_SIGNING_SECRET", "SENT-SB-SIGNING"),
        ("SENDBLUE_PHONE_NUMBER", "+15551000001"),
        ("SLACK_BOT_TOKEN", "SENT-SLACK-TOKEN"),
        ("SLACK_SIGNING_SECRET", "SENT-SLACK-SIGNING"),
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "SENT-SLACK-CSECRET"),
        ("TEAMS_APP_ID", "SENT-TEAMS-APPID"),
        ("TEAMS_APP_PASSWORD", "SENT-TEAMS-PASSWORD"),
        ("TEAMS_APP_TENANT_ID", "SENT-TEAMS-TENANT"),
        ("WHATSAPP_ACCESS_TOKEN", "SENT-WA-TOKEN"),
        ("WHATSAPP_PHONE_NUMBER_ID", "SENT-WA-PHONEID"),
        ("WHATSAPP_APP_SECRET", "SENT-WA-SECRET"),
        ("WHATSAPP_VERIFY_TOKEN", "SENT-WA-VERIFY"),
        ("WHATSAPP_BOT_USERNAME", "wa_bot"),
        ("TELEGRAM_BOT_TOKEN", "SENT-TG-TOKEN"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "SENT-TG-SECRET"),
        ("TELEGRAM_BOT_TOKEN_OPS", "SENT-TG-OPS-TOKEN"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN_OPS", "SENT-TG-OPS-SECRET"),
        ("LARK_APP_ID", "SENT-LARK-ID"),
        ("LARK_APP_SECRET", "SENT-LARK-SECRET"),
        ("LARK_VERIFICATION_TOKEN", "SENT-LARK-VTOKEN"),
        ("LARK_ENCRYPT_KEY", "SENT-LARK-ENCRYPT"),
        ("LINQ_API_KEY", "SENT-ENV-LINQ-KEY"),
        ("LINQ_SIGNING_SECRET", "SENT-ENV-LINQ-SIGNING"),
        ("LINQ_PHONE_NUMBER", "+15551000002"),
        ("LINQ_WHATSAPP_API_KEY", "SENT-ENV-LW-KEY"),
        ("LINQ_WHATSAPP_SIGNING_SECRET", "whsec_dGVzdA=="),
        ("LINQ_WHATSAPP_PHONE_NUMBER", "+37250000011"),
        ("LINQ_WHATSAPP_ALLOWED_MARKETS", "EEA"),
        ("PHOTON_PROJECT_ID", "photon-proj"),
        ("PHOTON_PROJECT_SECRET", "SENT-PHOTON-SECRET"),
        ("PHOTON_WEBHOOK_SECRET", "SENT-PHOTON-WEBHOOK"),
        ("PHOTON_PROJECT_ID_COPY", "photon-proj-copy"),
        ("PHOTON_PROJECT_SECRET_COPY", "SENT-PHOTON-COPY-SECRET"),
    ]);
    let sentinels = [
        "SENT-SB-KEYID",
        "SENT-SB-SECRET",
        "SENT-SB-SIGNING",
        "SENT-SLACK-TOKEN",
        "SENT-SLACK-SIGNING",
        "SENT-SLACK-CSECRET",
        "SENT-TEAMS-APPID",
        "SENT-TEAMS-PASSWORD",
        "SENT-TEAMS-TENANT",
        "SENT-WA-TOKEN",
        "SENT-WA-PHONEID",
        "SENT-WA-SECRET",
        "SENT-WA-VERIFY",
        "SENT-TG-TOKEN",
        "SENT-TG-SECRET",
        "SENT-TG-OPS-TOKEN",
        "SENT-TG-OPS-SECRET",
        "SENT-LARK-ID",
        "SENT-LARK-SECRET",
        "SENT-LARK-VTOKEN",
        "SENT-LARK-ENCRYPT",
        "SENT-ENV-LINQ-KEY",
        "SENT-ENV-LINQ-SIGNING",
        "SENT-ENV-LW-KEY",
        "SENT-PHOTON-SECRET",
        "SENT-PHOTON-WEBHOOK",
        "SENT-PHOTON-COPY-SECRET",
        "SENT-DB-LINQ-KEY",
        "SENT-DB-LINQ-SIGNING",
        "SENT-DB-LW-KEY",
        "SENT-DB-LW-SIGNING",
        "SENT-DB-LW-PREV",
        "SENT-INST-TOKEN",
    ];

    let store = FakeStore::new();
    store.set_config(
        "linq",
        "linq-v1",
        &linq_json(true, "+15551000003", "SENT-DB-LINQ-KEY"),
    );
    store.set_config(
        "linq-whatsapp",
        "lw-v1",
        r#"{"provider":"linq-whatsapp","apiKey":"SENT-DB-LW-KEY","signingSecret":"whsec_U0VOVC1EQi1MVy1TSUdOSU5H","previousSigningSecret":"whsec_U0VOVC1EQi1MVy1QUkVW","phoneNumber":"+37250000012","allowedMarkets":["EEA"],"allowedRecipients":["+37250000013"]}"#,
    );
    store.add_installation(fake_installation("i1", "SENT-INST-TOKEN"));

    let env = MessagingEnvironment::from_map(&source, None).unwrap();
    let reg = registry(&source, store.clone()).unwrap();
    assert!(
        reg.slack_workspace().is_some(),
        "trio + API_URL must enable"
    );

    let mut dumps = dump_all(&env);
    dumps.push(format!("{:?}", reg.platforms().await));
    dumps.push(format!("{:?}", reg.slack_workspace().unwrap()));
    for provider in [
        "sendblue",
        "teams",
        "whatsapp",
        "telegram",
        "telegram-ops",
        "lark",
        "linq",
        "linq-whatsapp",
        "photon",
        "photon-copy",
    ] {
        match reg.platform(provider).await.unwrap() {
            ResolvedPlatform::Mounted(mount) => {
                dumps.push(format!("{mount:?}"));
                dumps.push(format!("{mount:#?}"));
            }
            other => panic!(
                "{provider} did not mount: {}",
                matches!(other, ResolvedPlatform::Unknown)
            ),
        }
    }
    let resolved = reg
        .resolve_thread("slack~i1:C1", Some("space-1"))
        .await
        .unwrap();
    dumps.push(format!("{:?}", resolved.mount));
    dumps.push(format!("{:?}", resolved.installation.as_ref().unwrap()));

    // An unreadable row errors targeted; the error must not echo it.
    let store2 = FakeStore::new();
    store2.set_config(
        "linq",
        "linq-v1",
        &linq_json(true, "+15551000003", "SENT-DB-LINQ-KEY"),
    );
    store2.set_fail_open("linq", true);
    let reg2 = registry(&source, store2).unwrap();
    match reg2.platform("linq").await {
        Err(error) => {
            dumps.push(error.to_string());
            dumps.push(format!("{error:?}"));
        }
        Ok(_) => panic!("unreadable row mounted"),
    }

    for dump in &dumps {
        for sentinel in sentinels {
            assert!(!dump.contains(sentinel), "{sentinel} leaked into: {dump}");
        }
    }
}

/// Loopback Bot API double: mode 0 = valid username, 1 = HTTP 500,
/// 2 = invalid username. Counts every request it receives.
fn start_bot_api(mode: Arc<AtomicU8>, hits: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { break };
            hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf);
            let response = match mode.load(Ordering::SeqCst) {
                1 => "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n".to_string(),
                2 => {
                    let body = r#"{"ok":true,"result":{"username":"x9"}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => {
                    let body = r#"{"ok":true,"result":{"username":"rakazo_bot"}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            };
            let _ = socket.write_all(response.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[tokio::test]
async fn telegram_link_address_cached_300s_success_30s_failure() {
    let mode = Arc::new(AtomicU8::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let base = start_bot_api(mode.clone(), hits.clone());

    let source = env_map(&[
        ("TELEGRAM_BOT_TOKEN", "SENT-TG-TOKEN"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "tg-secret"),
    ]);
    let base_instant = Instant::now();
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let clock = {
        let offset = offset.clone();
        move || base_instant + *offset.lock().unwrap()
    };
    let reg = MessagingRegistry::new(
        &source,
        MessagingMountOptions {
            telegram_base_url: Some(base),
            ..Default::default()
        },
        FakeStore::new() as Arc<dyn MessagingConnections>,
    )
    .unwrap()
    .with_link_clock(Arc::new(clock));

    async fn addresses_at(
        reg: &MessagingRegistry,
        offset: &Arc<Mutex<Duration>>,
        secs: u64,
    ) -> BTreeMap<String, String> {
        *offset.lock().unwrap() = Duration::from_secs(secs);
        reg.addresses().await
    }

    let a = addresses_at(&reg, &offset, 0).await;
    assert_eq!(a.get("telegram").map(String::as_str), Some("@rakazo_bot"));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "first lookup");
    let a = addresses_at(&reg, &offset, 0).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "cached within window");
    assert_eq!(a.get("telegram").map(String::as_str), Some("@rakazo_bot"));
    let _ = addresses_at(&reg, &offset, 299).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "still cached at 299s");
    let _ = addresses_at(&reg, &offset, 301).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2, "re-lookup after 300s");

    mode.store(1, Ordering::SeqCst);
    let a = addresses_at(&reg, &offset, 602).await;
    assert_eq!(hits.load(Ordering::SeqCst), 3, "failure lookup happened");
    assert!(!a.contains_key("telegram"), "failure keeps no address");
    let a = addresses_at(&reg, &offset, 602).await;
    assert_eq!(hits.load(Ordering::SeqCst), 3, "failure cached 30s");
    assert!(!a.contains_key("telegram"));

    mode.store(0, Ordering::SeqCst);
    let a = addresses_at(&reg, &offset, 633).await;
    assert_eq!(hits.load(Ordering::SeqCst), 4, "retry after 30s");
    assert_eq!(a.get("telegram").map(String::as_str), Some("@rakazo_bot"));

    mode.store(2, Ordering::SeqCst);
    let a = addresses_at(&reg, &offset, 934).await;
    assert_eq!(hits.load(Ordering::SeqCst), 5, "invalid username lookup");
    assert!(
        !a.contains_key("telegram"),
        "invalid username has no address"
    );
}

#[tokio::test]
async fn slack_thread_scoping_and_named_telegram_translation() {
    assert_eq!(provider_of_thread_id("slack~i1:C1"), "slack");
    assert_eq!(provider_of_thread_id("telegram-work:42"), "telegram-work");

    let store = FakeStore::new();
    store.add_installation(fake_installation("i1", "inst-token-1"));
    let source = env_map(&[
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("SLACK_SIGNING_SECRET", "ssigning"),
        ("API_URL", "https://api.example.test"),
    ]);
    let reg = registry(&source, store.clone()).unwrap();

    match reg.resolve_thread("slack:C1", None).await {
        Err(RegistryError::InvalidThread(msg)) => {
            assert_eq!(msg, "Workspace-scoped messaging thread required")
        }
        other => panic!("slack:C1 in workspace mode: {}", other.is_ok()),
    }
    let before = store.lookups.load(Ordering::SeqCst);
    for thread in ["slack~:C1", "slack~i1"] {
        match reg.resolve_thread(thread, None).await {
            Err(RegistryError::InvalidThread(msg)) => {
                assert_eq!(msg, "Invalid messaging thread", "{thread}")
            }
            other => panic!("{thread}: ok={}", other.is_ok()),
        }
    }
    assert_eq!(
        store.lookups.load(Ordering::SeqCst),
        before,
        "malformed ids must be refused before any lookup"
    );

    let resolved = reg
        .resolve_thread("slack~i1:C1:1.001", Some("space-1"))
        .await
        .unwrap();
    assert_eq!(resolved.provider, "slack");
    assert_eq!(resolved.native_thread_id, "slack:C1:1.001");
    assert_eq!(resolved.installation.as_ref().unwrap().id, "i1");
    match &resolved.mount.config {
        PlatformConfig::Slack { bot_token, .. } => assert_eq!(bot_token, "inst-token-1"),
        other => panic!(
            "expected slack config, got {}",
            matches!(other, PlatformConfig::Slack { .. })
        ),
    }

    match reg.resolve_thread("slack~i1:C1", Some("space-2")).await {
        Err(RegistryError::WorkspaceUnavailable) => {}
        other => panic!("wrong space resolved: ok={}", other.is_ok()),
    }
    match reg.resolve_thread("slack~gone:C1", None).await {
        Err(RegistryError::WorkspaceUnavailable) => {}
        other => panic!("unknown installation resolved: ok={}", other.is_ok()),
    }

    // Workspace mode off: the static slack mount answers slack: ids.
    let static_source = env_map(&[
        ("SLACK_BOT_TOKEN", "xoxb-static"),
        ("SLACK_SIGNING_SECRET", "static-signing"),
    ]);
    let reg = registry(&static_source, FakeStore::new()).unwrap();
    let resolved = reg.resolve_thread("slack:C1", None).await.unwrap();
    assert_eq!(resolved.native_thread_id, "slack:C1");
    assert!(resolved.installation.is_none());

    // Named telegram: Rakazo id <-> adapter-native id, both ways.
    let named_source = env_map(&[
        ("TELEGRAM_BOT_TOKEN_WORK", "tg-work-token"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN_WORK", "tg-work-secret"),
    ]);
    let reg = registry(&named_source, FakeStore::new()).unwrap();
    let resolved = reg.resolve_thread("telegram-work:42", None).await.unwrap();
    assert_eq!(resolved.provider, "telegram-work");
    assert_eq!(resolved.native_thread_id, "telegram:42");
    assert_eq!(
        to_provider_thread_id(&resolved.mount, "telegram:42"),
        "telegram-work:42"
    );
    assert_eq!(to_adapter_thread_id(&resolved.mount, "other:9"), "other:9");
    assert_eq!(
        to_provider_thread_id(&resolved.mount, "telegram-work:42"),
        "telegram-work:42",
        "nonmatching prefix passes unchanged"
    );
}

#[tokio::test]
async fn paused_rotation_and_env_fallback_without_rebuild() {
    let source = env_map(&[
        ("LINQ_API_KEY", "env-key"),
        ("LINQ_SIGNING_SECRET", "env-signing"),
        ("LINQ_PHONE_NUMBER", "+15552223333"),
    ]);
    let store = FakeStore::new();
    let reg = registry(&source, store.clone()).unwrap();

    store.set_config("linq", "v1", &linq_json(true, "+15551000001", "row-key"));
    match reg.platform("linq").await.unwrap() {
        ResolvedPlatform::Mounted(mount) => {
            assert_eq!(mount.address.as_deref(), Some("+15551000001"));
            match &mount.config {
                PlatformConfig::Linq { api_key, .. } => assert_eq!(api_key, "row-key"),
                _ => panic!("expected linq config"),
            }
        }
        _ => panic!("enabled row did not mount"),
    }
    assert_eq!(
        reg.addresses().await.get("linq").map(String::as_str),
        Some("+15551000001"),
        "row address replaces env address"
    );

    // Rotation: new sealed text, next call uses it.
    store.set_config("linq", "v2", &linq_json(true, "+15551000002", "row-key-2"));
    assert_eq!(
        reg.addresses().await.get("linq").map(String::as_str),
        Some("+15551000002")
    );

    // Paused: not listed, no address, env mount suppressed.
    store.set_config("linq", "v3", &linq_json(false, "+15551000002", "row-key-2"));
    assert!(matches!(
        reg.platform("linq").await.unwrap(),
        ResolvedPlatform::Paused(_)
    ));
    assert!(
        !providers_list(&reg).await.iter().any(|p| p == "linq"),
        "paused provider listed"
    );
    assert!(!reg.addresses().await.contains_key("linq"));
    assert!(reg.can_send_direct("linq", "+1555", None).await);
    match reg.resolve_thread("linq:+15551000002", None).await {
        Err(RegistryError::Paused { provider }) => assert_eq!(provider, "linq"),
        other => panic!("paused thread resolved: ok={}", other.is_ok()),
    }

    // Row deleted: env mount answers again.
    store.remove_config("linq");
    assert_eq!(
        reg.addresses().await.get("linq").map(String::as_str),
        Some("+15552223333")
    );
}

#[tokio::test]
async fn malformed_wrong_provider_and_unreadable_rows() {
    let source = env_map(&[
        ("LINQ_API_KEY", "env-key"),
        ("LINQ_SIGNING_SECRET", "env-signing"),
        ("LINQ_PHONE_NUMBER", "+15552223333"),
    ]);
    let store = FakeStore::new();
    let reg = registry(&source, store.clone()).unwrap();

    store.set_config("linq", "bad-json", "not json at all");
    match reg.platform("linq").await.unwrap() {
        ResolvedPlatform::Mounted(mount) => {
            assert_eq!(
                mount.address.as_deref(),
                Some("+15552223333"),
                "malformed falls back to env"
            )
        }
        _ => panic!("malformed row did not fall back"),
    }

    store.set_config(
        "linq",
        "wrong-provider",
        r#"{"provider":"linq-whatsapp","apiKey":"k","signingSecret":"s","phoneNumber":"+15550000000"}"#,
    );
    match reg.platform("linq").await.unwrap() {
        ResolvedPlatform::Mounted(mount) => {
            assert_eq!(
                mount.address.as_deref(),
                Some("+15552223333"),
                "wrong provider falls back"
            )
        }
        _ => panic!("wrong-provider row did not fall back"),
    }

    // Unreadable: targeted load errors; bulk omits the DB mount and
    // (with no env fallback configured here) the provider entirely.
    let bare = registry(&BTreeMap::new(), store.clone()).unwrap();
    store.set_fail_open("linq", true);
    match bare.platform("linq").await {
        Err(RegistryError::Unavailable) => {}
        other => panic!("unreadable targeted load: ok={}", other.is_ok()),
    }
    assert!(
        !providers_list(&bare).await.iter().any(|p| p == "linq"),
        "unreadable row listed in bulk"
    );
    // With env configured, bulk shows the env mount (absent path).
    assert_eq!(
        providers_list(&reg)
            .await
            .iter()
            .filter(|p| *p == "linq")
            .count(),
        1
    );
    assert_eq!(
        reg.addresses().await.get("linq").map(String::as_str),
        Some("+15552223333")
    );
}

#[tokio::test]
async fn delayed_old_lookup_cannot_unpublish_newer_rotation() {
    let store = FakeStore::new();
    store.set_config("linq", "v1", &linq_json(true, "+15551000001", "k1"));
    let settings = Arc::new(DeploymentMessagingSettings::new(
        store.clone() as Arc<dyn MessagingConnections>,
        MessagingMountOptions::default(),
    ));
    *store.delay_next.lock().unwrap() = Some(Duration::from_millis(300));

    let slow = {
        let settings = settings.clone();
        tokio::spawn(async move { settings.load("linq").await })
    };
    // Let the slow lookup read v1 and start sleeping, then rotate.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(store.delayed.load(Ordering::SeqCst));
    store.set_config("linq", "v2", &linq_json(true, "+15551000002", "k2"));

    let fresh = settings.load("linq").await.unwrap();
    let fresh_phone = match &fresh {
        LoadedDeployment::Enabled(mount) => mount.address.clone(),
        _ => panic!("fresh load not enabled"),
    };
    assert_eq!(fresh_phone.as_deref(), Some("+15551000002"));

    let slow_done = slow.await.unwrap().unwrap();
    let slow_phone = match &slow_done {
        LoadedDeployment::Enabled(mount) => mount.address.clone(),
        _ => panic!("slow load not enabled"),
    };
    assert_eq!(slow_phone.as_deref(), Some("+15551000001"), "slow read v1");

    let after = settings.load("linq").await.unwrap();
    match &after {
        LoadedDeployment::Enabled(mount) => {
            assert_eq!(
                mount.address.as_deref(),
                Some("+15551000002"),
                "newest value wins"
            )
        }
        _ => panic!("post-rotation load not enabled"),
    }
}

#[tokio::test]
async fn can_send_direct_linq_whatsapp_eligibility() {
    let store = FakeStore::new();
    store.set_config(
        "linq-whatsapp",
        "lw1",
        r#"{"provider":"linq-whatsapp","apiKey":"k","signingSecret":"whsec_dGVzdA==","phoneNumber":"+37250000001","allowedMarkets":["EEA"],"allowedRecipients":["+37250000007"]}"#,
    );
    let reg = registry(&BTreeMap::new(), store.clone()).unwrap();
    assert!(
        reg.can_send_direct("linq-whatsapp", "+372 50000007", None)
            .await
    );
    assert!(
        !reg.can_send_direct("linq-whatsapp", "+37250000008", None)
            .await,
        "EEA number outside pilot list"
    );
    assert!(
        !reg.can_send_direct("linq-whatsapp", "+12025550123", None)
            .await,
        "US market not permitted"
    );
    assert!(
        reg.can_send_direct("telegram", "+1555", None).await,
        "unknown provider queues"
    );

    store.set_config(
        "linq-whatsapp",
        "lw2",
        r#"{"provider":"linq-whatsapp","enabled":false,"apiKey":"k","signingSecret":"whsec_dGVzdA==","phoneNumber":"+37250000001","allowedMarkets":["EEA"]}"#,
    );
    assert!(
        reg.can_send_direct("linq-whatsapp", "+12025550123", None)
            .await,
        "paused queues true"
    );
}

#[tokio::test]
async fn surface_enabled_follows_effective_platforms() {
    let empty = registry(&BTreeMap::new(), FakeStore::new()).unwrap();
    assert!(!empty.surface_enabled(false, false).await);

    let telegram = env_map(&[
        ("TELEGRAM_BOT_TOKEN", "tok"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "sec"),
    ]);
    let reg = registry(&telegram, FakeStore::new()).unwrap();
    assert!(
        reg.surface_enabled(false, false).await,
        "linked mode: any mount"
    );
    assert!(
        !reg.surface_enabled(false, true).await,
        "open signup needs model"
    );
    assert!(reg.surface_enabled(true, true).await);

    // Workspace-mode slack alone counts as a platform (R21).
    let trio = env_map(&[
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("SLACK_SIGNING_SECRET", "ssigning"),
        ("API_URL", "https://api.example.test"),
    ]);
    let reg = registry(&trio, FakeStore::new()).unwrap();
    assert!(reg.surface_enabled(false, false).await);
}

#[tokio::test]
async fn slack_workspaces_lists_rows_in_workspace_mode_only() {
    let store = FakeStore::new();
    store.add_installation(fake_installation("i2", "tok2"));
    store.add_installation(fake_installation("i1", "tok1"));
    let mut other = fake_installation("i9", "tok9");
    other.provider = "teams".into();
    store.add_installation(other);

    let trio = env_map(&[
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("SLACK_SIGNING_SECRET", "ssigning"),
        ("API_URL", "https://api.example.test"),
    ]);
    let reg = registry(&trio, store.clone()).unwrap();
    let rows = reg.slack_workspaces().await.unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["i1", "i2"]);

    let bare = registry(&BTreeMap::new(), store).unwrap();
    assert!(bare.slack_workspaces().await.unwrap().is_empty());
}
