# MSG-10 · A person writes to their bot: turns, owner commands, link codes

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-3 (`redeem_link_code`, `provision_identity`), MSG-4 (`record_in`, `send`), MSG-8 (event and sink); ORG-11 (`run_create`, `send_routing`); ORG-34 (stopping a chat, stop words) |
| Grade | **C** (a phone number acts as a person; YES approves access). Cases 1 to 8 written by Ari or Opus before the run |
| Size | no procedure; about 1,050 new lines |
| Files you may create or edit | `crates/db/src/messaging_turns.rs`, `crates/db/src/messaging_commands.rs`, `crates/core/src/messaging_commands.rs` (from ORG-34; add YES, NO, LEAVE), `bins/api/src/messaging_direct.rs`, `bins/api/src/messaging_receipts.rs`, `bins/api/tests/pg_messaging_direct.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod messaging_turns; pub mod messaging_commands;` · `bins/api/src/lib.rs`: two module lines · `app.rs`: give the sink of MSG-8 its `direct` part |

**I** = `apps/api/src/messaging/intake/direct-intake.ts`, **O** = `apps/api/src/messaging/messaging-owner-commands.ts`, **E** = `packages/db/src/threads/events.ts`.

## Scope
A direct text message from a known or unknown sender until a run is waiting; the function that writes an outside message into a chat (used by every later package); YES, NO, LEAVE, STOP; link codes; signup; the typing signal.
Not in it: files and ordering against slower messages (MSG-11; here a message with files is delivered as text plus one line per file, see D13); routines that a chat message starts (MSG-12); groups (MSG-12).

## Today in Rust
ORG-11: `run_create::{space_takes_work, create, wake}`, `send_routing::{active_runs, choose, add_steering}`. ORG-34: `thread_stop::cancel_thread_runs`, `run_stop::finish_stop`, `messaging_commands::{is_stop_word, STOPPED_NOTE}`. Use them; write no second run insert, busy check or stop. `bins/api/src/store_pg.rs` lines 2990 to 3240 show how the API seals a message and its event; `routines/claim.rs` `ensure_routine_member_thread` shows a member's own thread. `rakazo_contracts::threads::prompt_text_for_attachments`. MSG-3 gives `sanitize_label` for names.
`store_pg.rs` `send_message` cancels older queued runs of the sender. An outside message does not: do not call `send_message` or `run_create::cancel_superseded` here.

## Tables
`messages` (unique `threadId`+`clientNonce`; `blocks` sealed; `authorUserId`, `runId`), `pruned_message_nonces`, `tasks` (`prompt` sealed), `runs` (unique `spaceId`+`clientNonce`), `public.rakazo_runs`, `steering_messages`, `events`, `threads` (`nextMessageSeq`, `nextEventSeq`), `messaging_identities`, `messaging_outbound`, `messaging_channel_members`, `agent_connections`, `"user".deactivatedAt`, `spaces.pausedAt`, `spaces.deletingAt`.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; map `RKZ01` to the same outcome as that check, never to an internal error or a retry.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.
- `tasks`, `runs` and `messages` refer to their thread, bot and space; a message's nonce and `seq` are unique per thread. `updatedAt` of `tasks` and `runs` has no default.
- `threads` must belong to exactly one of bot, group, outside conversation, helper bot or member's bot (check `threads_owner_chk`); a member's thread needs both `memberBotId` and `memberUserId`. Test threads must obey this.
- Status changes of `runs` may fire a trigger that schedules the answer's delivery for TypeScript only; see MSG-7 R20 for the Rust job.

## Behaviour
Turn: `messaging_turns::append_turn(tx, TurnInput) -> Turn{message_id, seq, run_id, created_run}`

| Id | Rule | TS file:line |
|---|---|---|
| T1 | Same thread and client nonce again: return the message and its run, change nothing. Its run is the oldest whose `sourceMessageId` is the message, else the message's `runId`. A nonce in `pruned_message_nonces` also counts: no run. | E:470-511 |
| T2 | With a run wanted: `run_create::space_takes_work` first; refuse if it says no (paused or being deleted). Without a run: no such check. | E:516-519, `packages/db/src/spaces/spaces.ts:298-310` |
| T3 | Message first: thread row locked, next `seq`, role `user`, author if known. | E:525-531 |
| T4 | Busy or not: `send_routing::active_runs`, then `choose` (ORG-11 H1 to H4), after the thread lock. Skipped when a parallel run is asked for. | E:543-588 |
| T5 | `choose` gets the sender, the trigger, the channel id of the message and whether it comes from an outside group. It says: new run, join this run, or wait behind this run. | E:570-588 |
| T6 | New: `run_create::create` with the turn's trigger, the nonce `send:<message id>` if the turn has a nonce, the message as source and the model pin if given. The message's `runId` is set only if the caller asks to link it. | E:589-625 |
| T7 | Join or wait: `send_routing::add_steering`; `originTrigger` only for `messaging` and `webhook`; model pin. The message's `runId` = the busy run in both cases. | E:626-646,660 |
| T8 | It joins a `messaging` run that waits for a takeover: set `wakeAt=now()` if none is set, under the fence read; then `run_create::wake`. | E:647-659 |
| T9 | Then the caller's check (a closure with the transaction, the message and run id); "no" rolls everything back as `ClaimLost`. Then: the chat must still be open in this mode (shared thread of a shared bot, or member thread of a private bot), else `ChatMoved`. | E:662-668, `packages/db/src/bots/member-threads.ts:286-302` |
| T10 | Event `thread.message.created` with message id, role, blocks, author, run id. After the commit: notify the thread; space change `runs` if a run was created. | E:669-702 |

Direct message:

| Id | Rule | TS file:line |
|---|---|---|
| D1 | Sender = identity by platform and address. With an installation: an identity of another space → drop. Deactivated person → drop. Paused space → drop. All with success to the platform. | I:234-241 |
| D2 | `inbound_at` = the message's time, at most now; without one, now. | I:242-244 |
| D3 | Read the command from the text, and for YES and NO the newest `dm` row of this identity, before D4 releases anything. Not if `capReleaseHandle` equals this message: it released the replies itself before. | I:245-254 |
| D4 | Set `outboundSinceInbound=0`; `dmThreadId` only if the message is not older than `lastInboundAt`; display name if given; `capReleaseHandle` if the count was at least 140. | I:255-269 |
| D5 | `lastInboundAt` only ever moves forward (conditional update). If the count was at the limit, send the waiting rows. | I:270-272 |
| D6 | No text, no media address and no file (a reaction, for example): stop here. | I:273 |
| D7 | Order: STOP (only without file or media address), YES/NO/LEAVE (C5 to C9; if not matched, go on), link code, then an ordinary message. | I:274-288 |
| D8 | Unknown sender: link code; else only with open signup, without an installation and with text: `provision_identity`, then an ordinary message. Otherwise silence, success. | I:289-297,312-320 |
| D9 | Text = content, then the media address on a new line. Turn with trigger `messaging`, author and user = the identity's person, nonce `messaging:<platform>:<message id>`, one text block. | I:232,672-694 |
| D10 | Receiving chat: shared thread, or for a private bot the person's own (created if missing). Checked in the transaction with the bot row `FOR SHARE`: a shared chat only for the bot's owner; a member chat only while they are a member. Moved: look up once more, once. | I:697-704, `packages/adapters/src/threads/linked-chat-thread.ts:8-100` |
| D11 | Space being deleted: drop with success. Any other failure: failure to the platform, which sends again. | I:150-154, `apps/api/src/messaging/messaging-inbound.ts:94-100` |
| D12 | After a run was created: typing signal at once; if not answered after 60 s, a reaction. Each 2 s at most, failure only logged. "Answered" = run failed or cancelled, or mirrored and none of its bot messages has a row that is unsent or without handle. Timers end with the process. | I:705-731, `apps/api/src/messaging/messaging-receipts.ts:8-66` |
| D13 | Until MSG-11: each file of the event becomes the line `[file: <name> (unavailable: not received)]`. | `packages/adapters/src/messaging/intake/settle-inbound.ts:58-60` |

Commands:

| Id | Rule | TS file:line |
|---|---|---|
| C1 | Trim, upper case. Exactly `YES`, `NO`, `LEAVE`. Stop: `is_stop_word`. | `packages/core/src/messaging/messaging-commands.ts:8-60` |
| C2 | STOP: row with key `command:stop:<identity>:<message id>`, body `Nothing is running.`; if it already existed, do nothing more. Then, in the same transaction, `cancel_thread_runs` for the linked chat and this bot, scope `All`, note by this bot; if it cancelled any run, the body becomes `STOPPED_NOTE`. After the commit: send, then `finish_stop` if a run was cancelled. A routine's run beside the chat is stopped too. | O:76-110 |
| C3 | A code (MSG-3): confirmation `Linked. Messages here now reach "<bot>".` Not a code, or unknown: go on as an ordinary message. Real but refused: silence. After success also the person's change `preferences`. | O:28-74 |
| C4 | LEAVE: newest approved membership of this identity → `left`, conditional on `approved`; `You've left the channel. Your agent will no longer post there. The group chat itself is unchanged.` (key `command:leave:<membership>`). None → ordinary message. | O:165-193 |
| C5 | YES/NO answer only the newest `dm` row: status `sent`, with handle, at most 24 h old, key `invite:<channel>:<this identity>` or `connect:<bot>:<this bot>`. Otherwise an ordinary message. | O:130-156 |
| C6 | Invitation, conditional on `invited`: `approved` / `declined`; `You're in. Your agent will now see and reply to that group.` / `No problem, your agent will stay out of that group.` | O:199-224 |
| C7 | Connection, conditional on `pending`; for YES the contact check of MSG-3 rule A21 in the transaction. `Connection approved. Your agents can now message each other.` / `Connection declined.` | O:226-257 |
| C8 | On YES also the asking bot's owner, if that bot is shared, linked, and its platform takes unasked messages: `Your connection request was accepted. Your agents can now message each other.` (key `command:connected:<connection>`) | O:226-234,258-266 |
| C9 | Keys `command:approve|decline:<row id>`. Every confirmation replaces the earlier row with its key. Two chats in one transaction: lanes by identity id, ascending. | O:268-297 |

## Access
Only D1's identity decides who writes. Commands act on rows of that identity and bot, never on ids in the text. No answer tells an unknown sender anything.

## Transactions and order
Turn: space lock → thread → insert → bot `FOR SHARE` → event → runs → job. C2: lane lock of MSG-4 → `cancel_thread_runs` (thread, then runs). No platform call inside.

## Build steps
1. Commands and their words in core. 2. `messaging_turns.rs` with T1 to T10 and its own tests for what goes into `choose`. 3. `messaging_commands.rs`. 4. `messaging_direct.rs` joins them; `messaging_receipts.rs`.

## Acceptance tests
`bins/api/tests/pg_messaging_direct.rs`:
1. Unknown, deactivated, paused, other space's installation: no row anywhere. (D1, D8)
2. Private bot: a member's message lands in their thread only; former member: nothing written. (D10)
3. YES: newest row is the invitation; a later bot message; row not delivered; older than 24 h; invitation of another identity. (C5, C6)
4. YES to a connection between spaces with the rule off: nothing changes. (C7)
5. YES redelivered after it released waiting replies: ordinary message. (D3)
6. Link code: valid, expired, spent, of another space; pasted by a linked sender. (C3)
7. LEAVE twice with two groups leaves one. (C4)
8. STOP: nothing running, a chat run, a run with helper, a routine's run beside the chat (cancelled, with its own note in the chat), two copies at once; the answer's text and one row each time. (C2)
9. Same message twice, and at the same moment: one message, one run, one job. (T1)
10. Second message while a `messaging` run works joins it; while an app run works it waits with empty `runId`. (T4, T5, T7)
11. Joining a takeover wait sets `wakeAt`. (T8)
12. Old message after a newer one: `lastInboundAt` and `dmThreadId` stay. (D4, D5)
13. Bot switches to private between lookup and commit. (T9, D10)
14. Space deleted during the message; database failure. (D11)
15. Stored prompt, blocks and event are sealed; both run rows agree on status and trigger. (T6)
16. Receipt: answered within 60 s, not answered, run failed. (D12)

## Traps
- `external_messages.runId` and steering refer to `runs`, not to the worker's table. A run without its `runs` row cannot be mirrored back.
- "YES please" is an ordinary message.
- The joining of waiting messages into a run is done by TOOL-8 and TOOL-10; this package only writes the rows.

## Open points
None.
