//! Installing the page-browser helper on a hosted machine and
//! handing it a page request (TS `browser/page-browser-install.ts`).
//! The helper's files ship in the computer image's source tree;
//! this module vendors the release's copies under `page_files/`
//! because the Rust tree has no `infra/` directory to read at
//! runtime. The installer carries both files gzipped as one
//! archive, so they change together, and records their hash
//! where the image keeps it.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use std::io::Write;

use std::time::Duration;

use crate::computers::{ComputerRef, SandboxError};
use crate::types::AdapterContext;

use super::remote_core::{RemoteCore, check_aborted, is_sandbox_gone_error, random_uuid};
use super::remote_desktop::RunOptions;
use super::workspace_shell::shell_quote;

const PAGE_WRAPPER: &str = include_str!("page_files/rakazo-page-browser");
const PAGE_SECRETS: &str = include_str!("page_files/page_secrets.py");
const AGENT_BROWSER_SCRIPT: &str = include_str!("page_files/install-agent-browser.sh");

const AS_ROOT: &str = "if [ \"$(id -u)\" -eq 0 ]; then root=\"\"; else root=\"sudo -n\"; fi";

/// Installs the pinned agent-browser into /usr/local/bin with
/// the computer image's own script. It changes only when the
/// pinned version does, so a provider's saved base image can
/// carry it.
pub fn install_agent_browser_command() -> String {
    [
        "set -eu".to_owned(),
        AS_ROOT.to_owned(),
        format!(
            "$root sh -c {} sh /usr/local/bin >/dev/null",
            shell_quote(AGENT_BROWSER_SCRIPT)
        ),
    ]
    .join("\n")
}

/// Writes the page-browser wrapper and its secrets helper where
/// the computer image keeps them, from this release's copy,
/// unless they already match it. Small enough to run on every
/// boot, so a hosted computer always runs the helper its API
/// was released with.
pub fn install_page_browser_files_command() -> String {
    let mut hasher = Sha256::new();
    hasher.update(PAGE_WRAPPER.as_bytes());
    hasher.update(b"\0");
    hasher.update(PAGE_SECRETS.as_bytes());
    let version: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // One archive, so both files change together.
    let json = format!(
        "{{\"rakazo-page-browser\":{},\"page_secrets.py\":{}}}",
        serde_json::to_string(PAGE_WRAPPER).expect("a string always serializes"),
        serde_json::to_string(PAGE_SECRETS).expect("a string always serializes"),
    );
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(9));
    encoder
        .write_all(json.as_bytes())
        .expect("writing to memory cannot fail");
    let archive = STANDARD.encode(encoder.finish().expect("finishing gzip cannot fail"));
    let unpack = [
        "import gzip, json, os, sys",
        "files = json.loads(gzip.decompress(sys.stdin.buffer.read()))",
        "os.makedirs('/usr/local/lib/rakazo', exist_ok=True)",
        "for name, mode, target in (('page_secrets.py', 0o644, '/usr/local/lib/rakazo/page_secrets.py'),",
        "                           ('rakazo-page-browser', 0o755, '/usr/local/bin/rakazo-page-browser')):",
        "    with open(target + '.new', 'w', encoding='utf-8') as file:",
        "        file.write(files[name])",
        "    os.chmod(target + '.new', mode)",
        "    os.replace(target + '.new', target)",
        &format!(
            "open('/usr/local/lib/rakazo/page-browser.version', 'w').write({})",
            serde_json::to_string(&version).expect("a string always serializes")
        ),
    ]
    .join("\n");
    [
        "set -eu".to_owned(),
        format!(
            "if [ \"$(cat /usr/local/lib/rakazo/page-browser.version 2>/dev/null)\" = {version} ]; then exit 0; fi"
        ),
        AS_ROOT.to_owned(),
        format!(
            "printf '%s' {} | base64 -d | $root python3 -I -c {}",
            shell_quote(&archive),
            shell_quote(&unpack)
        ),
    ]
    .join("\n")
}

/// Everything a hosted Linux computer needs for the page tools;
/// idempotent and cheap once done.
pub fn install_page_browser_command() -> String {
    [
        install_agent_browser_command(),
        install_page_browser_files_command(),
    ]
    .iter()
    .map(|script| format!("( {script}\n)"))
    .collect::<Vec<_>>()
    .join(" && ")
}

/// A page request's stdin on a hosted computer. It can carry
/// saved logins and cards, so it waits in a folder only the
/// computer user can read, and the command removes it before
/// the helper starts.
pub struct PrivatePageInput {
    /// The request file inside the private folder.
    pub file: String,
    /// Creates the folder, mode 700.
    pub create: String,
    /// Removes the file and the folder again.
    pub cleanup: String,
    directory: String,
}

impl PrivatePageInput {
    /// Runs `command` with the request file on its stdin; the
    /// file and folder are gone before the command starts.
    pub fn run(&self, command: &str) -> String {
        format!(
            "bash -c {}",
            shell_quote(&format!(
                "exec 0< {} || exit 1; rm -f -- {} && rmdir -- {} || exit 1; {command}",
                shell_quote(&self.file),
                shell_quote(&self.file),
                shell_quote(&self.directory),
            ))
        )
    }
}

/// A fresh private input folder for one page request.
pub fn private_page_input() -> PrivatePageInput {
    let directory = format!("/tmp/rakazo-page-input-{}", random_uuid());
    let file = format!("{directory}/request");
    PrivatePageInput {
        create: format!("mkdir -m 700 -- {}", shell_quote(&directory)),
        cleanup: format!(
            "rm -f -- {} && {{ rmdir -- {} 2>/dev/null || test ! -e {}; }}",
            shell_quote(&file),
            shell_quote(&directory),
            shell_quote(&directory),
        ),
        file,
        directory,
    }
}

/// The page tools are optional, so a stalled download gives up
/// as Boat's and Daytona's do.
const PAGE_BROWSER_INSTALL_MS: u64 = 120_000;
/// What a page request hears when its command could not finish
/// (TS `PAGE_BROWSER_INTERRUPTED`).
const PAGE_BROWSER_INTERRUPTED: &str = "Page browser unavailable or interrupted";

/// Without the page tools, bots keep the desktop tools, which
/// still work: every failure here only logs, except an unsafe
/// stop, a gone machine, or the caller's own cancellation. The
/// installer runs from a file (it carries more than one command
/// may hold) under a 120 s deadline, and the file is removed
/// afterward unless the machine was left unsafe.
pub(crate) async fn install_page_browser(
    core: &RemoteCore,
    computer: &ComputerRef,
    context: &AdapterContext,
) -> Result<(), SandboxError> {
    let script = format!("/tmp/rakazo-page-browser-{}.sh", random_uuid());
    let mut installed = false;
    let mut stage = "transfer";
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    let mut failure: Option<SandboxError> = None;
    let work = async {
        core.use_desktop(computer, |desktop| {
            let script = script.clone();
            let bytes = install_page_browser_command().into_bytes();
            let signal = context.signal.clone();
            async move { desktop.write(vec![(script, bytes)], Some(&signal)).await }
        })
        .await?;
        stage = "install";
        check_aborted(context)?;
        let result = core
            .run_setup_command(
                computer,
                &format!(
                    "status=0; bash {} || status=$?; rm -f -- {}; exit \"$status\"",
                    shell_quote(&script),
                    shell_quote(&script)
                ),
                Some(context.signal.clone()),
                PAGE_BROWSER_INSTALL_MS,
            )
            .await?;
        exit_code = Some(result.exit_code);
        installed = result.exit_code == 0;
        Ok::<(), SandboxError>(())
    };
    match tokio::time::timeout(Duration::from_millis(PAGE_BROWSER_INSTALL_MS), work).await {
        Err(_) => timed_out = true,
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            if matches!(error, SandboxError::UnsafeStop(_))
                || context.signal.is_aborted()
                || is_sandbox_gone_error(&error)
            {
                failure = Some(error);
            }
        }
    }
    let unsafe_stop = matches!(failure, Some(SandboxError::UnsafeStop(_)));
    if !unsafe_stop {
        let cleanup = core
            .run_setup_command(
                computer,
                &format!("rm -f -- {}", shell_quote(&script)),
                None,
                10_000,
            )
            .await;
        if let Err(error) = cleanup
            && (is_sandbox_gone_error(&error) || matches!(error, SandboxError::UnsafeStop(_)))
        {
            return Err(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    check_aborted(context)?;
    if !installed {
        tracing::warn!(
            provider = %core.config.id,
            outcome = "install_failed",
            stage,
            exit_code = ?exit_code,
            timed_out,
            "sandbox.page_browser"
        );
    }
    Ok(())
}

/// Hands a page request to a command on its stdin, through a
/// private file (TS `runWithPrivateInput`). The request file is
/// removed in every case that is safe to touch the machine; a
/// cleanup that cannot finish only logs.
pub(crate) async fn run_with_private_input(
    core: &RemoteCore,
    computer: &ComputerRef,
    command: &str,
    input: &str,
    timeout_ms: u64,
    context: &AdapterContext,
) -> Result<(i32, String), SandboxError> {
    check_aborted(context)?;
    let page = private_page_input();
    let created = core
        .run(
            computer,
            &page.create,
            &RunOptions {
                timeout_ms: Some(10_000),
                ..Default::default()
            },
        )
        .await?;
    if created.exit_code != 0 {
        return Err(SandboxError::Other(
            "Could not prepare browser input".to_owned(),
        ));
    }
    let mut unsafe_stop = false;
    let outcome = page_input_body(
        core,
        computer,
        &page,
        command,
        input,
        timeout_ms,
        context,
        &mut unsafe_stop,
    )
    .await;
    let mut cleaned = false;
    if !unsafe_stop {
        for _ in 0..2 {
            let attempt = core
                .run(
                    computer,
                    &page.cleanup,
                    &RunOptions {
                        timeout_ms: Some(10_000),
                        ..Default::default()
                    },
                )
                .await;
            match attempt {
                Ok(result) if result.exit_code == 0 => {
                    cleaned = true;
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    if is_sandbox_gone_error(&error) || matches!(error, SandboxError::UnsafeStop(_))
                    {
                        return Err(error);
                    }
                }
            }
        }
    }
    if !cleaned {
        tracing::warn!(
            provider = %core.config.id,
            outcome = "input_cleanup_failed",
            "sandbox.page_browser"
        );
    }
    outcome
}

/// The transfer and the action itself, apart from the caller so
/// its cleanup always follows whatever happens here.
#[allow(clippy::too_many_arguments)]
async fn page_input_body(
    core: &RemoteCore,
    computer: &ComputerRef,
    page: &super::remote_page::PrivatePageInput,
    command: &str,
    input: &str,
    timeout_ms: u64,
    context: &AdapterContext,
    unsafe_stop: &mut bool,
) -> Result<(i32, String), SandboxError> {
    check_aborted(context)?;
    let write = core
        .use_desktop(computer, |desktop| {
            let file = page.file.clone();
            let bytes = input.as_bytes().to_vec();
            let signal = context.signal.clone();
            async move { desktop.write(vec![(file, bytes)], Some(&signal)).await }
        })
        .await;
    if let Err(error) = write {
        *unsafe_stop = matches!(error, SandboxError::UnsafeStop(_));
        if *unsafe_stop || is_sandbox_gone_error(&error) {
            return Err(error);
        }
        return Err(SandboxError::Other(
            "Could not transfer browser input".to_owned(),
        ));
    }
    check_aborted(context)?;
    // Not cancelled midway: an action already sent finishes,
    // then the abort is reported below.
    let result = core
        .run(
            computer,
            &page.run(command),
            &RunOptions {
                signal: Some(context.signal.clone()),
                timeout_ms: Some(timeout_ms),
                ..Default::default()
            },
        )
        .await;
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            *unsafe_stop = matches!(error, SandboxError::UnsafeStop(_));
            if *unsafe_stop || is_sandbox_gone_error(&error) {
                return Err(error);
            }
            check_aborted(context)?;
            // The bot gets the page tools' own failure, never
            // the provider's error text.
            return Err(SandboxError::Other(PAGE_BROWSER_INTERRUPTED.to_owned()));
        }
    };
    check_aborted(context)?;
    Ok((result.exit_code, result.stdout))
}
