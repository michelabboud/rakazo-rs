# TOOL-44 · Commands and files on a computer that only offers "run this"

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-20 |
| Grade | B |
| Size | no procedure · about 1,300 new lines without tests |
| Files you may create or edit | new folder `crates/adapters/src/sandbox/`: `mod.rs`, `exec_computer.rs`, `tar_stream.rs`, `workspace_shell.rs`, `abandoned.rs`, `base_snapshot.rs`, `provider_env.rs`; `crates/adapters/src/computer_providers.rs` (only `create()` and the variants of `CreatedProvider`); new `crates/adapters/tests/exec_computer.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod sandbox;` |

## Scope

The base for every provider whose machine is the computer image and is driven by one raw "execute" call (TOOL-45), and the helpers that all providers share: the registry of providers, reading their settings from the environment, the record of machines without an owner, the shared base snapshot. No provider yet.

## Today in Rust

`computer_providers.rs` has the 18 descriptors and `create()`, which answers "not available" for all but `docker`, `fake`, `none`. No tar code, no exec code.

## Contract

```rust
// sandbox/mod.rs
pub struct ProviderServices { pub reference_in_use: Arc<dyn ReferenceInUse>, pub on_unsafe_stop: Arc<dyn OnUnsafeStop>,
                              pub abandoned: Arc<dyn AbandonedMachines>, pub clock: Arc<dyn Clock> }
pub fn make(kind: &str, options: &SandboxProviderOptions, services: ProviderServices) -> Option<Result<Arc<dyn SandboxProvider>, SandboxError>>;
    // match with the lines of the packages 50-59; None = kind has no Rust provider yet
// exec_computer.rs
pub enum RawEvent { Stdout(Bytes), Stderr(Bytes), Exit(i32) }
#[async_trait] pub trait RawExec: Send + Sync {
    async fn exec(&self, computer: &ComputerRef, argv: Vec<String>, stdin: Option<ByteStream>, timeout: Duration, pty: bool, signal: &Signal) -> Result<RawStream, SandboxError>; }
pub struct ExecComputer<E: RawExec> { .. }  // prepare, execute_stream, list_files, read_file, write_file, export_stream, import_stream, run, collect
// abandoned.rs
#[async_trait] pub trait AbandonedMachines { async fn record(&self, m: &Machine) -> Result<(), SandboxError>; async fn forget(&self, m: &Machine); async fn delete_soon(&self, m: &Machine); }
pub async fn delete_unreferenced(records, machine, delete: impl Fn(Signal, Duration) -> Fut);
```

`CreatedProvider` gets one variant that holds `Arc<dyn SandboxProvider>`; its hand-written forwarding calls every method of it. The worker and the API implement `ProviderServices` in TOOL-46; tests use in-memory ones.

## Tables

None. The caller writes the rows.

## Behaviour

`X` = `packages/adapters/src/computers/sandbox/exec-computer.ts`, `W` = `workspace-shell.ts` beside it, `S` = `sandbox-cleanup.ts` beside it, `B` = `packages/adapters/src/computers/computer-base-snapshot.ts`, `E` = `sandbox-provider-env.ts`, `F` = `sandbox-factory.ts`.

| Id | Rule | TS |
|---|---|---|
| T44-1 | **Choosing by environment.** `SANDBOX_PROVIDER` absent → `docker`; empty → `none`; a known kind without one of its required variables, or which says it is not available → `none`; an unknown word stays and `create` fails with `Unknown SANDBOX_PROVIDER "<kind>". Use <kinds joined by " \| ">.` | E:10-21; F:10-29 |
| T44-2 | A required value is missing at `create`: the none provider with `Computers unavailable: <VARIABLE> is required for SANDBOX_PROVIDER=<kind>.` The field that a sign-in fills does not count as missing when there is an access token. | F:17-27 |
| T44-3 | Every option of every kind is read with the reader of its descriptor; also `SANDBOX_HOST_URL`, `SANDBOX_HOST_TOKEN`. A kind of which Rust has no provider yet: the none provider with the same sentence form naming the kind, and one log line at start. | E:23-34 |
| T44-4 | Workspace of the image: `/home/rakazo`. One file at most 64 MiB. Prepare: make the folder and `.browser-profiles`, then the desktop tools check, 300 s. | X:31-49, 252-263 |
| T44-5 | A command runs as `bash -c 'cd -- "$1" && shift && exec env "$@"' rakazo-exec <cwd> NAME=value … timeout --signal=TERM --kill-after=5s <n>s <argv>`. Names that do not match `[A-Za-z_][A-Za-z0-9_]*`: `invalid environment name <name>`. Seconds are rounded up, at least 1. Time limits as TOOL-17 bounds them. | X:568-596 |
| T44-6 | Output is decoded as UTF-8 across pieces, separately for both streams; the rest of the decoder comes before `Exit`. Cancelled before the start: the events of a cancelled command, nothing is sent. | X:264-298 |
| T44-7 | A stream that the reader does not read: pause the source above 8 MiB, go on below 4 MiB. Time over: exit 124 and `command timed out after <n> ms`; cancelled: exit 130. The provider gets 10 s more than the command before the channel is closed. | X:66-229 |
| T44-8 | Listing: `find <folder> -mindepth 1 -maxdepth 1 -printf` with the format of W; only files and folders; sorted by path. Which error lines of `find` are tolerated: W. | X:300-324; W:1-59 |
| T44-9 | Reading: `stat -c %s` first, then `cat` with a limit of one byte more; larger than the limit at either step → file too large with the limit. | X:326-355 |
| T44-10 | Writing: a temporary file in the same folder, mode 700 or 600, then rename; removed on failure. | X:357-393 |
| T44-11 | Export: one `find` gives the names (the save rules of TOOL-40 decide what is left out); the list goes to a private file in `/tmp`; `tar --format=pax --hard-dereference --null --no-recursion -T <list> -f -`; the list file is removed in every case with 10 s of its own. 30 min. No names: no tar. Result not 0: an error even if files were already handed on. | X:396-480 |
| T44-12 | Import: a tar stream into `tar -x -C <workspace> --no-same-owner -f -`; left-out paths are skipped, each path is checked to stay inside the workspace. | X:483-510 |
| T44-13 | Tar: write pax headers for long or non-ASCII names; read `path` from pax records; refuse a file above the limit before its content; an archive that ends early is an error. Only regular files. | X:598-762 |
| T44-14 | Output collected in memory is limited; above it `<label> command output is too large`. | X:533-565 |
| T44-15 | **Machines without an owner.** A provider records a machine as soon as it knows the id, and before the create call when it chose the name itself. If the record cannot be written after 3 tries, the machine is deleted and the start fails. After a failed start: up to 4 deletes of 10 s within 20 s, else the job runs now. The job is TOOL-31's. | S:5-98 |
| T44-16 | **Base snapshot** shared by all computers of one account: name `rakazo-computer-` + first 12 hex digits of the SHA-256 of the setup text. States ready, saving, absent. A start never waits for a build; it uses the snapshot only when it is ready. One build at a time in a process, at most 30 min; after a failure the next try after 15 min; a failed lookup after 60 s. `lost()` forgets it. | B:4-107 |

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. `mod.rs`, environment, `CreatedProvider`. 2. Tar writer and reader with property tests (random names, sizes 0, 511, 512, 513). 3. `ExecComputer` over a `RawExec` that runs the command on the test machine in a temporary folder (`bash`, `find`, `tar`, `timeout` exist there). 4. Abandoned machines. 5. Base snapshot with a fake clock.

## Acceptance tests

Port the cases of `exec-computer.test.ts`, `workspace-shell.test.ts`, `sandbox-cleanup.test.ts`, `sandbox-provider-env.test.ts`, `sandbox-factory.test.ts` (all beside the cited files). Named: 1. a 200 MiB export with a slow reader stays below 32 MiB of memory; 2. a file name with a line end and one with 300 characters survive export and import; 3. the command ignores TERM: killed after 5 s; 4. cancelled in the middle of an import: the machine's `tar` ends; 5. each row of T44-1 and T44-2.

## Traps

- `computer_providers.rs` is already over the size limit; add nothing there except the variant and the call of `make`.
- `timeout` answers 124 itself; a command may also answer 124. Only the marker of T44-7 says that the time was over.

## Open points

None.
