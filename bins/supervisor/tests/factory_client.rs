//! H13 factory qualification: the adapters docker factory
//! (`DockerSupervisorHttp` behind `create("docker")`) driven against
//! the real supervisor router on its fake backend — provision,
//! prepare, exec, file round trip, stop/resume, destroy/gone, and
//! the space computer limit distinct error.

use std::collections::HashMap;
use std::sync::Arc;

use rakazo_adapters::computer_providers::{create, SandboxProviderOptions};
use rakazo_adapters::computers::{
    CommandRequest, PortableFile, ProcessEvent, ProvisionRequest, SandboxError, SandboxProvider,
};
use rakazo_adapters::types::AdapterContext;
use rakazo_supervisor::backend::FakeBackend;
use rakazo_supervisor::config::SupervisorConfig;
use rakazo_supervisor::routes::{router, AppState};

const TOKEN: &str = "test-supervisor-token-at-least-32-chars";

struct TestServer {
    base: String,
    data_dir: std::path::PathBuf,
    handle: tokio::task::JoinHandle<()>,
}

async fn spawn(extra_env: &[(&str, &str)]) -> TestServer {
    let unique = format!(
        "rakazo-factory-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let data_dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut env_map: HashMap<String, String> = HashMap::new();
    env_map.insert("SANDBOX_SUPERVISOR_TOKEN".into(), TOKEN.into());
    env_map.insert("DATA_DIR".into(), data_dir.to_string_lossy().into_owned());
    env_map.insert("SANDBOX_SCREEN_NETWORK".into(), "published".into());
    for (key, value) in extra_env {
        env_map.insert((*key).into(), (*value).into());
    }
    let config = SupervisorConfig::from_env(&|name| env_map.get(name).cloned()).unwrap();
    let state = AppState {
        config,
        backend: Arc::new(FakeBackend::new()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    TestServer {
        base: format!("http://{addr}"),
        data_dir,
        handle,
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn home_path(server: &TestServer, bot: &str) -> String {
    server
        .data_dir
        .join("homes")
        .join(bot)
        .to_string_lossy()
        .into_owned()
}

fn context(space: &str, bot: &str) -> AdapterContext {
    let mut ctx = AdapterContext::new("factory-test", space, "user-1");
    ctx.bot_id = Some(bot.to_owned());
    ctx
}

fn provider(base: &str) -> rakazo_adapters::computer_providers::CreatedProvider {
    create(
        "docker",
        &SandboxProviderOptions {
            supervisor_url: Some(base.to_owned()),
            supervisor_token: Some(TOKEN.to_owned()),
            ..Default::default()
        },
    )
    .expect("docker factory builds")
}

#[tokio::test]
async fn docker_factory_drives_supervisor_lifecycle() {
    let server = spawn(&[]).await;
    let provider = provider(&server.base);
    let ctx = context("space-1", "bot-1");

    let provisioned = provider
        .provision(
            ProvisionRequest {
                bot_id: "bot-1".into(),
                home_path: home_path(&server, "bot-1"),
                provider_ref: None,
                provider_kind: Some("docker".into()),
                saved_at: None,
                size: None,
                trial: None,
                timezone: None,
                language: None,
            },
            &ctx,
        )
        .await
        .expect("provision over supervisor HTTP");
    assert!(!provisioned.id.is_empty());
    assert_eq!(provisioned.fresh, Some(true));

    provider
        .prepare(&provisioned, &ctx)
        .await
        .expect("prepare running computer");
    // Status probes poll: the fake backend finishes starting async.
    let mut running = None;
    for _ in 0..50 {
        running = provider.is_running(&provisioned, &ctx).await;
        if running == Some(Ok(true)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(running, Some(Ok(true)));

    let events = provider
        .execute(
            &provisioned,
            CommandRequest {
                argv: vec!["/bin/echo".into(), "hello-factory".into()],
                // No cwd: the docker provider rewrites cwds into the
                // container home; the fake backend runs on this host.
                cwd: None,
                ..Default::default()
            },
            &ctx,
        )
        .await
        .expect("exec over supervisor HTTP");
    let stdout: String = events
        .iter()
        .filter_map(|e| match e {
            ProcessEvent::Stdout { data } => Some(data.clone()),
            ProcessEvent::Stderr { data } => Some(data.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert!(stdout.contains("hello-factory"), "exec output: {stdout:?}");
    assert!(events
        .iter()
        .any(|e| matches!(e, ProcessEvent::Exit { code: 0 })));

    provider
        .write_file(
            &provisioned,
            PortableFile {
                path: "note.txt".into(),
                content: b"factory note".to_vec(),
                executable: false,
            },
            &ctx,
        )
        .await
        .expect("write file over supervisor HTTP");
    let read_back = provider
        .read_file(&provisioned, "note.txt", &ctx, None)
        .await
        .expect("read file over supervisor HTTP");
    assert_eq!(read_back, b"factory note");
    let listing = provider
        .list_files(&provisioned, "", &ctx)
        .await
        .expect("list files over supervisor HTTP");
    assert!(
        listing.iter().any(|f| f.path == "note.txt"),
        "listing: {listing:?}"
    );

    provider
        .stop(&provisioned, &ctx, false)
        .await
        .expect("stop over supervisor HTTP");
    assert_eq!(
        provider.is_running(&provisioned, &ctx).await,
        Some(Ok(false))
    );

    // Re-provision resumes the same machine rather than minting anew.
    let resumed = provider
        .provision(
            ProvisionRequest {
                bot_id: "bot-1".into(),
                home_path: home_path(&server, "bot-1"),
                provider_ref: None,
                provider_kind: Some("docker".into()),
                saved_at: None,
                size: None,
                trial: None,
                timezone: None,
                language: None,
            },
            &ctx,
        )
        .await
        .expect("resume provision");
    assert_eq!(resumed.id, provisioned.id);
    assert_eq!(resumed.fresh, Some(false));

    provider
        .destroy(&provisioned, &ctx, false)
        .await
        .expect("destroy over supervisor HTTP");
    let gone = provider.prepare(&provisioned, &ctx).await;
    assert!(gone.is_err(), "destroyed computer must not prepare: {gone:?}");
}

#[tokio::test]
async fn docker_factory_surfaces_space_limit_distinctly() {
    let server = spawn(&[("SANDBOX_MAX_COMPUTERS_PER_SPACE", "1")]).await;
    let provider = provider(&server.base);
    let first_ctx = context("space-limit", "bot-a");
    provider
        .provision(
            ProvisionRequest {
                bot_id: "bot-a".into(),
                home_path: home_path(&server, "bot-a"),
                provider_ref: None,
                provider_kind: Some("docker".into()),
                saved_at: None,
                size: None,
                trial: None,
                timezone: None,
                language: None,
            },
            &first_ctx,
        )
        .await
        .expect("first bot within limit");

    let second_ctx = context("space-limit", "bot-b");
    let err = provider
        .provision(
            ProvisionRequest {
                bot_id: "bot-b".into(),
                home_path: home_path(&server, "bot-b"),
                provider_ref: None,
                provider_kind: Some("docker".into()),
                saved_at: None,
                size: None,
                trial: None,
                timezone: None,
                language: None,
            },
            &second_ctx,
        )
        .await
        .expect_err("second bot exceeds the space limit");
    match err {
        SandboxError::ProvisionLimitReached(message) => {
            assert!(
                message.contains("Computer limit reached for space (max: 1)"),
                "{message}"
            );
        }
        other => panic!("expected typed provision-limit error, got {other:?}"),
    }
}
