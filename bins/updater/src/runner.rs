//! TS source: ~/projects/rakazo/infra/updater/src/host-command.ts
//! (`runHostCommand`, `commandEnvironment`, `truncateOutput` reuse).
//!
//! git and docker only, each as argv with no shell. A repository URL or a
//! branch reaches git as one argument and reaches Compose not at all, so no
//! caller-crafted string becomes part of a command line. Child processes get
//! connectivity and Docker settings from an allowlist, never the
//! application's secret-filled environment.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::envfile::truncate_output;

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    /// Complete machine-readable stdout.
    pub stdout: String,
    /// Truncated stdout/stderr for diagnostics and update step logs.
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub cwd: PathBuf,
    pub timeout_ms: u64,
    pub env: Option<BTreeMap<String, String>>,
}

pub trait UpdaterCommandRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [String],
        options: &'a RunOptions,
    ) -> Pin<Box<dyn Future<Output = CommandResult> + Send + 'a>>;
}

const PASSTHROUGH_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
];

/// Child processes get connectivity and Docker settings, never the
/// application's secret-filled env. The deploy-dir `safe.directory` pin is
/// applied last so a caller cannot widen it.
pub fn command_environment(
    source: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for key in PASSTHROUGH_ENV {
        if let Some(value) = source.get(*key) {
            env.insert(key.to_string(), value.clone());
        }
    }
    for (key, value) in overrides {
        env.insert(key.clone(), value.clone());
    }
    env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    env.insert("GIT_ASKPASS".to_string(), "true".to_string());
    env.insert("CI".to_string(), "1".to_string());
    if let Some(deploy_dir) = source.get("RAKAZO_DEPLOY_DIR") {
        let deploy_dir = deploy_dir.trim();
        if !deploy_dir.is_empty() {
            env.insert("GIT_CONFIG_COUNT".to_string(), "1".to_string());
            env.insert("GIT_CONFIG_KEY_0".to_string(), "safe.directory".to_string());
            env.insert("GIT_CONFIG_VALUE_0".to_string(), deploy_dir.to_string());
        }
    }
    env
}

fn process_env_map() -> BTreeMap<String, String> {
    std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Real subprocess runner (git/docker argv only).
pub struct HostCommandRunner;

impl UpdaterCommandRunner for HostCommandRunner {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: &'a [String],
        options: &'a RunOptions,
    ) -> Pin<Box<dyn Future<Output = CommandResult> + Send + 'a>> {
        Box::pin(async move {
            let refused = CommandResult {
                ok: false,
                exit_code: None,
                stdout: String::new(),
                output: "Refusing to run an unexpected program.".to_string(),
            };
            if (command != "git" && command != "docker")
                || args.iter().any(|arg| arg.contains('\0'))
            {
                return refused;
            }
            let overrides = options.env.clone().unwrap_or_default();
            let env = command_environment(&process_env_map(), &overrides);
            let child = match tokio::process::Command::new(command)
                .args(args)
                .current_dir(&options.cwd)
                .env_clear()
                .envs(env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    return CommandResult {
                        ok: false,
                        exit_code: None,
                        stdout: String::new(),
                        output: truncate_output(&error.to_string()),
                    };
                }
            };
            let waited = tokio::time::timeout(
                Duration::from_millis(options.timeout_ms),
                child.wait_with_output(),
            )
            .await;
            match waited {
                Err(_) => CommandResult {
                    ok: false,
                    exit_code: None,
                    stdout: String::new(),
                    output: truncate_output(&format!(
                        "Timed out after {}ms (killed).",
                        options.timeout_ms
                    )),
                },
                Ok(Err(error)) => CommandResult {
                    ok: false,
                    exit_code: None,
                    stdout: String::new(),
                    output: truncate_output(&error.to_string()),
                },
                Ok(Ok(output)) => {
                    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                    let combined = truncate_output(&format!("{stdout}{stderr}"));
                    let ok = output.status.success();
                    let text = if ok {
                        combined
                    } else {
                        let reason = format!("Command failed: {command} {}", args.join(" "));
                        let merged = if combined.is_empty() {
                            reason
                        } else {
                            format!("{combined}\n{reason}")
                        };
                        truncate_output(&merged)
                    };
                    CommandResult {
                        ok,
                        exit_code: output.status.code(),
                        stdout,
                        output: text,
                    }
                }
            }
        })
    }
}

pub type SharedRunner = Arc<dyn UpdaterCommandRunner>;

#[cfg(test)]
pub mod test_support {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    pub fn ok(output: &str) -> CommandResult {
        CommandResult {
            ok: true,
            exit_code: Some(0),
            stdout: output.to_string(),
            output: output.to_string(),
        }
    }

    pub fn failed(output: &str) -> CommandResult {
        CommandResult {
            ok: false,
            exit_code: Some(1),
            stdout: String::new(),
            output: output.to_string(),
        }
    }

    pub type Handler = Arc<
        dyn Fn(&str, &[String], Option<&BTreeMap<String, String>>) -> CommandResult + Send + Sync,
    >;

    #[derive(Clone)]
    pub struct Gate {
        pub started: Arc<Notify>,
        pub release: Arc<Notify>,
        consumed: Arc<AtomicBool>,
    }

    impl Gate {
        pub fn new() -> Self {
            Gate {
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                consumed: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    /// Scripted runner mirroring the TS tests' `UpdaterCommandRunner` fakes:
    /// records every call, answers through a handler closure, and can park
    /// the first matching `ls-remote` or Compose `pull` behind a gate so
    /// concurrency tests are deterministic.
    pub type RecordedCall = (String, Vec<String>, Option<BTreeMap<String, String>>);

    pub struct FakeRunner {
        pub handler: Handler,
        pub calls: Arc<Mutex<Vec<RecordedCall>>>,
        pub ls_remote_gate: Option<Gate>,
        pub pull_gate: Option<Gate>,
    }

    impl FakeRunner {
        pub fn new(handler: Handler) -> Self {
            FakeRunner {
                handler,
                calls: Arc::new(Mutex::new(Vec::new())),
                ls_remote_gate: None,
                pull_gate: None,
            }
        }

        pub fn with_gates(mut self, ls_remote_gate: Option<Gate>, pull_gate: Option<Gate>) -> Self {
            self.ls_remote_gate = ls_remote_gate;
            self.pull_gate = pull_gate;
            self
        }

        pub fn recorded_args(&self) -> Vec<Vec<String>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(_, args, _)| args.clone())
                .collect()
        }
    }

    impl UpdaterCommandRunner for FakeRunner {
        fn run<'a>(
            &'a self,
            command: &'a str,
            args: &'a [String],
            options: &'a RunOptions,
        ) -> Pin<Box<dyn Future<Output = CommandResult> + Send + 'a>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push((
                    command.to_string(),
                    args.to_vec(),
                    options.env.clone(),
                ));
                if let Some(gate) = &self.ls_remote_gate
                    && command == "git"
                    && args.iter().any(|arg| arg == "ls-remote")
                    && !gate.consumed.swap(true, Ordering::SeqCst)
                {
                    gate.started.notify_one();
                    gate.release.notified().await;
                }
                if let Some(gate) = &self.pull_gate
                    && command == "docker"
                    && args.iter().any(|arg| arg == "pull")
                    && !gate.consumed.swap(true, Ordering::SeqCst)
                {
                    gate.started.notify_one();
                    gate.release.notified().await;
                }
                (self.handler)(command, args, options.env.as_ref())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn child_env_is_allowlisted_and_pinned_last() {
        let env = command_environment(
            &source(&[
                ("PATH", "/usr/bin"),
                ("BETTER_AUTH_SECRET", "never-passed"),
                ("RAKAZO_DEPLOY_DIR", "/srv/rakazo"),
            ]),
            &source(&[("GIT_CONFIG_VALUE_0", "/attacker"), ("EXTRA", "kept")]),
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert!(!env.contains_key("BETTER_AUTH_SECRET"));
        assert_eq!(env.get("EXTRA").map(String::as_str), Some("kept"));
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("/srv/rakazo")
        );
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(env.get("CI").map(String::as_str), Some("1"));
    }

    #[tokio::test]
    async fn host_runner_refuses_unexpected_programs() {
        let runner = HostCommandRunner;
        let options = RunOptions {
            cwd: PathBuf::from("/tmp"),
            timeout_ms: 1_000,
            env: None,
        };
        let result = runner.run("rm", &["-rf".to_string()], &options).await;
        assert!(!result.ok);
        assert!(result.output.contains("Refusing to run"));
    }
}
