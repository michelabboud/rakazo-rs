//! Owned local commands (TS `desktop-process-tree.ts` and
//! `streamLocalCommand` in `desktop-sandbox.ts`): a command
//! runs directly, never through a shell, in its own process
//! group, with a minimal shell environment; cancel, timeout
//! and the end of the run end the whole group. Programs start
//! directly, so a `.bat`/`.cmd` batch file is rejected.
//!
//! On Windows the Job-object ownership stays with the desktop
//! app (the bridge serves Windows); spawning here answers
//! unsupported instead.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::computers::ProcessEvent;
use crate::types::AbortSignal;

use super::Utf8StreamDecoder;

/// The tree a spawned command belongs to (TS
/// `NativeProcessTree`).
pub trait ProcessTree: Send + Sync {
    fn alive(&self) -> bool;
    fn kill(&self);
    fn close(&self);
}

/// A command owning its process group (Unix `setsid`): the
/// group outlives the leader while children remain, so
/// background grandchildren stay reachable for cancel.
struct UnixProcessTree {
    pid: i32,
    closed: AtomicBool,
}

impl ProcessTree for UnixProcessTree {
    fn alive(&self) -> bool {
        if self.closed.load(Ordering::SeqCst) || self.pid <= 0 {
            return false;
        }
        // SAFETY: pid is our spawned child's group id.
        unsafe { libc::kill(-self.pid, 0) == 0 }
    }

    fn kill(&self) {
        if self.pid > 0 {
            // SAFETY: pid is our spawned child's group id.
            unsafe { libc::kill(-self.pid, libc::SIGKILL) };
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// What a shell, tools, and app launchers need (TS
/// `HOST_COMMAND_ENV`, matched case-insensitively, `LC_*`
/// included). Host commands get the request env over this,
/// never the backend's own variables.
const HOST_COMMAND_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERNAME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "PSMODULEPATH",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
];

/// The environment one local command inherits (TS
/// `hostCommandEnvironment`): the allowlisted host variables,
/// the request's own values over them, unset names removed.
pub fn host_command_environment(
    env: &HashMap<String, String>,
    unset_env: &[String],
) -> HashMap<String, String> {
    let mut allowed: HashMap<String, String> = HashMap::new();
    for (name, value) in std::env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        let upper = name.to_uppercase();
        if HOST_COMMAND_ENV.contains(&upper.as_str()) || upper.starts_with("LC_") {
            allowed.insert(name, value.to_string_lossy().into_owned());
        }
    }
    for (name, value) in env {
        allowed.insert(name.clone(), value.clone());
    }
    for name in unset_env {
        allowed.remove(name);
    }
    allowed
}

/// Batch files require cmd.exe and cannot be executed
/// directly (TS `WINDOWS_SHELL_SCRIPT`).
fn is_windows_shell_script(command: &str) -> bool {
    let lower = command.to_lowercase();
    lower.ends_with(".bat") || lower.ends_with(".cmd")
}

/// Argv for a direct spawn (TS `directCommandArgv`):
/// punctuation in paths and arguments is literal, a NUL byte
/// or an empty program refuses.
pub fn direct_command_argv(argv: &[String]) -> Option<Vec<String>> {
    if argv.is_empty() {
        return None;
    }
    if argv.iter().any(|arg| arg.contains('\0')) {
        return None;
    }
    let command = &argv[0];
    if command.is_empty() || is_windows_shell_script(command) {
        return None;
    }
    Some(argv.to_vec())
}

/// How a command its caller cancelled ends (TS
/// `abortedCommandEvents`).
pub fn aborted_command_events() -> Vec<ProcessEvent> {
    vec![
        ProcessEvent::Stderr {
            data: "command aborted\n".to_owned(),
        },
        ProcessEvent::Exit { code: 130 },
    ]
}

/// Spawn one command in its own process group (TS
/// `spawnOwnedCommand`, Unix form).
#[cfg(unix)]
pub fn spawn_owned_command(
    argv: &[String],
    cwd: &std::path::Path,
    env: &HashMap<String, String>,
) -> std::io::Result<(Child, Arc<dyn ProcessTree>)> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let child = command.spawn()?;
    let pid = child.id() as i32;
    Ok((
        child,
        Arc::new(UnixProcessTree {
            pid,
            closed: AtomicBool::new(false),
        }),
    ))
}

/// On non-Unix systems the direct form is unavailable; the
/// bridge serves those hosts.
#[cfg(not(unix))]
pub fn spawn_owned_command(
    _argv: &[String],
    _cwd: &std::path::Path,
    _env: &HashMap<String, String>,
) -> std::io::Result<(Child, Arc<dyn ProcessTree>)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "direct desktop commands are not available on this platform",
    ))
}

fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        3 => "SIGQUIT".to_owned(),
        4 => "SIGILL".to_owned(),
        5 => "SIGTRAP".to_owned(),
        6 => "SIGABRT".to_owned(),
        7 => "SIGBUS".to_owned(),
        8 => "SIGFPE".to_owned(),
        9 => "SIGKILL".to_owned(),
        10 => "SIGUSR1".to_owned(),
        11 => "SIGSEGV".to_owned(),
        12 => "SIGUSR2".to_owned(),
        13 => "SIGPIPE".to_owned(),
        14 => "SIGALRM".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

enum Msg {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Eof(bool),
    Exited(i32, Option<i32>),
}

fn exit_outcome(status: ExitStatus) -> (i32, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code().unwrap_or(1), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code().unwrap_or(1), None)
    }
}

fn spawn_error_text(argv0: &str, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!("spawn {argv0} ENOENT")
    } else {
        error.to_string()
    }
}

/// Run one direct command to its end (TS `streamLocalCommand`
/// collected): output in arrival order across both streams,
/// ending with the exit event — 130 when the caller cancels,
/// 124 at `timeout_ms`, 1 with the signal named when the
/// command is terminated, the spawn error's text when the
/// program cannot start (except `echo`, which answers its
/// arguments). `own` registers the tree before any output;
/// `sweep` runs when the run settles.
#[allow(clippy::too_many_arguments)]
pub async fn run_local_command(
    argv: &[String],
    cwd: &std::path::Path,
    timeout_ms: u64,
    signal: &AbortSignal,
    env: &HashMap<String, String>,
    unset_env: &[String],
    own: &(dyn Fn(Arc<dyn ProcessTree>) + Send + Sync),
    sweep: &(dyn Fn() + Send + Sync),
) -> Vec<ProcessEvent> {
    if signal.is_aborted() {
        return aborted_command_events();
    }
    let Some(direct) = direct_command_argv(argv) else {
        return vec![
            ProcessEvent::Stderr {
                data: "command rejected\n".to_owned(),
            },
            ProcessEvent::Exit { code: 1 },
        ];
    };
    let environment = host_command_environment(env, unset_env);
    let spawned = spawn_owned_command(&direct, cwd, &environment);
    let (mut child, tree) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            sweep();
            if direct[0] == "echo" {
                return vec![
                    ProcessEvent::Stdout {
                        data: format!("{}\n", direct[1..].join(" ")),
                    },
                    ProcessEvent::Exit { code: 0 },
                ];
            }
            return vec![
                ProcessEvent::Stderr {
                    data: spawn_error_text(&direct[0], &error),
                },
                ProcessEvent::Exit { code: 1 },
            ];
        }
    };
    own(tree.clone());

    let (sender, receiver) = mpsc::channel::<Msg>();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_sender = sender.clone();
    let out_thread = std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match stdout_pipe.as_mut().map(|pipe| pipe.read(&mut buffer)) {
                Some(Ok(0)) | None => break,
                Some(Ok(count)) => {
                    let _ = out_sender.send(Msg::Stdout(buffer[..count].to_vec()));
                }
                Some(Err(_)) => break,
            }
        }
        let _ = out_sender.send(Msg::Eof(false));
    });
    let err_sender = sender.clone();
    let err_thread = std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        loop {
            match stderr_pipe.as_mut().map(|pipe| pipe.read(&mut buffer)) {
                Some(Ok(0)) | None => break,
                Some(Ok(count)) => {
                    let _ = err_sender.send(Msg::Stderr(buffer[..count].to_vec()));
                }
                Some(Err(_)) => break,
            }
        }
        let _ = err_sender.send(Msg::Eof(true));
    });
    let exit_sender = sender.clone();
    let wait_thread = std::thread::spawn(move || {
        let outcome = match child.wait() {
            Ok(status) => exit_outcome(status),
            // A wait that fails reports through the close path
            // below as exit 1 with no signal.
            Err(_) => (1, None),
        };
        let _ = exit_sender.send(Msg::Exited(outcome.0, outcome.1));
    });

    let mut events: Vec<ProcessEvent> = Vec::new();
    let mut stdout_decoder = Utf8StreamDecoder::default();
    let mut stderr_decoder = Utf8StreamDecoder::default();
    let mut settled = false;
    let mut pending_exit: Option<(i32, Option<i32>)> = None;
    let mut eofs = 0usize;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    fn finish(events: &mut Vec<ProcessEvent>, settled: &mut bool, code: i32, line: Option<String>) {
        if *settled {
            return;
        }
        *settled = true;
        if let Some(line) = line {
            events.push(ProcessEvent::Stderr {
                data: format!("{line}\n"),
            });
        }
        events.push(ProcessEvent::Exit { code });
    }

    loop {
        if settled {
            break;
        }
        let mut drained_any = false;
        loop {
            match receiver.try_recv() {
                Ok(Msg::Stdout(bytes)) => {
                    drained_any = true;
                    let text = stdout_decoder.push(&bytes, false);
                    if !text.is_empty() {
                        events.push(ProcessEvent::Stdout { data: text });
                    }
                }
                Ok(Msg::Stderr(bytes)) => {
                    drained_any = true;
                    let text = stderr_decoder.push(&bytes, false);
                    if !text.is_empty() {
                        events.push(ProcessEvent::Stderr { data: text });
                    }
                }
                Ok(Msg::Eof(is_stderr)) => {
                    drained_any = true;
                    eofs += 1;
                    let text = if is_stderr {
                        stderr_decoder.finish()
                    } else {
                        stdout_decoder.finish()
                    };
                    if !text.is_empty() {
                        events.push(if is_stderr {
                            ProcessEvent::Stderr { data: text }
                        } else {
                            ProcessEvent::Stdout { data: text }
                        });
                    }
                }
                Ok(Msg::Exited(code, signal)) => {
                    drained_any = true;
                    pending_exit = Some((code, signal));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    drained_any = true;
                    eofs = 2;
                    if pending_exit.is_none() {
                        pending_exit = Some((1, None));
                    }
                    break;
                }
            }
        }
        if let Some((code, signal)) = pending_exit.take() {
            if eofs >= 2 {
                let line =
                    signal.map(|found| format!("command terminated by {}", signal_name(found)));
                finish(&mut events, &mut settled, code, line);
                break;
            }
            pending_exit = Some((code, signal));
        }
        if signal.is_aborted() {
            tree.kill();
            finish(
                &mut events,
                &mut settled,
                130,
                Some("command aborted".to_owned()),
            );
            break;
        }
        if Instant::now() >= deadline {
            tree.kill();
            finish(
                &mut events,
                &mut settled,
                124,
                Some(format!("command timed out after {timeout_ms} ms")),
            );
            break;
        }
        if !drained_any {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    if !settled {
        tree.kill();
    }
    drop(receiver);
    let _ = out_thread.join();
    let _ = err_thread.join();
    let _ = wait_thread.join();
    tree.close();
    sweep();
    events
}
