//! Spawning the helper child (PAG-5 H3, H9): Node 24 only,
//! an empty environment, the permission model scoped to the
//! helper's own folder, a 512 MiB heap cap, and stderr drained
//! to the log. The service runs without the helper (H11):
//! every failure here surfaces as `Unavailable` at the client.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Environment names (the deployment injects them via
/// env_file; `.env.example` lists them).
pub const ENV_HELPER_DIR: &str = "RAKAZO_RENDER_HELPER_DIR";
pub const ENV_NODE: &str = "RAKAZO_RENDER_NODE";

/// One running helper child.
pub struct HelperHandle {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    pub version: String,
}

impl HelperHandle {
    /// Resolve `node`, require major 24, and spawn
    /// `dist/main.mjs` from `dir` with Node's permission model
    /// confined to that folder.
    pub async fn spawn(dir: &Path, node_program: &str) -> Result<Self, std::io::Error> {
        // The child environment is empty, so resolve the program
        // against the parent's PATH before clearing it.
        let node_program = resolve_program(node_program);
        let version = node_version(&node_program).await?;
        let script = dir.join("dist/main.mjs");
        let dir_text = dir.to_string_lossy().into_owned();
        let mut command = Command::new(node_program);
        command
            .arg("--max-old-space-size=512")
            .arg("--permission")
            .arg("--allow-addons")
            .arg(format!("--allow-fs-read={dir_text}"))
            .arg(format!("--allow-fs-write={dir_text}"))
            .arg(&script)
            .env_clear()
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stderr = child.stderr.take().expect("stderr piped");
        // Stderr is the parent's log; drain it so the child never
        // blocks on a full pipe.
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::warn!(target: "render_helper", line = %line, "helper stderr");
            }
        });
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        Ok(Self {
            child,
            stdin,
            stdout,
            version,
        })
    }

    pub fn stdin(&mut self) -> &mut ChildStdin {
        &mut self.stdin
    }

    pub fn stdout(&mut self) -> &mut ChildStdout {
        &mut self.stdout
    }

    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// An absolute path for `program` (searched on PATH when it
/// has no path separator), or the program unchanged.
fn resolve_program(program: &str) -> String {
    let candidate = Path::new(program);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return program.to_owned();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return program.to_owned();
    };
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(program);
        if full.is_file() {
            return full.to_string_lossy().into_owned();
        }
    }
    program.to_owned()
}

/// `node --version` → "24.x.y", or an error when the program is
/// missing or is not Node 24.
pub async fn node_version(node_program: &str) -> Result<String, std::io::Error> {
    let output = Command::new(node_program)
        .arg("--version")
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await?;
    if !output.status.success() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "node --version failed",
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let major: u32 = text
        .strip_prefix('v')
        .and_then(|rest| rest.split('.').next())
        .and_then(|first| first.parse().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "unparseable node version")
        })?;
    if major != 24 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("render helper needs Node 24, found {text}"),
        ));
    }
    Ok(text)
}

/// The helper directory and Node program from the environment.
pub fn helper_env() -> (Option<PathBuf>, String) {
    let dir = std::env::var(ENV_HELPER_DIR)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let node = std::env::var(ENV_NODE)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "node".to_owned());
    (dir, node)
}
