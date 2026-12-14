# TOOL-54 · Computers at boxd and instabox

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-45, TOOL-49, TOOL-46 |
| Before the run (coordinator) | Download the published package `@boxd-sh/sdk` 0.3.0 and `@insforge/instabox-sdk` 0.9.0 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. If boxd's interface is gRPC, stop before the build and report: that needs a decision about a crate; build instabox alone. |
| Grade | B |
| Size | no procedure · about 1,350 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{boxd,instabox}.rs`, `crates/adapters/tests/{boxd,instabox}.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`boxd`, `instabox`) |

## Scope

Two providers. boxd uses TOOL-45 directly, instabox the base of TOOL-49.

## Today in Rust

Descriptors only.

## Tables

None. The caller writes the rows.

## Behaviour

`X` = `packages/adapters/src/providers/computer/boxd/boxd-sandbox.ts`, `S` = `packages/adapters/src/providers/computer/instabox/instabox-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T54-1 | boxd · New machine: name `rakazo-` + 20 hex digits, isolated (no credentials of the account inside, no way to other machines), automatic sleep off, from the base snapshot if ready. Refused → nothing to delete; answer lost → delete by name. Cancelled after the create: delete. | X:185-236 |
| T54-2 | boxd · Own machine: waking is a command that must succeed; it says whether the machine slept. Not found → new one. | X:193-200, 513-544 |
| T54-3 | boxd · Preparing is shared by all callers, with its own limits, and ends when the machine is stopped, so that it cannot wake it. The screen's proxy is added now because its certificate takes about 20 s. | X:290-331, 722-727 |
| T54-4 | boxd · Command: environment through a private file; output at most 16 MiB; closing the call ends the process group; 5 s for the exit, then it counts as ended. | X:333-381, 545-610 |
| T54-5 | boxd · Screen: all screens and terminals on port 6100, each with its token; wait up to 90 s until the proxy answers its own ready path. | X:75-83, 637-657, 759-776 |
| T54-6 | boxd · Files 64 MiB; a file that vanished since the list is left out; delete is limited by us because the call has no time limit. | X:383-471, 499-512, 612-636 |
| T54-7 | instabox · Create without the account's vault. Size `standard` sends no size. Record, then open the desktop; failed → delete. | S:98-112, 188-215 |
| T54-8 | instabox · Resize only a paused machine with another size; refused by the operation → size error `not_offered`, the machine stays. | S:216-235 |
| T54-9 | instabox · A command that can be cancelled, or above 600 s, is a background job; else a foreground call. Cancelled before the start: nothing is sent. The start fails without an answer: the process may run → fence, pause. A kill that fails is repeated, then the machine is paused. | S:34-37, 173-189, 376-470 |
| T54-10 | instabox · 404 is `Gone` only for a call about the machine itself. A rate limit says nothing about it. Time over is status 124, never an error. | S:138-139, 304-320, 493-506 |
| T54-11 | instabox · Home: a link from `/home/user` to the lasting home on new and resumed machines. 8 transfers at a time; reads up to 1 GiB. | S:37-45, 272-303 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. instabox. 2. boxd.

## Acceptance tests

Port `instabox-sandbox.test.ts` and `boxd-sandbox.test.ts`. Named: 1. create answer lost (boxd): deleted by name; 2. stop during prepare; 3. resize refused; 4. job without a handle: fenced and paused.

## Traps

- A paused instabox machine keeps the process in memory: fence before the pause, or a resume starts it again.

## Open points

The interface of boxd (see above).
