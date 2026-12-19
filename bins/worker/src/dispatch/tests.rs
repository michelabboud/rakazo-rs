use super::*;
use rakazo_adapters::{ScriptedAsk, ScriptedTurn};
use std::sync::atomic::{AtomicU64, Ordering};

#[tokio::test]
async fn lost_heartbeat_leaves_run_reclaimable() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let run_id = "heartbeating-run";
    enqueue_run(
        &queue,
        &store,
        RunRecord::new(run_id, "bot", "thread", "hang until stopped"),
    )
    .await
    .unwrap();
    let claim = queue.claim("worker").await.unwrap().unwrap();
    assert!(queue.ack(&claim).await.unwrap());
    let ctx = JobContext {
        worker_id: "worker".into(),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue,
    };
    let exporter: Arc<dyn SpanExporter> = Arc::new(crate::telemetry::NoopSpanExporter);
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        handle_run_continue(
            &store,
            &WorkerRuntime::scripted(),
            &exporter,
            &ctx,
            &claim,
            &build_run_tools(),
            &Arc::new(MemoryEffectReceipts::new()),
            &None,
            &None,
            &None,
            &None,
            Duration::ZERO,
        ),
    )
    .await
    .expect("the heartbeat must abort the turn");
    assert!(result.unwrap_err().contains("lease lost"));
    assert_eq!(
        store.status(run_id).await.unwrap(),
        Some(RunStatus::Running)
    );
    assert!(
        !store
            .events(run_id)
            .await
            .unwrap()
            .unwrap()
            .iter()
            .any(|event| event.kind == "done")
    );
}

fn fast_config() -> DispatchConfig {
    DispatchConfig {
        poll_interval: Duration::from_millis(10),
        retry_delay_secs: 1,
        worker_id: "test-worker".to_string(),
    }
}

#[test]
fn claim_tokens_are_unique_per_claim() {
    let a = claim_token("w1");
    let b = claim_token("w1");
    assert_ne!(a, b);
    assert!(a.starts_with("w1:"));
    assert_eq!(a.len(), "w1:".len() + 32);
}

/// Run the dispatch loop until `done` holds (or the deadline), then
/// stop it and return the run's status history. `done` builds the
/// poll future each round (the run store is async now).
async fn drive_until<F, Fut>(
    queue: Arc<WorkerQueue>,
    registry: HandlerRegistry,
    store: Arc<RunStore>,
    run_id: &str,
    mut done: F,
) -> Vec<RunStatus>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let stopping = AbortSignal::new();
    let stopper = stopping.clone();
    let health = HealthStatus::new(now_ms());
    let handle = tokio::spawn(async move {
        run_dispatch_loop(
            queue,
            registry,
            stopper,
            AbortSignal::new(),
            health,
            fast_config(),
        )
        .await;
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let reached = done().await;
    stopping.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    assert!(reached, "condition reached before deadline");
    store
        .status_history(run_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Poll future: the run reached `target`.
fn at_status(
    store: &Arc<RunStore>,
    run_id: &'static str,
    target: RunStatus,
) -> impl Future<Output = bool> {
    let store = Arc::clone(store);
    async move { matches!(store.status(run_id).await, Ok(Some(s)) if s == target) }
}

#[tokio::test]
async fn memory_queue_run_lifecycle_end_to_end() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let runtime = WorkerRuntime::scripted();
    let registry = default_registry(Arc::clone(&store), runtime.clone());

    let record =
        RunRecord::new("run-1", "bot-1", "thread-1", "say hello").with_script(vec![ScriptedTurn {
            assistant: Some("hello back".to_string()),
            complete: true,
            ..Default::default()
        }]);
    enqueue_run(&queue, &store, record).await.unwrap();

    let history = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-1",
        || at_status(&store, "run-1", RunStatus::Completed),
    )
    .await;

    assert_eq!(
        history,
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::Completed
        ]
    );
    let events = store.events("run-1").await.unwrap().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["progress", "text", "usage", "done"],
        "{events:?}"
    );
    assert_eq!(events[1].payload["text"], "hello back");
    assert_eq!(queue.memory_len(), Some(0), "job acked after completion");
    assert_eq!(runtime.kind_id(), "scripted");
}

#[tokio::test]
async fn unsupported_jobs_are_retained_while_supported_work_runs() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

    // An unsupported job sits ahead of the run in queue order.
    queue
        .enqueue(&Job {
            name: "future.task".to_string(),
            payload: serde_json::json!({"x": 1}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: Some("future:1".to_string()),
        })
        .await
        .unwrap();
    let record =
        RunRecord::new("run-1", "bot-1", "thread-1", "say hello").with_script(vec![ScriptedTurn {
            assistant: Some("hello back".to_string()),
            complete: true,
            ..Default::default()
        }]);
    enqueue_run(&queue, &store, record).await.unwrap();

    let history = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-1",
        || at_status(&store, "run-1", RunStatus::Completed),
    )
    .await;
    assert_eq!(history.last(), Some(&RunStatus::Completed));
    assert_eq!(
        queue.memory_len(),
        Some(1),
        "run job acked; unsupported job retained, not dropped"
    );

    // A later capable worker claims the retained row.
    let claimed = queue
        .claim_supported("capable", &["future.task".to_string()])
        .await
        .unwrap()
        .expect("retained job claimable by a capable worker");
    assert_eq!(claimed.name, "future.task");
}

#[tokio::test]
async fn scripted_failure_marks_run_failed_and_acks() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

    // The scripted runtime fails any prompt containing "fail this run".
    enqueue_run(
        &queue,
        &store,
        RunRecord::new("run-2", "bot-1", "thread-1", "please fail this run"),
    )
    .await
    .unwrap();

    let history = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-2",
        || at_status(&store, "run-2", RunStatus::Failed),
    )
    .await;

    assert_eq!(
        history,
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::Failed
        ]
    );
    let events = store.events("run-2").await.unwrap().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "error");
    assert_eq!(
        queue.memory_len(),
        Some(0),
        "failed run job acked, not retried forever"
    );
}

#[tokio::test]
async fn ask_pauses_run_waiting_input() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

    let record =
        RunRecord::new("run-3", "bot-1", "thread-1", "ask me").with_script(vec![ScriptedTurn {
            assistant: Some("which one?".to_string()),
            ask: Some(ScriptedAsk {
                text: "pick one".to_string(),
                detail: None,
                actions: None,
            }),
            ..Default::default()
        }]);
    enqueue_run(&queue, &store, record).await.unwrap();

    let history = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-3",
        || at_status(&store, "run-3", RunStatus::WaitingInput),
    )
    .await;

    assert_eq!(
        history,
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::WaitingInput
        ]
    );
    let events = store.events("run-3").await.unwrap().unwrap();
    assert_eq!(events.last().unwrap().kind, "ask");
    assert_eq!(queue.memory_len(), Some(0));
}

#[tokio::test]
async fn unknown_run_dropped_unknown_task_retained() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

    queue
        .enqueue(&Job {
            name: RUN_CONTINUE_TASK.to_string(),
            payload: serde_json::json!({"runId": "gone"}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: None,
        })
        .await
        .unwrap();
    queue
        .enqueue(&Job {
            name: "bogus.task".to_string(),
            payload: serde_json::json!({}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: None,
        })
        .await
        .unwrap();

    let _ = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "gone",
        || {
            let queue = Arc::clone(&queue);
            async move { queue.memory_len() == Some(1) }
        },
    )
    .await;
    // The unknown run's job was acked by its handler (dropped); the
    // bogus.task job was never claimed and stays queued (H11).
    assert!(
        store.is_empty().await.unwrap(),
        "no phantom runs created for dropped jobs"
    );
    assert_eq!(queue.memory_len(), Some(1), "bogus.task retained");
}

#[tokio::test]
async fn registry_routes_custom_handler() {
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let mut registry = HandlerRegistry::new();
    let calls = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&calls);
    registry.register(
        "test.echo",
        Arc::new(move |_ctx: JobContext, _job: ClaimedJob| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(HandlerOutcome::Ack)
            })
        }),
    );
    queue
        .enqueue(&Job {
            name: "test.echo".to_string(),
            payload: serde_json::json!({"runId": "run-x"}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: None,
        })
        .await
        .unwrap();

    let _ = drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-x",
        || {
            let queue = Arc::clone(&queue);
            let calls = Arc::clone(&calls);
            async move { calls.load(Ordering::SeqCst) == 1 && queue.memory_len() == Some(0) }
        },
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn single_mode_pg_failure_is_fatal_not_fallback() {
    // Review H3 regression: explicit Postgres mode (DATABASE_URL
    // present) with an unusable database must fail startup, never
    // fall back per-store into split-brain memory state.
    let config = WorkerConfig::from_get(&|key| match key {
        "DATABASE_URL" => Some("not-a-valid-url".to_string()),
        "WAKEUP_DRIVER" => Some("graphile".to_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(config.queue_kind, QueueKind::Pg);
    match build_queue_and_run_store(&config).await {
        Ok(_) => panic!("explicit PG with unusable database must fail startup"),
        Err(err) => assert!(err.contains("unreachable"), "fatal PG error: {err}"),
    }

    // Memory mode stays consistent: both stores memory, no error.
    let config = WorkerConfig::from_get(&|key| match key {
        "WAKEUP_DRIVER" => Some("memory".to_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(config.queue_kind, QueueKind::Memory);
    assert!(build_queue_and_run_store(&config).await.is_ok());
}
/// H5-rest proof: a Pi turn's model tool call executes through the
/// dispatch-built executor (registered echo tool), the result feeds
/// the next provider request, and the completion persists as a
/// fenced progress event on the run.
#[tokio::test]
async fn pi_tool_call_executes_through_dispatch_executor() {
    use rakazo_adapters::tools_executor::{ToolDefinition, ToolsExecutor, handler_fn};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    let tool_body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"path\\\":\\\"/x.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\ndata: [DONE]\n\n";
    let text_body = "data: {\"choices\":[{\"delta\":{\"content\":\"done echoing\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5,\"total_tokens\":16}}\n\ndata: [DONE]\n\n";
    let responses = vec![sse(tool_body), sse(text_body)];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
    tokio::spawn(async move {
        let mut captured = Vec::new();
        for response in &responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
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
            captured.push(String::from_utf8_lossy(&buf).into_owned());
            socket.write_all(response.as_bytes()).await.ok();
            socket.flush().await.ok();
        }
        let _ = tx.send(captured);
    });

    let invocations = Arc::new(AtomicU64::new(0));
    let tools = Arc::new(ToolsExecutor::new());
    {
        let invocations = Arc::clone(&invocations);
        tools.registry.register(
            ToolDefinition {
                name: "echo".to_string(),
                description: "Echo arguments".to_string(),
                input_schema: serde_json::json!({"type": "object"}),
                via_connector: false,
                read_only: Some(true),
                parallel_safe: true,
            },
            handler_fn(move |args: serde_json::Value| {
                let invocations = Arc::clone(&invocations);
                async move {
                    invocations.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!({"echoed": args}))
                }
            }),
        );
    }

    let mut env = std::collections::HashMap::new();
    env.insert(
        "RAKAZO_LOCAL_MODELS_URL".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
    env.insert(
        "RAKAZO_LOCAL_MODELS_API_KEY".to_string(),
        "test-key".to_string(),
    );
    let runtime = WorkerRuntime::Pi(rakazo_adapters::pi_runtime::PiAgentRuntime::with_env(env));

    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let mut registry = HandlerRegistry::new();
    registry.register(
        RUN_CONTINUE_TASK,
        run_continue_handler_with_tools(
            Arc::clone(&store),
            runtime,
            Arc::new(crate::telemetry::NoopSpanExporter),
            tools,
            None,
            None,
            None,
        ),
    );

    let mut record = RunRecord::new("run-pi-tools", "bot-1", "thread-1", "echo /x.txt");
    record.model_provider = Some("local".to_string());
    record.model_id = Some("test-model".to_string());
    enqueue_run(&queue, &store, record).await.unwrap();

    drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-pi-tools",
        || at_status(&store, "run-pi-tools", RunStatus::Completed),
    )
    .await;

    assert_eq!(
        invocations.load(Ordering::SeqCst),
        1,
        "echo handler ran once"
    );
    let bodies = rx.await.unwrap();
    assert_eq!(bodies.len(), 2, "two provider responses: {bodies:?}");
    assert!(
        bodies[0].contains("\"tools\""),
        "catalog offered: {}",
        bodies[0]
    );
    assert!(
        bodies[0].contains("\"echo\""),
        "echo in catalog: {}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("echoed"),
        "result fed back: {}",
        bodies[1]
    );
    let events = store.events("run-pi-tools").await.unwrap().unwrap();
    let texts: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(&e.payload).unwrap())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("tool echo completed")),
        "fenced completion persisted: {events:?}"
    );
}

#[tokio::test]
async fn approval_gated_tool_pauses_run_with_checkpoint() {
    use rakazo_adapters::tools_executor::{ToolDefinition, ToolsExecutor, handler_fn};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    let tool_body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"place_call\",\"arguments\":\"{\\\"number\\\":\\\"555\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\ndata: [DONE]\n\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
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
            socket.write_all(sse(tool_body).as_bytes()).await.ok();
            socket.flush().await.ok();
        }
    });

    let invocations = Arc::new(AtomicU64::new(0));
    let tools = Arc::new(ToolsExecutor::new());
    {
        let invocations = Arc::clone(&invocations);
        tools.registry.register(
            ToolDefinition::builtin("place_call"),
            handler_fn(move |_args: serde_json::Value| {
                let invocations = Arc::clone(&invocations);
                async move {
                    invocations.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::json!({ "called": true }))
                }
            }),
        );
    }

    let mut env = std::collections::HashMap::new();
    env.insert(
        "RAKAZO_LOCAL_MODELS_URL".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
    env.insert(
        "RAKAZO_LOCAL_MODELS_API_KEY".to_string(),
        "test-key".to_string(),
    );
    let runtime = WorkerRuntime::Pi(rakazo_adapters::pi_runtime::PiAgentRuntime::with_env(env));

    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let mut registry = HandlerRegistry::new();
    registry.register(
        RUN_CONTINUE_TASK,
        run_continue_handler_with_tools(
            Arc::clone(&store),
            runtime,
            Arc::new(crate::telemetry::NoopSpanExporter),
            tools,
            None,
            None,
            None,
        ),
    );

    let mut record = RunRecord::new("run-pi-pause", "bot-1", "thread-1", "call the number");
    record.model_provider = Some("local".to_string());
    record.model_id = Some("test-model".to_string());
    enqueue_run(&queue, &store, record).await.unwrap();

    drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-pi-pause",
        || at_status(&store, "run-pi-pause", RunStatus::WaitingInput),
    )
    .await;

    assert_eq!(
        invocations.load(Ordering::SeqCst),
        0,
        "approval-gated handler never ran"
    );
    let record = store.get("run-pi-pause").await.unwrap().unwrap();
    assert_eq!(record.status, RunStatus::WaitingInput);
    let checkpoint = record.checkpoint.expect("pause checkpoint persisted");
    assert_eq!(checkpoint["approvalPause"]["tool"], "place_call");
    let effect_key = checkpoint["approvalPause"]["effectKey"]
        .as_str()
        .unwrap_or_default();
    assert!(
        effect_key.starts_with("run-pi-pause:place_call:"),
        "effect key scoped to run+tool: {effect_key}"
    );
    let events = store.events("run-pi-pause").await.unwrap().unwrap();
    let texts: Vec<String> = events
        .iter()
        .map(|e| serde_json::to_string(&e.payload).unwrap())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("tool place_call paused")),
        "paused completion persisted: {events:?}"
    );
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_lease_renewal_storage_error_leaves_the_run_reclaimable() {
    use rakazo_db::PgJobQueue;
    use sqlx::postgres::PgPoolOptions;

    let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .unwrap();
    let queue_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    crate::run_store::ensure_run_schema(&pool).await.unwrap();
    let sql_queue = PgJobQueue::new(queue_pool.clone());
    sql_queue.migrate().await.unwrap();
    let run_id = claim_token("lease-storage");
    let queue_name = format!("queue-{run_id}");
    let store = Arc::new(RunStore::pg(pool.clone()));
    store
        .create(RunRecord::new(
            &run_id,
            "fixture-bot",
            "fixture-thread",
            "hang until stopped",
        ))
        .await
        .unwrap();
    let queue = Arc::new(WorkerQueue::pg(sql_queue));
    queue
        .enqueue(&Job {
            name: RUN_CONTINUE_TASK.into(),
            payload: serde_json::json!({"runId": run_id}),
            queue_name: Some(queue_name.clone()),
            available_at: Some(chrono::DateTime::UNIX_EPOCH),
            max_attempts: None,
            replace_key: Some(run_id.clone()),
        })
        .await
        .unwrap();
    let claim = PgJobQueue::new(queue_pool.clone())
        .claim("worker", Some(&queue_name))
        .await
        .unwrap()
        .unwrap();
    let ctx = JobContext {
        worker_id: "worker".into(),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue: Arc::clone(&queue),
    };

    let receive = {
        let store = Arc::clone(&store);
        tokio::spawn(async move {
            let exporter: Arc<dyn SpanExporter> = Arc::new(crate::telemetry::NoopSpanExporter);
            handle_run_continue(
                &store,
                &WorkerRuntime::scripted(),
                &exporter,
                &ctx,
                &claim,
                &build_run_tools(),
                &Arc::new(MemoryEffectReceipts::new()),
                &None,
                &None,
                &None,
                &None,
                Duration::from_millis(250),
            )
            .await
        })
    };
    let observed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if store
                .events(&run_id)
                .await
                .unwrap()
                .is_some_and(|events| events.iter().any(|event| event.kind == "progress"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    queue_pool.close().await;
    let result = tokio::time::timeout(Duration::from_secs(10), receive).await;
    let final_status = store.status(&run_id).await.unwrap();
    let done = store
        .events(&run_id)
        .await
        .unwrap()
        .unwrap()
        .iter()
        .any(|event| event.kind == "done");
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE key = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM public.rakazo_runs WHERE run_id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .unwrap();
    observed.expect("runtime started before losing its queue connection");
    assert!(result.unwrap().unwrap().unwrap_err().contains("lease lost"));
    assert_eq!(final_status, Some(RunStatus::Running));
    assert!(!done);
}
