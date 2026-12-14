# TOOL-20 · What every computer provider promises: errors, streams, kinds

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T2 (merged: it edits the same two files) |
| Before the run (coordinator) | Create the empty crate `crates/computers` (package `rakazo-computers`, `src/lib.rs` with the module lines of this file) and add it to the workspace. Dependencies: `rakazo-adapters`, `rakazo-db`, `rakazo-core`, `rakazo-contracts`, `rakazo-auth`, `tokio`, `sqlx`, `tracing`, `serde`, `serde_json`, `thiserror`, `futures-util`, `chrono`, `sha2`, all as they stand in the workspace. Add it as a dependency of `bins/worker` and `bins/api`. Reason: `rakazo-adapters` does not know the database and `rakazo-db` does not know providers; both programs need code that uses both. |
| Grade | B |
| Size | no procedure · about 1,100 new or changed lines |
| Files you may create or edit | `crates/adapters/src/computers.rs`, `crates/adapters/src/computer_providers.rs` (only `DockerSupervisorHttp`, `CreatedProvider`, the fake and none providers, `SandboxKindCapabilities`); new `crates/adapters/src/computer_errors.rs`, `crates/computers/src/kinds.rs`; new `crates/adapters/tests/provider_promises.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod computer_errors;` · `crates/computers/src/lib.rs`: `pub mod kinds;` |

## Scope

The errors a provider can return and what each means for the caller; command output and workspace files as streams; the facts per kind of computer; the Docker, fake and none providers brought to this contract. Nothing here reads or writes the database. The other providers are TOOL-44 and later.

## Today in Rust

- `crates/adapters/src/computers.rs`: the trait `SandboxProvider` has every method of the TypeScript interface (`packages/adapter-kit/src/interfaces.ts:129-314`) with the same names. Three differences matter: `execute` returns `Vec<ProcessEvent>` after the command has ended; `export_workspace` and `import_workspace` hold the whole workspace in memory; `SandboxError` has nine kinds, so a caller cannot tell "gone" from "not reachable".
- `computer_providers.rs`: 18 descriptors; `create()` makes a working provider only for `docker`, `fake`, `none`.

## Contract

```rust
// computers.rs
pub type ProcessStream = Pin<Box<dyn Stream<Item = Result<ProcessEvent, SandboxError>> + Send>>;
pub struct PortableStream { pub path: String, pub executable: bool, pub size: Option<u64>,
                            pub content: Pin<Box<dyn Stream<Item = Result<Bytes, SandboxError>> + Send>> }
pub type WorkspaceStream = Pin<Box<dyn Stream<Item = Result<PortableStream, SandboxError>> + Send>>;
async fn execute_stream(&self, computer, request: CommandRequest, context) -> Result<ProcessStream, SandboxError>;
async fn export_stream(&self, computer, context, limits: Option<WorkspaceExportLimits>) -> Result<WorkspaceStream, SandboxError>;
async fn import_stream(&self, computer, files: WorkspaceStream, context) -> Result<(), SandboxError>;
```

`execute`, `export_workspace` and `import_workspace` stay, with default bodies that collect the streams, so existing callers compile. If `bytes` is not in the tree of `rakazo-adapters`, use `Vec<u8>` for a chunk; do not add a dependency.

New kinds of `SandboxError`, each with the text of the cited TypeScript class: `Gone`, `Damaged`, `UnsafeStop`, `Unresponsive`, `Unavailable`, `RateLimited { retry_after_ms: Option<u64> }`, `AllowanceUsed`, `WorkspaceTooLarge`, `WorkspaceSaveFailed { disk_error: bool }`, `CwdMissing`, `BrowserStillRunning`, `ProviderAccount`. Methods: `is_gone`, `is_damaged`, `is_unsafe_stop`, `is_retryable`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| T20-1 | Meaning. `Gone`: the provider says the reference does not exist any more; a new one may be made. `Damaged`: the machine answers but cannot run commands or read its disk. `UnsafeStop`: a stop was not confirmed, so the machine may still run. `Unavailable`, `Unresponsive`, `RateLimited`: say nothing about the machine; the caller may try again. Never turn one of these into `Gone`. | `packages/adapters/src/computers/sandbox/sandbox-errors.ts:1-80` |
| T20-2 | Aggregated errors: `is_gone` and the others look at the error itself and at the errors inside it, as the cited helpers do. | as above |
| T20-3 | The Docker provider maps the supervisor's answers: 404 of a computer → `Gone`; 429 with the limit text → `ProvisionLimitReached` as today; connection refused, time out, 502–504 → `Unavailable`; everything else → `Other` with the safe detail that `safe_body_detail` gives. | `packages/adapters/src/providers/computer/docker/docker-sandbox.ts` (map its status handling line by line before you build) |
| T20-4 | A command stream ends with exactly one `Exit` or with an error. Dropping the stream ends the command and everything it started. `timeout_ms` is enforced by the provider; the result after a time out is the one the Docker provider gives today. | `interfaces.ts:207-211` |
| T20-5 | The supervisor returns a command's output at its end today. Read `bins/supervisor/src/routes.rs` `exec`: if it can answer in pieces, use that; if not, `execute_stream` gives the finished events in order. Do not change the supervisor; report which case it is. | — |
| T20-6 | An export with `limits` is refused before anything is copied when the provider can list first, otherwise at the moment the limit is passed. | `interfaces.ts:278-283` |
| T20-7 | `is_running` answers `Some(Ok(true))` only when the provider confirms this exact reference. An unreadable status is an error, not `false`. | `interfaces.ts:192-197` |
| T20-8 | Facts per kind: `graphical`, `server_home_mount` (always, never, by host), `remote_disk_mount`, `runs_on_user_machine`, `sized_usage`, `survives_stop`. Extend `SandboxKindCapabilities` with what is missing. An unknown kind gets the values of the cited default, never a panic. | `packages/adapters/src/computers/sandbox/sandbox-kind-capabilities.ts:1-34` |
| T20-9 | `fake` implements every method in memory and can be told to fail once with each error kind, to be slow, and to come back with a fresh machine. All later packages test with it. | `packages/adapters/src/providers/computer/fake/fake-sandbox.ts` |

## Access

None: a provider gets references that the caller has checked. It never logs a command, file content, or a screen address.

## Transactions and order

No database. Every call takes `AdapterContext.signal` and ends within two seconds after the signal.

## Build steps

1. Errors and helpers with unit tests for nesting. 2. Streams with default bodies. 3. Docker mapping. 4. Fake with a script of failures. 5. Kind facts and `rakazo_computers::kinds` (a thin read of them by the text in `computers.kind`).

## Acceptance tests — `crates/adapters/tests/provider_promises.rs`

A local HTTP server plays the supervisor. 1. One test per row of T20-3. 2. A stream that is dropped: the server sees the connection close. 3. An export over the limit stops after the first file too many. 4. `is_running` with status 500: an error. 5. Each error kind passes through `CreatedProvider` unchanged. 6. Fake: every method, every scripted failure. 7. A table of all 18 kinds with their facts, equal to the TypeScript registry.

## Traps

- `CreatedProvider` forwards every method by hand. A method it does not forward silently gets the trait's default.
- T2's code matches on `SandboxError`; run its tests again.

## Open points

- Whether the Docker supervisor should stream output is a later change in `bins/supervisor`; until then `shell` shows the output of a Docker computer at the end of the command, as its result.
