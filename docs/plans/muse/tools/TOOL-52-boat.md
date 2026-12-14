# TOOL-52 · Computers at Boat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-45, TOOL-46, TOOL-33 (its token reader for signed-in accounts; until then only keys) |
| Before the run (coordinator) | Download the published package `@boatdev/sdk` 1.13.0 in exactly the version of `packages/adapters/package.json` into a folder outside both repositories and name its path in the prompt. The TypeScript server calls the provider through this package, and the repository does not contain it; the addresses, headers and message forms are only there. Read it, never run it. |
| Grade | B |
| Size | no procedure · about 2,700 new lines without tests: **three runs, A, B, C**, in this order |
| Files you may create or edit | new: `crates/adapters/src/sandbox/boat/{mod,client,errors,commands,files,recover,stopped_file}.rs`, `crates/adapters/tests/boat.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`boat`) |

## Scope

Run A: client, errors, request gate, states, start, stop, delete, snapshot. Run B: commands, files, archives. Run C: waking and recovering a machine that fails, reading files of a stopped machine. Each run compiles and has its tests; `make` gets its line at the end of run B.

## Today in Rust

Descriptor only.

## Tables

None. The caller writes the rows.

## Behaviour

`C` = `packages/adapters/src/providers/computer/boat/boat-client.ts`, `R` = `boat-errors.ts`, `B` = `boat-sandbox.ts`, `Q` = `boat-stopped-file.ts`, all in `packages/adapters/src/providers/computer/boat/`.

| Id | Rule | TS |
|---|---|---|
| T52-1 | A · Errors keep Boat's code, status, waiting time and "not run" mark; the text never repeats a token that was sent. An error body is read up to 16 KiB in 2 s. | R:11-35, 260-345 |
| T52-2 | A · Meaning of failures: never answered or 500–530 as listed → `Unresponsive`; no room for the machine or still applying a change → as cited; account not paid → `ProviderAccount`; 429 → `RateLimited`. Sent again: only once; a request that never left the server always; a failure at Boat only for calls marked safe to repeat; never create, never the start of a command. | R:95-258; C:126-200 |
| T52-3 | A · One gate for all calls of this server: after a refusal "too many requests from this address" every call waits until the minute is over (at most 5 min), and they start again spread over 1 s. | R:65-94, 211-228 |
| T52-4 | A · A 404 means `Gone` only when reading the machine itself says so; a machine whose data was deleted after 14 days is gone too. Reading the state 60 s, resuming 2 min, deleting 60 s with polls that slow down to 5 s; the delete carries the header `X-Ascii-Confirm-Delete: <id>`; not deleted: `Boat <id> was not deleted within 60 seconds`. | C:20-31, 96-141, 205-300 |
| T52-5 | A · Provision: two calls for the same machine share one. New machine: 2 h, without the account's environment, with `RAKAZO_BOT_ID` and `RAKAZO_SANDBOX`, from the base snapshot if ready. Snapshot vanished: forget it and create without. Size not offered → the size error. The answer carries the real size. | B:279-363 |
| T52-6 | A · The snapshot build: an empty machine without data of a bot, setup, check, save, delete the build machine. | B:365-445, 1788-1798 |
| T52-7 | A · Stop: `cancelled` and `archived` need nothing. Else stop and wait for `archived`. If Boat cannot save the disk and the caller said "discard": once a forced stop. Delete: a machine that another key made is left with a log line and counts as done. | B:795-847 |
| T52-8 | B · Command: own time limit with a marker file that tells "time over" from "answered 124". Above 595 s it runs detached and is followed on its output stream; if that is not possible, by polling. Cancelled or failed while detached: it is ended. At most 1,000,000 bytes of the end of each stream. | B:120-153, 1364-1558, 1750-1786 |
| T52-9 | B · The environment goes through a private file that the command removes as it starts. | B:507-566, 1107-1140 |
| T52-10 | B · "The machine's own system files are missing" (patterns as cited) → `Damaged`; the next start prepares again. | B:1398-1442, 1599-1627 |
| T52-11 | B · Files: up to 5 MiB through the file call, up to 50 MiB as artifact, larger or too slow through a signed address; that address is only followed to Boat's own hosts, without redirects, without the key, and never appears in an error. | B:1217-1362, 1923-1965 |
| T52-12 | B · Export: one archive on the machine, detached, 9 min, limits checked by the same walk (status 4 = too many files, 5 = too many bytes); which messages of `find` and `tar` are tolerated: as cited; download 30 min. Import: first give write access to files that are read-only, then in parts. | B:674-752, 1810-1905 |
| T52-13 | B · Listing: a folder that vanished is an empty list; links are followed, loops left out. | B:607-629, 1833-1852 |
| T52-14 | C · Waking: every state with its step, as in the comment and code cited. Order for `error`: recover, wait; still no answer: forced stop to the last good snapshot and resume, **only at a start**; no snapshot, or the saved workspace is as new or newer → `Gone`. A stopped machine whose snapshot is older than the saved workspace is `Gone` at a start. | B:849-1005 |
| T52-15 | C · Another caller is already resuming: wait for it. Work that Boat refused without running is sent again until the machine is ready; work that may have run never. | B:947-1105 |
| T52-16 | C · Reading a file or folder of a stopped machine from its snapshot, 30 s: only if the snapshot was checked during this stop; every doubt → "not possible", and the caller wakes the machine. A link in the list: not possible. | Q:16-433 |
| T52-17 | Screen: the address must be protected by a token, else `Boat desktop URL is not protected`; the token is exchanged for a cookie on our side. | B:195-215, 568-605 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

Run A: errors → gate → client → life. Run B: command wrapper → follow → files → archive. Run C: the table of states as a pure function, then the loop, then Q.

## Acceptance tests

Port for A `boat-errors.test.ts` and the life cases of `boat-sandbox.test.ts`; for B its command and file cases and `boat-workspace-archive.test.ts`; for C the rest. Named: 1. create fails at Boat: one request; 2. ten callers at the gate; 3. command that answers 124 itself; 4. error text contains the token: masked; 5. machine in `error` with an older and with a newer saved workspace; 6. snapshot of a forced stop is not used for reading.

## Traps

- The comments in B are the specification; the code has about 60 small rules. Port method by method, do not redesign.
- A signed address is a secret.

## Open points

None.
