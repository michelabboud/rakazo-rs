//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/routes.ts
//! (computer create/resume/get/stop/delete/exec against Docker)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/computer-spec.ts
//! (`containerCreateOptions`: image, user, env, labels, binds, ports, limits)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/exec.ts
//! (`runContainerCommand` semantics: argv, cwd, env, timeout)
//!
//! Deferred with named TODOs (later waves): per-bot network creation and
//! reconnect (networks.ts), resume drift matching for mounts/GPU/DNS/locale
//! (routes.ts resume block), volume-subpath homes, screen setup
//! (screens.ts), and the host-run supervisor user fallback
//! (`hostComputerUser`): containers here always run as 1000:1000.

use std::collections::HashMap;
use std::time::Duration;

use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerSummary, DeviceRequest, HostConfig, Mount, PortBinding,
};
use bollard::query_parameters::RemoveContainerOptions;
use bollard::query_parameters::{CreateContainerOptionsBuilder, ListContainersOptionsBuilder};
// API_DEFAULT_VERSION re-exported at the crate root.
use bollard::API_DEFAULT_VERSION;
use bollard::Docker;
use futures_util::StreamExt;
use uuid::Uuid;

use crate::backend::{
    BackendError, BoxFuture, ComputerBackend, ComputerIdentity, ComputerRecord,
    CreateComputerOutcome, CreateComputerRequest, ExecOutcome, ExecRequest,
};
use crate::spec::{
    COMPUTER_CACHE_ENV, COMPUTER_USER, ComputerSpecConfig, SCREEN_VIEW_PORT, container_name_for,
};

fn check_identity(
    record_bot: &str,
    record_space: &str,
    identity: &ComputerIdentity,
) -> Result<(), BackendError> {
    let (Some(bot_id), Some(space_id)) = (&identity.bot_id, &identity.space_id) else {
        return Err(BackendError::MissingIdentity);
    };
    if bot_id != record_bot || space_id != record_space {
        return Err(BackendError::IdentityMismatch);
    }
    Ok(())
}

fn map_docker_error(err: bollard::errors::Error) -> BackendError {
    match err {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        } => BackendError::NotFound,
        other => BackendError::Other(other.to_string()),
    }
}

fn labels_of(summary: &ContainerSummary) -> (&str, &str) {
    let labels = summary.labels.as_ref();
    (
        labels
            .and_then(|l| l.get("rakazo.botId"))
            .map(String::as_str)
            .unwrap_or_default(),
        labels
            .and_then(|l| {
                l.get("rakazo.spaceId")
                    .or_else(|| l.get("rakazo.workspaceId"))
            })
            .map(String::as_str)
            .unwrap_or_default(),
    )
}

/// Docker-backed computer operations via bollard over the daemon socket.
pub struct DockerBackend {
    docker: Docker,
}

impl DockerBackend {
    /// Connect over the given unix socket path (or the default when None).
    pub fn connect(socket_path: Option<&str>) -> Result<Self, BackendError> {
        let docker = match socket_path {
            Some(path) => Docker::connect_with_unix(path, 120, API_DEFAULT_VERSION)
                .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?,
            None => Docker::connect_with_unix_defaults()
                .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?,
        };
        Ok(Self { docker })
    }

    /// Connect over a TCP Docker host (`DOCKER_HOST=tcp://…`).
    pub fn connect_http(host: &str) -> Result<Self, BackendError> {
        let docker = Docker::connect_with_http(host, 120, API_DEFAULT_VERSION)
            .map_err(|e| BackendError::Other(format!("docker connect: {e}")))?;
        Ok(Self { docker })
    }

    async fn inspect_record(
        &self,
        id: &str,
    ) -> Result<(ComputerRecord, HashMap<String, String>), BackendError> {
        let info = self
            .docker
            .inspect_container(id, None)
            .await
            .map_err(map_docker_error)?;
        let labels: HashMap<String, String> = info
            .config
            .as_ref()
            .and_then(|c| c.labels.clone())
            .unwrap_or_default();
        let bot_id = labels.get("rakazo.botId").cloned().unwrap_or_default();
        let space_id = labels
            .get("rakazo.spaceId")
            .or_else(|| labels.get("rakazo.workspaceId"))
            .cloned()
            .unwrap_or_default();
        let image = info
            .config
            .as_ref()
            .and_then(|c| c.image.clone())
            .unwrap_or_default();
        let running = info.state.as_ref().and_then(|s| s.running).unwrap_or(false);
        Ok((
            ComputerRecord {
                id: id.to_string(),
                bot_id,
                space_id,
                image,
                running,
            },
            labels,
        ))
    }

    async fn find_by_name(&self, name: &str) -> Option<ComputerRecord> {
        let (record, labels) = self.inspect_record(name).await.ok()?;
        // Only our managed computers count (TS isRakazoContainer).
        if labels.get("rakazo.managed").map(String::as_str) == Some("true") {
            Some(record)
        } else {
            None
        }
    }
}

impl ComputerBackend for DockerBackend {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>> {
        Box::pin(async move {
            let name = container_name_for(&request.bot_id);
            if let Some(existing) = self.find_by_name(&name).await {
                if existing.bot_id == request.bot_id && existing.space_id == request.space_id {
                    // TODO(deferred): routes.ts resume drift matching (image,
                    // mounts, GPU, DNS, locale, control publication). Any
                    // existing container for this bot+space resumes here.
                    let started = !existing.running;
                    if started {
                        self.docker
                            .start_container(&existing.id, None)
                            .await
                            .map_err(map_docker_error)?;
                    }
                    return Ok(CreateComputerOutcome {
                        id: existing.id,
                        image: spec.image.clone(),
                        resumed: true,
                        started: Some(started),
                    });
                }
                // Name taken by another bot/space: remove it (TS replace path
                // removes the incompatible existing computer first).
                self.docker
                    .remove_container(
                        &existing.id,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await
                    .map_err(map_docker_error)?;
            }

            let mut env: Vec<String> = COMPUTER_CACHE_ENV
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            env.extend(
                [
                    "DISPLAY=:1",
                    "HOME=/home/rakazo",
                    "PATH=/home/rakazo/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "NPM_CONFIG_PREFIX=/home/rakazo/.local",
                    "PIP_USER=1",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
            // Per-computer control token (TS randomUUID per create).
            env.push(format!("RAKAZO_COMPUTER_CONTROL_TOKEN={}", Uuid::new_v4()));
            if let Some(timezone) = &request.timezone {
                env.push(format!("TZ={timezone}"));
            }
            if let Some(language) = &request.language {
                env.push(format!("LANGUAGE={language}"));
            }
            if let Some(pac_url) = &spec.browser_proxy_pac_url {
                env.push(format!("RAKAZO_BROWSER_PROXY_PAC_URL={pac_url}"));
            }

            let mut labels: HashMap<String, String> = HashMap::new();
            labels.insert("rakazo.managed".into(), "true".into());
            labels.insert("rakazo.botId".into(), request.bot_id.clone());
            labels.insert("rakazo.spaceId".into(), request.space_id.clone());

            let view_key = format!("{SCREEN_VIEW_PORT}/tcp");
            let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
            port_bindings.insert(
                view_key.clone(),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".into()),
                    host_port: Some("0".into()),
                }]),
            );
            // TODO(deferred): SANDBOX_CONTROL_VIA_LOOPBACK publication of the
            // control port (7070) lands with the screen lifecycle (screens.ts).

            let mounts: Option<Vec<Mount>> = if spec.mounts.is_empty() {
                None
            } else {
                Some(
                    spec.mounts
                        .iter()
                        .map(|m| Mount {
                            typ: Some(bollard::models::MountType::BIND),
                            source: Some(m.source.clone()),
                            target: Some(m.target.clone()),
                            read_only: Some(m.read_only),
                            bind_options: m.propagation_rslave.then_some(
                                bollard::models::MountBindOptions {
                                    propagation: Some(
                                        bollard::models::MountBindOptionsPropagationEnum::RSLAVE,
                                    ),
                                    ..Default::default()
                                },
                            ),
                            ..Default::default()
                        })
                        .collect(),
                )
            };

            let host_config = HostConfig {
                binds: Some(vec![format!("{}:/home/rakazo", request.home_path)]),
                mounts,
                port_bindings: Some(port_bindings),
                shm_size: Some(256 * 1024 * 1024),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges:true".into()]),
                memory: Some(spec.resource_limits.memory),
                memory_swap: Some(spec.resource_limits.memory_swap),
                nano_cpus: Some(spec.resource_limits.nano_cpus),
                pids_limit: Some(spec.resource_limits.pids_limit),
                auto_remove: Some(false),
                network_mode: Some("bridge".into()),
                dns: spec.dns.clone(),
                device_requests: spec.compute_gpus.map(|count| {
                    vec![DeviceRequest {
                        count: Some(count),
                        capabilities: Some(vec![vec!["gpu".into()]]),
                        ..Default::default()
                    }]
                }),
                ..Default::default()
            };

            let options = CreateContainerOptionsBuilder::default().name(&name).build();
            let config = ContainerCreateBody {
                image: Some(spec.image.clone()),
                user: Some(COMPUTER_USER.to_string()),
                tty: Some(true),
                env: Some(env),
                labels: Some(labels),
                exposed_ports: Some(vec![view_key]),
                working_dir: Some("/home/rakazo".into()),
                host_config: Some(host_config),
                ..Default::default()
            };
            let created = self
                .docker
                .create_container(Some(options), config)
                .await
                .map_err(map_docker_error)?;
            self.docker
                .start_container(&created.id, None)
                .await
                .map_err(map_docker_error)?;
            Ok(CreateComputerOutcome {
                id: created.id,
                image: spec.image.clone(),
                resumed: false,
                started: None,
            })
        })
    }

    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>> {
        Box::pin(async move {
            let (record, labels) = self.inspect_record(id).await?;
            if labels.get("rakazo.managed").map(String::as_str) != Some("true") {
                return Err(BackendError::NotFound);
            }
            check_identity(&record.bot_id, &record.space_id, identity)?;
            Ok(record)
        })
    }

    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>> {
        Box::pin(async move {
            let options = ListContainersOptionsBuilder::default().all(true).build();
            let summaries = match self.docker.list_containers(Some(options)).await {
                Ok(summaries) => summaries,
                Err(_) => return Vec::new(),
            };
            let mut records: Vec<ComputerRecord> = Vec::new();
            for summary in summaries {
                if summary
                    .labels
                    .as_ref()
                    .and_then(|l| l.get("rakazo.managed"))
                    .map(String::as_str)
                    != Some("true")
                {
                    continue;
                }
                let (bot_id, space_id) = labels_of(&summary);
                if identity.bot_id.as_ref().is_some_and(|b| b != bot_id) {
                    continue;
                }
                if identity.space_id.as_ref().is_some_and(|s| s != space_id) {
                    continue;
                }
                let running =
                    summary.state == Some(bollard::models::ContainerSummaryStateEnum::RUNNING);
                records.push(ComputerRecord {
                    id: summary.id.clone().unwrap_or_default(),
                    bot_id: bot_id.to_string(),
                    space_id: space_id.to_string(),
                    image: summary.image.clone().unwrap_or_default(),
                    running,
                });
            }
            records.sort_by(|a, b| a.id.cmp(&b.id));
            records
        })
    }

    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize> {
        Box::pin(async move {
            let identity = ComputerIdentity {
                space_id: Some(space_id.to_string()),
                ..Default::default()
            };
            self.list(&identity).await.len()
        })
    }

    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            if record.running {
                // TS stopOrKill: stop, fall back to kill when it refuses.
                if self.docker.stop_container(id, None).await.is_err() {
                    // Best-effort kill; a still-running container surfaces on
                    // the next inspect rather than as a stop-route error.
                    let _ = self.docker.kill_container(id, None).await;
                }
                // TODO(deferred): browser-profile checkpoint before stop
                // (quiesceBrowserProfilesCommand) and network reclaim.
            }
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            match self
                .docker
                .remove_container(
                    &record.id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(()) => Ok(()),
                Err(e) => {
                    let mapped = map_docker_error(e);
                    // TS: already-gone is deleted.
                    if mapped == BackendError::NotFound {
                        Ok(())
                    } else {
                        Err(mapped)
                    }
                }
            }
        })
    }

    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>> {
        Box::pin(async move {
            let record = self.get(id, identity).await?;
            if !record.running {
                return Err(BackendError::NotRunning);
            }
            let argv = if request.argv.is_empty() {
                vec!["/bin/echo".to_string(), "ready".to_string()]
            } else {
                request.argv.clone()
            };
            let env: Vec<String> = request
                .env
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            let exec_config = CreateExecOptions {
                cmd: Some(argv),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                working_dir: Some(request.cwd.clone().unwrap_or_else(|| "/home/rakazo".into())),
                env: Some(env),
                ..Default::default()
            };
            let created = self
                .docker
                .create_exec(&record.id, exec_config)
                .await
                .map_err(map_docker_error)?;
            // TS bounds the command wall-clock (boundedSandboxCommandTimeoutMs
            // is applied by the route); enforce it here around the stream.
            let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(300_000));
            let collect = async {
                let mut stdout = String::new();
                let mut stderr = String::new();
                match self
                    .docker
                    .start_exec(
                        &created.id,
                        Some(StartExecOptions {
                            detach: false,
                            tty: false,
                            ..Default::default()
                        }),
                    )
                    .await
                {
                    Ok(StartExecResults::Attached { mut output, .. }) => {
                        while let Some(item) = output.next().await {
                            match item {
                                Ok(LogOutput::StdOut { message }) => {
                                    stdout.push_str(&String::from_utf8_lossy(&message));
                                }
                                Ok(LogOutput::StdErr { message }) => {
                                    stderr.push_str(&String::from_utf8_lossy(&message));
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    stderr.push_str(&e.to_string());
                                    break;
                                }
                            }
                        }
                    }
                    Ok(StartExecResults::Detached) => {}
                    Err(e) => {
                        return ExecOutcome {
                            stdout,
                            stderr: format!("{stderr}{e}"),
                            code: 1,
                        };
                    }
                }
                let code = match self.docker.inspect_exec(&created.id).await {
                    Ok(info) => info.exit_code.unwrap_or(1) as i32,
                    Err(_) => 1,
                };
                ExecOutcome {
                    stdout,
                    stderr,
                    code,
                }
            };
            match tokio::time::timeout(timeout, collect).await {
                Ok(outcome) => Ok(outcome),
                Err(_) => Ok(ExecOutcome {
                    stdout: String::new(),
                    stderr: "command timed out".to_string(),
                    code: 1,
                }),
            }
        })
    }
}
