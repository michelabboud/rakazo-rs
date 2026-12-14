# TOOL-59 · Commands on the machine the server runs on (desktop app, local development)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-44, TOOL-46, ACC-13..16 only for browser routes |
| Grade | C: runs commands as the user of the machine. Cases marked † exist before the run; deep review. |
| Size | no procedure · about 1,450 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{desktop,desktop_files,desktop_process,command_guard,host_bridge}.rs`, `crates/adapters/tests/{desktop,host_bridge}.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`desktop`) |

## Scope

The kind `desktop` in its two forms: directly, when the server itself is inside the desktop app or a development run; and through the bridge of the desktop app (`SANDBOX_HOST_URL`, `SANDBOX_HOST_TOKEN`). The program on the other side of the bridge is the desktop app and stays TypeScript. Windows: only the bridge; the direct form answers "not available".

## Today in Rust

Descriptor only.

## Tables

None. The caller writes the rows.

## Behaviour

`D` = `packages/adapters/src/providers/computer/desktop/desktop-sandbox.ts`, `G` = `desktop-command-guard.ts`, `T` = `desktop-process-tree.ts` beside it, `H` = `packages/adapters/src/computers/host/host-computer-sandbox.ts`, `Q` = `host-computer-protocol.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T59-1 | The direct form is allowed only inside the desktop app or in a development or test run; otherwise the cited error at start. | D:67-96 |
| T59-2 | Home: a folder for each home key under the data folder. "Stopped" is a mark beside the home, not in it. Running = the home exists and there is no mark; another error than "no mark" is an error. Delete of a computer keeps the home and sets the mark when the data folder is configured; only without one the folder is removed. | D:106-116, 176-204, 260-278, 445-497 |
| T59-3 | A command gets its own process group; cancel, stop and the end of the run end the whole group. Programs start directly, never through a shell; a `.bat` or `.cmd` is `command rejected`, status 1. At most 256 commands at the same time: `Too many local background commands`. | D:123-166, 289-325, 894-1010; T whole |
| T59-4 | Working folder: the home or a folder below one of the allowed ones; `/home/rakazo` and `/home/user` mean the home. Else the output `path is outside this computer's home` and status 1. | D:289-325, 499-502, 889-893 |
| T59-5 | **Files stay inside the home.** Every step of a path is opened relative to the folder opened before it, without following links, and checked again after opening; a file is written without cutting it first, then checked, then cut. On Linux use `openat2` with `RESOLVE_BENEATH` if the `rustix` or `libc` in the tree offers it, and the cited walk otherwise. | D:504-888 |
| T59-6 | Links that point nowhere or outside are left out of lists and exports. | D:363-443 |
| T59-7 | Removing folders of a workspace: by the opened folder, checked by device and number before each step. | `packages/adapters/src/providers/computer/desktop/desktop-workspace-cleanup.ts` whole |
| T59-8 | The guard on commands of a **shared Linux desktop** (it is used by TOOL-17, not only here): which words are refused, what is let through inside a plain `ssh host …`, and for which computers it applies. A check against honest mistakes; copy the rules and the tests. | G:1-171 |
| T59-9 | Bridge: `POST /computer`, bearer token, JSON at most 12 MiB, files at most 8 MiB, no redirects, limit of the command + 30 s, 2 min for screens, 10 min for the rest. Frames are lines: `value`, `done`, `error`, `heartbeat`. The text for a file that is too large is part of the protocol. | H:27-107; Q:1-128 |
| T59-10 | Not configured, refused and ended early: the three cited sentences. A command is never sent again. | H:38-39, 59-64, 98 |
| T59-11 | Picture, actions and browser routes over the bridge: the methods of Q; types of `host-screen.ts`. | Q:78-103; `packages/adapters/src/computers/screens/host-screen.ts:4-113` |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

The caller has checked that this deployment allows the host (TOOL-46 T46-11). The token of the bridge is never logged.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. Files with the containment tests first. 2. Processes. 3. Provider. 4. Guard. 5. Bridge against a local server.

## Acceptance tests

Port `desktop-sandbox-write-containment.test.ts`, `desktop-sandbox-command.test.ts`, `desktop-command-guard.test.ts`, `desktop-workspace-cleanup.test.ts`, `packages/adapters/src/computers/host/host-computer.test.ts`. Named: 1. † every containment case of the first file; 2. † a child of a child ends on cancel; 3. † server image (production) refuses the kind; 4. answer ends without `done`; 5. heartbeat during a long command.

## Traps

- `std::fs` follows links; none of its path functions may touch a path of the workspace.
- The native Mac and Windows screens (`agent-desktop-host-screen.ts`, `cua-host-screen.ts`) run inside the desktop app; do not port them.

## Open points

Whether a release of the Rust server for the desktop app is planned; until then the direct form serves development only.
