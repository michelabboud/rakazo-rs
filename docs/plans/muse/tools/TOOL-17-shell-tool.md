# TOOL-17 · The shell tool and background commands

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-16 (paths), TOOL-43, TOOL-5 (`prepare` and cards); ORG-24 (`crates/db/src/vault/commands.rs`) fills `CommandSecrets` through the trait here |
| Grade | C (runs commands, gives them secrets). Cases 1–13 exist before the run; deep review. |
| Size | 1 bot tool · about 1,350 new lines |
| Files you may create or edit | new: `crates/computers/src/background.rs`, `crates/computers/src/desktop_guard.rs`, `bins/worker/src/run_tools/shell/{mod,run,env,output}.rs`, `crates/core/src/shell_texts.rs`, `bins/worker/tests/pg_shell_tool.rs` |
| Shared lines | `crates/computers/src/lib.rs`: `pub mod background; pub mod desktop_guard;` · `crates/core/src/lib.rs`: `pub mod shell_texts;` · `bins/worker/src/run_tools/mod.rs`: `pub mod shell;` · `registry.rs`: one line |

## Scope

`shell`: running a command, showing its output while it runs, commands that go on after the answer, stopping them, the desktop-protection command guard, the shared stream-output/early-return helper (used by ACC-24 too), and the command history events. Also the three scripts for background work that the idle loop (TOOL-29) and stopping a run (ORG-34) use.

## Today in Rust

Nothing. ORG-34 stops runs and needs `background::cancel_run_work`. MEM-26 and ACC-24 call `desktop_guard` and `shell::output` respectively.

## Behaviour

`C` = `packages/adapters/src/runs/tools/run-tools-computer.ts`, `I` = `packages/adapters/src/computers/computer-idle.ts`, `S` = `packages/adapters/src/computers/sandbox/shell-command-stream.ts`, `B` = `packages/core/src/node/sandbox-command.ts`, `AE` = `packages/adapters/src/computers/sandbox/agent-environment.ts`, `DG` = `packages/adapters/src/providers/computer/desktop/desktop-command-guard.ts`. Description and schema: `packages/adapters/src/tools/builtin-computer.tool-definition.ts:34-44, 254-265`.

| Id | Rule | TS |
|---|---|---|
| T17-1 | Arguments: `command` (not empty), `cwd` optional, and the others of the schema. Default folder: the bot's folder. A folder that does not exist → the cited error, not a start in another folder. | C:553-741 |
| T17-2 | Started as `bash -c <launch script> rakazo-background-launch <computer id> <run id> <uuid> <command>`. The launch, cancel and probe scripts are copied word for word. The marker names they write are read by both servers. | C:553-741; I:89-357 |
| T17-3 | Environment per command: what the cited code adds, in its order: the run's browser profile and display, the values of the bot's saved secrets that are allowed for commands, and nothing from the server's own environment. Names only in logs. | C:553-741; `packages/adapters/src/computers/sandbox/sandbox-command-environment.ts`, `agent-environment.ts` (open both) |
| T17-4 | While the command runs, the output so far is published at most every 400 ms through TOOL-9, redacted before it leaves. | C:84-124, 553-741 |
| T17-5 | **Bounded output & redaction (C1, C2):** each stream keeps its first and last 65,536 UTF-16 code units (never splitting a surrogate pair), joined by `\n[... output omitted ...]\n`. Secrets are removed before cutting, across the cut, across both `stdout`/`stderr` streams (`redactShellStreams`), and holding back an unfinished streaming secret prefix (`withholdPartial`). A secret >= half window replaces the stream with the omission marker. Order of standard output and error output as it arrived; exit code in the result. | `B:38-94`; `S:35, 170-234`; `AE:3-25` |
| T17-6 | **Early return & background completion (C3, C4, C5):** returns when the command exits, or earlier once output has arrived and goes quiet: 1 s (`SHELL_STREAM_IDLE_MS`) when the last 4,000 chars show a link (`https?://\S`) **and** a one-time code (`ONE_TIME_CODE` at `S:30-31`), else 10 s (`SHELL_STREAM_QUIET_MS`). Without any output it waits until exit. When returning early: `{stdout, stderr, code: null, running: true, notice: "Still running. Tell the user any one-time code or sign-in URL in the output."}` while reading to the end in the background. `deliver_finished(pending, turn)` delivers exited commands after a turn that did not return a running command (only already-exited if the turn had tool calls, else waits for all; skipped on error/aborted), formatted with `automated("Shell command finished.")`, `exit code: …`, `stdout:`, `stderr:`. | `S:11-46, 73-168, 241-337`; `C:553-741` |
| T17-7 | A program that needs a screen on a machine without one adds the notice of C:817-819. | C:817-819 |
| T17-8 | Event `computer.command` with the command (redacted), the folder, the result and the times. `computer/commands` (TOOL-29) reads these. Redaction covers the values of all secrets of the run and the form they have after quoting. | C:84-124 |
| T17-9 | Cancel: the run's stop or drain ends the stream; `cancel_run_work` then ends processes of this run and leaves other runs' work alone. | I:89-357 |
| T17-10 | Probe: `active`, `idle` or `unknown`. `unknown` is never treated as idle. | I:89-357, 1169-1220 |
| T17-11 | Access class: effect, sequential. Approval: TOOL-5 decides with `tool_requires_approval`; the card shows the whole command. | TOOL-5 |
| T17-12 | After a break: a call found `executing` is uncertain. Do not run it again; `recover` gives `None`. | TOOL-1 |
| T17-13 | Any command marks the computer dirty. | K of TOOL-43 |
| T17-14 | **Desktop-protection guard (`desktop_guard.rs`):** when `desktop_guard_applies(computer)` is true (`computer.graphical` and either the running/ready kind or stored/target kind has `!native_shell`), check `protected_computer_lifecycle_refusal(command)` before running. Refuses `killall5`/`xkill`, `kill`/`pkill`/`killall` with `-1`/`-u` or a shared desktop process (`chrom|brave|rakazo-browser|xvfb|x11vnc|websockify|novnc|fluxbox|dbus-daemon|xdg-desktop-portal`), local `systemctl`/`service` `stop|restart|kill` (allowing commands inside plain `ssh host ...` to a remote host), or modifying/redirecting into `.browser-profiles`, `/tmp/.x11-unix`, `/tmp/.x<n>-lock`. Refusal returns `Not run: this would stop or break browser or desktop processes that other bots share, and your own browser restarts by itself at your next screen action.` (`desktop-command-guard.prompt.ts:1-3`). Reused by MEM-26 C3. | `DG:1-171`; `desktop-command-guard.prompt.ts:1-3` |

## Contract

```rust
pub trait CommandSecrets: Send + Sync { async fn for_command(&self, cx: &RunToolContext) -> Result<Vec<(String, SecretValue)>, ToolError>; }
pub async fn cancel_run_work(sandbox: &dyn SandboxProvider, c: &ComputerRef, computer_id: &str, run_id: &str, cx) -> Result<(), SandboxError>;
pub async fn probe(sandbox, c, marker: &str, cx) -> BackgroundWorkState;
// bins/worker/src/run_tools/shell/output.rs — takes generic streams, called by TOOL-17 and ACC-24 (`user_computer_shell`)
pub async fn observe_shell_streams(/* stream of stdout/stderr/exit events, secrets, on_output */) -> ...;
pub async fn deliver_finished(/* pending completions, turn summary, signal */) -> ...;
// crates/computers/src/desktop_guard.rs — called by TOOL-17 and MEM-26 C3
pub fn desktop_guard_applies(...) -> bool;
pub fn protected_computer_lifecycle_refusal(command: &str) -> Option<String>;
pub fn desktop_guard_refusal_message() -> &'static str;
```

Until ORG-24 (`crates/db/src/vault/commands.rs`) supplies `CommandSecrets`, the default gives an empty list.

## Access

The command runs on the run's computer only. On a shared computer the folder rule of TOOL-16 sets the start folder; it is not a wall between bots, and TypeScript does not claim one.

## Transactions and order

Effect `executing` → command → effect result. No transaction during the command. The stream's end and the run's cancel race: the first one settles the call.

## Build steps

1. `background.rs` with the three scripts and tests that run them in a local `bash` with a temporary folder. 2. `desktop_guard.rs` with `desktop_guard_applies` and `protected_computer_lifecycle_refusal` (unit tests for local kill/service/paths vs `ssh remote-host`). 3. `env.rs`. 4. `output.rs` (generic over streams so ACC-24 reuses it directly). 5. `run.rs`. 6. Events.

## Acceptance tests — `bins/worker/tests/pg_shell_tool.rs`

1. Output, error output, exit code 3. 2. Command of 10 s with partial output: published more than once, at most every 400 ms. 3. Waiting time over: result and living process; the probe says `active`; later `idle`. 4. Cancel: the child and its child are gone, a process of another run lives. 5. Output above the limit: both ends kept (65,536 UTF-16 units, no split surrogate pair). 6. A secret printed by the command: hidden in progress, event, result; across the cut, across both streams, and partial streaming prefix withheld. 7. Missing folder. 8. Quotes, line ends, `$`, backslashes in the command arrive unchanged. 9. No server variable is visible: the test sets one and prints the environment. 10. Worker dies during the command: the new worker does not run it again. 11. Machine without a screen. 12. Device-code prompt (URL + one-time code): returns after 1 s quiet with `running: true` and notice; `deliver_finished` delivers final output after a later turn. 13. Desktop guard refuses `pkill rakazo-browser`, `systemctl restart xvfb`, `rm /tmp/.x11-unix/X0` on a shared graphical computer, and allows `ssh example.com 'systemctl restart app'`. Port `shell-command-stream.test.ts` cases.

## Traps

- Redact before you cut, or half a secret survives.
- A provider that gives its output only at the end (Docker today) must still honour cancel.

## Open points

- Which saved secrets a command gets is decided by ORG-24 (`vault/commands.rs`).
