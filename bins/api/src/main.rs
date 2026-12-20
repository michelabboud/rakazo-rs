//! TS sources: ~/projects/rakazo/apps/api/src/index.ts (boot + listen) and
//! app.ts (`createApp`). Binds `API_HOST`/`API_PORT` (default 127.0.0.1:3100,
//! env.ts) and serves the Axum app from `app.rs`.
//! SIGINT and Unix SIGTERM stop accepting connections and give active
//! requests up to 20 seconds to finish, then give auth mail 5 seconds.
//! Unix SIGUSR2 uses the same 25-second shutdown budget. Worker-owned runs
//! drain in the worker.

use std::{io, sync::Arc, time::Duration};

use axum::Router;
use rakazo_api::{app, auth_routes::AuthMailQueue, env::AppEnv};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);
const AUTH_MAIL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    deploy: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    fn install() -> io::Result<Self> {
        #[cfg(unix)]
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            #[cfg(unix)]
            interrupt: signal(SignalKind::interrupt())?,
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            deploy: signal(SignalKind::user_defined2())?,
        })
    }

    async fn wait(&mut self) -> io::Result<&'static str> {
        #[cfg(unix)]
        {
            Ok(tokio::select! {
                _ = self.interrupt.recv() => "SIGINT",
                _ = self.terminate.recv() => "SIGTERM",
                _ = self.deploy.recv() => "SIGUSR2",
            })
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await?;
            Ok("Ctrl+C")
        }
    }
}

async fn serve_until_shutdown(
    listener: TcpListener,
    application: Router,
    mail: AuthMailQueue,
    mut signals: ShutdownSignals,
    http_drain_timeout: Duration,
    device_hub: Option<Arc<rakazo_adapters::paired_computer::DeviceHub>>,
) -> io::Result<()> {
    let (stop, stopped) = oneshot::channel();
    let server = async move {
        axum::serve(
            listener,
            application.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
    };
    tokio::pin!(server);
    // MSG-13 Y3: Telegram polling starts without holding up
    // the server; its own init retries cover failures.
    rakazo_api::telegram_polling::start_for_shutdown();
    let signal = tokio::select! {
        result = &mut server => return drain_server(std::future::ready(result), &mail, http_drain_timeout, AUTH_MAIL_DRAIN_TIMEOUT).await,
        signal = signals.wait() => signal?,
    };

    warn!(signal, "shutdown signal received");
    // ACC-14: paired computers get their 1001 close and lose
    // their connection rows before the HTTP drain begins.
    if let Some(hub) = &device_hub {
        hub.close().await;
    }
    rakazo_api::referral_mail::stop().await; if let Some(bridge) = rakazo_api::phone_call_bridge::current_bridge() { bridge.drain().await; }
    // MSG-11 F12: while the process is surely still up,
    // settling direct messages' backup jobs become due
    // just past the download grace, then HTTP drains.
    if let Some(direct) = rakazo_api::messaging_webhooks::direct_for_shutdown() {
        direct.prepare_hand_off().await;
    }
    // MSG-13 Y9: polling loops end before the hand-over
    // below; after this no update is taken.
    rakazo_api::telegram_polling::stop_for_shutdown().await;
    let _ = stop.send(());
    // Keep all signal listeners installed until exit. Later signals cannot
    // start a second drain or extend its deadline.
    let drained = drain_server(server, &mail, http_drain_timeout, AUTH_MAIL_DRAIN_TIMEOUT).await;
    // MSG-11 F12: downloads still running got what was
    // left of the grace during the drain; now their jobs
    // are due now, in order, bounded like the drain.
    if let Some(direct) = rakazo_api::messaging_webhooks::direct_for_shutdown() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            direct.hand_off_pending(),
        )
        .await;
    }
    // ACC-9 P8: delivery on the way out, bounded like the HTTP drain.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rakazo_adapters::product_events::flush_all_product_events(),
    )
    .await;
    drained
}

async fn drain_server(
    server: impl Future<Output = io::Result<()>>,
    mail: &AuthMailQueue,
    http_drain_timeout: Duration,
    mail_drain_timeout: Duration,
) -> io::Result<()> {
    let result = match timeout(http_drain_timeout, server).await {
        Ok(result) => result,
        Err(_) => {
            warn!(?http_drain_timeout, "API connection drain timed out");
            Ok(())
        }
    };
    if timeout(mail_drain_timeout, mail.drain()).await.is_err() {
        mail.abort();
        warn!(?mail_drain_timeout, "authentication mail drain timed out");
    }
    result
}

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // Outstanding blocking I/O must not extend the shutdown budget.
    runtime.shutdown_background();
    result
}

async fn run() -> io::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let signals = ShutdownSignals::install().inspect_err(|err| {
        tracing::error!(error = %err, "API shutdown signal registration failed");
    })?;
    rakazo_api::auth_routes::validate_registration_config()
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let env = AppEnv::from_process();
    let addr = env.socket_addr();
    let mut state = app::AppState::new(env.database_url.clone());
    let postgres = match app::parse_store_kind(std::env::var("RAKAZO_STORE").ok().as_deref()) {
        Ok(app::StoreKind::Postgres) if state.pool.is_none() => {
            let msg = "RAKAZO_STORE=postgres requires a valid DATABASE_URL";
            tracing::error!("{msg}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
        }
        Ok(kind) => kind == app::StoreKind::Postgres,
        Err(msg) => {
            tracing::error!("{msg}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
        }
    };
    // ACC-14: the paired-computer hub and client (Postgres mode,
    // devices enabled); a bad forward origin stops startup.
    if postgres && let Some(pool) = state.pool.clone() {
        match rakazo_api::device_connect::build_for_process(
            pool,
            &env.api_host,
            env.api_port,
            env.database_url.as_deref(),
        )
        .await
        {
            Ok(Some((hub, computers))) => {
                state.device_hub = Some(hub);
                state.paired_computers = Some(computers);
            }
            Ok(None) => {}
            Err(message) => {
                tracing::error!("{message}");
                return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
            }
        }
    }
    let device_hub = state.device_hub.clone();
    let startup_pool = state.pool.clone().filter(|_| postgres);
    let mail = AuthMailQueue::from_process();
    let application = app::try_live_router_ready(state, &mail)
        .await
        .inspect_err(|error| {
            tracing::error!(%error, "invalid API startup configuration");
        })?;

    if let Some(pool) = startup_pool {
        app::prepare_postgres(&pool).await?;
    }

    let listener = TcpListener::bind(addr).await.inspect_err(|err| {
        tracing::error!(%addr, error = %err, "api bind failed");
    })?;
    info!(addr = %listener.local_addr()?, "rakazo-api listening");
    serve_until_shutdown(
        listener,
        application,
        mail,
        signals,
        HTTP_DRAIN_TIMEOUT,
        device_hub,
    )
    .await
    .inspect_err(|err| tracing::error!(error = %err, "api server error"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get};
    use futures_util::{StreamExt, stream};
    use std::{convert::Infallible, net::SocketAddr, process::Stdio};
    use tokio::{io::AsyncBufReadExt, net::TcpStream, process::Command, time::sleep};

    use std::{
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use rakazo_adapters::{
        EmailError, EmailProvider, EmailProviderDescriptor, EmulatorEmail, TransactionalEmail,
    };
    use tokio::sync::Notify;
    use tower::ServiceExt;

    const MAIL_TEST_DEADLINE: Duration = Duration::from_secs(5);

    #[derive(Default)]
    struct ShutdownMailer {
        started: Notify,
        release: Notify,
        cancelled: Notify,
        sent: AtomicBool,
        drained: AtomicBool,
    }

    struct ObserveCancellation<'a>(&'a ShutdownMailer);

    impl Drop for ObserveCancellation<'_> {
        fn drop(&mut self) {
            if !self.0.sent.load(Ordering::Relaxed) {
                self.0.cancelled.notify_one();
            }
        }
    }

    impl EmailProvider for ShutdownMailer {
        fn describe(&self) -> EmailProviderDescriptor {
            EmulatorEmail::new().describe()
        }

        fn send<'a>(
            &'a self,
            _message: TransactionalEmail,
        ) -> Pin<Box<dyn Future<Output = Result<(), EmailError>> + Send + 'a>> {
            Box::pin(async {
                let _send = ObserveCancellation(self);
                self.started.notify_one();
                self.release.notified().await;
                self.sent.store(true, Ordering::Relaxed);
                Ok(())
            })
        }

        fn drain(&self) -> Pin<Box<dyn Future<Output = Result<(), EmailError>> + Send + '_>> {
            Box::pin(async {
                self.drained.store(true, Ordering::Relaxed);
                Ok(())
            })
        }
    }

    async fn queue_auth_mail(mailer: Arc<ShutdownMailer>) -> AuthMailQueue {
        use axum::http::{Request, StatusCode, header};
        use rakazo_api::auth_routes::{AuthStore, auth_router};

        let mail = AuthMailQueue::new(mailer.clone());
        let store = AuthStore::new_in_memory().with_signup_policy(true, vec![]);
        let router = mail.build_router(|| auth_router(store));
        let response = router
            .oneshot(
                Request::post("/email-otp/send-verification-otp")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"email":"shutdown@example.test","type":"sign-in"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        timeout(MAIL_TEST_DEADLINE, mailer.started.notified())
            .await
            .unwrap();
        mail
    }

    #[tokio::test]
    async fn mail_drains_after_the_http_deadline() {
        let mailer = Arc::new(ShutdownMailer::default());
        let mail = queue_auth_mail(mailer.clone()).await;
        struct OnHttpDrop(Option<oneshot::Sender<()>>);
        impl Drop for OnHttpDrop {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let (tx, rx) = oneshot::channel();
        let guard = OnHttpDrop(Some(tx));
        let server = async move {
            let _guard = guard;
            std::future::pending().await
        };
        let release = async {
            rx.await.unwrap();
            mailer.release.notify_one();
        };
        let (result, ()) = timeout(MAIL_TEST_DEADLINE * 2, async {
            tokio::join!(
                drain_server(server, &mail, Duration::ZERO, MAIL_TEST_DEADLINE),
                release,
            )
        })
        .await
        .expect("HTTP and mail shutdown finished");
        result.unwrap();
        assert!(mailer.sent.load(Ordering::Relaxed));
        assert!(mailer.drained.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn mail_deadline_cancels_pending_delivery() {
        let mailer = Arc::new(ShutdownMailer::default());
        let mail = queue_auth_mail(mailer.clone()).await;
        drain_server(
            std::future::ready(Err(io::Error::other("fixture server error"))),
            &mail,
            MAIL_TEST_DEADLINE,
            Duration::ZERO,
        )
        .await
        .expect_err("mail timeout preserves the server error");
        timeout(MAIL_TEST_DEADLINE, mailer.cancelled.notified())
            .await
            .unwrap();
        assert!(!mailer.sent.load(Ordering::Relaxed));
    }

    const CHILD_ENV: &str = "RAKAZO_API_SHUTDOWN_TEST_CHILD";

    async fn shutdown_signal_child() {
        let signals = ShutdownSignals::install().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = Router::new().route(
            "/stream",
            get(|| async {
                Body::from_stream(
                    stream::iter([Ok::<_, Infallible>("stream started")]).chain(stream::pending()),
                )
            }),
        );
        println!(
            "shutdown child listening {}",
            listener.local_addr().unwrap()
        );
        serve_until_shutdown(
            listener,
            app,
            AuthMailQueue::from_process(),
            signals,
            Duration::from_secs(1),
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unix_signals_close_listener_and_bound_stream_drain() {
        if std::env::var_os(CHILD_ENV).is_some() {
            return shutdown_signal_child().await;
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for signal in ["-INT", "-TERM", "-USR2"] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .env(CHILD_ENV, "1")
                .args([
                    "--exact",
                    "tests::unix_signals_close_listener_and_bound_stream_drain",
                    "--nocapture",
                ])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
            let addr: SocketAddr = timeout(Duration::from_secs(5), async {
                loop {
                    let line = lines
                        .next_line()
                        .await
                        .unwrap()
                        .expect("child announced its address");
                    if let Some(addr) = line.strip_prefix("shutdown child listening ") {
                        break addr.parse().unwrap();
                    }
                }
            })
            .await
            .unwrap();
            let mut response = client
                .get(format!("http://{addr}/stream"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.chunk().await.unwrap().unwrap(), "stream started");

            let pid = child.id().unwrap().to_string();
            assert!(
                Command::new("kill")
                    .args([signal, &pid])
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
            timeout(Duration::from_secs(3), async {
                loop {
                    if TcpStream::connect(addr).await.is_err() {
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("listener closed after shutdown signal");
            assert!(
                child.try_wait().unwrap().is_none(),
                "the stream is still draining"
            );
            assert!(
                Command::new("kill")
                    .args(["-TERM", &pid])
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
            let status = timeout(Duration::from_secs(3), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(status.success(), "{signal} child exited with {status}");
            assert!(!matches!(response.chunk().await, Ok(Some(_))));
            let listener = TcpListener::bind(addr).await.expect("replacement can bind");
            let replacement = async {
                let app = Router::new().route("/health", get(|| async { "ready" }));
                axum::serve(listener, app).await.unwrap();
            };
            let response = tokio::select! {
                response = client.get(format!("http://{addr}/health")).send() => response.unwrap(),
                () = replacement => panic!("replacement stopped serving"),
            };
            assert!(response.status().is_success());
        }
    }
}
