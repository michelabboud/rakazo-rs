# MTG-14 · A bot calls the person in a chat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 (tools), TOOL-2 (messages and events written by a run), the skills area for the teaching check (Y16) |
| Grade | **B** (the cooldown and the single answer are concurrency rules; cases 2 to 6 first) |
| Size | 5 procedures in `threads`, 2 in `notifications` (one stream), job `call.expire`, 2 bot tools; about 1,400 new lines |
| Files you may create or edit | create `crates/core/src/call_requests.rs`, `crates/db/src/calls.rs`, `crates/db/src/call_end.rs`, `bins/api/src/rpc_calls_pg.rs`, `bins/api/src/incoming_call_stream.rs`, `bins/worker/src/call_expire.rs`, `bins/worker/src/run_tools/calls.rs`, `bins/api/tests/pg_calls.rs`, `bins/worker/tests/pg_call_tools.rs` |
| Shared lines | `lib.rs` of core, db, api, worker: module lines · `pg_procedures.rs`: the seven names below · worker `main.rs`: register `call.expire`, and one call of `call_expire::reconcile` in the periodic loop · `run_tools/mod.rs` between the area comments: `calls::register` |
| Mount | `answerCall`, `endCall` in `bins/api/src/rpc_threads2.rs`; `confirmCallAnswer`, `releaseCallAnswer`, `declineCall` in `bins/api/src/rpc_registry_fill.rs`; the two notification paths in `bins/api/src/rpc_mail2.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**C** = `packages/adapters/src/calls/call-request.ts`, **T** = `apps/api/src/routes/threads.ts`, **U** = `apps/api/src/routes/account.ts`, **K** = `packages/contracts/src/threads/threads-rpc.ts`, **R** = `packages/core/src/calls/call-request.ts`.

## Scope

`threads/answerCall`, `confirmCallAnswer`, `releaseCallAnswer`, `declineCall`, `endCall`; `notifications/subscribeCalls`, `declineIncomingCall`; job `call.expire`; tools `call_user`, `end_call`.

Not in it: pushes to phones and `registerCallPush` (MTG-15; this package offers the hook `trait CallRinger { fn ring(..); }` with a version that does nothing); speech (MTG-13); calls to telephone numbers (MTG-16).

## Today in Rust

`bins/api/src/rpc_threads2.rs` (`answer_call` … `end_call`) and `rpc_mail2.rs` (incoming calls) from memory. `subscribeCalls` answers once and ends. Types: `rakazo_contracts::threads_message_blocks` (`CallRequest`, `VoiceCall`, `CallRequestStatus`). Sealing: `rakazo_auth::content_rows::seal_message_blocks` keeps `kind` and `status` readable. Event insert with sequence: `crates/db/src/run_cancellation.rs` `append_cancellation_event` shows the statement.

## Tables

`messages` (`clientNonce` unique per thread; blocks sealed), `events`, `threads`, `tasks`, `runs`, `user_voice_credentials` (existence only). No table of its own: a call **is** the message with nonce `call:<callId>:request`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| Y1 | Settings: `PHONE_CALLS_ENABLED` must be `true`; `PHONE_CALL_COOLDOWN_MINUTES` 2; `PHONE_CALL_RING_SECONDS` 45; other values than positive numbers use the default. Off: all seven procedures answer 404. | R:5-15; `apps/api/src/routes/context.ts:717-720`; U:611, 625 |
| Y2 | Nonces: `call:<id>:request`, `call:<id>:marker`, `call:<id>:<random>` for each spoken message. The call id is the part between the first and the last colon. | R:24-27; `packages/core/src/calls/call-nonce.ts:9-25` |
| Y3 | `call_user` is offered only with calls on, not in a group, not during a call, not for outside chats, not in background runs. Called anyway: "Calls require a one-to-one chat.". | `packages/adapters/src/runs/tools/run-tool-selection.ts:360-365`; `run-tools-messaging.ts:255-265` |
| Y4 | Texts: reason cut at 120, opening at 240 without splitting a character; empty → "reason is required." / "opening is required.". Off → "Calls are disabled.". | C:68-79, 251 |
| Y5 | Ringing is serialized per person over all their spaces: advisory lock `call:<user>` (joined form). Under it, in this order: the chat is the bot's own one-to-one chat with this person (shared bot: its owner; private bot: that member), else "Calls require the bot's own one-to-one chat."; a voice provider exists; no bot called this person within the cooldown. Texts C:49, C:63 ("minute" for 1). | C:39-66, 256-294 |
| Y6 | Then, under the run's lease: message (role bot, `call_request`, `ringing`, expiry, marks the chat unread) and event `thread.message.created` with the call id. After the commit: thread signal, expire job, signal to the person, ring. | C:295-353 |
| Y7 | Job not stored: the call is settled as `missed` at once, tool answer "Could not ring the user. Send a message instead.". Success: `{ok:true,status:"ringing"}`. In Rust put the job into the transaction; the case then cannot occur. | C:330-341 |
| Y8 | **Settle**: lock the thread, then read the message; only from an allowed status; `ringing` past its expiry always becomes `missed`. The update is conditional on the stored status; one caller wins, every other gets nothing. | C:107-184 |
| Y9 | For the person's calls from `ringing`, the thread must still be one that can ring them: own unarchived shared bot, or their private chat while they are a member. | C:135-137, 358-373 |
| Y10 | Each settlement writes `thread.message.updated` in the same transaction, then signals thread and person; a ring that was stopped before its end is also ended on the phones. | C:200-232 |
| Y11 | `answerCall`: `ringing → answered`, keeps the answer key. With a key a job `call.expire:<call>:<key>` after 120 s takes the answer back if it is not confirmed. Not answered: 409 "This call is no longer ringing.". Output: opening, reason, answerKey. | T:582-600; C:185-195 |
| Y12 | `confirmCallAnswer`: same key; sets confirmed and removes that job. Already confirmed: success, no write. Other key or state: 409 "This call has ended.". | T:601-615; C:161-164, 197-199 |
| Y13 | `releaseCallAnswer`: unconfirmed answer with the same key → `missed`. Anything else: success without change. | T:616-630; C:156-160 |
| Y14 | `declineCall` with `declined` or `missed`: 409 as Y11 when the result differs from the wish, also when it had already run out. | T:631-644 |
| Y15 | The five `threads` procedures work only for a chat with a bot, never a group (404). | T:584, 604, 619, 633, 647 |
| Y16 | `endCall`: 409 "Stop teaching first" while the bot is being taught. Then the call card, if `answered`, gets the duration. | T:645-657; `apps/api/src/bots/taught-skills.ts:130-138` |
| Y17 | No spoken message of this call from the person: success, nothing else. Otherwise one transaction: marker message (`voice_call`, nonce marker), event, task with the prompt `HANG_UP_PROMPT`, run (`queued`, trigger `call_end`, nonce `call:<id>:<random>`), event `thread.call.ended`. A second hang-up meets the unique nonce (`messages_threadId_clientNonce_key`): nothing of this transaction is kept, success, no second run. In a paused space with a spoken message: 403 `SPACE_PAUSED` (common rules), checked before the transaction. Then signal and wake. | T:659-746; `apps/api/src/bots/hidden-turns.prompt.ts:63-64` |
| Y18 | `end_call` is offered only in a run whose message or own nonce belongs to a call. Title 40, farewell 160. The marker of that call is created or, if it exists, gets title and farewell; event `thread.call.ended` only when something changed; the two answer texts of C:528-530. | C:443-531; `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts:597-599` |
| Y19 | `declineIncomingCall` needs only the call id and works across the person's spaces: unknown 404; not ringing any more 409. | U:623-651 |
| Y20 | `subscribeCalls`: at once, and after each signal on `incoming-calls:<user>`, the full list; heartbeats as in the other streams. List: ringing and not run out, newest first, one per bot, read from at most 50 messages over all spaces. | U:609-622; C:375-419 |
| Y21 | `call.expire` without a key: from `ringing`, waits while the space is paused. With a key: from `answered`, if unconfirmed, also in a paused space. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:439-449` |
| Y22 | Reconcile: the 100 oldest ringing calls get their expire job again if it is missing. | C:422-440 |

## Access

`threads/*`: the general rule for a chat plus "the chat's person is the caller". Y19 and Y20 read over all spaces of the caller, with the caller's id in every condition; membership in the call's space is part of Y9.

## Transactions and order

Lock order: `call:<user>`, thread, message. Seal the new blocks inside the transaction, from the blocks just read. Signals and rings after the commit; none of them can fail the call.

## Build steps

1. Pure: nonces, settings, texts, `is_ringing`, state change of Y8 as a function of block, time and input.
2. `calls.rs`: `settle`, `request_user_call`, `incoming_calls`, `reconcile`. 3. `call_end.rs`: Y17, Y18.
4. Handlers; stream with a listener on the realtime connection of `bins/api/src/` as used by `threads/subscribe`.
5. Job, tools, reconcile.

## Acceptance tests

1. Tool call to ended call: rows, events, jobs, stream messages. 2. Two bots call the same person at once, in two spaces: one rings, one gets the cooldown text. (Y5)
3. Two devices answer at once; answer against decline; answer against the end of the ring: one winner each, 50 rounds. (Y8)
4. Answer with key, not confirmed, 120 s later: missed. Confirmed: stays. Confirmed twice. Released with the wrong key. (Y11-Y13)
5. Hang-up twice at the same time, and after `end_call`: one marker, one run. (Y17, Y18) 6. Hang-up without a spoken message. (Y17)
7. A member's private chat with a private bot rings that member only; after they left the space nothing rings and no answer is accepted. (Y5, Y9)
8. Another member, another space, a group, signed out, calls switched off, for all seven procedures.
9. `declineIncomingCall` while another space is open. (Y19) 10. Stream: a frame after each change, none for other people. (Y20)
11. Paused space: the jobs of Y21; a hang-up with a spoken message gets 403 and leaves no marker, task or run. (Y17, Y21) 12. Lost job is restored. (Y22) 13. Reason and opening are unreadable in the raw row, `status` is readable.

## Traps

- The status in the raw row is at the block's position, normally 0. Compare this plain copy in `WHERE`, and write the whole sealed block.
- Y22 and Y20: the index `messages_call_recovery_idx` is partial. Use its exact expression `blocks #> ARRAY['0','status']` and its conditions on role and nonce, otherwise all messages are read.
- `clear` of a chat locks the thread first as well; keep the order of Y8.
- `run_context` in the worker already prints call blocks; do not build a second text form.

## Open points

- Whether the notifications stream owner wants `subscribeCalls` in the same file as `notifications/subscribe`. This package assumes a file of its own.
