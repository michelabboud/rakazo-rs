# MEM-26 · Watches that look at files, a command or an app's tool

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-20; TOOL-15 and TOOL-20 (start a computer, run a command); TOOL-17 (shell: variables from the vault, and the desktop command guard); PAG-11 (`crates/core/src/watch_refusal.rs`); CON-7, CON-10, CON-17 (connected tools) |
| Grade | **C**: runs commands and app calls without a person, with the owner's accounts. The tests marked † must exist before the implementation. |
| Size | 3 watch kinds; about 900 new lines without tests |
| Files you may create or edit | create `bins/worker/src/watches/{computer,tool,args}.rs`, `bins/worker/tests/pg_watches_computer_tool.rs`; edit `bins/worker/src/watches/mod.rs` (registration), `bins/api/src/routines_pg/create.rs` (validation call) |
| Shared lines | none |

## Scope

Kinds `files`, `command`, `tool` behind MEM-20's `WatchKind`, and their validation when a routine is saved.

## Today in Rust

Nothing reads a computer or a connected tool for a routine. `rakazo_core` has the approval identity of connected tools after TOOL-36.

## Tables

`bots`, `computers`, `approval_rules` (read); the vault's use record through its own module.

## Behaviour

W = `/home/michel/projects/rakazo/packages/adapters/src/routines/routine-watch.ts`, WA = `routine-watch-args.ts` beside it.

### Files and commands

| Id | Rule | TS |
|---|---|---|
| C1 | Computer: the bot's; for a member's private routine of a private bot that member's computer. None: `This bot has no computer to check.` | W 356-373 |
| C2 | Folder: shared computer → the bot's own folder under `bots/<id>`; own computer → the workspace. On a shared computer a path outside this folder is refused: `The watched path must stay inside the bot's folder.`; also checked when saving. | W 341-354, 874-877 |
| C3 | Command on a graphical Linux computer: the shell tool's guard is asked first. Refused: `The check command is refused by the desktop-protection guard: <reason>.` | W 375-387 |
| C4 | For a command, read the vault variables and everything that must be masked **before** the computer starts. Keys not reachable: `KeysUnavailable`, the computer stays asleep. | W 388-409; MEM-20 T5 |
| C5 | Start the computer: 5 minutes. Busy, stopped or timed out → `Retry(None)`. Other error: `Could not start the bot's computer: <text>`. Afterwards set the sleep time as a routine does. | W 410-433 |
| C6 | The check has its own 60 s after the start. Error of the provider: `The check could not run on the computer: <text>`. | W 434-436, 520-550 |
| C7 | Command: `sh -lc <command>` in the bot's folder; a computer with a native shell uses that. Exit not 0: `The check command exited with <code>: <stderr>` or `… <code>.`; stderr masked, 1,500 characters and `…`. | W 438-479 |
| C8 | Every vault item whose variable was passed is recorded as used by `routine_watch` once the command was started, also if it fails. | W 448-470 |
| C9 | Result with tracked fields: MEM-20 R4 over the raw output with the values to mask. Without: fingerprint of the masked output, detail = its first 1,500 characters. | W 480-485 |
| C10 | Files: the script `FILES_SCRIPT` unchanged, with the paths as arguments, never inside the script. Paths inside the folder are passed as `./name`. | W 324-339, 487-503 |
| C11 | Errors: `Could not list the watched files (exit N): <stderr>` or `… (exit N).`; a path that does not exist: `Nothing exists at <a>, <b>.` | W 504-525 |
| C12 | Entries `path → size:time`, without `./`. More than 2,000: fingerprint only and `N watched files; something among them changed.` | W 526-531 |

### Tools

| Id | Rule | TS |
|---|---|---|
| T1 | Connections of the owner in this space. None possible: `No integrations are available to check.` | W 553-562 |
| T2 | List the tools (CON-7 and CON-10); error → `ToolFailed("Could not list the integration's tools: <text>")`. Not in the list: ask the connector to resolve the name; error → `ToolFailed("Could not look up the integration's tool.")`; not found → `ToolFailed("No connected integration has a tool named <name>.")` | W 563-596 |
| T3 | Only a tool that only reads: `rakazo_core::watch_refusal` (PAG-11, port of `watchToolRefusal`; do not write it again) with the tool's approval name and aliases, its connector, its declared kind and the person's approval rules. A refusal pauses with its text. Checked at **every** check, not only when saved. Declared kind: explicit approval → no; batch → unknown; else the tool's flag. | W 597-613, 908-911; `packages/core/src/runs/action-approval.ts:170-193` |
| T4 | Arguments: a text that is exactly `{{today}}`, `{{today+Nd}}` or `{{today-Nd}}` (1 to 3 digits) becomes the date `YYYY-MM-DD` in the routine's zone, UTC without one; depth at most 8; nothing else is changed. | WA 1-38 |
| T5 | Call with its own 60 s. An error event, `isError: true` or an `error` field: `ToolFailed("<tool> failed: <text, 1,500>")`. | W 575, 614-629 |
| T6 | Composio: `logId` and `logIds` at the top level do not count in the comparison. | W 630-641 |
| T7 | With tracked fields MEM-20 R4; else fingerprint of the result, detail = MEM-20 R6 text, 1,500 characters. The note says the data is untrusted (MEM-20 N1). | W 632-634 |

### When saving

| Id | Rule | TS |
|---|---|---|
| V1 | Only C2, and for a tool T2 and T3 without calling it, when the API has the person's connections. If it has none, the first check decides. Errors as `BAD_REQUEST` with their text. | W 871-905; `apps/api/src/routes/routines.ts:72-83` |

## Access

The owner's account and computer. MEM-20 T2 has already refused files and commands where the chat may not reach the computer.

## Transactions and order

No transaction during a check. Order for a command: C1, C2, C3, C4, C5, C7, C8.

## Build steps

1. `args.rs`. 2. `computer.rs` against the `fake` provider. 3. `tool.rs` against a fake connector. 4. Registration and V1.

## Acceptance tests

1. † `../other`, an absolute path and a link that leads out of the folder on a shared computer: refused. 2. † A path with spaces, quotes, `$(…)`, `-delete` and a line break is treated as a name. 3. † A tool that writes, one without a declared kind, one that became a writing tool after saving: refused at the check, nothing called. 4. † A vault value in output, error text and tracked item never appears in state, message or prompt. 5. Deleted folder: paused with C11. 6. Computer busy: next check in 60 s, state unchanged. 7. Key service away: computer not started. 8. Exit 2 with and without stderr. 9. 2,001 files. 10. First tool failure: kept, second: paused. 11. `{{today+2d}}` at 23:30 in Los Angeles; `due {{today}}` unchanged; depth 9 unchanged. 12. Composio log ids change only: unchanged. 13. Vault use recorded once per check, none when the start fails. 14. Private bot with two members: each routine uses its member's computer.

## Traps

- Masking comes before the hash for plain output but after parsing for tracked output; do not swap them, the stored hashes would change.
- A tab or line break in a file name breaks the script's lines in TS too. Keep it.

## Open points

- Vault variables and the desktop command guard (`packages/adapters/src/providers/computer/desktop/desktop-command-guard.ts:21-171`, text in `desktop-command-guard.prompt.ts`) come from TOOL-17, which runs first. Call its function. If it is not in main, stop and report; never write a second one.
