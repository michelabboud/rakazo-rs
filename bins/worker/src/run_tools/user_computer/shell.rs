//! `user_computer_shell` (ACC-24): run a command on
//! the person's paired computer and shape its output
//! (X1–X4, C1–C4). TS source:
//! `run-tools-user-computer.ts` (handler),
//! `shell-command-stream.ts` (observe),
//! `sandbox-command.ts` (bounded output), and
//! `agent-environment.ts` (stream redaction). The
//! still-running completion registers with the call
//! observer (C5's delivery into later turns is
//! TOOL-10/17 wiring; the observer seam is here).

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt};
use serde_json::{Value, json};

use rakazo_adapters::agent_runtime::ShellCompletion;
use rakazo_adapters::paired_computer::protocol::{BaseFields, Command, HostComputerRequest};
use rakazo_adapters::paired_computer::ClientError;
use rakazo_core::computers::host_screen::USER_COMPUTER_SHELL_TOOL;
use rakazo_core::secret_values::redact_secrets;

use super::super::context::{RunToolContext, ToolDeps};
use super::super::registry::{ToolRegistrar, ToolSpec};
use super::super::reply::{ToolCall, ToolError, ToolReply};
use super::{offer_shell, prepare_owner_device, target_device};

const DESCRIPTION: &str = "Run a command on the user's own computer. Use only when the task needs their local files, credentials, or network. cwd defaults to their home folder and must stay inside it.";

/// Output kept per stream end (C1): 256K units total.
const SHELL_OUTPUT_HALF_CHARS: usize = (256 * 1024) / 4;
/// Idle window for a sign-in prompt (C3).
const SHELL_STREAM_IDLE_MS: u64 = 1_000;
/// Quiet window for other output (C3).
const SHELL_STREAM_QUIET_MS: u64 = 10_000;
/// Recent output scanned for a sign-in prompt.
const SIGN_IN_PROMPT_SCAN_CHARS: usize = 4_000;
/// The omission marker between kept windows (C1).
const COMMAND_OUTPUT_OMITTED: &str = "\n[... output omitted ...]\n";
/// Appended while a command is still running.
const SHELL_STILL_RUNNING_NOTICE: &str =
    "Still running. Tell the user any one-time code or sign-in URL in the output.";
const DEFAULT_TIMEOUT_MS: i64 = 5 * 60_000;
const MAX_TIMEOUT_MS: i64 = 60 * 60_000;

fn to_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn from_units(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

fn first_chars(units: &[u16], length: usize) -> Vec<u16> {
    let end = length.min(units.len());
    if end == 0 {
        return Vec::new();
    }
    let code = units[end - 1];
    let cut = if (0xd800..=0xdbff).contains(&code) && end < units.len() {
        end - 1
    } else {
        end
    };
    units[..cut].to_vec()
}

fn last_chars(units: &[u16], length: usize) -> Vec<u16> {
    let start = units.len().saturating_sub(length);
    if start >= units.len() {
        return Vec::new();
    }
    let code = units[start];
    let cut = if (0xdc00..=0xdfff).contains(&code) && start > 0 {
        start + 1
    } else {
        start
    };
    if cut >= units.len() {
        Vec::new()
    } else {
        units[cut..].to_vec()
    }
}

/// The bounded head+tail window over one stream,
/// in UTF-16 units (C1; cuts never split a pair).
#[derive(Clone, Debug)]
pub struct BoundedOutput {
    head: Vec<u16>,
    tail: Vec<u16>,
    half: usize,
}

impl BoundedOutput {
    pub fn new(half: usize) -> Self {
        Self { head: Vec::new(), tail: Vec::new(), half }
    }

    pub fn append(&mut self, text: &str) {
        let units = to_units(text);
        if units.is_empty() {
            return;
        }
        if self.head.is_empty() && self.tail.len() + units.len() > 2 * self.half {
            let mut seed = self.tail.clone();
            seed.extend_from_slice(&units[..(self.half + 1).min(units.len())]);
            self.head = first_chars(&seed, self.half);
        }
        if units.len() >= 2 * self.half && !self.head.is_empty() {
            self.tail = last_chars(&units, self.half);
        } else {
            self.tail.extend_from_slice(&units);
            if self.tail.len() > 2 * self.half {
                self.tail = last_chars(&self.tail, self.half);
            }
        }
    }

    /// `(head, tail)` windows; head is `None` until cut.
    pub fn windows(&self) -> (Option<Vec<u16>>, Vec<u16>) {
        if self.head.is_empty() {
            (None, self.tail.clone())
        } else {
            (Some(self.head.clone()), last_chars(&self.tail, self.half))
        }
    }

    pub fn recent(&self, length: usize) -> String {
        let start = self.tail.len().saturating_sub(length);
        from_units(&self.tail[start.min(self.tail.len())..])
    }
}

fn secret_units(secret: &str) -> Vec<u16> {
    to_units(secret)
}

/// All (overlapping) occurrences of `needle` in `haystack`.
fn find_all(haystack: &[u16], needle: &[u16]) -> Vec<(usize, usize)> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    (0..=haystack.len() - needle.len())
        .filter(|start| &haystack[*start..*start + needle.len()] == needle)
        .map(|start| (start, start + needle.len()))
        .collect()
}

/// Move a window's cuts past any secret they intersect.
fn secret_safe_window(
    text: &[u16],
    mut start: usize,
    mut end: usize,
    secrets: &[String],
) -> (usize, usize) {
    if start == 0 && end == text.len() {
        return (start, end);
    }
    loop {
        let mut moved = false;
        for secret in secrets {
            for (match_start, match_end) in find_all(text, &secret_units(secret)) {
                if match_start < start && start < match_end {
                    start = match_end;
                    moved = true;
                }
                if match_start < end && end < match_end {
                    end = match_start;
                    moved = true;
                }
            }
        }
        if !moved {
            return (start, end);
        }
    }
}

/// TS `redactSpanningSecret`: a secret split across
/// the stdout/stderr boundary is removed as one.
fn redact_spanning_secret(
    stdout: &mut Vec<u16>,
    stderr: &mut Vec<u16>,
    secret: &[u16],
) {
    if secret.len() < 2 || stdout.is_empty() || stderr.is_empty() {
        return;
    }
    let head_len = (secret.len() - 1).min(stdout.len());
    let tail_len = (secret.len() - 1).min(stderr.len());
    let mut boundary = stdout[stdout.len() - head_len..].to_vec();
    boundary.extend_from_slice(&stderr[..tail_len]);
    let Some(index) = find_all(&boundary, secret).first().map(|(at, _)| *at) else {
        return;
    };
    let start = stdout.len() - head_len + index;
    let end = start + secret.len();
    if start >= stdout.len() || end <= stdout.len() {
        return;
    }
    let keep = start;
    let rest: Vec<u16> = stderr[end - stdout.len()..].to_vec();
    stdout.truncate(keep);
    stdout.extend(to_units("[redacted]"));
    *stderr = rest;
}

/// Longest suffix of `text` that is a proper prefix
/// of `secret`, in UTF-16 units.
fn secret_prefix_suffix_length(text: &[u16], secret: &[u16]) -> usize {
    let max = (secret.len() - 1).min(text.len());
    let region_start = text.len() - max;
    for index in region_start..text.len() {
        if text[index] != secret[0] {
            continue;
        }
        let size = text.len() - index;
        if text[index..] == secret[..size] {
            return size;
        }
    }
    0
}

/// How far `text` continues `secret` from `offset`.
fn secret_continuation_length(text: &[u16], secret: &[u16], offset: usize) -> usize {
    let limit = (secret.len() - offset).min(text.len());
    let mut size = 0;
    while size < limit && text[size] == secret[offset + size] {
        size += 1;
    }
    size
}

fn splits_surrogate_pair(text: &[u16], index: usize) -> bool {
    if index == 0 || index >= text.len() {
        return false;
    }
    (0xd800..=0xdbff).contains(&text[index - 1]) && (0xdc00..=0xdfff).contains(&text[index])
}

fn publish_withheld(text: &[u16], hold_start: usize, hold_end: usize) -> Vec<u16> {
    if hold_start == 0 && hold_end == 0 {
        return text.to_vec();
    }
    let mut start = hold_start;
    let mut end = if hold_end > 0 {
        text.len().saturating_sub(hold_end)
    } else {
        text.len()
    };
    if splits_surrogate_pair(text, start) {
        start += 1;
    }
    if splits_surrogate_pair(text, end) {
        end = end.saturating_sub(1);
    }
    if end <= start {
        Vec::new()
    } else {
        text[start..end].to_vec()
    }
}

/// Withhold secret prefixes still arriving (C2's
/// live-view rule), across the joined streams.
fn withhold_secret_prefix(
    stdout: &mut Vec<u16>,
    stderr: &mut Vec<u16>,
    secrets: &[Vec<u16>],
) {
    let mut stdout_hold = 0usize;
    let mut stderr_hold_end = 0usize;
    let mut stderr_hold_start = 0usize;
    for secret in secrets {
        if secret.len() < 2 {
            continue;
        }
        let stdout_prefix = secret_prefix_suffix_length(stdout, secret);
        stdout_hold = stdout_hold.max(stdout_prefix);
        stderr_hold_end = stderr_hold_end.max(secret_prefix_suffix_length(stderr, secret));
        if stdout_prefix > 0 {
            stderr_hold_start =
                stderr_hold_start.max(secret_continuation_length(stderr, secret, stdout_prefix));
        }
    }
    *stdout = publish_withheld(stdout, 0, stdout_hold);
    *stderr = publish_withheld(stderr, stderr_hold_start, stderr_hold_end);
}

/// TS `redactShellStreams`: per-stream redaction,
/// spanning-secret passes, then prefix withholding.
fn redact_shell_streams(
    stdout: &str,
    stderr: &str,
    secrets: &[String],
    withhold_partial: bool,
) -> (String, String) {
    let values: Vec<&String> = secrets.iter().filter(|s| !s.is_empty()).collect();
    let owned: Vec<String> = values.iter().map(|s| (*s).clone()).collect();
    let mut out = to_units(&redact_secrets(stdout, &owned));
    let mut err = to_units(&redact_secrets(stderr, &owned));
    for _ in 0..owned.len() {
        let before_out = out.clone();
        let before_err = err.clone();
        for secret in &owned {
            redact_spanning_secret(&mut out, &mut err, &secret_units(secret));
        }
        if out == before_out && err == before_err {
            break;
        }
    }
    if withhold_partial {
        let units: Vec<Vec<u16>> = owned.iter().map(|s| secret_units(s)).collect();
        withhold_secret_prefix(&mut out, &mut err, &units);
    }
    (from_units(&out), from_units(&err))
}

fn slice_units(units: &[u16], start: usize, end: usize) -> Vec<u16> {
    let start = start.min(units.len());
    let end = end.clamp(start, units.len());
    units[start..end].to_vec()
}

/// TS `redactCommandWindows`: redact each kept window
/// with secret-safe cuts (C2).
fn redact_command_windows(
    stdout: &BoundedOutput,
    stderr: &BoundedOutput,
    secrets: &[String],
    withhold_partial: bool,
) -> (String, String) {
    let (out_head, out_tail) = stdout.windows();
    let (err_head, err_tail) = stderr.windows();
    if out_head.is_none() && err_head.is_none() {
        return redact_shell_streams(
            &from_units(&out_tail),
            &from_units(&err_tail),
            secrets,
            withhold_partial,
        );
    }
    let margin = secrets
        .iter()
        .map(|secret| secret.encode_utf16().count().saturating_sub(1))
        .max()
        .unwrap_or(0);
    if margin >= SHELL_OUTPUT_HALF_CHARS {
        return (
            if out_tail.is_empty() { String::new() } else { COMMAND_OUTPUT_OMITTED.to_owned() },
            if err_tail.is_empty() { String::new() } else { COMMAND_OUTPUT_OMITTED.to_owned() },
        );
    }
    // Join the tails as TS does: stderr's head window
    // follows stdout's tail in the joined text.
    let mut joined = out_tail.clone();
    joined.extend_from_slice(err_head.as_deref().unwrap_or(&err_tail));
    let start = if out_head.is_none() { 0 } else { margin };
    let end = joined.len() - if err_head.is_none() { 0 } else { margin };
    let (safe_start, safe_end) = secret_safe_window(&joined, start, end, secrets);
    let joined_stdout = slice_units(&out_tail, safe_start, safe_end);
    let stderr_from = out_tail.len().max(safe_start);
    let joined_stderr = slice_units(&joined, stderr_from, safe_end);
    let (joined_stdout, joined_stderr) = redact_shell_streams(
        &from_units(&joined_stdout),
        &from_units(&joined_stderr),
        secrets,
        withhold_partial,
    );
    let clip = |text: &[u16], from: usize, to: usize| -> String {
        let (s, e) = secret_safe_window(text, from, to, secrets);
        from_units(&slice_units(text, s, e))
    };
    let stdout_text = match &out_head {
        None => joined_stdout,
        Some(head) => {
            let clipped = clip(head, 0, head.len() - margin);
            format!(
                "{}{COMMAND_OUTPUT_OMITTED}{}",
                redact_secrets(&clipped, secrets),
                joined_stdout
            )
        }
    };
    let stderr_text = match &err_head {
        None => joined_stderr,
        Some(_) => {
            let tail_clipped = clip(&err_tail, margin, err_tail.len());
            let (_, tail_redacted) =
                redact_shell_streams("", &tail_clipped, secrets, withhold_partial);
            format!("{joined_stderr}{COMMAND_OUTPUT_OMITTED}{tail_redacted}")
        }
    };
    (stdout_text, stderr_text)
}

/// The sign-in link test: `http(s)://` plus a
/// non-space character (S).
fn has_sign_in_link(text: &str) -> bool {
    for scheme in ["https://", "http://"] {
        let mut from = 0;
        while let Some(at) = text[from..].find(scheme) {
            let after = from + at + scheme.len();
            if text[after..].chars().next().is_some_and(|c| !c.is_whitespace()) {
                return true;
            }
            from = after;
        }
    }
    false
}

/// The one-time-code test (S's `ONE_TIME_CODE`).
fn has_one_time_code(text: &str) -> bool {
    let bytes: Vec<char> = text.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let upper_token = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let head: String = bytes[i..i + 4].iter().collect();
        if head != "Code" && head != "code" {
            i += 1;
            continue;
        }
        let boundary_before = i == 0 || !word(bytes[i - 1]);
        let mut j = i + 4;
        if !boundary_before || j >= bytes.len() || word(bytes[j]) {
            i += 1;
            continue;
        }
        while j < bytes.len() && matches!(bytes[j], ' ' | '\t' | '\n' | '\r' | ':' | '"' | '\'' | '`') {
            j += 1;
        }
        // Optional "is" plus white space.
        if j + 2 < bytes.len()
            && bytes[j] == 'i'
            && bytes[j + 1] == 's'
            && bytes[j + 2].is_whitespace()
        {
            j += 2;
            while j < bytes.len() && bytes[j].is_whitespace() {
                j += 1;
            }
        }
        // Token: [A-Z0-9]{4,}(-[A-Z0-9]{4,})* with a
        // following word boundary.
        let token_start = j;
        let mut groups = 0usize;
        let mut token_end = j;
        let mut dashed = false;
        loop {
            let group_start = j;
            while j < bytes.len() && upper_token(bytes[j]) {
                j += 1;
            }
            if j - group_start < 4 {
                break;
            }
            groups += 1;
            token_end = j;
            if j < bytes.len() && bytes[j] == '-' {
                let mut k = j + 1;
                while k < bytes.len() && upper_token(bytes[k]) {
                    k += 1;
                }
                if k - (j + 1) >= 4 {
                    dashed = true;
                    j += 1;
                    continue;
                }
            }
            break;
        }
        if groups > 0 && (j >= bytes.len() || !word(bytes[j])) {
            let token: String = bytes[token_start..token_end].iter().collect();
            if dashed {
                return true;
            }
            let has_letter = token.chars().any(|c| c.is_ascii_uppercase());
            let has_digit = token.chars().any(|c| c.is_ascii_digit());
            if token.len() >= 6 && has_letter && has_digit {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn shows_sign_in_prompt(stdout_recent: &str, stderr_recent: &str) -> bool {
    (has_sign_in_link(stdout_recent) || has_sign_in_link(stderr_recent))
        && (has_one_time_code(stdout_recent) || has_one_time_code(stderr_recent))
}

enum ProcessFrame {
    Stdout(String),
    Stderr(String),
    Exit(i64),
}

fn decode_frame(value: &Value) -> Option<ProcessFrame> {
    match value.get("type")?.as_str()? {
        "stdout" => Some(ProcessFrame::Stdout(value.get("data")?.as_str()?.to_owned())),
        "stderr" => Some(ProcessFrame::Stderr(value.get("data")?.as_str()?.to_owned())),
        "exit" => Some(ProcessFrame::Exit(value.get("code")?.as_i64()?)),
        _ => None,
    }
}

/// The observed outcome: finished, or still running
/// with a completion to register (C3).
pub enum Observed {
    Finished { stdout: String, stderr: String, code: i64 },
    Running {
        stdout: String,
        stderr: String,
        completion: Pin<Box<dyn futures::Future<Output = ShellCompletion> + Send>>,
    },
}

async fn finish_stream<S>(
    mut stream: S,
    mut stdout: BoundedOutput,
    mut stderr: BoundedOutput,
    secrets: Vec<String>,
) -> ShellCompletion
where
    S: Stream<Item = Result<Value, ClientError>> + Send + Unpin,
{
    let mut code: Option<i64> = None;
    loop {
        match stream.next().await {
            None => break,
            Some(Err(error)) => {
                let (out, err) = redact_command_windows(&stdout, &stderr, &secrets, false);
                let message = redact_secrets(&error.to_string(), &secrets);
                return ShellCompletion {
                    stdout: out,
                    stderr: if err.is_empty() { message } else { err },
                    code: 1,
                };
            }
            Some(Ok(value)) => match decode_frame(&value) {
                Some(ProcessFrame::Stdout(data)) => stdout.append(&data),
                Some(ProcessFrame::Stderr(data)) => stderr.append(&data),
                Some(ProcessFrame::Exit(exit)) => {
                    code = Some(exit);
                    break;
                }
                None => continue,
            },
        }
    }
    let (out, err) = redact_command_windows(&stdout, &stderr, &secrets, false);
    ShellCompletion { stdout: out, stderr: err, code: code.unwrap_or(0) as i32 }
}

/// Read a command's event stream (S `observeShellCommand`):
/// quiet output returns still-running with a completion.
pub async fn observe<S>(
    mut stream: S,
    secrets: Vec<String>,
) -> Result<Observed, String>
where
    S: Stream<Item = Result<Value, ClientError>> + Send + Unpin + 'static,
{
    let mut stdout = BoundedOutput::new(SHELL_OUTPUT_HALF_CHARS);
    let mut stderr = BoundedOutput::new(SHELL_OUTPUT_HALF_CHARS);
    let mut code: Option<i64> = None;
    let mut printed = false;
    let mut sign_in = false;
    loop {
        let next = if printed {
            let wait = Duration::from_millis(if sign_in {
                SHELL_STREAM_IDLE_MS
            } else {
                SHELL_STREAM_QUIET_MS
            });
            match tokio::time::timeout(wait, stream.next()).await {
                Ok(next) => next,
                Err(_) => {
                    let (out, err) =
                        redact_command_windows(&stdout, &stderr, &secrets, true);
                    let completion_secrets = secrets.clone();
                    let completion = tokio::spawn(async move {
                        finish_stream(stream, stdout, stderr, completion_secrets).await
                    });
                    let future: Pin<Box<dyn futures::Future<Output = ShellCompletion> + Send>> =
                        Box::pin(async move {
                            completion.await.unwrap_or(ShellCompletion {
                                stdout: String::new(),
                                stderr: "command failed".to_owned(),
                                code: 1,
                            })
                        });
                    return Ok(Observed::Running { stdout: out, stderr: err, completion: future });
                }
            }
        } else {
            stream.next().await
        };
        match next {
            None => break,
            Some(Err(error)) => {
                return Err(redact_secrets(&error.to_string(), &secrets));
            }
            Some(Ok(value)) => match decode_frame(&value) {
                Some(ProcessFrame::Stdout(data)) => stdout.append(&data),
                Some(ProcessFrame::Stderr(data)) => stderr.append(&data),
                Some(ProcessFrame::Exit(exit)) => {
                    code = Some(exit);
                    break;
                }
                None => continue,
            },
        }
        let recent_out = stdout.recent(SIGN_IN_PROMPT_SCAN_CHARS);
        let recent_err = stderr.recent(SIGN_IN_PROMPT_SCAN_CHARS);
        printed = !recent_out.is_empty() || !recent_err.is_empty();
        sign_in = shows_sign_in_prompt(&recent_out, &recent_err);
    }
    let (out, err) = redact_command_windows(&stdout, &stderr, &secrets, false);
    Ok(Observed::Finished { stdout: out, stderr: err, code: code.unwrap_or(0) })
}

/// `sandboxCommandTimeoutMs` over the injected env.
fn sandbox_command_timeout_ms(ctx: &RunToolContext) -> i64 {
    let configured = (ctx.deps.env)("SANDBOX_COMMAND_TIMEOUT_MS")
        .and_then(|value| value.trim().parse::<f64>().ok());
    match configured {
        Some(value) if value.is_finite() && value > MAX_TIMEOUT_MS as f64 => MAX_TIMEOUT_MS,
        Some(value) if value.fract() == 0.0 && value >= 1.0 && value <= MAX_TIMEOUT_MS as f64 => {
            value as i64
        }
        _ => DEFAULT_TIMEOUT_MS,
    }
}

/// `nativeShellCommandArgv`.
fn native_shell_argv(command: &str, platform: &str, shell: &str) -> Vec<String> {
    if platform == "win32" {
        vec![
            shell.to_owned(),
            "-NoLogo".to_owned(),
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            command.to_owned(),
        ]
    } else {
        vec![shell.to_owned(), "-lc".to_owned(), command.to_owned()]
    }
}

fn normalize_path(path: &str, win: bool) -> String {
    let sep = if win { '\\' } else { '/' };
    let (prefix, rest) = if win && path.len() >= 2 && path.as_bytes()[1] == b':' {
        (format!("{}\\", &path[..2]), &path[2..])
    } else if win && path.starts_with("\\\\") {
        // UNC: keep \\server\share as the prefix.
        let trimmed = path.trim_start_matches('\\');
        match trimmed.find('\\') {
            Some(at) => {
                let after_server = &trimmed[at + 1..];
                match after_server.find('\\') {
                    Some(end) => {
                        (format!("\\\\{}\\", &trimmed[..at + 1 + end]), &after_server[end + 1..])
                    }
                    None => (format!("\\\\{trimmed}\\"), ""),
                }
            }
            None => (format!("\\\\{trimmed}\\"), ""),
        }
    } else if path.starts_with(sep) {
        (sep.to_string(), &path[1..])
    } else {
        (String::new(), path)
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split(sep) {
        match part {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(last) if *last != "..") {
                    parts.pop();
                } else if prefix.is_empty() {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join(&sep.to_string());
    if prefix.is_empty() {
        if joined.is_empty() { ".".to_owned() } else { joined }
    } else if joined.is_empty() {
        prefix
    } else {
        format!("{prefix}{joined}")
    }
}

fn is_absolute(path: &str, win: bool) -> bool {
    if win {
        path.len() >= 2 && path.as_bytes()[1] == b':'
            || path.starts_with('\\')
            || path.starts_with('/')
    } else {
        path.starts_with('/')
    }
}

/// `userComputerCwd`: the requested directory inside
/// the user's home, or the home itself.
fn user_computer_cwd(platform: &str, home: &str, cwd: &Value) -> Result<String, String> {
    let win = platform == "win32";
    let sep = if win { '\\' } else { '/' };
    let requested = cwd.as_str().unwrap_or("").trim();
    if requested.is_empty() || requested == "~" {
        return Ok(home.to_owned());
    }
    let expanded = if requested.len() > 1
        && requested.starts_with('~')
        && matches!(requested.as_bytes()[1], b'\\' | b'/')
    {
        let rest = &requested[2..];
        if is_absolute(home, win) {
            format!("{}{}{}", home.trim_end_matches(sep), sep, rest)
        } else {
            rest.to_owned()
        }
    } else {
        requested.to_owned()
    };
    let resolved = if is_absolute(&expanded, win) {
        normalize_path(&expanded, win)
    } else {
        normalize_path(&format!("{}{}{}", home.trim_end_matches(sep), sep, expanded), win)
    };
    // Escape check on segments (case-insensitive on win32 drives).
    let home_norm = normalize_path(home, win);
    let rel_ok = {
        let (h, r) = if win {
            (home_norm.to_lowercase(), resolved.to_lowercase())
        } else {
            (home_norm.clone(), resolved.clone())
        };
        let home_parts: Vec<&str> = h.split(sep).filter(|p| !p.is_empty()).collect();
        let res_parts: Vec<&str> = r.split(sep).filter(|p| !p.is_empty()).collect();
        res_parts.len() >= home_parts.len()
            && res_parts[..home_parts.len()] == home_parts[..]
    };
    if !rel_ok {
        return Err("cwd must be inside the user's home folder; cd elsewhere within the command".to_owned());
    }
    let _ = &home_norm;
    Ok(resolved)
}

fn base_fields(ctx: &RunToolContext) -> BaseFields {
    BaseFields {
        bot_id: ctx.run.bot_id.clone(),
        run_id: Some(ctx.run.run_id.clone()),
    }
}

async fn last_value(
    mut stream: Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>>,
) -> Result<Value, String> {
    let mut last: Option<Value> = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(value) => last = Some(value),
            Err(error) => return Err(error.to_string()),
        }
    }
    last.ok_or_else(|| "no response".to_owned())
}

async fn run_shell(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let device = target_device(&ctx, USER_COMPUTER_SHELL_TOOL, &call.args)
        .await
        .map_err(ToolError::Failed)?;
    let owner = ctx.user_computer_owner.clone().expect("target_device needs owner");
    let gateway = ctx.deps.computers.clone().expect("target_device needs gateway");
    let command = call.args.get("command").and_then(Value::as_str).unwrap_or("").to_owned();
    let secrets = ctx.secret_values();
    let finish_error = |message: String| -> ToolError {
        if ctx.signal.is_aborted() {
            ToolError::RunLost
        } else {
            ToolError::Failed(format!(
                "The user's computer did not finish the command: {}",
                ctx.redact(&message)
            ))
        }
    };
    let attempt = async {
        let provision = gateway
            .request(
                &owner,
                HostComputerRequest::Provision { base: base_fields(&ctx) },
                Some(&device.device_id),
            )
            .await
            .map_err(|error| error.to_string())?;
        last_value(provision).await?;
        let environment_stream = gateway
            .request(
                &owner,
                HostComputerRequest::Environment { base: base_fields(&ctx) },
                Some(&device.device_id),
            )
            .await
            .map_err(|error| error.to_string())?;
        let environment = last_value(environment_stream).await?;
        let platform = environment.get("platform").and_then(Value::as_str).unwrap_or("");
        let shell_name = environment.get("shell").and_then(Value::as_str).unwrap_or("");
        let home = environment.get("home").and_then(Value::as_str).unwrap_or("");
        let argv = native_shell_argv(&command, platform, shell_name);
        let cwd = user_computer_cwd(platform, home, call.args.get("cwd").unwrap_or(&Value::Null))?;
        let stream = gateway
            .request(
                &owner,
                HostComputerRequest::Execute {
                    base: base_fields(&ctx),
                    command: Command {
                        argv,
                        cwd: Some(cwd),
                        env: None,
                        unset_env: None,
                        timeout_ms: Some(sandbox_command_timeout_ms(&ctx)),
                    },
                },
                Some(&device.device_id),
            )
            .await
            .map_err(|error| error.to_string())?;
        observe(stream, secrets).await
    };
    match attempt.await {
        Err(message) => Err(finish_error(message)),
        Ok(Observed::Finished { stdout, stderr, code }) => {
            Ok(ToolReply::new(json!({ "stdout": stdout, "stderr": stderr, "code": code })))
        }
        Ok(Observed::Running { stdout, stderr, completion }) => {
            if let Some(observer) = &call.observer {
                observer.on_shell_still_running(completion);
            }
            Ok(ToolReply::new(json!({
                "stdout": stdout,
                "stderr": stderr,
                "code": Value::Null,
                "running": true,
                "notice": SHELL_STILL_RUNNING_NOTICE,
            })))
        }
    }
}

/// Register `user_computer_shell`.
pub fn register(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    registrar.tool({
        let mut spec = ToolSpec::effect(
            USER_COMPUTER_SHELL_TOOL,
            DESCRIPTION,
            Arc::new(|ctx, call| Box::pin(run_shell(ctx, call))),
        );
        spec.input_schema = json!({
            "type": "object",
            "properties": {
                "computerId": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 64,
                    "description": "Id from user_computer_list. Omit to use the bound computer.",
                },
                "command": { "type": "string" },
                "cwd": { "type": "string" },
            },
            "required": ["command"],
        });
        spec.prepare = Some(Arc::new(|ctx, mut prepared| {
            Box::pin(async move {
                prepare_owner_device(&ctx, &mut prepared).await?;
                Ok(prepared)
            })
        }));
        spec.offer = Arc::new(offer_shell);
        spec
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_windows_keep_both_ends() {
        let mut out = BoundedOutput::new(10);
        out.append("0123456789ABCDEFGHIJ"); // 20 = 2*half
        out.append("klmnopqrstuvwxyz"); // pushes past: head taken
        let (head, tail) = out.windows();
        let head = head.expect("cut");
        assert_eq!(head.len(), 10);
        assert_eq!(tail.len(), 10);
        let mut small = BoundedOutput::new(10);
        small.append("short");
        let (head, tail) = small.windows();
        assert!(head.is_none());
        assert_eq!(from_units(&tail), "short");
    }

    #[test]
    fn sign_in_prompt_detection() {
        assert!(shows_sign_in_prompt("Go to https://example.com/login Code: ABCD-1234", ""));
        assert!(shows_sign_in_prompt("", "visit http://x.test now, code is FZ8Q4X8BJ"));
        assert!(!shows_sign_in_prompt("Fetching https://example.com", ""));
        assert!(!shows_sign_in_prompt("error E404 happened", "error E404"));
        assert!(!shows_sign_in_prompt("Code: ABCD-1234", ""));
    }

    #[test]
    fn spanning_secret_is_redacted_across_streams() {
        let (stdout, stderr) =
            redact_shell_streams("token abc", "def leaked", &["abcdef".to_owned()], false);
        assert!(!stdout.contains("abc"), "{stdout}");
        assert!(!stderr.contains("def"), "{stderr}");
        assert!(stdout.contains("[redacted]"));
    }

    #[test]
    fn cwd_stays_inside_home() {
        let v = |s: &str| Value::String(s.to_owned());
        assert_eq!(user_computer_cwd("linux", "/home/u", &Value::Null).unwrap(), "/home/u");
        assert_eq!(user_computer_cwd("linux", "/home/u", &v("docs")).unwrap(), "/home/u/docs");
        assert_eq!(user_computer_cwd("linux", "/home/u", &v("~/docs")).unwrap(), "/home/u/docs");
        assert_eq!(
            user_computer_cwd("linux", "/home/u", &v("docs/../x")).unwrap(),
            "/home/u/x"
        );
        assert!(user_computer_cwd("linux", "/home/u", &v("../etc")).is_err());
        assert!(user_computer_cwd("linux", "/home/u", &v("/etc")).is_err());
        assert_eq!(
            user_computer_cwd("win32", "C:\\Users\\u", &v("docs")).unwrap(),
            "C:\\Users\\u\\docs"
        );
        assert!(user_computer_cwd("win32", "C:\\Users\\u", &v("D:\\x")).is_err());
    }

    #[test]
    fn argv_and_timeout_by_platform() {
        assert_eq!(
            native_shell_argv("ls", "linux", "/bin/bash"),
            vec!["/bin/bash", "-lc", "ls"]
        );
        assert_eq!(
            native_shell_argv("ls", "win32", "pwsh"),
            vec!["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "ls"]
        );
    }
}
