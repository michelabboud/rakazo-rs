//! TS sources: ~/projects/rakazo/apps/api/src/index.ts (boot + listen) and
//! app.ts (`createApp`). Binds `API_HOST`/`API_PORT` (default 127.0.0.1:3100,
//! env.ts) and serves the Axum app from `app.rs`.
//! SIGINT and Unix SIGTERM stop accepting connections and give active
//! requests up to 20 seconds to finish. Unix SIGUSR2 uses the same HTTP
//! drain for deploy handoff. Worker-owned runs drain in the worker.

use std::{io, time::Duration};

use axum::Router;
use rakazo_api::{app, auth_routes::AuthMailQueue, env::AppEnv};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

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
    drain_timeout: Duration,
) -> io::Result<()> {
    let (stop, stopped) = oneshot::channel();
    let server = async move {
        axum::serve(listener, application)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    };
    tokio::pin!(server);
    let signal = tokio::select! {
        result = &mut server => return drain_server(std::future::ready(result), &mail, drain_timeout).await,
        signal = signals.wait() => signal?,
    };

    warn!(signal, "shutdown signal received");
    let _ = stop.send(());
    // Keep all signal listeners installed until exit. Later signals cannot
    // start a second drain or extend its deadline.
    drain_server(server, &mail, drain_timeout).await
}

async fn drain_server(
    server: impl Future<Output = io::Result<()>>,
    mail: &AuthMailQueue,
    drain_timeout: Duration,
) -> io::Result<()> {
    match timeout(drain_timeout, async {
        let result = server.await;
        mail.drain().await;
        result
    })
    .await
    {
        Ok(result) => result,
        Err(_) => {
            mail.abort();
            warn!(
                ?drain_timeout,
                "API connection or authentication mail drain timed out"
            );
            Ok(())
        }
    }
}

fn main() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // After the HTTP drain, outstanding blocking I/O must not hold the process open.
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
    let state = app::AppState::new(env.database_url.clone());
    match app::parse_store_kind(std::env::var("RAKAZO_STORE").ok().as_deref()) {
        Ok(app::StoreKind::Postgres) if state.pool.is_none() => {
            let msg = "RAKAZO_STORE=postgres requires a valid DATABASE_URL";
            tracing::error!("{msg}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
        }
        Ok(_) => {}
        Err(msg) => {
            tracing::error!("{msg}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg));
        }
    }
    let mail = AuthMailQueue::from_process();
    let application = mail
        .build_router(|| app::try_live_router(state))
        .inspect_err(|error| {
            tracing::error!(%error, "invalid API startup configuration");
        })?;

    let listener = TcpListener::bind(addr).await.inspect_err(|err| {
        tracing::error!(%addr, error = %err, "api bind failed");
    })?;
    info!(addr = %listener.local_addr()?, "rakazo-api listening");
    serve_until_shutdown(listener, application, mail, signals, HTTP_DRAIN_TIMEOUT)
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
