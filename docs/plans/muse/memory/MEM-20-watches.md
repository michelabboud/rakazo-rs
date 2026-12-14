# MEM-20 · Watches: check, compare, run only when something changed; HTTPS and MCP events

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-18, MEM-19, MSG-12 (`rakazo_core::routine_events`); MEM-28 for the kind `mcp` |
| Grade | **B**: outside calls and state that decides about runs. Deep review after the run. |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | create `crates/core/src/routines/watch/{mod,schema,reading,mcp,notes}.rs`, `crates/db/src/routines/watch_claim.rs`, `bins/worker/src/watches/{mod,tick,http,mcp}.rs`, `crates/core/tests/watch_reading.rs`, `bins/worker/tests/pg_watches.rs`; edit `crates/db/src/routines/claim.rs` (only the branch MEM-19 W9) |
| Shared lines | module lines |

## Scope

The common part of every watch (claim, outcome, retry, pause, run), the comparison of two readings, the kind `http`, the state rules of the kind `mcp`. Kinds `files`, `command`, `tool`: MEM-26. Kind `restock`: MEM-27. Reading MCP events: MEM-28.

## Today in Rust

`rakazo_contracts::routines` has `RoutineWatch` and its state. `bins/api/src/rpc_routines2.rs` `validate_routine_watch` checks the input of the sample data; move its checks into `schema.rs` and let it call them. No watch is checked by the worker.

## Contract for the other kinds

```rust
// bins/worker/src/watches/mod.rs
pub struct WatchTarget { pub id, pub space_id, pub user_id, pub bot_id, pub timezone, pub member_user_id, pub watch, pub state, pub filters }
pub enum WatchError { Permanent(String), Retry(Option<String>), ToolFailed(String), KeysUnavailable, Other }
pub struct Outcome { pub changed: bool, pub state: StoredWatchState, pub batch: Option<McpBatch>, pub delay_ms: u64 }
#[async_trait] pub trait WatchKind { async fn check(&self, target: &WatchTarget, previous: Option<&StoredWatchState>, now: i64) -> Result<Outcome, WatchError>; }
```
A kind that is not registered: `Permanent("This change trigger is not available on this server.")`.

## Tables

`routines` (`watch`, `watchState`, `eventFilters`), `messages`, `events`, and those of MEM-19 for the run.

## Behaviour

W = `/home/michel/projects/rakazo/packages/adapters/src/routines/routine-watch.ts`, RE = `routine-watch-reading.ts`, WP = `routine-watch.prompt.ts`, WE = `routine-watch-errors.ts`, MW = `routine-mcp-watch.ts` beside it, CW = `packages/contracts/src/routines/routine-watch.ts`.

### Tick

| Id | Rule | TS |
|---|---|---|
| T1 | Settings as CW 95-185, with its limits and texts. A stored watch that cannot be read: `The change trigger's settings are not valid.` A stored condition that cannot be read: `The routine's conditions cannot be read.` Both pause (T6). | W 157-161, 205-240 |
| T2 | `files` and `command` when the bot is private and the routine is not a member's, or the bot is shared and the home chat is a private one: pause with `PRIVATE_CHAT_COMPUTER_OFF` (text at its definition in `packages/db/src`). | W 686-687; `run-routines.ts:217-223` |
| T3 | The check runs **outside** any transaction. Every write afterwards has the condition: same id, same owner, active, `nextRunAt` still the slot. Nothing matched → the result is thrown away. | W 716-735, 755-770, 806-811 |
| T4 | To keep two workers from checking the same slot, hold a session advisory lock on the routine's id during the check; not obtained → leave the row. The row itself stays unlocked. | replaces the job key of TS |
| T5 | **Retry.** `Retry`, `KeysUnavailable`, or the first `ToolFailed` (previous state has no `retrying: true`). For `http`, `mcp`, `restock` and a first `ToolFailed`: state `failed` with `retrying: true`, kept fingerprint and, where given at the cited lines, entries, MCP part and restock part, detail = the text; next check after one interval from now. Otherwise (computer busy, keys away): next check in 60 s, state unchanged. | W 689-735 |
| T6 | **Pause.** Every other error: `active` false, `nextRunAt` null, state `failed` without `retrying`, detail = the reason; message of the bot: `I paused the **<name>** routine because its change check failed: <reason>` + blank line + `Reply here and I'll help fix it.` | W 750-785 |
| T7 | First failure of an `http`, `restock` or `mcp` check: system line (block kind `meta`) `The **<name>** routine's HTTPS|restock|MCP event check failed: <text> I'll keep checking.`, with one of the three words. Not repeated while `retrying` is set. | W 736-746 |
| T8 | An unreadable MCP state pauses with `The saved MCP event cursor is invalid.` and stores no fingerprint, entries or MCP part. Any other unexpected error of an `mcp` check is not a pause: the slot stays due. | W 689-704, 750-755 |
| T9 | Next check = max(now, slot) + max(interval, delay of the check). | W 787-791 |
| T10 | **Unchanged:** the next check later than the end → MEM-19 F1. Else write date and state. With `loud`: system line `<name> routine: watching for changes` for the first reading, `<name> routine: no changes` otherwise. | W 804-824 |
| T11 | **Changed:** MEM-19's firing with: state written in the same statement as the date; prompt + note; no nonce, no joining, no skipping; `lastRunAt` now. For `mcp` also MEM-28 `still_authorized` inside the transaction; false → roll back, the slot stays due. | W 792-803; `run-routines.ts:243-277` |
| T12 | Lines are best effort after the commit. | W 826-863 |

### Comparing (pure)

| Id | Rule | TS |
|---|---|---|
| R1 | `compare_reading` in the order of the cited lines: condition but no entries → unchanged with `Too many watched items to check the condition.`; no earlier fingerprint, or a condition and no earlier entries → `baseline`; equal → `unchanged`; condition and nothing new passes → `unchanged` with `No new or updated item matched the condition.`; else `changed`. | RE 22-85 |
| R2 | With a condition only added or updated items count, never removed ones; of several records with one id only those whose tracked fields were not there before. | RE 24-28, 55-104 |
| R3 | Detail: lines `New: `, `Updated: ` or `Edited: `, `Gone: ` or `Removed: `; names sorted, 20 shown, ` (and N more)`; known secrets masked. | RE 79-83, 106-136 |
| R4 | Tracked items: every object at any depth that has the first field as text or number; signature `item:` + JSON with sorted keys `{fields, title}`; title from the first of `name, title, subject, summary, filename, snippet`, 120 characters. More than 2,000 items: fingerprint and `N watched items; something among them changed.` | RE 138-150, 171-241 |
| R5 | Fingerprint = hex SHA-256 over JSON with keys sorted by UTF-16 units, over the fields without titles. It must equal the value TS stored: both servers read the same rows. | RE 219-225, 285-300 |
| R6 | Text of a tool result and JSON of a tool result: cited lines; `The result is not JSON, so its tracked fields cannot be read.`; `The previous watch reading is invalid.` | RE 158-169, 242-265, 302-352 |

### HTTPS

| Id | Rule | TS |
|---|---|---|
| H1 | `GET` through `safe_http`, port 443 only, 15 s, 1,000,000 bytes, no redirect, no credentials. | W 241-260 |
| H2 | Address refused → pause `Could not check the HTTPS endpoint.`; other transport error → retry with the same text; 408, 429, 5xx → retry `HTTPS check returned status N.`; other non-2xx → pause with it; too large → pause `HTTPS check response is too large.` | W 261-276 |
| H3 | Not JSON: hash of the text; with tracked fields `Tracked HTTP fields require a JSON response.` Nesting over 64: `HTTPS check JSON is too deeply nested.` | W 277-292 |
| H4 | Only the fingerprint is stored: no entries, detail null. The address never reaches a message, an error or a log; the log has the routine id and a fixed kind. | W 293-298; WE 20-45 |

### MCP events

| Id | Rule | TS |
|---|---|---|
| M1 | Seen ids: SHA-256 as base64url without padding, the last 256, only while the server's revision is the same. Already seen events are dropped. | MW 73-95 |
| M2 | `gap` = the server said truncated, or the revision changed since the last check. Outcome, details and the effect of a condition: cited lines. A gap alone starts a run only without a condition. | MW 96-125 |
| M3 | Error texts: `MCP events are unavailable.`, `Could not check for MCP events.`, else the client's. | MW 18-38, 50 |

### Notes for the run

| Id | Rule | TS |
|---|---|---|
| N1 | Texts of WP, character by character, as constants; they are read by TOOL-39 T39-15 and ORG-14 W6. Description of what is watched: W 185-196. The HTTPS address never appears. | WP 1-23, 43-49; W 193-203 |
| N2 | MCP payload: 2,000 UTF-16 units each, `payloadTruncated: true` when cut. | WP 25-41 |
| N3 | `task_instructions(prompt)` = the part before the first note. | W 661-668 |

## Access

The owner's account is used for every check. Saving a watch: MEM-18 C4 and MEM-31 U8 call `validate`, which for `http` checks only the input.

## Transactions and order

Read target → lock of T4 → check without a transaction → one short transaction → messages. At most 8 checks at the same time per worker; a slow check must not hold back timer routines, so they run in their own task.

## Build steps

1. `schema.rs`. 2. `reading.rs` with the TS test cases as a table. 3. `notes.rs`, `mcp.rs`. 4. `watch_claim.rs`, `tick.rs` with a test kind. 5. `http.rs`. 6. `mcp.rs` behind a port that MEM-28 fills.

## Acceptance tests

1. Cases of `routine-watch.test.ts` for R1 to R6. 2. Twelve fingerprints computed by TS (put the pairs into the test) equal Rust's. 3. First reading: no run; same: no run; other: one run with the note. 4. Two workers on one slot: one request arrives at the test server. 5. 503, 503, 200: one line, two failed states, then a comparison with the fingerprint before. 6. 404: paused, message. 7. Redirect, port 8443, private address: H2. 8. Edited while the check runs: the result is dropped. 9. Condition that nothing passes, then the same data again: not judged again. 10. Last check before the end: ended with a notice. 11. `loud`. 12. MCP: same id twice, revision change with and without condition, 300 events. 13. Unreadable MCP state: T8. 14. A 15 s check does not delay a timer routine. 15. No text anywhere contains the address.

## Traps

- T5 counts the interval from now, T9 from the later of now and slot.
- JSON numbers: `1.0` and `1` are the same in TS. Print numbers as JavaScript does, or R5 breaks.
- The order of object keys in JavaScript puts integer-like keys first; sorting removes that, but R2 walks entries in that order only for matching, where it does not matter.

## Open points

- `Other` errors that are not an MCP check pause in TS with the raw error text. Use the fixed text `The check could not be completed.` instead, so that internal errors are not shown.
