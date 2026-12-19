//! TOOL-46 provider routing: ports of TS `configured-sandbox.test.ts`,
//! `host-aware-sandbox.test.ts` (routing parts), and the unsafe-stop
//! quarantine part of `sandbox-sandbox-safety-stop.test.ts`.
//!
//! The TS suites drive a per-account "desktop" provider through a
//! mocked registry. The Rust registry's per-account kinds are
//! boat/wuying, so the saved kind here is `wuying` with the same
//! values shape; behaviour under test is identical.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sqlx::PgPool;

use rakazo_adapters::computer_providers::CreatedProvider;
use rakazo_adapters::computers::{
    BackgroundWorkState, ComputerRef, NativeEnvironment, PageBrowserCommand, PageBrowserResult,
    ProvisionRequest, SandboxError, SandboxProvider,
};
use rakazo_adapters::fake_sandbox::FakeSandboxProvider;
use rakazo_adapters::sandbox::Clock;
use rakazo_adapters::types::AdapterContext;
use rakazo_computers::host_aware::HostAwareSandbox;
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::{ConfiguredOptions, ConfiguredSandbox};
use rakazo_computers::router_settings::{
    ComputerGrant, ComputerProviderSelection, StoredSettings, parse_stored_settings,
};
use rakazo_computers::stub_provider::StubProvider;

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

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
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

/// A clock tests advance by hand (TS fake timers).
struct FakeClock {
    now: Mutex<i64>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(1_000_000),
        })
    }
    fn advance(&self, ms: i64) {
        *self.now.lock().unwrap() += ms;
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
    fn monotonic_ms(&self) -> u64 {
        self.now_ms().max(0) as u64
    }
}

fn ctx() -> AdapterContext {
    AdapterContext::new("1", "s", "u")
}

fn values() -> BTreeMap<String, String> {
    [
        ("accessKeyId", "test-id"),
        ("accessKeySecret", "test-secret-value"),
        ("regionId", "cn-hangzhou"),
        ("desktopId", "ecd-fake"),
        ("endUserId", "end-user"),
        ("mcpUrl", "https://gateway.example.com/mcp"),
        ("mcpToken", "tok-value"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

fn settings() -> StoredSettings {
    StoredSettings {
        provider: "wuying".to_owned(),
        values: values(),
        connections: BTreeMap::new(),
        grant: None,
        ciphertext: None,
        secret_id: None,
    }
}

fn with_desktop_id(mut settings: StoredSettings, desktop_id: &str) -> StoredSettings {
    settings
        .values
        .insert("desktopId".to_owned(), desktop_id.to_owned());
    settings
}

/// A stub standing in for a saved wuying connection (TS TestDesktop).
fn saved_stub(provision_ref: &str) -> Arc<StubProvider> {
    let mut stub = StubProvider::new("wuying");
    stub.provision_ref = Some(provision_ref.to_owned());
    stub.owns = Some(Arc::new({
        let owned = provision_ref.to_owned();
        move |kind: &str, reference: &str| Some(kind == "wuying" && reference == owned)
    }));
    stub.bills = Some(Arc::new(|kind: &str| Some(kind == "wuying")));
    Arc::new(stub)
}

fn provision_request(bot_id: &str) -> ProvisionRequest {
    ProvisionRequest {
        bot_id: bot_id.to_owned(),
        home_path: "/h".to_owned(),
        provider_ref: None,
        provider_kind: None,
        saved_at: None,
        size: None,
        trial: None,
        timezone: None,
        language: None,
    }
}

fn computer_ref(kind: &str, bot_id: &str, provider_ref: &str) -> ComputerRef {
    ComputerRef {
        id: provider_ref.to_owned(),
        bot_id: bot_id.to_owned(),
        kind: kind.to_owned(),
        provider_ref: provider_ref.to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

/// TS `setup()`: a configured sandbox over a fake primary, with
/// the deployment and per-account saved connections as stubs.
struct Setup {
    sandbox: Arc<ConfiguredSandbox>,
    deployment: Arc<StubProvider>,
    own_stub: Arc<StubProvider>,
    own: Arc<Mutex<HashMap<String, StoredSettings>>>,
    selection: Arc<Mutex<ComputerProviderSelection>>,
}

impl Setup {
    fn new(initial: ComputerProviderSelection) -> Self {
        let deployment = saved_stub("ecd-fake");
        let own_stub = saved_stub("ecd-own");
        let own: Arc<Mutex<HashMap<String, StoredSettings>>> = Arc::new(Mutex::new(HashMap::new()));
        let selection = Arc::new(Mutex::new(initial));
        let clock = FakeClock::new();
        let primary = Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        ))));
        let load: rakazo_computers::router::LoadSelectionFn = {
            let selection = selection.clone();
            Arc::new(move || {
                let selection = selection.clone();
                Box::pin(async move { Ok(selection.lock().unwrap().clone()) })
            })
        };
        let load_own: rakazo_computers::router::LoadOwnFn = {
            let own = own.clone();
            Arc::new(move |bot_id: String| {
                let own = own.clone();
                Box::pin(async move { Ok(own.lock().unwrap().get(&bot_id).cloned()) })
            })
        };
        let create_provider: rakazo_computers::router::CreateProviderFn = {
            let deployment = deployment.clone();
            let own_stub = own_stub.clone();
            Arc::new(move |chosen: StoredSettings| {
                let deployment = deployment.clone();
                let own_stub = own_stub.clone();
                Box::pin(async move {
                    let is_deployment =
                        chosen.values.get("desktopId").map(String::as_str) == Some("ecd-fake");
                    let stub = if is_deployment { deployment } else { own_stub };
                    Ok(Arc::new(ProviderCore::Stub(stub)))
                })
            })
        };
        let sandbox = Arc::new(ConfiguredSandbox::new(
            primary,
            load,
            ConfiguredOptions {
                load_own: Some(load_own),
                created_on_own: None,
                create_provider,
                clock: clock.clone() as Arc<dyn Clock>,
            },
        ));
        Self {
            sandbox,
            deployment,
            own_stub,
            own,
            selection,
        }
    }

    async fn select(&self, next: ComputerProviderSelection) {
        *self.selection.lock().unwrap() = next;
        self.sandbox.refresh().await.expect("refresh after select");
    }

    fn set_own(&self, bot_id: &str, settings: StoredSettings) {
        self.own.lock().unwrap().insert(bot_id.to_owned(), settings);
    }
}

fn default_selection() -> ComputerProviderSelection {
    ComputerProviderSelection {
        provider: "default".to_owned(),
        settings: None,
    }
}

fn wuying_selection() -> ComputerProviderSelection {
    ComputerProviderSelection {
        provider: "wuying".to_owned(),
        settings: Some(settings()),
    }
}

#[tokio::test]
async fn new_computers_go_to_selected_provider() {
    let setup = Setup::new(default_selection());
    setup.sandbox.refresh().await.unwrap();
    assert_eq!(
        setup
            .sandbox
            .provision_kind(None)
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "fake"
    );
    let on_primary = setup
        .sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    assert_eq!(on_primary.kind, "fake");

    setup.select(wuying_selection()).await;
    assert_eq!(setup.sandbox.describe().id, "wuying");
    assert_eq!(
        setup
            .sandbox
            .provision_kind(None)
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "wuying"
    );
    let on_selected = setup
        .sandbox
        .provision(provision_request("b"), &ctx())
        .await
        .unwrap();
    assert_eq!(on_selected.kind, "wuying");
    assert_eq!(on_selected.provider_ref, "ecd-fake");
}

#[tokio::test]
async fn existing_computer_stays_on_its_own_kind_provider() {
    let setup = Setup::new(wuying_selection());
    setup.sandbox.refresh().await.unwrap();
    let on_selected = setup
        .sandbox
        .provision(provision_request("w"), &ctx())
        .await
        .unwrap();
    assert_eq!(on_selected.kind, "wuying");
    setup
        .select(ComputerProviderSelection {
            provider: "default".to_owned(),
            settings: Some(settings()),
        })
        .await;
    // A selected-provider reference means nothing to the primary.
    let mut request = provision_request("p");
    request.provider_ref = Some(on_selected.provider_ref.clone());
    request.provider_kind = Some("wuying".to_owned());
    let on_primary = setup.sandbox.provision(request, &ctx()).await.unwrap();
    assert_eq!(on_primary.kind, "fake");
    assert_eq!(on_primary.fresh, Some(true));

    setup.sandbox.prepare(&on_selected, &ctx()).await.unwrap();
    setup.deployment.clear_calls();
    setup
        .sandbox
        .list_files(&on_selected, "", &ctx())
        .await
        .unwrap();
    assert!(
        setup
            .deployment
            .recorded()
            .contains(&"listFiles".to_owned())
    );
    assert_eq!(
        setup.sandbox.bills_while_running(&on_selected.kind),
        Some(true)
    );
}

#[tokio::test]
async fn own_team_computer_runs_on_saved_desktop() {
    let setup = Setup::new(wuying_selection());
    setup.set_own("mine", with_desktop_id(settings(), "ecd-own"));
    setup.sandbox.refresh().await.unwrap();
    assert_eq!(
        setup
            .sandbox
            .provision_kind(Some("mine"))
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "wuying"
    );
    let mine = setup
        .sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    let theirs = setup
        .sandbox
        .provision(provision_request("theirs"), &ctx())
        .await
        .unwrap();
    assert_eq!(mine.provider_ref, "ecd-own");
    assert_eq!(theirs.provider_ref, "ecd-fake");

    setup.sandbox.prepare(&mine, &ctx()).await.unwrap();
    setup.deployment.clear_calls();
    setup.own_stub.clear_calls();
    setup.sandbox.list_files(&mine, "", &ctx()).await.unwrap();
    assert!(setup.own_stub.recorded().contains(&"listFiles".to_owned()));
    assert!(setup.deployment.recorded().is_empty());
}

#[tokio::test]
async fn own_connection_marks_owned_starts() {
    let setup = Setup::new(wuying_selection());
    setup.set_own("mine", with_desktop_id(settings(), "ecd-own"));
    setup.sandbox.refresh().await.unwrap();
    assert!(
        setup
            .sandbox
            .own_connection("mine")
            .await
            .transpose()
            .unwrap()
            .unwrap()
    );
    assert!(
        !setup
            .sandbox
            .own_connection("theirs")
            .await
            .transpose()
            .unwrap()
            .unwrap()
    );
    let mine = setup
        .sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    assert_eq!(mine.own_connection, Some(true));
    let theirs = setup
        .sandbox
        .provision(provision_request("theirs"), &ctx())
        .await
        .unwrap();
    assert_eq!(theirs.own_connection, None);
}

#[tokio::test]
async fn computer_stays_on_deployment_until_restart_on_own() {
    let setup = Setup::new(wuying_selection());
    setup.sandbox.refresh().await.unwrap();
    let before = setup
        .sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    setup.set_own("mine", with_desktop_id(settings(), "ecd-own"));
    setup.sandbox.refresh().await.unwrap();

    setup.sandbox.prepare(&before, &ctx()).await.unwrap();
    setup.deployment.clear_calls();
    setup.sandbox.list_files(&before, "", &ctx()).await.unwrap();
    assert!(
        setup
            .deployment
            .recorded()
            .contains(&"listFiles".to_owned())
    );

    let mut request = provision_request("mine");
    request.provider_ref = Some(before.provider_ref.clone());
    request.provider_kind = Some("wuying".to_owned());
    let after = setup.sandbox.provision(request, &ctx()).await.unwrap();
    assert_eq!(after.provider_ref, "ecd-own");
    assert_eq!(after.fresh, Some(true));
}

#[tokio::test]
async fn own_desktop_even_when_default_is_another_provider() {
    let setup = Setup::new(default_selection());
    setup.set_own("mine", with_desktop_id(settings(), "ecd-own"));
    setup.sandbox.refresh().await.unwrap();
    assert_eq!(
        setup
            .sandbox
            .provision_kind(None)
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "fake"
    );
    assert_eq!(
        setup
            .sandbox
            .provision_kind(Some("mine"))
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "wuying"
    );
    let mine = setup
        .sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    assert_eq!(mine.kind, "wuying");
}

#[tokio::test]
async fn background_probe_answers_active_or_idle() {
    let setup = Setup::new(default_selection());
    let computer = setup
        .sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    let state = setup
        .sandbox
        .inspect_background_work(&computer, "marker", &ctx())
        .await;
    assert!(matches!(
        state,
        BackgroundWorkState::Active | BackgroundWorkState::Idle
    ));
}

#[tokio::test]
async fn delete_machine_uses_saved_connection_for_its_kind_only() {
    use rakazo_adapters::computers::UnreferencedMachine;
    use rakazo_adapters::types::AbortSignal;

    let primary_stub = Arc::new(StubProvider::new("fake"));
    let saved = saved_stub("ecd-fake");
    let primary = Arc::new(ProviderCore::Stub(primary_stub.clone()));
    let load: rakazo_computers::router::LoadSelectionFn =
        Arc::new(|| Box::pin(async { Ok(wuying_selection()) }));
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let saved = saved.clone();
        Arc::new(move |_chosen: StoredSettings| {
            let saved = saved.clone();
            Box::pin(async move { Ok(Arc::new(ProviderCore::Stub(saved))) })
        })
    };
    let sandbox = ConfiguredSandbox::new(
        primary,
        load,
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider,
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    sandbox.refresh().await.unwrap();
    let machine = UnreferencedMachine {
        provider: "wuying".to_owned(),
        machine_id: "machine-1".to_owned(),
        home_key: Some("home".to_owned()),
    };
    sandbox
        .delete_machine(machine, AbortSignal::new())
        .await
        .transpose()
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.delete_calls.lock().unwrap().clone(),
        vec![("wuying".to_owned(), "machine-1".to_owned())]
    );
    // No connection for this kind: never ask another kind's provider.
    let error = sandbox
        .delete_machine(
            UnreferencedMachine {
                provider: "incus".to_owned(),
                machine_id: "rakazo-1".to_owned(),
                home_key: Some("home".to_owned()),
            },
            AbortSignal::new(),
        )
        .await
        .transpose()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("No configured computer provider")
    );
    assert!(primary_stub.delete_calls.lock().unwrap().is_empty());
}

fn retained_selection() -> ComputerProviderSelection {
    let mut retained = settings();
    retained.provider = "test-cloud".to_owned();
    retained.values = [("apiKey", "test-key")]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    retained.connections = [("wuying".to_owned(), values())].into_iter().collect();
    ComputerProviderSelection {
        provider: "test-cloud".to_owned(),
        settings: Some(retained),
    }
}

#[tokio::test]
async fn retained_connection_routes_after_provider_switch() {
    let setup = Setup::new(wuying_selection());
    let computer = setup
        .sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    setup.select(retained_selection()).await;
    setup.sandbox.prepare(&computer, &ctx()).await.unwrap();
    setup.deployment.clear_calls();
    setup
        .sandbox
        .list_files(&computer, "", &ctx())
        .await
        .unwrap();
    assert!(
        setup
            .deployment
            .recorded()
            .contains(&"listFiles".to_owned())
    );
}

#[tokio::test]
async fn keeps_home_asks_retained_connection_not_selected() {
    // TS: the deployment connection reports no persistent home;
    // the provider the switch selects keeps its disk.
    let mut deployment_stub = StubProvider::new("wuying");
    deployment_stub.persistent_home = false;
    deployment_stub.provision_ref = Some("ecd-fake".to_owned());
    deployment_stub.owns = Some(Arc::new(|kind: &str, reference: &str| {
        Some(kind == "wuying" && reference == "ecd-fake")
    }));
    let deployment = Arc::new(deployment_stub);
    let selected_stub = saved_stub("ecd-selected");
    let selection = Arc::new(Mutex::new(wuying_selection()));
    let load: rakazo_computers::router::LoadSelectionFn = {
        let selection = selection.clone();
        Arc::new(move || {
            let selection = selection.clone();
            Box::pin(async move { Ok(selection.lock().unwrap().clone()) })
        })
    };
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let deployment = deployment.clone();
        let selected_stub = selected_stub.clone();
        Arc::new(move |chosen: StoredSettings| {
            let deployment = deployment.clone();
            let selected_stub = selected_stub.clone();
            Box::pin(async move {
                let stub = if chosen.provider == "wuying" {
                    deployment
                } else {
                    selected_stub
                };
                Ok(Arc::new(ProviderCore::Stub(stub)))
            })
        })
    };
    let sandbox = Arc::new(ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        load,
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider,
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    ));
    sandbox.refresh().await.unwrap();
    let computer = sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    assert_eq!(computer.kind, "wuying");
    *selection.lock().unwrap() = retained_selection();
    sandbox.refresh().await.unwrap();
    // TS asks the retained connection, not the selected provider.
    assert!(sandbox.describe().capabilities.persistent_home);
    assert_eq!(sandbox.keeps_home(&computer).await, Some(false));
}

#[tokio::test]
async fn unreachable_computer_reports_gone() {
    let setup = Setup::new(wuying_selection());
    let computer = setup
        .sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    setup.select(default_selection()).await;
    let error = setup.sandbox.prepare(&computer, &ctx()).await.unwrap_err();
    assert!(
        error.to_string().contains("no longer configured"),
        "{error}"
    );
}

#[tokio::test]
async fn environment_describes_where_a_computer_will_start() {
    let setup = Setup::new(wuying_selection());
    setup.sandbox.refresh().await.unwrap();
    *setup.deployment.environment_value.lock().unwrap() = Some(NativeEnvironment {
        home: "C:\\Users\\bot".to_owned(),
        shell: "powershell.exe".to_owned(),
        platform: "win32".to_owned(),
    });
    let computer = computer_ref("wuying", "new", "");
    let environment = setup
        .sandbox
        .environment(&computer, &ctx())
        .await
        .transpose()
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(environment.home, "C:\\Users\\bot");
    assert_eq!(environment.shell, "powershell.exe");
    assert_eq!(environment.platform, "win32");
}

/// A sandbox whose two saved connections do not recognise their
/// references (TS `ownsReference: undefined`): starts are told
/// apart by the recorded `createdOnOwnConnection` map instead.
struct CreatedOnOwnSetup {
    sandbox: Arc<ConfiguredSandbox>,
    deployment: Arc<StubProvider>,
    mine: Arc<StubProvider>,
    own: Arc<Mutex<Option<StoredSettings>>>,
    created: Arc<Mutex<HashMap<String, bool>>>,
}

impl CreatedOnOwnSetup {
    fn new() -> Self {
        let mut deployment = StubProvider::new("wuying");
        deployment.provision_ref = Some("sandbox-1".to_owned());
        let deployment = Arc::new(deployment);
        let mut mine = StubProvider::new("wuying");
        mine.provision_ref = Some("sandbox-own".to_owned());
        let mine = Arc::new(mine);
        let own: Arc<Mutex<Option<StoredSettings>>> = Arc::new(Mutex::new(None));
        let created: Arc<Mutex<HashMap<String, bool>>> = Arc::new(Mutex::new(HashMap::new()));
        let selection = Arc::new(Mutex::new(wuying_selection()));
        let primary = Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        ))));
        let load: rakazo_computers::router::LoadSelectionFn = {
            let selection = selection.clone();
            Arc::new(move || {
                let selection = selection.clone();
                Box::pin(async move { Ok(selection.lock().unwrap().clone()) })
            })
        };
        let load_own: rakazo_computers::router::LoadOwnFn = {
            let own = own.clone();
            Arc::new(move |_bot_id: String| {
                let own = own.clone();
                Box::pin(async move { Ok(own.lock().unwrap().clone()) })
            })
        };
        let created_on_own: rakazo_computers::router::CreatedOnOwnFn = {
            let created = created.clone();
            Arc::new(move |computer: ComputerRef| {
                let created = created.clone();
                Box::pin(
                    async move { created.lock().unwrap().get(&computer.provider_ref).copied() },
                )
            })
        };
        let create_provider: rakazo_computers::router::CreateProviderFn = {
            let deployment = deployment.clone();
            let mine = mine.clone();
            Arc::new(move |chosen: StoredSettings| {
                let deployment = deployment.clone();
                let mine = mine.clone();
                Box::pin(async move {
                    let is_mine =
                        chosen.values.get("desktopId").map(String::as_str) == Some("sandbox-own");
                    let stub = if is_mine { mine } else { deployment };
                    Ok(Arc::new(ProviderCore::Stub(stub)))
                })
            })
        };
        let sandbox = Arc::new(ConfiguredSandbox::new(
            primary,
            load,
            ConfiguredOptions {
                load_own: Some(load_own),
                created_on_own: Some(created_on_own),
                create_provider,
                clock: FakeClock::new() as Arc<dyn Clock>,
            },
        ));
        Self {
            sandbox,
            deployment,
            mine,
            own,
            created,
        }
    }

    async fn refresh(&self) {
        self.sandbox.refresh().await.expect("refresh");
    }
}

#[tokio::test]
async fn deployment_computers_stay_when_owner_connects_same_provider() {
    let setup = CreatedOnOwnSetup::new();
    setup.refresh().await;
    let before = setup
        .sandbox
        .provision(provision_request("home"), &ctx())
        .await
        .unwrap();
    assert_eq!(before.provider_ref, "sandbox-1");
    setup
        .created
        .lock()
        .unwrap()
        .insert(before.provider_ref.clone(), false);

    *setup.own.lock().unwrap() = Some(with_desktop_id(settings(), "sandbox-own"));
    setup.refresh().await;
    setup.sandbox.list_files(&before, "", &ctx()).await.unwrap();
    assert_eq!(setup.deployment.recorded(), vec!["listFiles".to_owned()]);
    assert!(setup.mine.recorded().is_empty());

    let mut request = provision_request("home");
    request.provider_ref = Some(before.provider_ref.clone());
    request.provider_kind = Some("wuying".to_owned());
    let after = setup.sandbox.provision(request, &ctx()).await.unwrap();
    assert_eq!(after.provider_ref, "sandbox-own");
    assert_eq!(after.own_connection, Some(true));
    setup.sandbox.list_files(&after, "", &ctx()).await.unwrap();
    assert_eq!(setup.mine.recorded(), vec!["listFiles".to_owned()]);
}

#[tokio::test]
async fn own_computer_never_moves_to_deployment_after_disconnect() {
    let setup = CreatedOnOwnSetup::new();
    *setup.own.lock().unwrap() = Some(with_desktop_id(settings(), "sandbox-own"));
    let computer = setup
        .sandbox
        .provision(provision_request("home"), &ctx())
        .await
        .unwrap();
    assert_eq!(computer.provider_ref, "sandbox-own");

    *setup.own.lock().unwrap() = None;
    setup.refresh().await;
    let error = setup
        .sandbox
        .list_files(&computer, "", &ctx())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("no longer configured"),
        "{error}"
    );
    assert!(setup.deployment.recorded().is_empty());
}

#[tokio::test]
async fn refuses_a_reference_from_another_account_connection() {
    let setup = Setup::new(default_selection());
    setup.set_own("mine", with_desktop_id(settings(), "ecd-own"));
    let computer = setup
        .sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    assert_eq!(computer.provider_ref, "ecd-own");
    let foreign = ComputerRef {
        provider_ref: "ecd-another".to_owned(),
        ..computer
    };
    let error = setup.sandbox.prepare(&foreign, &ctx()).await.unwrap_err();
    assert!(
        error.to_string().contains("no longer configured"),
        "{error}"
    );
}

#[tokio::test]
async fn primary_kinds_the_registry_does_not_know_stay_on_primary() {
    // A kind Settings never selects can only belong to the
    // primary, even when the primary now provisions elsewhere.
    let mut primary_stub = StubProvider::new("fake");
    primary_stub.provision_kind_answer = Some("host".to_owned());
    let primary = Arc::new(ProviderCore::Stub(Arc::new(primary_stub)));
    let sandbox = ConfiguredSandbox::new(
        primary,
        Arc::new(|| Box::pin(async { Ok(default_selection()) })),
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider: Arc::new(|_chosen: StoredSettings| {
                Box::pin(async {
                    Ok(Arc::new(ProviderCore::Created(Arc::new(
                        CreatedProvider::Fake(FakeSandboxProvider::new()),
                    ))))
                })
            }),
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    sandbox.refresh().await.unwrap();
    let computer = computer_ref("host", "a", "host-1");
    sandbox.prepare(&computer, &ctx()).await.unwrap();
}

#[tokio::test]
async fn bills_primary_kinds_the_primarys_way() {
    let mut primary_stub = StubProvider::new("fake");
    primary_stub.bills = Some(Arc::new(|kind: &str| Some(kind != "fake")));
    let primary = Arc::new(ProviderCore::Stub(Arc::new(primary_stub)));
    let sandbox = ConfiguredSandbox::new(
        primary,
        Arc::new(|| Box::pin(async { Ok(default_selection()) })),
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider: Arc::new(|_chosen: StoredSettings| {
                Box::pin(async {
                    Ok(Arc::new(ProviderCore::Created(Arc::new(
                        CreatedProvider::Fake(FakeSandboxProvider::new()),
                    ))))
                })
            }),
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    // The primary's own kind bills the primary's way (TS bills a
    // kind only the primary runs through the primary).
    assert_eq!(sandbox.bills_while_running("fake"), Some(false));
    assert_eq!(sandbox.bills_while_running("docker"), Some(true));
}

#[tokio::test]
async fn settings_are_read_once_per_window_then_again_before_gone() {
    let selection = Arc::new(Mutex::new(default_selection()));
    let loads = Arc::new(AtomicUsize::new(0));
    let own_loads = Arc::new(AtomicUsize::new(0));
    let deployment = saved_stub("ecd-fake");
    let load: rakazo_computers::router::LoadSelectionFn = {
        let selection = selection.clone();
        let loads = loads.clone();
        Arc::new(move || {
            let selection = selection.clone();
            let loads = loads.clone();
            Box::pin(async move {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(selection.lock().unwrap().clone())
            })
        })
    };
    let load_own: rakazo_computers::router::LoadOwnFn = {
        let own_loads = own_loads.clone();
        Arc::new(move |_bot_id: String| {
            let own_loads = own_loads.clone();
            Box::pin(async move {
                own_loads.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            })
        })
    };
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let deployment = deployment.clone();
        Arc::new(move |_chosen: StoredSettings| {
            let deployment = deployment.clone();
            Box::pin(async move { Ok(Arc::new(ProviderCore::Stub(deployment))) })
        })
    };
    let sandbox = Arc::new(ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        load,
        ConfiguredOptions {
            load_own: Some(load_own),
            created_on_own: None,
            create_provider,
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    ));
    sandbox.refresh().await.unwrap();
    let on_primary = sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    loads.store(0, Ordering::SeqCst);
    own_loads.store(0, Ordering::SeqCst);
    for _ in 0..5 {
        sandbox.list_files(&on_primary, "", &ctx()).await.unwrap();
    }
    // A kind Settings never selects reaches its provider without
    // reading any settings.
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    assert_eq!(own_loads.load(Ordering::SeqCst), 0);

    // Another instance saves a wuying connection and starts a
    // computer on it before this one rereads.
    *selection.lock().unwrap() = wuying_selection();
    let remote = computer_ref("wuying", "a", "ecd-fake");
    sandbox.list_files(&remote, "", &ctx()).await.unwrap();
    assert!(deployment.recorded().contains(&"listFiles".to_owned()));
    let reads = loads.load(Ordering::SeqCst);
    for _ in 0..5 {
        sandbox.list_files(&remote, "", &ctx()).await.unwrap();
    }
    assert_eq!(loads.load(Ordering::SeqCst), reads);
}

#[tokio::test]
async fn starts_on_last_settings_while_store_unreadable() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load: rakazo_computers::router::LoadSelectionFn = {
        let failing = failing.clone();
        Arc::new(move || {
            let failing = failing.clone();
            Box::pin(async move {
                if failing.load(Ordering::SeqCst) {
                    Err(SandboxError::Other("secret store unavailable".to_owned()))
                } else {
                    Ok(default_selection())
                }
            })
        })
    };
    let sandbox = ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        load,
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider: Arc::new(|_chosen: StoredSettings| {
                Box::pin(async {
                    Ok(Arc::new(ProviderCore::Created(Arc::new(
                        CreatedProvider::Fake(FakeSandboxProvider::new()),
                    ))))
                })
            }),
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    sandbox.refresh().await.unwrap();
    failing.store(true, Ordering::SeqCst);
    // The clock never advances, so no reload is attempted; the
    // stale-selection path is exercised by the next test.
    assert_eq!(
        sandbox
            .provision_kind(Some("a"))
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "fake"
    );
    let created = sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    assert_eq!(created.kind, "fake");
}

#[tokio::test]
async fn routes_on_last_settings_while_store_unreadable() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let clock = FakeClock::new();
    let deployment = saved_stub("ecd-fake");
    let load: rakazo_computers::router::LoadSelectionFn = {
        let failing = failing.clone();
        Arc::new(move || {
            let failing = failing.clone();
            Box::pin(async move {
                if failing.load(Ordering::SeqCst) {
                    Err(SandboxError::Other("secret store unavailable".to_owned()))
                } else {
                    Ok(wuying_selection())
                }
            })
        })
    };
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let deployment = deployment.clone();
        Arc::new(move |_chosen: StoredSettings| {
            let deployment = deployment.clone();
            Box::pin(async move { Ok(Arc::new(ProviderCore::Stub(deployment))) })
        })
    };
    let sandbox = ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        load,
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider,
            clock: clock.clone() as Arc<dyn Clock>,
        },
    );
    sandbox.refresh().await.unwrap();
    let computer = sandbox
        .provision(provision_request("a"), &ctx())
        .await
        .unwrap();
    failing.store(true, Ordering::SeqCst);
    clock.advance(10_000);
    deployment.clear_calls();
    sandbox.list_files(&computer, "", &ctx()).await.unwrap();
    assert!(deployment.recorded().contains(&"listFiles".to_owned()));
    // Never calling a computer gone while the store is unreadable:
    // the load error surfaces instead.
    let unknown = ComputerRef {
        provider_ref: "ecd-unknown".to_owned(),
        ..computer.clone()
    };
    let error = sandbox.prepare(&unknown, &ctx()).await.unwrap_err();
    assert!(
        error.to_string().contains("secret store unavailable"),
        "{error}"
    );
}

#[tokio::test]
async fn adapters_reused_until_ciphertext_or_credentials_change() {
    let saved = Arc::new(Mutex::new({
        let mut s = settings();
        s.ciphertext = Some("encrypted-1".to_owned());
        s
    }));
    let loads = Arc::new(AtomicUsize::new(0));
    let creates = Arc::new(AtomicUsize::new(0));
    let load: rakazo_computers::router::LoadSelectionFn = {
        let saved = saved.clone();
        let loads = loads.clone();
        Arc::new(move || {
            let saved = saved.clone();
            let loads = loads.clone();
            Box::pin(async move {
                loads.fetch_add(1, Ordering::SeqCst);
                let s = saved.lock().unwrap().clone();
                Ok(ComputerProviderSelection {
                    provider: s.provider.clone(),
                    settings: Some(s),
                })
            })
        })
    };
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let creates = creates.clone();
        Arc::new(move |_chosen: StoredSettings| {
            let creates = creates.clone();
            Box::pin(async move {
                creates.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(ProviderCore::Created(Arc::new(
                    CreatedProvider::Fake(FakeSandboxProvider::new()),
                ))))
            })
        })
    };
    let sandbox = ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        load,
        ConfiguredOptions {
            load_own: None,
            created_on_own: None,
            create_provider,
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    sandbox
        .provision_kind(None)
        .await
        .transpose()
        .unwrap()
        .unwrap();
    sandbox
        .provision_kind(None)
        .await
        .transpose()
        .unwrap()
        .unwrap();
    // Starts within the window reuse the settings already read.
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    // Rust has no secret-store change listener: a refresh with
    // the same ciphertext reuses the adapter (TS evicts on the
    // change callback); a new ciphertext rebuilds it.
    sandbox.refresh().await.unwrap();
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    saved.lock().unwrap().ciphertext = Some("encrypted-2".to_owned());
    sandbox.refresh().await.unwrap();
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    saved
        .lock()
        .unwrap()
        .values
        .insert("mcpToken".to_owned(), "tok-replacement".to_owned());
    sandbox.refresh().await.unwrap();
    assert_eq!(creates.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn sign_in_adapter_survives_token_rotation() {
    let saved = Arc::new(Mutex::new({
        let mut s = settings();
        s.values = BTreeMap::new();
        s.grant = Some(ComputerGrant {
            access_token: "token-1".to_owned(),
            refresh_token: Some("refresh-1".to_owned()),
            expires_at: Some(1.0),
        });
        s.secret_id = Some("secret-1".to_owned());
        s.ciphertext = Some("encrypted-1".to_owned());
        s
    }));
    let creates = Arc::new(AtomicUsize::new(0));
    let load_own: rakazo_computers::router::LoadOwnFn = {
        let saved = saved.clone();
        Arc::new(move |_bot_id: String| {
            let saved = saved.clone();
            Box::pin(async move { Ok(Some(saved.lock().unwrap().clone())) })
        })
    };
    let create_provider: rakazo_computers::router::CreateProviderFn = {
        let creates = creates.clone();
        Arc::new(move |_chosen: StoredSettings| {
            let creates = creates.clone();
            Box::pin(async move {
                creates.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(ProviderCore::Stub(saved_stub("ecd-fake"))))
            })
        })
    };
    let sandbox = ConfiguredSandbox::new(
        Arc::new(ProviderCore::Created(Arc::new(CreatedProvider::Fake(
            FakeSandboxProvider::new(),
        )))),
        Arc::new(|| Box::pin(async { Ok(default_selection()) })),
        ConfiguredOptions {
            load_own: Some(load_own),
            created_on_own: None,
            create_provider,
            clock: FakeClock::new() as Arc<dyn Clock>,
        },
    );
    sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    {
        let mut current = saved.lock().unwrap();
        current.grant = Some(ComputerGrant {
            access_token: "token-2".to_owned(),
            refresh_token: Some("refresh-2".to_owned()),
            expires_at: Some(2.0),
        });
        current.ciphertext = Some("encrypted-2".to_owned());
    }
    sandbox.refresh().await.unwrap();
    sandbox
        .provision(provision_request("mine"), &ctx())
        .await
        .unwrap();
    assert_eq!(creates.load(Ordering::SeqCst), 1);
}

#[test]
fn parse_reads_only_complete_saved_settings() {
    let plaintext = serde_json::to_string(&serde_json::json!({
        "provider": "wuying",
        "values": values(),
    }))
    .unwrap();
    let parsed = parse_stored_settings(&plaintext).expect("complete settings parse");
    assert_eq!(parsed.provider, "wuying");
    assert_eq!(parsed.values, values());

    let mut blank_region = values();
    blank_region.insert("regionId".to_owned(), String::new());
    let plaintext = serde_json::to_string(&serde_json::json!({
        "provider": "wuying",
        "values": blank_region,
    }))
    .unwrap();
    let parsed = parse_stored_settings(&plaintext).expect("blank optional region parses");
    assert_eq!(parsed.values.get("regionId").map(String::as_str), Some(""));

    let mut blank_token = values();
    blank_token.insert("mcpToken".to_owned(), String::new());
    let plaintext = serde_json::to_string(&serde_json::json!({
        "provider": "wuying",
        "values": blank_token,
    }))
    .unwrap();
    assert_eq!(parse_stored_settings(&plaintext), None);
    assert_eq!(parse_stored_settings("not json"), None);
}

// ---------- HostAwareSandbox (TS host-aware-sandbox.test.ts, routing parts) ----------

fn host_enabled_fn(enabled: bool) -> Arc<rakazo_computers::host_aware::HostEnabledFn> {
    Arc::new(move || Box::pin(async move { enabled }))
}

fn host_aware(
    isolated: Arc<StubProvider>,
    host: Arc<StubProvider>,
    enabled: bool,
) -> HostAwareSandbox<StubProvider, StubProvider> {
    HostAwareSandbox::new(isolated, host, host_enabled_fn(enabled))
}

#[tokio::test]
async fn host_aware_refuses_old_host_reference_when_switched_off() {
    let isolated = Arc::new(StubProvider::new("fake"));
    let host = Arc::new(StubProvider::new("desktop"));
    let sandbox = host_aware(isolated, host, false);
    let computer = computer_ref("desktop", "host", "old-host");
    let error = sandbox
        .execute(
            &computer,
            rakazo_adapters::computers::CommandRequest {
                argv: vec!["echo".to_owned(), "no".to_owned()],
                ..Default::default()
            },
            &ctx(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("disabled"), "{error}");
}

#[tokio::test]
async fn host_aware_provision_kind_follows_the_switch() {
    let sandbox = host_aware(
        Arc::new(StubProvider::new("fake")),
        Arc::new(StubProvider::new("desktop")),
        true,
    );
    assert_eq!(
        sandbox
            .provision_kind(None)
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "desktop"
    );
    let sandbox = host_aware(
        Arc::new(StubProvider::new("fake")),
        Arc::new(StubProvider::new("desktop")),
        false,
    );
    assert_eq!(
        sandbox
            .provision_kind(None)
            .await
            .transpose()
            .unwrap()
            .unwrap(),
        "fake"
    );
}

#[tokio::test]
async fn host_aware_provisions_on_the_enabled_side() {
    let sandbox = host_aware(
        Arc::new(StubProvider::new("fake")),
        Arc::new(StubProvider::new("desktop")),
        true,
    );
    let computer = sandbox
        .provision(provision_request("switch"), &ctx())
        .await
        .unwrap();
    assert_eq!(computer.kind, "desktop");
    sandbox.destroy(&computer, &ctx(), false).await.unwrap();

    let sandbox = host_aware(
        Arc::new(StubProvider::new("fake")),
        Arc::new(StubProvider::new("desktop")),
        false,
    );
    let computer = sandbox
        .provision(provision_request("iso"), &ctx())
        .await
        .unwrap();
    assert_eq!(computer.kind, "fake");
    sandbox.destroy(&computer, &ctx(), false).await.unwrap();
}

#[test]
fn host_aware_bills_by_computer_kind_not_current_setting() {
    let mut isolated = StubProvider::new("fake");
    isolated.bills = Some(Arc::new(|_kind: &str| Some(true)));
    let mut host = StubProvider::new("desktop");
    host.bills = Some(Arc::new(|_kind: &str| Some(false)));
    let sandbox = host_aware(Arc::new(isolated), Arc::new(host), true);
    assert_eq!(sandbox.bills_while_running("fake"), Some(true));
    assert_eq!(sandbox.bills_while_running("desktop"), Some(false));
}

#[tokio::test]
async fn host_aware_forwards_page_browser_and_refuses_without_one() {
    let mut isolated = StubProvider::new("fake");
    isolated.page_browser_value = Some(PageBrowserResult {
        payload: serde_json::json!({
            "ok": true,
            "url": "https://example.test",
            "title": "Example",
            "tree": "",
            "elements": [],
        }),
    });
    let sandbox = host_aware(
        Arc::new(isolated),
        Arc::new(StubProvider::new("desktop")),
        false,
    );
    let computer = sandbox
        .provision(provision_request("page"), &ctx())
        .await
        .unwrap();
    let command = PageBrowserCommand {
        action: "snapshot".to_owned(),
        payload: serde_json::Value::Null,
    };
    let result = sandbox
        .page_browser(&computer, command.clone(), &ctx())
        .await
        .transpose()
        .unwrap()
        .unwrap();
    assert_eq!(result.payload["ok"], serde_json::json!(true));
    assert_eq!(result.payload["url"], "https://example.test");
    // The host side has no page browser: the refusal payload
    // (TS ComputerBrowserProvider fallback), never a backend run.
    let host_computer = ComputerRef {
        kind: "desktop".to_owned(),
        ..computer.clone()
    };
    let refused = sandbox
        .page_browser(&host_computer, command, &ctx())
        .await
        .transpose()
        .unwrap()
        .unwrap();
    assert_eq!(refused.payload["fallback"], "computer_act");
    sandbox.destroy(&computer, &ctx(), false).await.unwrap();
}

#[test]
fn production_refuses_the_desktop_provider() {
    // SAFETY: this test binary's other tests never read NODE_ENV,
    // and this test restores the variable before returning.
    unsafe { std::env::set_var("NODE_ENV", "production") };
    let result = std::panic::catch_unwind(|| {
        let env = rakazo_computers::SandboxEnv::new(
            "desktop".to_owned(),
            rakazo_adapters::computer_providers::SandboxProviderOptions::default(),
        );
        rakazo_computers::build_base_provider("desktop", &env.options, None, &env, None)
    });
    // SAFETY: see the set_var above.
    unsafe { std::env::remove_var("NODE_ENV") };
    let error = match result.unwrap() {
        Ok(_) => panic!("desktop in production must refuse"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("runs bot commands directly on this host"),
        "{error}"
    );
}

// ---------- PostgreSQL-backed reads ----------

async fn seed_org_user_space(pool: &PgPool, tag: &str) -> (String, String, String) {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let user = format!("user_{tag}_{run}");
    let space = format!("space_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&user).bind(format!("{}@example.test", user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&space)
        .bind(&org)
        .execute(pool)
        .await
        .unwrap();
    (org, user, space)
}

fn test_secrets() -> Arc<rakazo_db::secrets::SecretStore> {
    Arc::new(rakazo_db::secrets::SecretStore::with_key(
        "pg-provider-router-test-key-0123456789".to_owned(),
    ))
}

fn settings_plaintext() -> String {
    serde_json::to_string(&serde_json::json!({
        "provider": "wuying",
        "values": values(),
    }))
    .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_deployment_selection_reads_and_falls_back() {
    use rakazo_computers::router_settings::{
        DEPLOYMENT_COMPUTER_PROVIDER_RECORD, load_provider_selection,
    };
    use rakazo_db::secrets::{PutOptions, SecretStore};

    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let secrets: Arc<SecretStore> = test_secrets();
        let stored = secrets
            .put(
                &pool,
                &settings_plaintext(),
                PutOptions {
                    record_id: Some(DEPLOYMENT_COMPUTER_PROVIDER_RECORD.to_owned()),
                    ephemeral: false,
                },
            )
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "computerProvider", "computerProviderCipher", "updatedAt")
               VALUES ('default', 'wuying', $1, now())
               ON CONFLICT (id) DO UPDATE SET "computerProvider" = 'wuying',
                 "computerProviderCipher" = EXCLUDED."computerProviderCipher", "updatedAt" = now()"#,
        )
        .bind(&stored.reference)
        .execute(&pool)
        .await
        .unwrap();

        let selection = load_provider_selection(&pool, &secrets, false)
            .await
            .unwrap();
        assert_eq!(selection.provider, "wuying");
        let saved = selection.settings.expect("saved settings present");
        assert_eq!(saved.provider, "wuying");
        assert_eq!(saved.ciphertext.as_deref(), Some(stored.reference.as_str()));

        // An unreadable store falls back unless strict: routing
        // never mistakes it for a removed connection.
        sqlx::query(r#"UPDATE deployment_settings SET "computerProviderCipher" = 'not-a-sealed-secret' WHERE id = 'default'"#)
            .execute(&pool)
            .await
            .unwrap();
        let fallback = load_provider_selection(&pool, &secrets, false)
            .await
            .unwrap();
        assert_eq!(fallback.provider, "default");
        assert_eq!(fallback.settings, None);
        let strict = load_provider_selection(&pool, &secrets, true).await;
        assert!(strict.is_err(), "strict load must surface the failure");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_owner_settings_only_for_team_computers() {
    use rakazo_computers::router_settings::load_owner_settings;
    use rakazo_db::secrets::{PutOptions, SecretStore};

    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let (_org, user, space) = seed_org_user_space(&pool, "own").await;
        let run = nonce();
        let secrets: Arc<SecretStore> = test_secrets();
        let secret_id = format!("secret_{run}");
        let stored = secrets
            .put(
                &pool,
                &settings_plaintext(),
                PutOptions {
                    record_id: Some(secret_id.clone()),
                    ephemeral: false,
                },
            )
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, NULL, 'computer-provider', $3)"#,
        )
        .bind(&secret_id)
        .bind(&user)
        .bind(&stored.reference)
        .execute(&pool)
        .await
        .unwrap();
        let team_home = format!("home_team_{run}");
        let dedicated_home = format!("home_dedicated_{run}");
        for (home, scope) in [(&team_home, "team"), (&dedicated_home, "dedicated")] {
            sqlx::query(
                r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'wuying', now())"#,
            )
            .bind(format!("computer_{home}"))
            .bind(&space)
            .bind(&user)
            .bind(scope)
            .bind(format!("scope_{home}"))
            .bind(home)
            .execute(&pool)
            .await
            .unwrap();
        }

        let loaded = load_owner_settings(&pool, &secrets, &team_home, false)
            .await
            .unwrap()
            .expect("team owner settings load");
        assert_eq!(loaded.provider, "wuying");
        assert_eq!(loaded.secret_id.as_deref(), Some(secret_id.as_str()));
        assert_eq!(
            load_owner_settings(&pool, &secrets, &dedicated_home, false)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            load_owner_settings(&pool, &secrets, "home_missing", false)
                .await
                .unwrap(),
            None
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_created_on_own_connection_reads_newest_start() {
    use rakazo_computers::router_settings::created_on_own_connection;

    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let (_org, user, space) = seed_org_user_space(&pool, "runs").await;
        let run = nonce();
        let computer_id = format!("computer_{run}");
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, "updatedAt")
               VALUES ($1, $2, $3, 'team', $4, $5, 'wuying', now())"#,
        )
        .bind(&computer_id)
        .bind(&space)
        .bind(&user)
        .bind(format!("scope_{run}"))
        .bind(format!("home_{run}"))
        .execute(&pool)
        .await
        .unwrap();
        for (suffix, own, age) in [("a", true, "2 hours"), ("b", false, "1 hour")] {
            sqlx::query(
                r#"INSERT INTO computer_runs (id, "computerId", kind, "startedAt", "providerRef", "ownConnection")
                   VALUES ($1, $2, 'wuying', now() - interval '1 hour' * $3, $4, $5)"#,
            )
            .bind(format!("run_{suffix}_{run}"))
            .bind(&computer_id)
            .bind(if suffix == "a" { 2 } else { 1 })
            .bind(format!("ref-{suffix}"))
            .bind(own)
            .execute(&pool)
            .await
            .unwrap();
            let _ = age;
        }
        // An older false start never shadows the newest true one.
        sqlx::query(
            r#"INSERT INTO computer_runs (id, "computerId", kind, "startedAt", "providerRef", "ownConnection")
               VALUES ($1, $2, 'wuying', now() - interval '3 hours', 'ref-a', false)"#,
        )
        .bind(format!("run_old_{run}"))
        .bind(&computer_id)
        .execute(&pool)
        .await
        .unwrap();

        assert_eq!(
            created_on_own_connection(&pool, "ref-a").await.unwrap(),
            Some(true)
        );
        assert_eq!(
            created_on_own_connection(&pool, "ref-b").await.unwrap(),
            Some(false)
        );
        assert_eq!(
            created_on_own_connection(&pool, "ref-missing").await.unwrap(),
            None
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_unsafe_stop_quarantines_and_drafts_recordings() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let (_org, user, space) = seed_org_user_space(&pool, "stop").await;
        let run = nonce();
        let bot_one = format!("bot_one_{run}");
        let bot_two = format!("bot_two_{run}");
        for bot in [&bot_one, &bot_two] {
            sqlx::query(
                r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#,
            )
            .bind(bot)
            .bind(&space)
            .bind(&user)
            .execute(&pool)
            .await
            .unwrap();
        }
        let computer_id = format!("computer_{run}");
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind,
               state, "providerRef", "screenUrl", "screenGeneration", "controlFence",
               "controlHolder", "controlLeaseId", "controlUserId", "controlBotId",
               "controlLeaseExpiresAt", "updatedAt")
               VALUES ($1, $2, $3, 'team', $4, $5, 'novita', 'running', 'guest-1',
               'http://screen', 2, 3, $6, 'lease-1', $3, $7, now() + interval '1 hour', now())"#,
        )
        .bind(&computer_id)
        .bind(&space)
        .bind(&user)
        .bind(format!("scope_{run}"))
        .bind(format!("home_{run}"))
        .bind(&user)
        .bind(&bot_one)
        .execute(&pool)
        .await
        .unwrap();
        // One recording under the held lease, one under another
        // lease, one finished recording reusing the dead lease id.
        for (suffix, bot, status, lease) in [
            ("live", &bot_one, "recording", "lease-1"),
            ("other", &bot_two, "recording", "lease-2"),
            ("done", &bot_one, "ready", "lease-1"),
        ] {
            sqlx::query(
                r#"INSERT INTO taught_skills (id, "spaceId", "botId", "userId", goal, status, recording, "updatedAt")
                   VALUES ($1, $2, $3, $4, 'goal', $5, jsonb_build_object('controlLeaseId', $6), now())"#,
            )
            .bind(format!("skill_{suffix}_{run}"))
            .bind(&space)
            .bind(bot)
            .bind(&user)
            .bind(status)
            .bind(lease)
            .execute(&pool)
            .await
            .unwrap();
        }

        rakazo_computers::services::on_unsafe_stop(&pool, "guest-1")
            .await
            .unwrap();

        let row = sqlx::query(
            r#"SELECT state, "screenUrl", "screenGeneration", "controlFence", "controlHolder", "controlLeaseId"
               FROM computers WHERE id = $1"#,
        )
        .bind(&computer_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        use sqlx::Row;
        assert_eq!(row.try_get::<String, _>("state").unwrap(), "quarantined");
        assert_eq!(row.try_get::<Option<String>, _>("screenUrl").unwrap(), None);
        assert_eq!(row.try_get::<i32, _>("screenGeneration").unwrap(), 3);
        assert_eq!(row.try_get::<i32, _>("controlFence").unwrap(), 4);
        assert_eq!(row.try_get::<String, _>("controlHolder").unwrap(), "none");
        assert_eq!(row.try_get::<Option<String>, _>("controlLeaseId").unwrap(), None);

        for (suffix, expected) in [("live", "draft"), ("other", "recording"), ("done", "ready")] {
            let status: String = sqlx::query_scalar("SELECT status FROM taught_skills WHERE id = $1")
                .bind(format!("skill_{suffix}_{run}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(status, expected, "skill {suffix}");
        }

        // An unknown machine is an error, never a silent pass.
        let error = rakazo_computers::services::on_unsafe_stop(&pool, "guest-unknown")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("No stored computer"),
            "{error}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_run_sandbox_starts_when_saved_settings_unreadable() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "computerProvider", "computerProviderCipher", "updatedAt")
               VALUES ('default', 'wuying', 'not-a-sealed-secret', now())
               ON CONFLICT (id) DO UPDATE SET "computerProvider" = 'wuying',
                 "computerProviderCipher" = 'not-a-sealed-secret', "updatedAt" = now()"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let env = rakazo_computers::SandboxEnv::new(
            "docker".to_owned(),
            rakazo_adapters::computer_providers::SandboxProviderOptions::default(),
        );
        let sandbox = rakazo_computers::create_run_sandbox(
            Some(pool.clone()),
            Some(test_secrets()),
            &env,
        )
        .await
        .unwrap();
        assert_eq!(sandbox.describe().id, "docker");
    })
    .await;
}
