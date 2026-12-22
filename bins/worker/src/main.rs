//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! TS source: ~/projects/rakazo/apps/worker/src/health.ts
//!
//! Rakazo worker binary (`bins/worker`, port 3100-class service with no
//! HTTP surface: dispatch, drain, heartbeat). Boot mirrors index.ts:
//! resolve env (`WAKEUP_DRIVER`, `DATABASE_URL`, `RUN_DRAIN_ENABLED`,
//! `AGENT_RUNTIME`), select the queue and agent runtime, start the
//! health heartbeat, then claim-and-dispatch jobs until a shutdown
//! signal, draining in-flight runs per the `RUN_DRAIN` contract.
//!
//! Wave-5 scope and recorded deferrals (TS source named at each):
//! - Queue: Postgres lease queue (`PgJobQueue`, Wave 3) replaces the
//!   Graphile host; `WAKEUP_DRIVER=memory` keeps the in-memory twin.
//! - Runtime: selected in `runtime.rs` — scripted for
//!   `AGENT_RUNTIME=scripted`, Pi for the TS default when a model key
//!   resolves via `PiRuntimeConfig::resolve`, scripted-with-warning
//!   otherwise (loud fallback, never silent).
//! - Background handlers (`routine.wakeup`, `secret.cleanup`,
//!   `approval.expire`, `jobs.prune`) run over in-memory stores
//!   (`routines.rs` tick with fenced claims; `cleanup.rs`); the tick
//!   loop below claims due routines on an interval. A separate sweep
//!   fails abandoned Postgres runs. Broader reconciliation and realtime
//!   `runs:ready` handoff are deferred (index.ts `createRunReconciler`,
//!   `RunWorkerHost`).
//! - Run store: Postgres (`rakazo_runs`, see run_store.rs) when
//!   `DATABASE_URL` is set, in-memory otherwise — the same selection
//!   rule and loud fallback as the queue above.
//!
//! Several helpers (`enqueue_run`, `worker_health_is_fresh`, registry
//! introspection) are exercised by unit tests and consumed by that later
//! integration wave rather than by this binary's own loop, hence the
//! crate-wide dead-code allowance below.

#![allow(dead_code)]

// Consume the library facade (lib.rs) instead of redeclaring the
// modules: the binary and lib previously compiled every module twice,
// double-counting tests and splitting warning surfaces (review L1).
use rakazo_worker::audit_log;
use rakazo_worker::cleanup;
use rakazo_worker::cloud_agent_connections;
use rakazo_worker::cloud_agent_poll;
use rakazo_worker::computer_control_expire;
use rakazo_worker::config;
use rakazo_worker::connection_cleanup;
use rakazo_worker::device_expire;
use rakazo_worker::dispatch;
use rakazo_worker::drain;
use rakazo_worker::health;
use rakazo_worker::jobs::purchase_poll;
use rakazo_worker::media;
use rakazo_worker::member_computer_cleanup;
use rakazo_worker::messaging_credential_cleanup;
use rakazo_worker::messaging_delivery;
use rakazo_worker::messaging_settle;
use rakazo_worker::page_app_unused;
use rakazo_worker::phone_calls;
use rakazo_worker::push_delivery;
use rakazo_worker::routines;
use rakazo_worker::run_failure::run_reconciliation_loop;
use rakazo_worker::runtime;
use rakazo_worker::secret_cleanup_pg;
use rakazo_worker::team_chat;
use rakazo_worker::team_chat_ambient;
use rakazo_worker::telemetry;
use rakazo_worker::watches;
use rakazo_worker::work_activity;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rakazo_adapters::AbortSignal;
use tracing::{error, info, warn};

use cleanup::{ApprovalStore, DeadJobStore, SecretStore};
use config::WorkerConfig;
use dispatch::{DispatchConfig, register_background_handlers, run_dispatch_loop};
use drain::{RunDrain, run_drain_limit_ms};
use health::{HEALTH_INTERVAL, HealthStatus, WORKER_HEALTH_FILE, now_ms, start_worker_health};
use routines::RoutineStore;

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler installs");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let config = WorkerConfig::from_env()?;
    if let Some(warning) = &config.queue_warning {
        warn!("{warning}");
    }
    // H1b one-shot ops mode: RAKAZO_CONTENT_MIGRATION=encrypt|reencrypt|decrypt
    // runs the content backfill against DATABASE_URL and exits (no loops
    // start). TS twin: `migrateContent` in packages/db encryption.
    if let Ok(mode_value) = std::env::var("RAKAZO_CONTENT_MIGRATION") {
        let Some(mode) = rakazo_db::ContentMigrationMode::parse(&mode_value) else {
            eprintln!("RAKAZO_CONTENT_MIGRATION must be encrypt, reencrypt, or decrypt");
            return Ok(ExitCode::from(2));
        };
        let Some(ring) = rakazo_auth::content_rows::ContentKeyRing::from_process_env() else {
            eprintln!("content migration needs ENCRYPTION_KEY configured");
            return Ok(ExitCode::from(2));
        };
        let url = config.database_url.as_deref().unwrap_or_default();
        let pool = rakazo_worker::queue::connect_pool(url, config.pool_max).await?;
        let report = rakazo_db::migrate_content(&pool, &ring, mode, 200).await?;
        for progress in &report {
            println!(
                "{} scanned={} updated={}",
                progress.table, progress.scanned, progress.updated
            );
        }
        pool.close().await;
        return Ok(ExitCode::SUCCESS);
    }
    // OTel spans (rakazo.agent.run / pi.ai.request / pi.agent.tool) are
    // generic and operator-configured: nothing is sent anywhere unless
    // OTEL_EXPORTER_OTLP_ENDPOINT is set (TS gate); no fixed destination
    // exists in code.
    let otel_config = telemetry::OtelConfig::from_env();
    let span_exporter = telemetry::default_span_exporter(&otel_config);
    match &otel_config.endpoint {
        Some(endpoint) => {
            info!(otel_endpoint = %endpoint, "OTLP trace export configured");
        }
        None => {
            info!("OTLP tracing disabled (OTEL_EXPORTER_OTLP_ENDPOINT unset)");
        }
    }
    let worker_runtime = runtime::select_worker_runtime(&|k| std::env::var(k).ok())?;
    let runtime_kind = worker_runtime.kind_id();

    let (job_queue, store) = dispatch::build_queue_and_run_store(&config)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let routine_store = Arc::new(RoutineStore::new());
    // H7 slice 2: on the Postgres queue kind the scheduler tick claims due
    // routine rows from the shared `routines` table (the table the API
    // writes); the in-memory store above remains the memory-kind driver.
    let pg_routines = dispatch::pg_routine_repository(&config)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    // ACC-14: the paired-computer client (the worker holds no
    // sockets; requests forward to the API process holding them).
    // ACC-24: consumed by the own-computer tools.
    let paired_computers = job_queue.pool().map(|pool| {
        let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> =
            Arc::new(rakazo_db::device_connections::PgDeviceStore::new(pool));
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Arc::new(rakazo_adapters::paired_computer::PairedComputers::new(
            store,
            None,
            &std::env::var("ENCRYPTION_KEY").unwrap_or_default(),
            http,
        ))
    });

    // TOOL-43: the shared computer lifecycle (sandbox,
    // home store, jobs) the run computers start from.
    let computer_lifecycle = match job_queue.pool() {
        Some(pool) => {
            let ring = rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new);
            match rakazo_worker::run_computer::RunComputer::lifecycle_deps(
                &pool,
                Arc::new(rakazo_db::queue::PgJobQueue::new(pool.clone())),
                ring,
            )
            .await
            {
                Ok(deps) => Some(deps),
                Err(error) => {
                    tracing::warn!(reason = %error, "computer lifecycle unavailable; run computers disabled");
                    None
                }
            }
        }
        None => None,
    };
    let paired_dyn: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>> =
        paired_computers
            .as_ref()
            .map(|c| Arc::clone(c) as Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>);
    // MSG-15: the ambient judge shares the run runtime.
    let judge_runtime: Arc<dyn rakazo_adapters::AgentRuntime> =
        Arc::new(worker_runtime.clone());
    let mut registry = dispatch::default_registry_with_computers(
        Arc::clone(&store),
        worker_runtime,
        Arc::clone(&span_exporter),
        paired_dyn,
        computer_lifecycle,
        paired_computers.clone(),
    );
    register_background_handlers(
        &mut registry,
        Arc::clone(&job_queue),
        Arc::clone(&store),
        Arc::clone(&routine_store),
        Arc::new(SecretStore::new()),
        Arc::new(ApprovalStore::new()),
        Arc::new(DeadJobStore::new()),
    );
    // MEM-19: on Postgres the wakeup job claims through the shared
    // scan code instead of the in-memory store.
    if let Some(repo) = &pg_routines {
        registry.register(
            routines::ROUTINE_WAKEUP_TASK,
            rakazo_worker::routine_clock::routine_wakeup_handler_pg(
                Arc::clone(&job_queue),
                repo.clone(),
            ),
        );
    }
    // PAG-17: the media deps are built in the PG block below and
    // the recovery pass spawns once the stop signal exists.
    let mut media_deps: Option<Arc<media::MediaDeps>> = None;
    let mut cloud_agent_poll_deps: Option<Arc<cloud_agent_poll::CloudAgentPollDeps>> = None;
    let mut purchase_poll_deps_for_sweep: Option<Arc<purchase_poll::PurchasePollDeps>> = None;
    // MSG-4: the outbound sweep loop spawns once the stop signal
    // exists, from the delivery built in the PG block below.
    let mut outbound_delivery: Option<Arc<messaging_delivery::MessagingDelivery>> = None;
    // MSG-23: the live status card follower spawns once the
    // stop signal exists, from the follower built in the PG
    // block below (off until an APNs provider exists).
    let mut work_activity_follower: Option<(sqlx::PgPool, Arc<work_activity::WorkFollower>)> = None;
    // H11: durable messaging delivery runs only against Postgres
    // (the outbound rows and lane locks live there). Unregistered in
    // memory mode, so messaging.send work stays queued for a capable
    // PG worker instead of being claimed and dropped.
    if let Some(pool) = job_queue.pool() {
        // TOOL-5 step 7: the Postgres expiry handler
        // replaces the in-memory twin on this queue kind.
        registry.register(
            cleanup::APPROVAL_EXPIRE_TASK,
            cleanup::approval_expire_handler_pg(
                pool.clone(),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            ),
        );
        registry.register(
            device_expire::DEVICE_EXPIRE_TASK,
            device_expire::device_expire_handler(pool.clone()),
        );
        registry.register(
            computer_control_expire::TASK,
            computer_control_expire::handler(pool.clone()),
        );
        registry.register(
            page_app_unused::TASK,
            page_app_unused::page_app_unused_handler(pool.clone()),
        );
        // CON-12: the three connection cleanup jobs. The
        // saved-credentials secret comes from the same env
        // the API seals provider configs with.
        let connection_deps = Arc::new(rakazo_db::connections::ConnectionDeps::new(
            pool.clone(),
            std::env::var("BETTER_AUTH_SECRET").ok(),
        ));
        for task in [
            connection_cleanup::TASK_CLEANUP,
            connection_cleanup::TASK_ORGANIZATION_CLEANUP,
            connection_cleanup::TASK_HOSTED_SIGN_IN_CLEANUP,
        ] {
            registry.register(
                task,
                connection_cleanup::connection_cleanup_handler(Arc::clone(&connection_deps)),
            );
        }
        // MOD-3: the durable secret cleanup job replaces
        // the in-memory handler in PostgreSQL mode. Without
        // a configured key the store cannot open values,
        // but cleanup deletes need no key.
        let secret_store = Arc::new(
            rakazo_db::secrets::SecretStore::from_process_env().unwrap_or_else(|error| {
                tracing::warn!("secret store not configured: {error}");
                rakazo_db::secrets::SecretStore::with_key(String::new())
            }),
        );
        registry.register(
            secret_cleanup_pg::TASK,
            secret_cleanup_pg::secret_cleanup_handler(pool.clone(), secret_store),
        );
        // MSG-2 step 5: replaced installation credentials
        // drain through the legacy cleanup job (PG rows).
        registry.register(
            messaging_credential_cleanup::CREDENTIAL_CLEANUP_TASK,
            messaging_credential_cleanup::messaging_credential_cleanup_handler(pool.clone()),
        );
        // MSG-22: Expo receipt checks drop tokens whose device
        // is gone. The client sends EXPO_ACCESS_TOKEN when set.
        registry.register(
            push_delivery::RECEIPT_TASK,
            push_delivery::receipt_handler(
                pool.clone(),
                rakazo_adapters::expo_push::ExpoClient::new(
                    std::env::var("EXPO_ACCESS_TOKEN").ok().filter(|value| !value.trim().is_empty()),
                ),
            ),
        );
        registry.register(
            member_computer_cleanup::MEMBER_COMPUTER_CLEANUP_TASK,
            member_computer_cleanup::member_computer_cleanup_handler(pool.clone()),
        );
        // MSG-23: live status cards. MTG-15 has not landed
        // its HTTP/2 APNs client, so no provider is built
        // and the follower stays off (feature off).
        if let Some(provider) = work_activity::activity_push_provider() {
            work_activity_follower = Some((
                pool.clone(),
                Arc::new(work_activity::WorkFollower::new(
                    pool.clone(),
                    std::env::var("ENCRYPTION_KEY").unwrap_or_default(),
                    rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
                    provider,
                )),
            ));
        }
        // TOOL-24: the cloud-agent poll job over
        // Postgres; the run tools write intents, this
        // job reconciles them against the provider.
        let cloud_agent_deps = Arc::new(
            cloud_agent_poll::CloudAgentPollDeps::new(
                pool.clone(),
                Arc::new(rakazo_db::queue::PgJobQueue::new(pool.clone())),
            )
            .with_user_cloud_agents(cloud_agent_connections::seam_for_pool(pool.clone())),
        );
        cloud_agent_poll_deps = Some(Arc::clone(&cloud_agent_deps));
        registry.register(
            cloud_agent_poll::TASK,
            cloud_agent_poll::cloud_agent_poll_handler(cloud_agent_deps),
        );
        // BIL-17: the purchase poll job; its sweep
        // re-enqueues due polls whose job was lost.
        let purchase_poll_deps = Arc::new(purchase_poll::PurchasePollDeps::new(
            pool.clone(),
            Arc::new(rakazo_db::queue::PgJobQueue::new(pool.clone())),
        ));
        registry.register(
            purchase_poll::TASK,
            purchase_poll::purchase_poll_handler(Arc::clone(&purchase_poll_deps)),
        );
        purchase_poll_deps_for_sweep = Some(purchase_poll_deps);
        // MTG-16: the phone-call recover job. A bad telephony
        // configuration refuses the start, as configuredPhoneCalls
        // throws; without a provider the handler fails so the
        // job is retried, never dropped.
        {
            let phone_env: std::collections::HashMap<String, String> = std::env::vars().collect();
            rakazo_adapters::telephony_core::configured_telephony(&|name| {
                phone_env.get(name).cloned()
            })
            .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
        }
        registry.register(
            phone_calls::TASK,
            phone_calls::recover_handler(phone_calls::service_for_pool(
                pool.clone(),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            )),
        );
        // MSG-5: the platform registry resolves env mounts,
        // encrypted deployment connections and Slack workspaces;
        // invalid platform configuration refuses the start the way
        // TS composition throws (TELEGRAM_GROUPS, partial Slack trio).
        let platform_source: std::collections::BTreeMap<String, String> =
            std::env::vars().collect();
        let platform_registry = Arc::new(
            rakazo_adapters::messaging_registry::MessagingRegistry::new(
                &platform_source,
                rakazo_adapters::messaging_rest::MessagingMountOptions::default(),
                Arc::new(
                    rakazo_db::messaging_connections::PgMessagingConnections::new(
                        pool.clone(),
                        std::env::var("ENCRYPTION_KEY").unwrap_or_default(),
                    ),
                ),
            )
            .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?,
        );
        let platform_sender = Arc::new(rakazo_adapters::messaging_send::PlatformSender::new(
            platform_registry,
            Arc::new(rakazo_adapters::messaging_send::ReqwestPlatformHttp::new()),
        ));
        let delivery = Arc::new(messaging_delivery::MessagingDelivery::new(
            rakazo_db::messaging_outbound::MessagingOutboundRepository::new(pool.clone()),
            platform_sender,
            rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
        ));
        registry.register(
            messaging_delivery::MESSAGING_SEND_TASK,
            messaging_delivery::messaging_send_handler(Arc::clone(&delivery)),
        );
        outbound_delivery = Some(Arc::clone(&delivery));
        registry.register(
            messaging_delivery::MESSAGING_REPLY_TASK,
            messaging_delivery::messaging_reply_handler(Arc::clone(&delivery)),
        );
        // MSG-7: the previous releases' progress and
        // whole-outbox jobs, drained by this one.
        registry.register(
            messaging_delivery::MESSAGING_PROGRESS_TASK,
            messaging_delivery::messaging_progress_handler(Arc::clone(&delivery)),
        );
        registry.register(
            messaging_delivery::MESSAGING_DELIVER_TASK,
            messaging_delivery::messaging_deliver_handler(delivery),
        );
        // MSG-11: the direct-message backup settle job.
        registry.register(
            messaging_settle::SETTLE_TASK,
            messaging_settle::settle_handler(
                pool.clone(),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            ),
        );
        // MSG-14: the team-chat backup engage job.
        registry.register(
            team_chat::ENGAGE_TASK,
            team_chat::engage_handler(
                pool.clone(),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            ),
        );
        // MSG-15: the ambient decision job.
        registry.register(
            team_chat_ambient::AMBIENT_TASK,
            team_chat_ambient::ambient_handler(
                pool.clone(),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
                Some(Arc::new(team_chat_ambient::ModelJudge::from_env(
                    pool.clone(),
                    Arc::clone(&judge_runtime),
                    Arc::new(
                        rakazo_db::secrets::SecretStore::from_process_env().unwrap_or_else(
                            |error| {
                                tracing::warn!("secret store not configured: {error}");
                                rakazo_db::secrets::SecretStore::with_key(String::new())
                            },
                        ),
                    ),
                    &|key| std::env::var(key).ok(),
                ))),
            ),
        );
        // PAG-17: finished videos are checked by the media.poll
        // job. The deployment's hosted provider comes from the
        // same env names the TS factory reads; a bad configuration
        // refuses the start, as the TS factory throws.
        let media_env: std::collections::HashMap<String, String> = std::env::vars().collect();
        let hosted_media =
            rakazo_adapters::media::factory::create_media_generation_provider(&media_env)
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
        media_deps = Some(Arc::new(media::MediaDeps::new(
            pool.clone(),
            Arc::clone(&job_queue),
            hosted_media,
        )));
        if let Some(deps) = &media_deps {
            registry.register(
                media::MEDIA_POLL_TASK,
                media::poll::media_poll_handler(Arc::clone(deps)),
            );
        }
    }

    let stopping = AbortSignal::new();
    let drain = RunDrain::new(
        stopping.clone(),
        run_drain_limit_ms(config.run_drain_enabled),
    );

    let health_status = HealthStatus::new(now_ms());
    let jobs_down_exit = Arc::new(AtomicBool::new(false));
    let stop_for_health = stopping.clone();
    let flag_for_health = Arc::clone(&jobs_down_exit);
    let worker_health = start_worker_health(
        health_status.clone(),
        WORKER_HEALTH_FILE,
        HEALTH_INTERVAL,
        Arc::new(move |down_ms: i64| {
            // index.ts: a runner down past the limit with a healthy
            // database gets a fresh process from Docker.
            error!(down_ms, "job runner stayed down; exiting");
            flag_for_health.store(true, Ordering::SeqCst);
            stop_for_health.abort();
        }),
    );

    let signal_stop = stopping.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_stop.abort();
    });

    let reconciler = job_queue.pool().map(|pool| {
        tokio::spawn(run_reconciliation_loop(
            pool,
            rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            stopping.clone(),
        ))
    });

    // MSG-4 Q17: the stalled-outbound sweep, one page per tick.
    let outbound_sweep = outbound_delivery.map(|delivery| {
        messaging_delivery::spawn_sweep_loop(delivery, Arc::clone(&job_queue), stopping.clone())
    });

    // MSG-23: the live status card follower beside the sweeps.
    let work_activity_task = work_activity_follower.map(|(pool, follower)| {
        tokio::spawn(work_activity::run_follow_loop(pool, follower, stopping.clone()))
    });

    // MSG-14: the stalled team-chat sweep beside it.
    let team_chat_sweep = job_queue.pool().map(|pool| {
        team_chat::spawn_sweep_loop(
            pool,
            rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            stopping.clone(),
        )
    });

    // TOOL-32: the control-lease sweep fills gaps the per-lease
    // expiry jobs miss while the worker is down.
    let control_expiry_sweep = job_queue.pool().map(|pool| {
        tokio::spawn(computer_control_expire::run_sweep_loop(
            pool,
            stopping.clone(),
        ))
    });

    // ACC-2: audit retention + forwarding on the same pool; a bad
    // AUDIT_* setting refuses the start here.
    let audit_log_task = match job_queue.pool() {
        Some(pool) => Some(audit_log::spawn(pool, stopping.clone())?),
        None => None,
    };

    // PAG-17 Q11: the media recovery pass runs beside the other
    // periodic passes, never twice at once.
    let media_reconcile_task =
        media_deps.map(|deps| media::poll::spawn_reconcile_loop(deps, stopping.clone()));

    // TOOL-24: the cloud-agent reconcile pass queues
    // every due poll whose job never landed.
    let cloud_agent_reconcile_task = cloud_agent_poll_deps
        .map(|deps| cloud_agent_poll::spawn_reconcile_loop(deps, stopping.clone()));

    // BIL-17 J9: the purchase reconcile pass queues
    // every due poll whose job never landed.
    let purchase_reconcile_task = purchase_poll_deps_for_sweep
        .map(|deps| purchase_poll::spawn_sweep_loop(deps, stopping.clone()));

    // The PG scan commits each occurrence with its run wake. In-memory
    // routines use the local scan and wakeup handler.
    {
        let tick_queue = Arc::clone(&job_queue);
        let tick_runs = Arc::clone(&store);
        let tick_routines = Arc::clone(&routine_store);
        let tick_stop = stopping.clone();
        let tick_owner = config.worker_id.clone();
        let tick_pg = pg_routines.clone();
        let tick_watch_kinds = std::sync::Arc::new(watches::WatchKinds::mounted(
            std::sync::Arc::new(watches::SafeHttpFetch),
            None,
        ));
        tokio::spawn(async move {
            while !tick_stop.is_aborted() {
                match &tick_pg {
                    Some(repo) => {
                        routines::tick_routines_pg(&tick_queue, repo, now_ms(), 25).await;
                        watches::tick_watches_pg(
                            repo,
                            &tick_queue,
                            &tick_watch_kinds,
                            now_ms(),
                            25,
                        )
                        .await;
                    }
                    None => {
                        routines::tick_routines(
                            &tick_queue,
                            &tick_runs,
                            &tick_routines,
                            &tick_owner,
                            now_ms(),
                        )
                        .await;
                    }
                }
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                while !tick_stop.is_aborted() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        });
    }

    info!(
        queue = if job_queue.is_memory() { "memory" } else { "postgres" },
        run_store = store.kind_id(),
        agent_runtime = runtime_kind,
        run_drain_enabled = config.run_drain_enabled,
        worker_id = %config.worker_id,
        "worker ready"
    );

    run_dispatch_loop(
        job_queue,
        registry,
        stopping,
        drain.signal(),
        health_status,
        DispatchConfig::default(),
    )
    .await;

    // Second stop path (TS stopNow): end the drain window at once, then
    // stop the heartbeat (unlinks the health file) and exit.
    drain.end();
    if let Some(sweep) = control_expiry_sweep {
        sweep.abort();
        let _ = sweep.await;
    }
    if let Some(reconciler) = reconciler {
        reconciler.abort();
        if let Err(error) = reconciler.await
            && !error.is_cancelled()
        {
            error!("abandoned run sweep task panicked");
        }
    }
    if let Some(audit_log_task) = audit_log_task {
        audit_log_task.abort();
        if let Err(error) = audit_log_task.await
            && !error.is_cancelled()
        {
            error!("audit log reconciler task panicked");
        }
    }
    if let Some(media_reconcile_task) = media_reconcile_task {
        media_reconcile_task.abort();
        if let Err(error) = media_reconcile_task.await
            && !error.is_cancelled()
        {
            error!("media recovery task panicked");
        }
    }
    if let Some(outbound_sweep) = outbound_sweep {
        outbound_sweep.abort();
        if let Err(error) = outbound_sweep.await
            && !error.is_cancelled()
        {
            error!("messaging outbound sweep task panicked");
        }
    }
    if let Some(work_activity_task) = work_activity_task {
        work_activity_task.abort();
        if let Err(error) = work_activity_task.await
            && !error.is_cancelled()
        {
            error!("work activity follower task panicked");
        }
    }
    if let Some(team_chat_sweep) = team_chat_sweep {
        team_chat_sweep.abort();
        if let Err(error) = team_chat_sweep.await
            && !error.is_cancelled()
        {
            error!("team chat sweep task panicked");
        }
    }
    if let Some(purchase_reconcile_task) = purchase_reconcile_task {
        purchase_reconcile_task.abort();
        if let Err(error) = purchase_reconcile_task.await
        {
            tracing::warn!("purchase reconcile task ended: {error}");
        }
    }
    if let Some(cloud_agent_reconcile_task) = cloud_agent_reconcile_task {
        cloud_agent_reconcile_task.abort();
        if let Err(error) = cloud_agent_reconcile_task.await
            && !error.is_cancelled()
        {
            error!("cloud agent reconcile task panicked");
        }
    }
    worker_health.stop().await;
    drain.shutdown();
    span_exporter.shutdown();

    Ok(if jobs_down_exit.load(Ordering::SeqCst) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    // INFO by default (TS root logger posture), RUST_LOG overrides.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    // ACC-9 P8: the worker's analytics sender, flushed at shutdown.
    let _events =
        rakazo_adapters::product_events::ProductEvents::from_env(|name| std::env::var(name).ok());
    let result = run().await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rakazo_adapters::product_events::flush_all_product_events(),
    )
    .await;
    match result {
        Ok(code) => code,
        Err(error) => {
            error!("worker startup failed: {error}");
            ExitCode::FAILURE
        }
    }
}
