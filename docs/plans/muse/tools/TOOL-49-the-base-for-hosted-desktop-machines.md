# TOOL-49 · The base for hosted desktop machines (E2B, Novita, instabox, DigitalOcean)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-44, TOOL-45 |
| Grade | B |
| Size | no procedure · about 1,150 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{remote_desktop,remote_archive}.rs`, `crates/adapters/tests/remote_desktop.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: two module lines |

## Scope

The life of a machine that a provider starts from a template, pauses and resumes; commands, files and screens through its client. TOOL-50, 54 and 56 only write the client.

## Today in Rust

Nothing.

## Contract

```rust
#[async_trait] pub trait RemoteDesktopSdk { async fn create(template, CreateOptions, size) -> Arc<dyn RemoteDesktop>;
  async fn connect(id); async fn connect_running(id); async fn keep_alive(id, Duration); async fn is_running(id, signal); async fn pause(id); async fn kill(id) -> bool; async fn resize(id, size) /* optional */ }
#[async_trait] pub trait RemoteDesktop { fn id(); fn host(port); async fn set_timeout(Duration); async fn run(command, RunOptions); files: make_dir, list, info, read, write }
pub struct RemoteDesktopSandbox { id, label, template, traffic_access_header: Option<..>, sdk: Arc<dyn RemoteDesktopSdk> }
```

## Tables

None. The caller writes the rows.

## Behaviour

`R` = `packages/adapters/src/computers/sandbox/remote-desktop-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T49-1 | Constants: display 20, home `/home/user/rakazo-home`, installing page tools 120 s, archive parts 32 MiB, archives 30 min. Machines are made with "pause on time out", 1280×800 and the bot id as a label. | R:58-66, 173-180 |
| T49-2 | An open handle is kept per machine; a use moves its end time to idle time from now; two calls for the same machine share one connection. A connection that fails drops the handle, a rate limit does not. | R:284-331 |
| T49-3 | Work that hits a machine which is not running: the machine is resumed, and the caller gets `computer was not running and has been resumed; try again`. The work is **not** repeated, because it may have run. | R:186-210, 337-351 |
| T49-4 | Provision: own reference → other size wanted and the machine is paused: resize first; connect; gone → new machine. A new machine is `fresh`. | R:365-421 |
| T49-5 | Prepare: folders, desktop tools, browser, then the page tools. A failure of the page tools only writes a log line; their request file is private (700) and is removed. | R:436-498 |
| T49-6 | A command gets its environment through a private file or standard input, as cited, never in the command text. Cancelled or over time: the ending of TOOL-44 T44-7. After an uncertain end the machine is paused (`onUnsafeStop` first): a command that may still run must not keep running. | R:502-588, 825-898 |
| T49-7 | Screens: the address is the one of the provider's port; if the provider asks for a traffic token it goes in the header that the provider names, not in the address. | R:590-625 |
| T49-8 | Files: limits before reading; writing then mode 700 for executables; lists as TOOL-44. A missing folder is an empty list only where R says so. | R:627-674, 850-870 |
| T49-9 | Export: one archive on the machine, outside the workspace, read in parts of 32 MiB; removed in every case. The limits are checked from the list before the archive is made. Import: 32 files at a time. | R:676-741 |
| T49-10 | `keep_alive` moves the end time without a resume; `stop` = pause; `destroy` = delete; both succeed for a machine that is gone. | R:744-771 |
| T49-11 | The template is missing at the provider: start from the stock template and log it once. | R:773-793 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. The two traits and an in-memory machine that behaves like the one in the TypeScript test support (`remote-desktop-sandbox.test-support.ts`): absolute end time, pause at the end, files. 2. Life. 3. Commands. 4. Files and archives.

## Acceptance tests

Port `remote-desktop-archive.test.ts` and the cases of `packages/adapters/src/providers/computer/e2b/e2b-sandbox.test.ts` that do not test E2B itself. Named: 1. work on a paused machine is sent once; 2. two starts at the same time make one connection; 3. resize refused: the size error, machine still usable; 4. cancel during a command whose end is not confirmed: paused and reported; 5. the archive is removed after a failure in the middle.

## Traps

- A call that only reads the state must never resume a paused machine; most providers resume on "connect".

## Open points

None.
