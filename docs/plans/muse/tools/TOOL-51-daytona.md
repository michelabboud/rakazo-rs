# TOOL-51 · Computers at Daytona

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-45, TOOL-46 |
| Before the run (coordinator) | Download the published package `@daytona/sdk` 0.231.0 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. |
| Grade | B |
| Size | no procedure · about 1,150 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{daytona,daytona_api}.rs`, `crates/adapters/tests/daytona.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`daytona`) |

## Scope

The whole provider `daytona` over its HTTP interface.

## Today in Rust

Descriptor only.

## Tables

None. The caller writes the rows.

## Behaviour

`D` = `packages/adapters/src/providers/computer/daytona/daytona-sandbox.ts`, `Y` = `daytona-workspace.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T51-1 | Provision: own machine → connect with a fresh state check; gone → new one. New: name `rakazo-<uuid>`, labels `botId` and `rakazo: computer`, `VNC_RESOLUTION` 1280x800, no automatic stop, no automatic delete, the snapshot of the settings if set, 120 s. A rate limit refused it: nothing was made. Any other failure: delete by name. Success: record the machine. | D:249-298 |
| T51-2 | A handle is trusted for 60 s; after that, and always at a start, the service is asked. Ended during a teardown → `Daytona connection was invalidated during teardown`. | D:68-69, 504-548 |
| T51-3 | Bringing up from any state, 120 s in all; from `archived` or `restoring` 600 s counted from the start; look every second. 400 and 404 mean an old state: read again and act on it, fail if it is the same. 409: another change is running, read again. Stopped, paused, archived → start. Error or failed build → once `recover` if the service says it is recoverable, else `Gone`. Destroyed or being destroyed → `Gone`. On its way up with the wish "started" → the service's own wait; all other states → wait. | D:60-69, 768-858 |
| T51-4 | Stop: not found, stopped, archived, archiving, error, failed build, deleted → success; started or paused → stop; everything else → wait, 120 s in all. Revoke the screen addresses first, end the desktop, then stop with the same rules as T51-3. | D:445-461, 860-935 |
| T51-5 | Delete: 120 s, waits; not found is success; by id or by name for machines without an owner, with the time left as the limit. | D:463-485, 561-582 |
| T51-6 | `is_running` is true only for `started`; not found is false; everything else is an error. | D:300-312, 744-756 |
| T51-7 | Command: one call, seconds rounded up, environment in its own field. The output comes in one piece as standard output. The time-out error of the service becomes the events of a time-out. | D:318-353 |
| T51-8 | Screen: address from the service's signed preview, 3,600 s, one for each screen and port, kept until it is revoked. | D:60-62, 675-735 |
| T51-9 | Private input for the page tools: a file made with a private folder, checked after transfer, removed in every case; cancelled → the cited sentence. | D:133-215 |
| T51-10 | Files: the service's file calls; a list limit before any download; 8 downloads at a time with a byte limit for a batch. A file that vanished is left out **only** while the workspace root can still be listed; otherwise the error stands, because a machine that is gone would give half a home. | D:363-443, 644-673; Y:16-107 |
| T51-11 | Executable: an `x` in the permissions or bit 0o100. | Y:12-14 |
| T51-12 | 429 → `RateLimited` with `Retry-After`. | `packages/adapters/src/providers/computer/daytona/daytona-rate-limit.ts` (20 lines) |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. HTTP client for exactly the calls used. 2. States as a pure function (state, last action) → next action. 3. Provider. 4. Files.

## Acceptance tests

Port `daytona-sandbox.test.ts` and `daytona-workspace.test.ts`. Named: 1. each state at start and at stop; 2. create fails after the service accepted it; 3. machine vanishes in the middle of an export: error; 4. one file vanishes: left out; 5. stopped by hand on the website: noticed after 60 s.

## Traps

- Never repeat a create.

## Open points

None.
