//! TOOL-45 Linux desktop over a recording host:
//! the page-browser stdin secrecy, the control
//! fence and token, exit-code meanings, the
//! stopped-browser slot retention, the IPv6
//! screen origin, and the prepare scripts'
//! hashes against the ones computed from the
//! TypeScript text.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};

use rakazo_adapters::computers::{
    ComputerRef, PageBrowserCommand, SandboxError, SandboxProvider, ScreenRequest, ScreenView,
};
use rakazo_adapters::sandbox::desktop_scripts::{
    DesktopEnv, INSTALL_LINUX_BROWSER, PREPARE_LINUX_DESKTOP, VERIFY_LINUX_DESKTOP,
};
use rakazo_adapters::sandbox::image_computer::ImageComputerSandbox;
use rakazo_adapters::sandbox::linux_desktop::{DesktopHost, DesktopRun, LinuxDesktop, SecretText};
use rakazo_adapters::sandbox::{ByteStream, RawEvent, RawStream};
use rakazo_adapters::types::{AbortSignal, AdapterContext, BoxFuture};

fn computer_ref() -> ComputerRef {
    ComputerRef {
        id: "computer-1".to_owned(),
        bot_id: "bot-1".to_owned(),
        kind: "docker".to_owned(),
        provider_ref: "computer-1".to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn context() -> AdapterContext {
    let mut context = AdapterContext::new("op-1", "space-1", "user-1");
    context.bot_id = Some("bot-1".to_owned());
    context.screen_lease_id = Some("lease-1".to_owned());
    context
}

fn env() -> DesktopEnv {
    DesktopEnv {
        home_dir: "/home/rakazo".to_owned(),
        workspace_dir: "/home/rakazo".to_owned(),
        browser_profiles_dir: "/home/rakazo/.browser-profiles".to_owned(),
        display_start: 20,
        preserve_primary_display: false,
        port_start: Some(6100),
        bind_host: "127.0.0.1".to_owned(),
    }
}

/// A host that records every command and stdin
/// payload and answers with scripted exits.
#[derive(Clone)]
struct FakeHost {
    runs: Arc<Mutex<Vec<String>>>,
    inputs: Arc<Mutex<Vec<(String, String)>>>,
    run_code: i32,
    run_stdout: String,
    input_code: i32,
    input_stdout: String,
    supports: bool,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            runs: Arc::new(Mutex::new(Vec::new())),
            inputs: Arc::new(Mutex::new(Vec::new())),
            run_code: 0,
            run_stdout: "RAKAZO_DESKTOP=0:view-token\n".to_owned(),
            input_code: 0,
            input_stdout: "{\"ok\":true}".to_owned(),
            supports: true,
        }
    }
}

#[async_trait::async_trait]
impl DesktopHost for FakeHost {
    async fn environment(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<DesktopEnv, SandboxError> {
        Ok(env())
    }

    async fn run(
        &self,
        _computer: &ComputerRef,
        command: &str,
        _context: &AdapterContext,
    ) -> Result<DesktopRun, SandboxError> {
        self.runs.lock().unwrap().push(command.to_owned());
        Ok(DesktopRun {
            code: self.run_code,
            stdout: self.run_stdout.clone(),
            stderr: String::new(),
        })
    }

    async fn run_with_input(
        &self,
        _computer: &ComputerRef,
        command: &str,
        input: &SecretText,
        _timeout_ms: u32,
        _context: &AdapterContext,
    ) -> Option<Result<DesktopRun, SandboxError>> {
        if !self.supports {
            return None;
        }
        self.inputs
            .lock()
            .unwrap()
            .push((command.to_owned(), input.expose().to_owned()));
        Some(Ok(DesktopRun {
            code: self.input_code,
            stdout: self.input_stdout.clone(),
            stderr: String::new(),
        }))
    }

    async fn screen_url(
        &self,
        _computer: &ComputerRef,
        port: i64,
        _context: &AdapterContext,
    ) -> Result<Option<String>, SandboxError> {
        Ok(Some(format!("http://127.0.0.1:{port}/embed.html")))
    }

    fn supports_input(&self) -> bool {
        self.supports
    }
}

#[tokio::test]
async fn page_browser_secret_travels_on_stdin_only() {
    let host = FakeHost::new();
    let desktops = LinuxDesktop::new(host.clone());
    let secret = SecretText::new("{\"text\":\"saved-password\"}\n".to_owned());
    assert_eq!(
        format!("{secret:?}"),
        "[secret]",
        "the debug form leaks nothing"
    );
    let request = PageBrowserCommand {
        action: "navigate".to_owned(),
        payload: json!({ "url": "https://example.test/" }),
    };
    let result = desktops
        .page_browser(&computer_ref(), &request, &context())
        .await
        .unwrap();
    assert_eq!(result.payload["ok"], true);
    let inputs = host.inputs.lock().unwrap();
    assert_eq!(inputs.len(), 1);
    let (command, input) = &inputs[0];
    assert!(
        input.contains("\"command\""),
        "stdin carries the JSON command: {input}"
    );
    assert!(
        command.contains("rakazo-page-browser navigate"),
        "{command}"
    );
    assert!(
        !command.contains("saved-password"),
        "the secret is in argv: {command}"
    );
    // And it is in no recorded run command either.
    for run in host.runs.lock().unwrap().iter() {
        assert!(!run.contains("saved-password"), "secret in a run command");
    }
}

#[tokio::test]
async fn control_command_carries_lease_and_token() {
    let host = FakeHost::new();
    let desktops = LinuxDesktop::new(host.clone());
    desktops
        .set_screen_control(&computer_ref(), true, &context(), Some("control-token"))
        .await
        .unwrap();
    let runs = host.runs.lock().unwrap();
    let command = runs.last().unwrap();
    assert!(
        command.contains("lease-1"),
        "the fence lease rides the command: {command}"
    );
    assert!(
        command.contains("control-token"),
        "the control token is written: {command}"
    );
}

#[tokio::test]
async fn fenced_out_screen_reads_by_direction() {
    // Interactive against a fenced-out screen (75):
    // the browser still runs.
    let mut host = FakeHost::new();
    host.run_code = 75;
    let desktops = LinuxDesktop::new(host);
    let error = desktops
        .set_screen_control(&computer_ref(), true, &context(), Some("tok"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::BrowserStillRunning),
        "{error:?}"
    );
    // Revoking with the browser still running (76):
    // the stopped-release error.
    let mut host = FakeHost::new();
    host.run_code = 76;
    let desktops = LinuxDesktop::new(host);
    let error = desktops
        .set_screen_control(&computer_ref(), false, &context(), Some("tok"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::BrowserStoppedRelease),
        "{error:?}"
    );
}

#[tokio::test]
async fn old_fence_is_screen_unavailable() {
    let mut host = FakeHost::new();
    host.run_code = 75;
    let desktops = LinuxDesktop::new(host);
    let error = desktops
        .connect_screen(
            &computer_ref(),
            &ScreenRequest {
                view: ScreenView::Stream,
                interactive: false,
                control_token: None,
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::ScreenUnavailable),
        "{error:?}"
    );
}

#[tokio::test]
async fn helper_exit_two_passes_its_reply_through() {
    let mut host = FakeHost::new();
    host.input_code = 2;
    host.input_stdout = "{\"ok\":false,\"error\":\"unknown command\"}".to_owned();
    let desktops = LinuxDesktop::new(host);
    let request = PageBrowserCommand {
        action: "purchase_check".to_owned(),
        payload: json!({}),
    };
    let result = desktops
        .page_browser(&computer_ref(), &request, &context())
        .await
        .unwrap();
    assert_eq!(result.payload["ok"], false);
    assert_eq!(result.payload["error"], "unknown command");
}

#[tokio::test]
async fn failed_stop_keeps_the_slot_for_retry() {
    // The browser did not stop (76) and no release marker:
    // a plain failure, so the caller retries the slot.
    let mut host = FakeHost::new();
    host.run_code = 76;
    host.run_stdout = String::new();
    let desktops = LinuxDesktop::new(host);
    let error = desktops
        .release_screen(&computer_ref(), &context())
        .await
        .unwrap_err();
    assert!(matches!(error, SandboxError::Other(_)), "{error:?}");
    // The browser stopped (marker) but teardown failed:
    // the stopped-release error.
    let mut host = FakeHost::new();
    host.run_code = 1;
    host.run_stdout = "RAKAZO_DESKTOP_RELEASED=0\n".to_owned();
    let desktops = LinuxDesktop::new(host);
    let error = desktops
        .release_screen(&computer_ref(), &context())
        .await
        .unwrap_err();
    assert!(
        matches!(error, SandboxError::BrowserStoppedRelease),
        "{error:?}"
    );
}

struct FakeImage;

#[allow(async_fn_in_trait)]
impl rakazo_adapters::sandbox::image_computer::ImageComputer for FakeImage {
    fn kind(&self) -> &str {
        "fake-image"
    }
    fn label(&self) -> &str {
        "Fake"
    }
    fn exec_raw<'a>(
        &'a self,
        _computer: &'a ComputerRef,
        _argv: Vec<String>,
        _stdin: Option<ByteStream>,
        _timeout: Duration,
        _pty: bool,
        _signal: &'a AbortSignal,
    ) -> BoxFuture<'a, Result<RawStream, SandboxError>> {
        Box::pin(async move {
            let events = vec![
                Ok(RawEvent::Stdout(bytes::Bytes::from_static(
                    b"RAKAZO_DESKTOP=0:view-token\n",
                ))),
                Ok(RawEvent::Exit(0)),
            ];
            Ok(Box::pin(futures_util::stream::iter(events)) as RawStream)
        })
    }
    fn screen_address<'a>(
        &'a self,
        _computer: &'a ComputerRef,
        _context: &'a AdapterContext,
    ) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move { Ok("::1".to_owned()) })
    }
}

#[tokio::test]
async fn ipv6_screen_address_is_bracketed() {
    let sandbox = ImageComputerSandbox::new(Arc::new(FakeImage));
    let session = sandbox
        .connect_screen(
            &computer_ref(),
            ScreenRequest {
                view: ScreenView::Stream,
                interactive: false,
                control_token: None,
            },
            &context(),
        )
        .await
        .unwrap();
    let url = session.url.expect("screen url");
    assert!(url.starts_with("http://[::1]:"), "{url}");
    assert!(url.contains("/embed.html?"), "{url}");
}

#[test]
fn prepare_scripts_match_the_typescript_hashes() {
    let hash = |text: &str| {
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    assert_eq!(
        hash(&PREPARE_LINUX_DESKTOP),
        "b24caec37118f293b6937dbe1b05445b8f2276d224654d00d06dc6addb236857"
    );
    assert_eq!(
        hash(&INSTALL_LINUX_BROWSER),
        "e3441ba87f8cf2ead83f5fbcf2de77d69cde1873459351abe084dd15c77ace06"
    );
    assert_eq!(
        hash(&VERIFY_LINUX_DESKTOP),
        "eaddc481c6239f3a9d7d9be99a24bfb799663d5aab8c581776e6d49343d7a982"
    );
}
