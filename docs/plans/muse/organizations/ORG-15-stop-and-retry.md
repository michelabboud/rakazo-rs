# ORG-15 · Stop a chat, stop a helper, try a failed reply again

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-34 (`thread_stop`, `run_stop::finish_stop`), ORG-11 (`run_create`), TOOL-8 (only for `retryable` in `run.failed`; without it retry answers 409, which is correct) |
| Grade | **B** |
| Size | 3 procedures; about 450 new lines without tests |
| Files you may create or edit | create `crates/db/src/run_retry.rs`, `bins/api/src/rpc_thread_runs_pg.rs`, `bins/api/tests/pg_stop_retry.rs` |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `bins/api/src/app.rs`: mount in PostgreSQL mode · `bins/api/src/pg_procedures.rs`: `threads/stop`, `threads/stopHelper`, `threads/retry` |

**ST** = `apps/api/src/threads/thread-stop.ts`, **RY** = `apps/api/src/threads/thread-retry.ts`.

## Scope

`/rpc/threads/stop`, `/rpc/threads/stopHelper`, `/rpc/threads/retry`, for a bot's chat and for a group.

Not in it: the stop itself with its events and notes (ORG-34 S1 to S9), the word "stop" typed as a message (ORG-12, ORG-13) or sent from a phone (MSG-10), stopping one routine's run (works), the result card of a helper (TOOL-23).

## Today in Rust

- All three run in memory: `bins/api/src/rpc_threads2.rs` `threads_stop` (3271), `threads_stop_helper` (3288), `threads_retry` (3305). Reuse the input types.
- ORG-34: `thread_stop::{cancel_thread_runs, StopTarget, StopScope}`, `run_stop::finish_stop`.
- `crates/core/src/runs/run_state.rs`: `can_retry_run` (257).
- `resolve_thread_id` and `lock_chat` in `store_pg.rs` resolve bot chats and groups.

## Tables

`threads`, `runs`, `tasks`, `attempts`, `rakazo_runs`, `rakazo_jobs`, `steering_messages`, `messages`, `events`, `computer_execution_leases`, `computers`, `routines` (`name`), `chat_groups`, `chat_group_members`.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| S1 | `stop`: `cancel_thread_runs` with scope `All`, the chat's bot or, in a group, all active members, and no note; then `finish_stop`. `{ok:true}`, also when nothing was running. | `apps/api/src/routes/threads.ts:414-418`; ST:51-67 |
| S2 | `stopHelper`: input target and `messageId`; scope `HelperOf(messageId)`. `{ok:true}`, also when none is found. | `routes/threads.ts:424-428` |
| Y1 | `retry`: input target and `runId`. Order: space lock (ORG-11 C10) → in a group its row and active members (fewer than 2: 404) → thread `FOR UPDATE`. | RY:98-103 |
| Y2 | A run with `retryOfRunId` = this run exists: of another thread or person → 404 "Resource not found"; cancelled, or its bot is no longer an active member → Y5; else answer its id and wake it again if `queued` or `waiting_takeover`. | RY:104-120, 185-187 |
| Y3 | The run is not in this space and thread: 404 "Resource not found". | RY:121-127 |
| Y4 | Allowed only if: the caller is the run's person; status `failed`; its newest `run.failed` event has `retryable: true`; `can_retry_run`; the source message is in this thread, role `user`, written by the caller; no newer message that would be answered (below); this bot has no active run in the thread. | RY:29-85 |
| Y5 | Otherwise 409 "This reply can no longer be retried." | RY:21-25, 129-133 |
| Y6 | New run by `run_create::create` with the task prompt, trigger, `groupReplyOptional`, source message and, if pinned, the model of the failed run; `retryOfRunId` = the failed run; no nonce. If the source message pointed to the failed run, it now points to the new one. | RY:137-172 |
| Y7 | Group: `updatedAt` = now. Event `thread.meta` with `{retryQueued:true}` and the run id. After the commit: notify, signal `runs`. Answer `{runId}`. | RY:173-195 |

"A newer message that would be answered" is `findNewerReplyInput`; open it in `packages/db/src/threads/` and port it as one query. TOOL-8 T8-13 needs the same question: share the function.

## Access

Bot chat and group as `threads/send` (private chat only its member; group every member of the space). `stop` by another member of a shared chat is allowed. `retry` only by the person of the run. Others: 404.

## Transactions and order

Space lock (only `retry`) → group row → thread → helper threads by id → runs by id. `stop` takes no space lock. Three attempts as in ORG-11 C12.

## Build steps

1. `run_retry.rs`.
2. `rpc_thread_runs_pg.rs`: the three handlers.

## Acceptance tests (`bins/api/tests/pg_stop_retry.rs`)

1. `stop` with a queued, a running and a waiting run and one helper: all `cancelled` in both tables, the waiting messages of the bot are gone, the chat shows no note "Stopped. …". (S1)
2. In a group: the waiting messages of every active member bot are gone. (S1)
3. A running run with a computer lease: `FakeSupervisor` got the calls, the lease is expired. Nothing running: `{ok:true}`, no row written. (S1)
4. `stopHelper`: only the helper ends; with a message of another thread nothing happens. (S2)
5. Retry: success; twice and 10 times at once → one run; by another member; with a newer message; with a busy bot; event without `retryable`; completed run. (Y2 to Y6)
6. Retry in a group whose bot was removed: 409. (Y2, Y5)
7. Private chat of another member, former member, other space, signed out: 404, 404, 404, 401. (Access)

## Traps

- A retry takes the space lock before the thread; `stop` takes none. Do not let them share one opening.

## Open points

None.
