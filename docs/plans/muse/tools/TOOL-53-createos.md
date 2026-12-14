# TOOL-53 · Computers at CreateOS

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-44, TOOL-18 (actions), TOOL-46 |
| Grade | B |
| Size | no procedure · about 2,000 new lines without tests: **two runs, A then B** |
| Files you may create or edit | new: `crates/adapters/src/sandbox/createos/{mod,api,screens,browser,files}.rs`, `crates/adapters/tests/createos.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: one module line and one line between `// providers:start` and `// providers:end` (`createos`) |

## Scope

Run A: client, life, commands, files. Run B: screens, pictures, actions, browsers. This provider has its own screens and no terminal; it does not use TOOL-45.

## Today in Rust

Descriptor only.

## Tables

None. The caller writes the rows.

## Behaviour

`O` = `packages/adapters/src/providers/computer/createos/createos-sandbox.ts`. The interface is plain HTTP and JSON, written out in this file; no package is needed.

| Id | Rule | TS |
|---|---|---|
| T53-1 | A · Base address `https://api.sb.createos.sh`; another one must be https, or a loopback address. Answers at most 16 MiB in 30 s, errors 8 KiB in 1 s. Form of answers and errors: as cited. | O:86-100, 1654-1735 |
| T53-2 | A · 404 inside a machine: read the machine. Paused or starting → resume and repeat **once**; machine itself 404 → `Gone`; machine runs → `<thing> is missing`, which must not read as gone. | O:1556-1613 |
| T53-3 | A · States: wait while `creating`, `pausing`, `resuming`, `forking`; a failed read while waiting is ignored; never settled → `Unavailable`. `destroying`, `destroyed`, `failed` → `Gone`. Paused or error → resume (409 = someone else did). Error again or failed → delete it, because it counts for the account's limit, then `Gone`. | O:96-99, 1418-1477 |
| T53-4 | A · Provision as cited: own machine is brought up and its automatic pause set again (failure ignored unless gone); new one: record it, wait, else give it up. | O:414-470 |
| T53-5 | A · Automatic pause at the service is only the second net: it fires clearly after our own sleep; off when our sleep is off or the time is above 86,400 s. | O:1642-1653 |
| T53-6 | A · Stop: pause; 409 → wait and accept paused or gone. Delete: 404 is success. `keep_alive` is a small command, because reading does not count. | O:728-740, 777-806 |
| T53-7 | A · Command: the environment travels on standard input, then the command gets an empty input. | O:505-527, 1387-1416 |
| T53-8 | A · Files and export: size first; export closes the browsers of the profiles it copies; walk as cited; whether there is anything to export is asked from the machine, never from memory. | O:605-723, 1341-1385 |
| T53-9 | B · Screen of a bot: a map in a file on the machine, changed under a file lock by the cited script (copy as text). `screen-0` is never deleted. A slot that is being released is marked `draining:`. | O:82-175, 953-1067 |
| T53-10 | B · Connecting and releasing at the same time: one gate for each session; release marks first, waits for connects that already have the screen, then deletes; if the delete fails the mark is taken back. A connect that finds the mark, or a screen that vanished, tries once more; then the answer is a session without address. | O:383-388, 741-775, 810-947 |
| T53-11 | B · The address must belong to the cited hosts and use https, else `CreateOS screen URL host is not allowed`. The address gets `autoconnect`, `resize=scale`, the token, and `view_only` when not interactive. Giving control back does nothing; taking it without a token: `interactive screen requires a control token`; with one: `CreateOS screen control changes are unsupported`. | O:537-548, 878-892, 1737-1776 |
| T53-12 | B · Picture and actions: as cited; only up and down for scrolling, with the pointer moved first. | O:559-603, 1096-1183 |
| T53-13 | B · Browser of a profile: start, take a free port from a stable offset, check that **this** browser owns the port (another may have taken it), else stop it and try again. The Python scripts are copied as text. | O:176-342, 1185-1326 |

A cited block that is longer than about 60 lines was read for its structure and its comments; the row gives the intent, the block decides details.

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

A: client with a local server → states → files. B: map script run with Python in a temporary folder → gate → actions → browser.

## Acceptance tests

Port `createos-sandbox.test.ts` (A and B). Named: 1. each state at start; 2. 404 for a paused machine, for a missing file, for a missing machine; 3. connect during release; 4. two processes ask for a screen at the same time; 5. foreign host in a screen address.

## Traps

- Do not use the words "sandbox not found" in other errors; callers search for them.

## Open points

None.
