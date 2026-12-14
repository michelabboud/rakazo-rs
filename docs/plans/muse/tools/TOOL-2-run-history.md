# TOOL-2 · Writing messages and events into a conversation from a run

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 (`RunToolContext`, `RunSecrets`), T5, T6 |
| Grade | B (several writers share one conversation's counters). Deep review after the run. |
| Size | about 900 new lines without tests |
| Files you may create or edit | new: `crates/db/src/run_history.rs`, `crates/db/src/run_history/{blocks,sanitize}.rs`, `bins/worker/src/run_tools/post.rs`; edit: `bins/worker/src/bot_message.rs` (use the new functions, same results) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_history;` · `bins/worker/src/run_tools/mod.rs`: `pub mod post;` |

## Scope

The one Rust way to add an event, add a bot message, or replace a block of a message of the same run. Every tool that shows something in the chat uses it: cards, files, plots, pages, questions, helper status.

Not here: ending a run and messages that arrive meanwhile (TOOL-8), what is shown while the model writes (TOOL-9), question and approval cards (TOOL-5), sending by a person (done).

## Today in Rust

- `bins/worker/src/bot_message.rs::persist_bot_completion` (as changed by T5) allocates both counters, seals, marks unread, inserts message and event and notifies. Its SQL is correct; move it into `run_history` as functions that take a transaction, and call them from there.
- `rakazo_auth::content_rows::{seal_message_blocks, seal_event_payload, message_search_tokens, open_json_located}`; `rakazo-db` already depends on `rakazo-auth`.
- `crates/db/src/run_settlement.rs` holds the lock functions. `run_settlement/cancellation.rs::{append_cancellation_event, notify_cancellation_event}` is the model for an event append and a notification after commit.

## Tables

- `threads`: `"nextMessageSeq"`, `"nextEventSeq"` integer. The value before the increment is the number of the new row.
- `messages`: `blocks` jsonb (sealed), `"toolHistory"` (sealed text, never sent to clients), `"searchTokens"`, unique `("threadId", seq)` and the nonce key of the model; read both in `schema.prisma` before you write the conflict clause.
- `events`: `payload` jsonb (sealed), unique `("threadId", seq)`.
- `thread_reads`: unread marks. `runs."firstResponseAt"`.

## Contract

```rust
pub struct RunWrite<'a> { pub run_id: &'a str, pub space_id: &'a str, pub thread_id: &'a str, pub bot_id: &'a str,
    pub lease: Option<(&'a str, i32)> }                       // owner, runs."leaseFence"
pub struct NewMessage { pub role: Role, pub blocks: Vec<Value>, pub tool_history: Option<Value>,
    pub mark_unread: Option<bool>, pub client_nonce: Option<String> }
pub struct Written { pub message_id: Option<String>, pub event_seq: Option<i32>, pub first_response: bool }

pub async fn append_event_in(tx, ring, w: &RunWrite, kind: &str, payload: Value) -> Result<EventRow, HistoryError>;
pub async fn add_message_in(tx, ring, w: &RunWrite, m: NewMessage) -> Result<Written, HistoryError>;
pub async fn replace_block_in(tx, ring, w, message_id: &str, edit: impl Fn(&Value) -> Option<Value>) -> Result<Written, _>;
pub async fn add_or_replace_block_in(tx, ring, w, block: Value, matches: impl Fn(&Value)->bool, mark_unread) -> Result<Written,_>;
pub async fn notify_thread(pool, thread_id, seq);             // after commit, logs and swallows its error
pub enum HistoryError { RunLost, ThreadGone, Storage(sqlx::Error) }

// bins/worker/src/run_tools/post.rs — what tools call
impl RunToolContext {
    pub async fn post_blocks(&self, blocks: Vec<Value>) -> Result<Option<String>, ToolError>;       // message id
    pub async fn post_or_replace(&self, block: Value, matches: impl Fn(&Value)->bool) -> Result<Option<String>, ToolError>;
    pub async fn append_event(&self, kind: &str, payload: Value) -> Result<(), ToolError>;
}
```

A tool that also writes its own rows calls `begin_thread_write`, the `_in` function, commits, then `notify_thread`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| T2-1 | The thread row is locked by the counter update, then the run row is share-locked and checked. A run that is gone or `cancelled` writes nothing: `RunLost`. | `packages/db/src/threads/events.ts:742-813, 1029-1046`; `packages/db/src/threads/messages.ts:512-549` |
| T2-2 | With a lease the fence must be equal and the owner equal or null. A null owner is a run that paused or finished and keeps its fence. | `messages.ts:507-549` |
| T2-3 | An event `run.cancelled` is accepted only with a run id whose status is already `cancelled`. | `messages.ts:552-569`; `events.ts:745-758` |
| T2-4 | A `thread.meta` event with a thinking marker is accepted only from the current owner of a `running` run. | `events.ts:1056-1058, 1088-1094` |
| T2-5 | Event and message numbers start at the counter value and the counter moves on by one. Keep the guard `GREATEST(counter, max(seq) + 1)` that `bot_message.rs` has. A missing number is allowed. | `events.ts:782-799`; `messages.ts:400-434` |
| T2-6 | Payload strings may hold broken UTF-16 halves only through `\u` escapes of outside JSON. Replace an unpaired half by U+FFFD and remove U+0000 before storing; PostgreSQL refuses both. | `events.ts:746-747, 1061-1062` |
| T2-7 | `runs."firstResponseAt"` is set once, by the first event that counts as an answer: `thread.progress` with `streaming: true`, no `activity: true`, and a non-blank `text` or `delta`; or `thread.message.created` with role `bot` and a non-blank text block or a block of the kinds at the cited lines. | `packages/db/src/runs/run-timing.ts:4-48`; `events.ts:1074-1085` |
| T2-8 | A bot message marks the chat unread for every member of the space, or only for the owner of a private chat, unless `mark_unread = false`. In a run with trigger `bot_message` the default is `false`. | `messages.ts:409-417`; `packages/adapters/src/runs/assembly/run-messages.ts:133` |
| T2-9 | `steps` blocks carry kept call data for later turns. Split it before writing: the clients' blocks have none of it, `toolHistory` has it, in the message and in its event alike. Port `splitToolHistory`. | `messages.ts:426-437`; `packages/core/src/messages/events.ts:494`; `run-messages.ts:256-258` |
| T2-10 | Message and event `thread.message.created` with `{messageId, role, blocks, callId?}` are in one transaction. `callId` comes from the nonce by the same function as TS uses. | `run-messages.ts:246-291` |
| T2-11 | In a background run (`isBackgroundRunTrigger`) only `ask` and `computer` blocks are posted; when none is left, nothing is written and the result is `None`. `post_or_replace` writes nothing at all there. | `run-messages.ts:140-143, 189` |
| T2-12 | Before writing, known secret values are redacted in `text`, `bot_message_sent`, `bot_message_received`, `page.title`, and in `steps` labels, notes, arguments and results. Arguments are parsed as JSON, redacted inside their values and written again; unreadable arguments become `{}`. Any other block is written as the tool gave it: the tool redacts its own free text. | `run-messages.ts:49-96` |
| T2-13 | `add_or_replace_block_in` locks the thread, looks through this run's bot messages from new to old, replaces the first matching block and appends `thread.message.updated` with `{messageId, role: "bot", blocks}`. An equal block writes nothing. No match: a new message. | `run-messages.ts:177-243` |
| T2-14 | Editing a message keeps blocks this version does not know byte for byte. Only the matched block changes. | `run-messages.ts:203-217` |
| T2-15 | After an edit `searchTokens` are computed again from the new blocks. | compute as in `add_message_in`; check against the API's message edit in `bins/api/src/store_pg.rs` |
| T2-16 | A deadlock or serialization error (`40P01`, `40001`) repeats the whole transaction, at most three times, with a short random wait. Nothing was committed, so nothing is doubled. | `run-messages.ts:108-117` |
| T2-17 | Notification: `pg_notify('rakazo_events', {"topic":"thread:<id>","payload":"{\"cursor\":<seq>}"})` after commit. A failed notification is logged and does not fail the tool. | existing `bot_message.rs` |

## Access

All ids come from `RunToolContext.run`. `replace_block_in` and `add_or_replace_block_in` touch only messages with this `runId`, this `threadId` and role `bot`.

## Transactions and order

Order inside a transaction: thread counter update (takes the lock) → run `FOR SHARE` → message insert → event counter and insert → `firstResponseAt`. A caller that already holds the thread lock from `begin_thread_write` repeats it without harm.

## Build steps

1. `sanitize.rs` (T2-6) and `blocks.rs` (`split_tool_history`, `redact_blocks`, `is_run_response`). Port the cases of `packages/core/src/messages/events.test.ts:1317-1331` and `packages/db/src/runs/run-timing.ts`.
2. `append_event_in`, `add_message_in` from the SQL in `bot_message.rs`.
3. `replace_block_in`, `add_or_replace_block_in`.
4. Change `persist_bot_completion` to call them. Its existing tests stay green without edits.
5. `post.rs`.

## Acceptance tests — `bins/worker/tests/pg_run_history.rs`

1. A message and its event: numbers, sealed columns, opened payload equal to the blocks (T2-5, 10).
2. 20 writers on one conversation, two connections each: no equal numbers, no deadlock error reaches the caller (T2-16).
3. Cancelled run, wrong fence, other owner: nothing written, `RunLost`; null owner with the right fence writes (T2-1, 2).
4. `run.cancelled` on a running run is refused (T2-3).
5. First answer: activity progress does not set the time, a text does, a second text does not change it (T2-7).
6. Unread: normal run, `bot_message` run, private chat (T2-8).
7. Kept calls are in `toolHistory` and neither in `blocks` nor in the event (T2-9).
8. Background run: a text gives `None`, an `ask` is written (T2-11).
9. A known secret inside a step's argument value is redacted and the argument is still valid JSON (T2-12).
10. Replace: newest matching message only, unknown sibling block unchanged, equal block writes no event (T2-13, 14).
11. Two parallel `post_or_replace` with the same match: one message (T2-13).
12. Text with U+0000 and an unpaired half is stored (T2-6).
13. Conversation deleted under a running tool: `RunLost`, no panic.

## Traps

- `events` and the worker copy's `events` array are two different things. This package writes only the table.
- Sealing needs the row id and the thread id before the insert. Make the id in Rust, not in SQL.
- The worker's `unique_id` makes ids of another form than TS; new rows use the shared id helper named in `00-common.md`.

## Open points

None.
