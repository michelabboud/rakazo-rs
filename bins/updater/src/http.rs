//! TS source: ~/projects/rakazo/infra/updater/src/index.ts
//! (`createUpdaterApp`: routes, bearer middleware, refusal mapping, lenient
//! body parsing, async apply).
//!
//! Routes:
//! - `GET /health` — unauthenticated, for the Compose healthcheck
//! - `GET /state`, `POST /plan`, `POST /apply`, `POST /rollback` — bearer
//!   token (`RAKAZO_UPDATER_TOKEN`) required; refusals are 400 with
//!   `{ "error": ... }`, anything else is 500.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::engine::Engine;
use crate::errors::UpdaterError;
use crate::secrets::has_valid_bearer_token;
use crate::validation::{UpdateRequest, validate_update_request};

pub fn build_router(engine: Arc<Engine>) -> Router {
    let auth_engine = Arc::clone(&engine);
    Router::new()
        .route("/health", get(health))
        .route("/state", get(state))
        .route("/plan", post(plan))
        .route("/apply", post(apply))
        .route("/rollback", post(rollback))
        .layer(middleware::from_fn_with_state(auth_engine, require_auth))
        .with_state(engine)
}

async fn require_auth(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if !has_valid_bearer_token(authorization, &engine.config().token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    next.run(request).await
}

fn refusal(error: UpdaterError) -> Response {
    let status =
        StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({ "error": error.message() }))).into_response()
}

/// Lenient body parse: an unreadable/invalid JSON body becomes `{}`, which
/// then fails request validation with a plain 400 reason (TS `body()`).
fn parse_request(body: &Bytes) -> Result<UpdateRequest, UpdaterError> {
    let value: Value =
        serde_json::from_slice(body).unwrap_or_else(|_| Value::Object(Default::default()));
    validate_update_request(&value).map_err(UpdaterError::refused)
}

async fn health(State(engine): State<Arc<Engine>>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "updater",
        "image": engine.config().image,
    }))
}

async fn state(State(engine): State<Arc<Engine>>) -> Response {
    match engine.state().await {
        Ok(state) => Json(state).into_response(),
        Err(error) => refusal(error),
    }
}

async fn plan(State(engine): State<Arc<Engine>>, body: Bytes) -> Response {
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(error) => return refusal(error),
    };
    match engine.plan(request).await {
        Ok(plan) => Json(plan).into_response(),
        Err(error) => refusal(error),
    }
}

async fn apply(
    State(engine): State<Arc<Engine>>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let request = match parse_request(&body) {
        Ok(request) => request,
        Err(error) => return refusal(error),
    };
    if query.get("async").map(String::as_str) == Some("1") {
        return match engine.apply_async(request) {
            Ok(()) => (StatusCode::ACCEPTED, Json(json!({ "started": true }))).into_response(),
            Err(error) => refusal(error),
        };
    }
    match engine.apply_sync(request).await {
        Ok(record) => Json(record).into_response(),
        Err(error) => refusal(error),
    }
}

async fn rollback(State(engine): State<Arc<Engine>>) -> Response {
    match engine.rollback().await {
        Ok(record) => Json(record).into_response(),
        Err(error) => refusal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{UpdaterConfig, resolve_updater_config};
    use crate::runner::SharedRunner;
    use crate::runner::test_support::{FakeRunner, Gate, Handler, failed, ok};
    use crate::test_support::TempDir;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    const TOKEN: &str = "test-updater-token-value-0123456789abcdef";
    const CURRENT: &str = "1111111111111111111111111111111111111111";
    const TARGET: &str = "2222222222222222222222222222222222222222";

    fn tags_stdout() -> String {
        format!("{CURRENT}\trefs/tags/v1.0.0\n{TARGET}\trefs/tags/v1.1.0\n")
    }

    fn stable_handler() -> Handler {
        Arc::new(|command, args, _env| {
            if command == "git" && args.iter().any(|arg| arg == "ls-remote") {
                return ok(&tags_stdout());
            }
            ok("")
        })
    }

    fn config_for(dir: &Path, extra: &[(&str, &str)]) -> UpdaterConfig {
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        env.insert(
            "RAKAZO_DEPLOY_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        );
        env.insert("RAKAZO_UPDATER_TOKEN".to_string(), TOKEN.to_string());
        for (key, value) in extra {
            env.insert(key.to_string(), value.to_string());
        }
        resolve_updater_config(&env).expect("test config resolves")
    }

    fn deployment(env_contents: &str) -> (TempDir, PathBuf, UpdaterConfig) {
        let dir = TempDir::new("http");
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, env_contents).expect("write .env");
        let config = config_for(dir.path(), &[]);
        (dir, env_file, config)
    }

    fn app_for(config: UpdaterConfig, runner: FakeRunner) -> (Router, Arc<FakeRunner>) {
        let runner = Arc::new(runner);
        let shared: SharedRunner = runner.clone();
        let engine = Arc::new(Engine::new(config, shared));
        (build_router(engine), runner)
    }

    fn bearer() -> String {
        format!("Bearer {TOKEN}")
    }

    async fn call(
        app: Router,
        method: &str,
        path: &str,
        authorization: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(authorization) = authorization {
            builder = builder.header("authorization", authorization);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&value).expect("encode body"))
            }
            None => Body::empty(),
        };
        let response = app
            .oneshot(builder.body(body).expect("build request"))
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn call_authed(
        app: Router,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call(app, method, path, Some(&bearer()), body).await
    }

    fn official_body() -> Value {
        json!({ "repoUrl": "https://github.com/elie222/rakazo", "branch": "main" })
    }

    fn env_text(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read .env")
    }

    fn link_tag(dir: &Path) -> Option<String> {
        std::fs::read_link(dir.join("current"))
            .ok()
            .and_then(|target| {
                target
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
    }

    async fn wait_for_state(app: &Router, label: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..400 {
            let (_, value) = call_authed(app.clone(), "GET", "/state", None).await;
            if pred(&value) {
                return value;
            }
            last = value;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for state ({label}); last={last}");
    }

    #[tokio::test]
    async fn health_answers_without_credentials() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call(app, "GET", "/health", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["service"], json!("updater"));
        assert_eq!(value["image"], json!("ghcr.io/elie222/rakazo/app"));
    }

    #[tokio::test]
    async fn privileged_routes_reject_missing_and_wrong_tokens() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        for (method, path) in [
            ("GET", "/state"),
            ("POST", "/plan"),
            ("POST", "/apply"),
            ("POST", "/rollback"),
        ] {
            let (status, value) = call(app.clone(), method, path, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
            assert_eq!(value, json!({ "error": "unauthorized" }));
        }
        for authorization in [
            format!("Bearer {}", "x".repeat(TOKEN.len())),
            TOKEN.to_string(),
            "Basic abc".to_string(),
            format!("Bearers{TOKEN}"),
        ] {
            let (status, _value) =
                call(app.clone(), "GET", "/state", Some(&authorization), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{authorization}");
        }
    }

    #[tokio::test]
    async fn state_reports_the_deployment_without_docker() {
        let (dir, _env, config) =
            deployment("RAKAZO_IMAGE_TAG=v1.0.0\nRAKAZO_IMAGE_TAG_PREVIOUS=v0.9.0\n");
        let (app, runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call_authed(app, "GET", "/state", None).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(
            value["deployDir"],
            json!(dir.path().to_string_lossy().into_owned())
        );
        assert_eq!(value["currentTag"], json!("v1.0.0"));
        assert_eq!(value["previousTag"], json!("v0.9.0"));
        assert_eq!(
            value["imageRef"],
            json!("ghcr.io/elie222/rakazo/app:v1.0.0")
        );
        assert_eq!(value["checkout"]["present"], json!(false));
        assert_eq!(value["capabilities"]["asyncApply"], json!(true));
        assert_eq!(value["running"], json!(false));
        assert!(value["lastRun"].is_null());
        assert!(value["currentReleaseLink"].is_null());
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn state_and_plan_fail_closed_without_env_file() {
        let dir = TempDir::new("noenv");
        let config = config_for(dir.path(), &[]);
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call_authed(app.clone(), "GET", "/state", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            value["error"].as_str().is_some_and(|e| e.contains(".env")),
            "{value}"
        );

        // A refused plan leaves no wedged single-flight state behind: the
        // second attempt is refused the same way (TS regression case).
        for _ in 0..2 {
            let (status, value) =
                call_authed(app.clone(), "POST", "/plan", Some(official_body())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(
                value["error"].as_str().is_some_and(|e| e.contains(".env")),
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn apply_revalidates_url_and_branch_at_its_boundary() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        for repo_url in [
            "http://github.com/a/b",
            "file:///etc/passwd",
            "https://user:pw@github.com/a/b",
            "--upload-pack=id",
            "https://github.com/a/b?x=1",
        ] {
            let (status, value) = call_authed(
                app.clone(),
                "POST",
                "/apply",
                Some(json!({ "repoUrl": repo_url, "branch": "main" })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{repo_url}");
            assert!(value["error"].as_str().is_some_and(|e| !e.is_empty()));
        }
        let (status, _value) = call_authed(
            app,
            "POST",
            "/apply",
            Some(json!({
                "repoUrl": "https://github.com/elie222/rakazo",
                "branch": "--exec=id",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn fork_build_without_checkout_is_refused() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call_authed(
            app,
            "POST",
            "/apply",
            Some(json!({
                "repoUrl": "https://github.com/someone/rakazo",
                "branch": "main",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            value["error"]
                .as_str()
                .is_some_and(|e| e.contains("no .git directory")),
            "{value}"
        );
    }

    #[tokio::test]
    async fn rollback_without_previous_tag_is_refused() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call_authed(app, "POST", "/rollback", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            value["error"]
                .as_str()
                .is_some_and(|e| e.contains("nothing to roll back")),
            "{value}"
        );
    }

    #[tokio::test]
    async fn plan_stable_reports_target_and_compose_diff() {
        let (dir, _env, config) =
            deployment("RAKAZO_IMAGE_TAG=v1.0.0\nRAKAZO_IMAGE_TAG_PREVIOUS=v0.9.0\n");
        let compose = dir.path().join("infra/compose/docker-compose.prod.yml");
        std::fs::create_dir_all(compose.parent().unwrap()).unwrap();
        std::fs::write(&compose, "services: {}\n").unwrap();
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, value) = call_authed(app, "POST", "/plan", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["strategy"], json!("pull"));
        assert_eq!(value["currentTag"], json!("v1.0.0"));
        assert_eq!(value["targetTag"], json!(format!("sha-{TARGET}")));
        assert_eq!(value["targetCommit"], json!(TARGET));
        assert_eq!(value["upToDate"], json!(false));
        assert!(
            value["reason"]
                .as_str()
                .is_some_and(|r| r.contains("v1.1.0"))
        );
        assert_eq!(value["composeFileDiff"][0]["exists"], json!(true));
        assert_eq!(value["checkout"]["present"], json!(false));
    }

    #[tokio::test]
    async fn plan_fork_uses_exact_branch_ref_despite_decoys() {
        let (dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let decoy = "9".repeat(40);
        let stdout = format!(
            "{decoy}\trefs/heads/feature/main\n{TARGET}\trefs/heads/main\n{decoy}\trefs/heads/old-main\n"
        );
        let handler: Handler = Arc::new(move |_command, args, _env| {
            if args.iter().any(|arg| arg == "ls-remote") {
                return ok(&stdout);
            }
            ok("")
        });
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, value) = call_authed(
            app,
            "POST",
            "/plan",
            Some(json!({
                "repoUrl": "https://github.com/example/fork",
                "branch": "main",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["strategy"], json!("build"));
        assert_eq!(value["targetCommit"], json!(TARGET));
        let ls_remote = runner
            .recorded_args()
            .into_iter()
            .find(|args| args.iter().any(|arg| arg == "ls-remote"))
            .expect("ls-remote called");
        assert_eq!(
            ls_remote.last().map(String::as_str),
            Some("refs/heads/main")
        );
    }

    #[tokio::test]
    async fn plan_fork_with_only_decoy_refs_is_refused() {
        let (dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let handler: Handler = Arc::new(|_command, args, _env| {
            if args.iter().any(|arg| arg == "ls-remote") {
                return ok(&format!("{}\trefs/heads/feature/main\n", "9".repeat(40)));
            }
            ok("")
        });
        let (app, _runner) = app_for(config, FakeRunner::new(handler));
        let (status, _value) = call_authed(
            app,
            "POST",
            "/plan",
            Some(json!({
                "repoUrl": "https://github.com/example/fork",
                "branch": "main",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn plan_apply_rollback_flip_pins_and_symlink() {
        let (dir, env_file, config) =
            deployment("RAKAZO_IMAGE_TAG=v1.0.0\nRAKAZO_IMAGE_TAG_PREVIOUS=v0.9.0\n");
        let (app, runner) = app_for(config, FakeRunner::new(stable_handler()));

        let (status, plan) = call_authed(app.clone(), "POST", "/plan", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        assert_eq!(plan["targetTag"], json!(format!("sha-{TARGET}")));

        let (status, record) =
            call_authed(app.clone(), "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        assert_eq!(record["restart"], json!("recreated"));
        assert_eq!(record["fromTag"], json!("v1.0.0"));
        assert_eq!(record["toTag"], json!(format!("sha-{TARGET}")));
        let step_ids: Vec<&str> = record["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|step| step["id"].as_str())
            .collect();
        assert_eq!(step_ids, vec!["pull", "recreate"]);

        let env_after = env_text(&env_file);
        assert!(
            env_after.contains(&format!("RAKAZO_IMAGE_TAG=sha-{TARGET}")),
            "{env_after}"
        );
        assert!(
            env_after.contains("RAKAZO_IMAGE_TAG_PREVIOUS=v1.0.0"),
            "{env_after}"
        );
        assert_eq!(
            link_tag(dir.path()).as_deref(),
            Some(format!("sha-{TARGET}").as_str())
        );
        assert!(
            dir.path()
                .join("releases")
                .join(format!("sha-{TARGET}"))
                .is_dir()
        );

        let (status, state) = call_authed(app.clone(), "GET", "/state", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state["currentTag"], json!(format!("sha-{TARGET}")));
        assert_eq!(state["previousTag"], json!("v1.0.0"));
        assert_eq!(state["currentReleaseLink"], json!(format!("sha-{TARGET}")));
        assert_eq!(state["lastRun"]["ok"], json!(true));

        let pulls_before = runner
            .recorded_args()
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "pull"))
            .count();
        let (status, rolled) = call_authed(app.clone(), "POST", "/rollback", None).await;
        assert_eq!(status, StatusCode::OK, "{rolled}");
        assert_eq!(rolled["ok"], json!(true));
        assert_eq!(rolled["toTag"], json!("v1.0.0"));
        let pulls_after = runner
            .recorded_args()
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "pull"))
            .count();
        assert_eq!(pulls_before, pulls_after, "rollback must not re-pull");

        let env_after = env_text(&env_file);
        assert!(env_after.contains("RAKAZO_IMAGE_TAG=v1.0.0"), "{env_after}");
        assert!(
            env_after.contains(&format!("RAKAZO_IMAGE_TAG_PREVIOUS=sha-{TARGET}")),
            "{env_after}"
        );
        assert_eq!(link_tag(dir.path()).as_deref(), Some("v1.0.0"));
    }

    #[tokio::test]
    async fn apply_serializes_before_async_preflight_can_race() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let gate = Gate::new();
        let started = gate.started.clone();
        let release = gate.release.clone();
        let runner = FakeRunner::new(stable_handler()).with_gates(Some(gate), None);
        let (app, _runner) = app_for(config, runner);
        let first_app = app.clone();
        let first = tokio::spawn(async move {
            call_authed(first_app, "POST", "/apply", Some(official_body())).await
        });
        started.notified().await;
        let (status, value) =
            call_authed(app.clone(), "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"], json!("An update is already running."));
        release.notify_one();
        let (status, value) = first.await.expect("first apply completes");
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], json!(true));
    }

    #[tokio::test]
    async fn plan_is_single_flight() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let gate = Gate::new();
        let started = gate.started.clone();
        let release = gate.release.clone();
        let runner = FakeRunner::new(stable_handler()).with_gates(Some(gate), None);
        let (app, _runner) = app_for(config, runner);
        let first_app = app.clone();
        let first = tokio::spawn(async move {
            call_authed(first_app, "POST", "/plan", Some(official_body())).await
        });
        started.notified().await;
        let (status, value) =
            call_authed(app.clone(), "POST", "/plan", Some(official_body())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"], json!("A plan is already running."));
        release.notify_one();
        let (status, _value) = first.await.expect("first plan completes");
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn async_apply_starts_then_completes() {
        let (_dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let gate = Gate::new();
        let started = gate.started.clone();
        let release = gate.release.clone();
        let runner = FakeRunner::new(stable_handler()).with_gates(None, Some(gate));
        let (app, _runner) = app_for(config, runner);
        let (status, value) =
            call_authed(app.clone(), "POST", "/apply?async=1", Some(official_body())).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{value}");
        assert_eq!(value, json!({ "started": true }));

        started.notified().await;
        let state = wait_for_state(&app, "running", |value| value["running"] == json!(true)).await;
        assert_eq!(state["running"], json!(true));

        let (status, value) =
            call_authed(app.clone(), "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(value["error"], json!("An update is already running."));

        release.notify_one();
        let state = wait_for_state(&app, "finished", |value| {
            value["running"] == json!(false) && value["lastRun"]["ok"] == json!(true)
        })
        .await;
        assert_eq!(state["lastRun"]["toTag"], json!(format!("sha-{TARGET}")));
    }

    #[tokio::test]
    async fn recreate_failure_recovers_prior_image_and_reverts_pin() {
        let (dir, env_file, config) =
            deployment("RAKAZO_IMAGE_TAG=v1.0.0\nRAKAZO_IMAGE_TAG_PREVIOUS=v0.9.0\n");
        let ups = Arc::new(Mutex::new(0usize));
        let ups_handler = Arc::clone(&ups);
        let handler: Handler = Arc::new(move |command, args, _env| {
            if command == "git" && args.iter().any(|arg| arg == "ls-remote") {
                return ok(&tags_stdout());
            }
            if command == "docker" && args.iter().any(|arg| arg == "pull") {
                return ok("pulled");
            }
            if command == "docker" && args.iter().any(|arg| arg == "up") {
                let mut count = ups_handler.lock().unwrap();
                *count += 1;
                return if *count == 1 {
                    failed("api did not become healthy")
                } else {
                    ok("restored")
                };
            }
            ok("")
        });
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) =
            call_authed(app.clone(), "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(false));
        assert_eq!(record["restart"], json!("not-required"));
        let step_ids: Vec<&str> = record["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|step| step["id"].as_str())
            .collect();
        assert_eq!(step_ids, vec!["pull", "recreate", "recover"]);
        assert!(
            record["restartAdvice"].as_str().is_some_and(
                |advice| advice.contains("restored the previously running v1.0.0 image")
            ),
            "{record}"
        );

        let up_calls: Vec<_> = runner
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, args, _)| args.iter().any(|arg| arg == "up"))
            .cloned()
            .collect();
        assert_eq!(up_calls.len(), 2);
        let env_tag = |call: &(String, Vec<String>, Option<BTreeMap<String, String>>)| {
            call.2
                .as_ref()
                .and_then(|env| env.get("RAKAZO_IMAGE_TAG"))
                .cloned()
        };
        assert_eq!(
            env_tag(&up_calls[0]).as_deref(),
            Some(format!("sha-{TARGET}").as_str())
        );
        assert_eq!(env_tag(&up_calls[1]).as_deref(), Some("v1.0.0"));

        assert!(env_text(&env_file).contains("RAKAZO_IMAGE_TAG=v1.0.0"));
        assert_eq!(
            link_tag(dir.path()),
            None,
            "failed run must not flip the symlink"
        );

        let (_status, state) = call_authed(app.clone(), "GET", "/state", None).await;
        assert_eq!(state["running"], json!(false));
        assert_eq!(state["lastRun"]["ok"], json!(false));
        assert_eq!(state["lastRun"]["fromTag"], json!("v1.0.0"));
        assert_eq!(state["lastRun"]["toTag"], json!(format!("sha-{TARGET}")));
    }

    #[tokio::test]
    async fn fork_fetch_failure_restores_previous_remote() {
        let (dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let previous_remote = "https://github.com/example/previous-fork";
        let next_remote = "https://github.com/example/next-fork";
        let stdout = format!("{TARGET}\trefs/heads/main\n");
        let handler: Handler = Arc::new(move |_command, args, _env| {
            let joined = args.join(" ");
            if joined == "rev-parse HEAD" {
                return ok(CURRENT);
            }
            if joined == "rev-parse --abbrev-ref HEAD" {
                return ok("main");
            }
            if joined == "remote get-url origin" {
                return ok(previous_remote);
            }
            if args.iter().any(|arg| arg == "status")
                || joined == "ls-files --others --exclude-standard"
            {
                return ok("");
            }
            if args.iter().any(|arg| arg == "ls-remote") {
                return ok(&stdout);
            }
            if args.first().map(String::as_str) == Some("fetch") {
                return failed("registry unavailable");
            }
            ok("")
        });
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) = call_authed(
            app,
            "POST",
            "/apply",
            Some(json!({ "repoUrl": next_remote, "branch": "main" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(false));
        let step_ids: Vec<&str> = record["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|step| step["id"].as_str())
            .collect();
        assert_eq!(step_ids, vec!["remote", "fetch", "restore-remote"]);
        let set_urls: Vec<Vec<String>> = runner
            .recorded_args()
            .into_iter()
            .filter(|args| args.len() >= 3 && args[..3] == ["remote", "set-url", "origin"])
            .collect();
        assert_eq!(
            set_urls,
            vec![
                vec![
                    "remote".to_string(),
                    "set-url".to_string(),
                    "origin".to_string(),
                    next_remote.to_string()
                ],
                vec![
                    "remote".to_string(),
                    "set-url".to_string(),
                    "origin".to_string(),
                    previous_remote.to_string()
                ],
            ]
        );
    }

    #[tokio::test]
    async fn fork_merge_failure_restores_prior_branch() {
        let (dir, _env, config) = deployment("RAKAZO_IMAGE_TAG=local\n");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let stdout = format!("{TARGET}\trefs/heads/main\n");
        let handler: Handler = Arc::new(move |_command, args, _env| {
            let joined = args.join(" ");
            if joined == "rev-parse HEAD" {
                return ok(CURRENT);
            }
            if joined == "rev-parse --abbrev-ref HEAD" {
                return ok("deploy");
            }
            if joined == "remote get-url origin" {
                return ok("https://github.com/example/fork");
            }
            if args.iter().any(|arg| arg == "status")
                || joined == "ls-files --others --exclude-standard"
            {
                return ok("");
            }
            if args.iter().any(|arg| arg == "ls-remote") {
                return ok(&stdout);
            }
            if args.first().map(String::as_str) == Some("merge") {
                return failed("not a fast-forward");
            }
            ok("")
        });
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) = call_authed(
            app,
            "POST",
            "/apply",
            Some(json!({
                "repoUrl": "https://github.com/example/fork",
                "branch": "main",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(false));
        let step_ids: Vec<&str> = record["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|step| step["id"].as_str())
            .collect();
        assert_eq!(
            step_ids,
            vec!["fetch", "checkout", "merge", "restore-checkout"]
        );
        assert!(runner.recorded_args().iter().any(|args| {
            args == &vec![
                "checkout".to_string(),
                "-B".to_string(),
                "deploy".to_string(),
                CURRENT.to_string(),
            ]
        }));
    }

    #[tokio::test]
    async fn fork_recreate_failure_restores_checkout_then_recovers() {
        let (dir, env_file, config) = deployment("RAKAZO_IMAGE_TAG=local\n");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_handler = Arc::clone(&seen);
        let stdout = format!("{TARGET}\trefs/heads/main\n");
        let ups = Arc::new(Mutex::new(0usize));
        let ups_handler = Arc::clone(&ups);
        let handler: Handler = Arc::new(move |command, args, _env| {
            {
                let mut seen = seen_handler.lock().unwrap();
                seen.push(args.to_vec());
            }
            let joined = args.join(" ");
            if joined == "rev-parse HEAD" {
                let merged = seen_handler
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|seen| seen.first().map(String::as_str) == Some("merge"));
                return ok(if merged { TARGET } else { CURRENT });
            }
            if joined == "rev-parse --abbrev-ref HEAD" {
                return ok("main");
            }
            if joined == "remote get-url origin" {
                return ok("https://github.com/example/fork");
            }
            if args.iter().any(|arg| arg == "status")
                || joined == "ls-files --others --exclude-standard"
            {
                return ok("");
            }
            if args.iter().any(|arg| arg == "ls-remote") {
                return ok(&stdout);
            }
            if command == "docker" && args.iter().any(|arg| arg == "up") {
                let mut count = ups_handler.lock().unwrap();
                *count += 1;
                return if *count == 1 {
                    failed("api did not become healthy")
                } else {
                    ok("restored")
                };
            }
            ok("")
        });
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) = call_authed(
            app,
            "POST",
            "/apply",
            Some(json!({
                "repoUrl": "https://github.com/example/fork",
                "branch": "main",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(false));
        let step_ids: Vec<&str> = record["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|step| step["id"].as_str())
            .collect();
        assert_eq!(
            step_ids,
            vec![
                "fetch",
                "checkout",
                "merge",
                "recreate",
                "restore-checkout",
                "recover"
            ]
        );
        assert!(runner.recorded_args().iter().any(|args| {
            args == &vec![
                "checkout".to_string(),
                "-B".to_string(),
                "main".to_string(),
                CURRENT.to_string(),
            ]
        }));
        assert!(env_text(&env_file).contains("RAKAZO_IMAGE_TAG=local"));
    }

    #[tokio::test]
    async fn rollback_reuses_cached_image_without_pulling() {
        let (dir, env_file, config) =
            deployment("RAKAZO_IMAGE_TAG=v1.0.0\nRAKAZO_IMAGE_TAG_PREVIOUS=v0.9.0\n");
        let handler: Handler = Arc::new(|_command, _args, _env| ok(""));
        let (app, runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) = call_authed(app, "POST", "/rollback", None).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        let calls = runner.recorded_args();
        assert!(
            !calls
                .iter()
                .any(|args| args.iter().any(|arg| arg == "pull"))
        );
        let up = calls
            .iter()
            .find(|args| args.iter().any(|arg| arg == "up"))
            .expect("compose up called");
        assert!(up.iter().any(|arg| arg == "--pull"));
        assert!(up.iter().any(|arg| arg == "never"));
        let env_after = env_text(&env_file);
        assert!(env_after.contains("RAKAZO_IMAGE_TAG=v0.9.0"), "{env_after}");
        assert!(
            env_after.contains("RAKAZO_IMAGE_TAG_PREVIOUS=v1.0.0"),
            "{env_after}"
        );
        assert_eq!(link_tag(dir.path()).as_deref(), Some("v0.9.0"));
    }

    #[tokio::test]
    async fn env_file_keeps_mode_and_unrelated_values() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (dir, env_file, config) = deployment("FAKE_SETTING=kept\nRAKAZO_IMAGE_TAG=v1.0.0\n");
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&env_file).unwrap();
        let (app, _runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, record) = call_authed(app, "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        let after = std::fs::metadata(&env_file).unwrap();
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        assert!(env_text(&env_file).contains("FAKE_SETTING=kept"));
        let _ = dir;
    }

    #[tokio::test]
    async fn missing_app_password_is_added_before_recreate() {
        let (dir, env_file, config) =
            deployment("POSTGRES_PASSWORD=kept\nRAKAZO_IMAGE_TAG=v1.0.0\n");
        let env_file_at_up = env_file.clone();
        let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let captured_handler = Arc::clone(&captured);
        let handler: Handler = Arc::new(move |command, args, _env| {
            if command == "git" && args.iter().any(|arg| arg == "ls-remote") {
                return ok(&tags_stdout());
            }
            if command == "docker" && args.iter().any(|arg| arg == "up") {
                *captured_handler.lock().unwrap() =
                    std::fs::read_to_string(&env_file_at_up).unwrap_or_default();
            }
            ok("")
        });
        let (app, _runner) = app_for(config, FakeRunner::new(handler));
        let (status, record) = call_authed(app, "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        let at_recreate = captured.lock().unwrap().clone();
        assert!(
            at_recreate.contains("POSTGRES_APP_PASSWORD="),
            "{at_recreate}"
        );
        assert!(env_text(&env_file).contains("POSTGRES_PASSWORD=kept"));
        let _ = dir;
    }

    #[tokio::test]
    async fn already_current_apply_is_a_noop_that_heals_the_link() {
        let (dir, _env, config) = deployment(&format!("RAKAZO_IMAGE_TAG=sha-{TARGET}\n"));
        let (app, runner) = app_for(config, FakeRunner::new(stable_handler()));
        let (status, record) = call_authed(app, "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        assert_eq!(record["steps"].as_array().map(Vec::len), Some(0));
        assert!(
            record["restartAdvice"]
                .as_str()
                .is_some_and(|advice| advice.contains(&format!("Already running sha-{TARGET}")))
        );
        assert!(
            !runner
                .recorded_args()
                .iter()
                .any(|args| args.iter().any(|arg| arg == "up"))
        );
        assert_eq!(
            link_tag(dir.path()).as_deref(),
            Some(format!("sha-{TARGET}").as_str())
        );
    }

    const RUNTIME_SHA: &str =
        "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// Answers the runtime-verification docker reads: every recreated
    /// service runs `CURRENT` from the published image, and the
    /// supervisor selects computer tag `comp_tag`.
    fn managed_handler(comp_tag: &'static str) -> Handler {
        Arc::new(move |command, args, _env| {
            if command == "git" && args.iter().any(|arg| arg == "ls-remote") {
                return ok(&tags_stdout());
            }
            if command != "docker" {
                return ok("");
            }
            match args.first().map(String::as_str) {
                Some("ps") => {
                    let service = args
                        .iter()
                        .find_map(|a| a.strip_prefix("label=com.docker.compose.service="))
                        .unwrap_or("");
                    if service == "supervisor" {
                        ok("abc123abc123\n")
                    } else {
                        ok("aaaa1111aaaa\n")
                    }
                }
                Some("exec") => {
                    if args.iter().any(|a| a.contains("RAKAZO_COMPUTER_IMAGE")) {
                        ok(&format!(
                            "{}:{comp_tag}\n",
                            crate::config::OFFICIAL_COMPUTER_IMAGE
                        ))
                    } else {
                        ok(&format!("{CURRENT}\n"))
                    }
                }
                Some("inspect") => ok(RUNTIME_SHA),
                Some("image") => ok(RUNTIME_SHA),
                _ => ok(""),
            }
        })
    }

    #[tokio::test]
    async fn scheduled_apply_refuses_unverifiable_runtime_and_manual_still_works() {
        use crate::engine::apply_stable_update;
        let (dir, _env, _config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let config = config_for(dir.path(), &[("RAKAZO_AUTO_UPDATE_INTERVAL_HOURS", "6")]);
        assert!(config.auto_update_interval_ms > 0);
        let engine = Arc::new(Engine::new(
            config,
            Arc::new(FakeRunner::new(stable_handler())) as SharedRunner,
        ));
        // No containers answer `docker ps`: the running API cannot be
        // identified, so the scheduled apply refuses before touching
        // anything (runtime-state verification).
        let error = engine.apply_scheduled().await.unwrap_err();
        assert_eq!(error.status_code(), 400);
        assert!(
            error.message().contains("Could not identify the running API"),
            "{}",
            error.message()
        );

        let error = apply_stable_update(&engine).await.unwrap_err();
        assert!(error.contains("Could not identify the running API"), "{error}");

        // Manual apply stays independent of the scheduled safeguards.
        let app = build_router(Arc::clone(&engine));
        let (status, record) = call_authed(app, "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
    }

    #[tokio::test]
    async fn scheduled_apply_verifies_uniform_runtime_and_updates() {
        let (dir, env_file, _config) = deployment("RAKAZO_IMAGE_TAG=v1.0.0\n");
        let config = config_for(dir.path(), &[("RAKAZO_AUTO_UPDATE_INTERVAL_HOURS", "6")]);
        let engine = Arc::new(Engine::new(
            config,
            Arc::new(FakeRunner::new(managed_handler("v1"))) as SharedRunner,
        ));
        let record = engine.apply_scheduled().await.expect("scheduled apply succeeds");
        assert!(record.ok, "{record:?}");
        let env = std::fs::read_to_string(&env_file).expect("read .env");
        assert!(
            env.contains(&format!("RAKAZO_IMAGE_TAG=sha-{TARGET}")),
            "{env}"
        );
        assert!(
            env.contains(&format!("RAKAZO_IMAGE_TAG_PREVIOUS=sha-{CURRENT}")),
            "baseline pin recorded: {env}"
        );
    }

    #[tokio::test]
    async fn manual_apply_stale_computer_reconciles_and_pins_computer() {
        let (dir, env_file, _config) = deployment(&format!(
            "RAKAZO_IMAGE_TAG=sha-{TARGET}\nRAKAZO_COMPUTER_IMAGE_TAG=old-comp\n"
        ));
        let config = config_for(
            dir.path(),
            &[("RAKAZO_UPDATE_SERVICES", "computer,supervisor")],
        );
        let (app, _runner) = app_for(config, FakeRunner::new(managed_handler("old-comp")));
        // App tag already matches, but the computer image is stale: the
        // apply must reconcile instead of reporting up-to-date.
        let (status, record) = call_authed(app, "POST", "/apply", Some(official_body())).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        assert_eq!(record["ok"], json!(true));
        let env = std::fs::read_to_string(&env_file).expect("read .env");
        assert!(
            env.contains(&format!("RAKAZO_COMPUTER_IMAGE_TAG=sha-{TARGET}")),
            "computer pin moved with the app: {env}"
        );
        assert!(
            env.contains("RAKAZO_COMPUTER_IMAGE_TAG_PREVIOUS=cached-"),
            "previous computer pin is the cache tag: {env}"
        );
    }

    #[tokio::test]
    async fn main_plan_up_to_date_requires_current_computer() {
        let (dir, _env, _config) = deployment(&format!(
            "RAKAZO_IMAGE_TAG=sha-{TARGET}\nRAKAZO_COMPUTER_IMAGE_TAG=old-comp\n"
        ));
        let config = config_for(
            dir.path(),
            &[("RAKAZO_UPDATE_SERVICES", "computer,supervisor")],
        );
        // Main-channel plan resolves the remote head via ls-remote on
        // the branch ref; answer that alongside the tag listing.
        let base = managed_handler("old-comp");
        let handler: Handler = Arc::new(move |command, args, env| {
            if command == "git"
                && args.iter().any(|arg| arg == "ls-remote")
                && args.iter().any(|arg| arg.contains("main"))
            {
                return ok(&format!("{TARGET}\trefs/heads/main\n"));
            }
            base(command, args, env)
        });
        let (app, _runner) = app_for(config, FakeRunner::new(handler));
        let body = json!({
            "repoUrl": "https://github.com/elie222/rakazo",
            "branch": "main",
            "channel": "main"
        });
        let (status, plan) = call_authed(app, "POST", "/plan", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        assert_eq!(
            plan["upToDate"],
            json!(false),
            "app tag matches but stale computer means not up to date: {plan}"
        );
    }

    #[tokio::test]
    async fn rollback_refuses_without_previous_computer_pin() {
        let (dir, _env, _config) = deployment(&format!(
            "RAKAZO_IMAGE_TAG=sha-{TARGET}\nRAKAZO_IMAGE_TAG_PREVIOUS=sha-{CURRENT}\n"
        ));
        let config = config_for(
            dir.path(),
            &[("RAKAZO_UPDATE_SERVICES", "computer,supervisor")],
        );
        let (app, _runner) = app_for(config, FakeRunner::new(managed_handler("v1")));
        let (status, body) = call_authed(app, "POST", "/rollback", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("previous computer image pin")),
            "{body}"
        );
    }
}
