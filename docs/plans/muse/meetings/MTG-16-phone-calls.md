# MTG-16 · Telephone calls a bot places for its owner

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases, transaction locks), MTG-12 (default voice connection), TOOL-1, TOOL-2 (a run's messages and events), TOOL-5 (approvals) |
| Grade | **C** (calls to outsiders, the operator's money, approvals). Cases 1-11 are written by Ari or Opus before the run; deep review |
| Size | 3 procedures, 2 web routes, job `phone_call.recover`, 2 bot tools; about 1,450 new lines |
| Files you may create or edit | create `crates/core/src/phone_numbers.rs`, `crates/core/src/telephony.rs` (trait), `crates/db/src/phone_calls.rs`, `crates/db/src/phone_call_cards.rs`, `bins/api/src/rpc_phone_calls_pg.rs`, `bins/api/src/phone_call_http.rs`, `bins/worker/src/phone_calls.rs`, `bins/worker/src/run_tools/phone_calls.rs`, `bins/api/tests/pg_phone_calls.rs`, `bins/worker/tests/pg_phone_call_tools.rs`; edit `crates/adapters/src/telephony.rs` |
| Shared lines | `lib.rs` of core, db, api, worker: module lines · `pg_procedures.rs`: `phoneCalls/transcript`, `phoneCalls/end`, `phoneCalls/say` · `app.rs`: mount `phone_call_http::router` when telephony is configured · worker `main.rs`: register `phone_call.recover` · `run_tools/mod.rs` between the area comments: `phone_calls::register` · `crates/db/src/queue.rs`: `cancel_in(tx, key)` when it does not exist yet |
| Mount | The three procedure paths are in `bins/api/src/rpc_voice2.rs` (`build_router`). The two web routes are new. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**S** = `packages/adapters/src/phone-calls/phone-call-service.ts`, **C** = `packages/adapters/src/phone-calls/phone-call-cards.ts`, **T** = `packages/adapters/src/providers/telephony/twilio/twilio-telephony.ts`, **F** = `packages/adapters/src/phone-calls/telephony-provider.ts`, **R** = `apps/api/src/phone-calls/phone-call-routes.ts`, **A** = `packages/adapters/src/phone-calls/phone-call-tool-access.ts`, **K** = `packages/contracts/src/phone-calls/phone-calls.ts`.

## Scope

`phoneCalls/transcript`, `end`, `say`; `POST /api/phone-calls/events`, `POST /api/phone-calls/inbound`; job `phone_call.recover`; tools `place_call`, `read_phone_call`; the card of a call in the chat; the run that tells the bot the result.

Not in it: the audio socket and the talking agent (MTG-17). **Until MTG-17 is in main `place_call` is never offered**, because an answered call would be silent. The service has `set_bridge_ready(bool)` for that, default false; the tests set it.

## Today in Rust

`crates/adapters/src/telephony.rs` is used by nothing. Keep: the wire format, `stream_twiml`, signature, form builders, SID checks, limits, the emulator, `TwilioConfig::from_env`. Change: its trait cannot be used as `dyn` and has no abort; the body limit is checked after the whole body was read; the shared HTTP client's text goes into errors.
`crates/core/src/approvals.rs` already lists `place_call`. `rpc_voice2.rs` has an emulator of the life cycle in memory; leave it.

## Tables

- `phone_lines`: `id, spaceId, userId, provider, externalId, number, createdAt`; unique `(provider, externalId)`, `(userId, provider)`.
- `phone_calls`: `id, spaceId, userId, botId, threadId, runId, lineId` null, `provider, externalId` null, `toNumber, toLabel, goal, facts, language` null, `status, endReason` null, `outcome` null, `transcript` (jsonb list), `streamTokenHash, maxSeconds, connectedAt, endedAt, createdAt`; unique `(provider, externalId)`.
- By cascade a call goes with its space, bot, chat or person, a line with its space or person; a deleted line leaves `lineId` null. `runId` has no foreign key.
- Sealed for `userId`: `toNumber`, `toLabel`, `goal`, `outcome`, `facts`, `transcript` (`packages/db/src/encryption/content-encryption.ts:110-123`).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| H1 | Configuration: `TELEPHONY_PROVIDER` empty → no calls at all; `emulator` not in production; `twilio`; else start-up error "Unknown telephony provider". Public origin: the published inbound origin, else `API_URL`; it must be https except with the emulator. | F:10-52 |
| H2 | Spaces: `TELEPHONY_SPACE_IDS` as a list; `*` means all; **empty means none**; the emulator serves all. Limits 50 numbers, 10 calls per day and person, 60 minutes. | F:54-80 |
| H3 | Numbers: only full US and Canadian ones, no emergency and N11 service numbers, no refused area codes, no exchange 976; result `+1…`. The seven messages and the code list word for word. | `packages/core/src/phone-calls/phone-number.ts:6-79` |
| H4 | `read_phone_call` is offered: calls possible in this space, the run's person owns the bot, not a group, not a channel, not another member's chat, not a background run. | A:31-38 |
| H5 | `place_call` is offered: H4, a run the owner started, not during a voice call, and the default voice connection of the person can hold a live conversation (today only `openai`). | A:51-69 |
| H6 | Input: `to` ≤ 40, `name` ≤ 80, `goal` ≤ 600, at most 12 facts (label ≤ 60, value ≤ 200), language 2-35 letters, spaces, hyphens; all trimmed. Wrong: "place_call needs to, name, goal, and at most 12 facts as {label, value}.". | S:93-127; K:26-29 |
| H7 | Before the approval the input is brought into its final form; the card shows exactly that; the approved call uses **the stored input**, not a new one of the model. The card is valid once. Title and lines as S:130-147. | `packages/adapters/src/runs/tools/run-tool-request.ts:621-625, 784-793`; S:118-147 |
| H8 | Approval: in "ask" and "auto" a person answers every time; no rule and no reviewing model replaces it. In "never ask" it runs without a card only in a run the owner started into which nothing from outside came; otherwise it is refused. | `packages/core/src/runs/action-approval.ts:111-119, 869-892`; `run-tool-gate.ts:451-457` |
| H9 | The call's id is made from the effect's key (SHA-256 of `place_call:<key>`, formed as a UUID). An existing call is returned and nothing is dialed again. | S:166-170, 235-240 |
| H10 | Daily limit: calls of the person in the last 24 hours, in all spaces, failed ones included: "You can place at most N calls a day.". Checked before a number is bought, and again in the transaction under the lock `phone-call-daily` + user id (pair form). | S:241-245, 262-274, 366-374 |
| H11 | The person's number is used again. The first call buys one, within the operator's limit: "This deployment has no phone numbers left to give out." / "A phone number could not be set up. Try again later.". When another call bought one at the same time, theirs is used and this one given back. | S:376-424 |
| H12 | One transaction: the call (`dialing`, hash of a new 32-byte token), the bot's message with the card (nonce `phone-call:<id>`, unread), event `thread.message.created`, and the recover job in 105 s. All under the run's lease. | S:259-325 |
| H13 | Then the provider is called: 45 s of ringing, time limit in seconds, the audio address with call id and token, 30 s deadline. Failure: the call ends as `failed` without waking the bot, and the tool says "The call could not be placed. Try again later.". | S:336-354 |
| H14 | The provider's id is stored only while none is stored. If the call has ended in between, it is hung up. If storing fails, it is hung up and the error goes on. | S:355-362, 426-448 |
| H15 | Status callback: unknown or ended call, or ringing: nothing. Answered: only from `dialing` to `connected`. Else the end, with the reason table S:172-181. | S:450-507 |
| H16 | End, exactly once: lock thread, then call; keep a reason already stored; `completed` within 5 s of the limit becomes `time_limit`; outcome at most 2,000 characters; duration given or measured; recover job removed; card and event; task and run (trigger `phone_call`, nonce `phone-call-wake:<id>`) with the prompt of `wakes.prompt.ts:22-24`. **In a paused space** the database refuses the run: end the call with everything except task and run. Check first; if the trigger still refuses (`RKZ01`), roll back and repeat the end once without them. **Intended difference from TS** (decided): a call that is over must not be shown as live; in TS the refused run undoes the whole end until the pause is over. The bot is not woken later; it can read the result with `read_phone_call`. | S:565-676 |
| H17 | `phoneCalls/end`: own, live call; otherwise success without effect. The reason `ended_by_user` is stored first, then the hang-up (15 s). If that fails, the reason is taken back and the error returned. | S:688-726 |
| H18 | `phoneCalls/transcript`: own call in this space, else 404 "That call was not found.". An unreadable transcript counts as empty in TS; in Rust it is an error (common rules). | S:728-741 |
| H19 | `phoneCalls/say`: 1 to 1,000 characters; 404; 409 "The call has ended."; 409 "The call has ended or its transcript is full."; then a signal to the process that holds the call. | S:794-813; K:57-68 |
| H20 | Transcript: at most 600 lines, of which the last 50 are only for the person. Read, extended and written whole under the row lock. The card's count only grows. | S:509-527; C:50-118 |
| H21 | Card: changed under the thread lock, event `thread.message.updated`, not after the end, except for the line count. | C:25-87 |
| H22 | `read_phone_call`: only from the chat the call was placed in, of the same bot and person; else "No call with that id.". Text of the other side is outside text. | S:743-782 |
| H23 | Recover: no row, or ended → nothing. `ended_by_user` → hang up and end. Lease alive → again in 45 s. No provider id → `failed`. Provider: gone → `completed`; over → its reason; ringing → again; live → new token, again in 45 s, audio pointed here (`redirect`). | S:815-878 |
| H24 | The job also runs in a paused space. Without a configured provider it fails and is repeated. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:433-438` |
| H25 | Web routes: body ≤ 64 KiB (413); signature over **our** address, not the one received (401); status 204; a call to our number gets the spoken text of S:49-50. | R:32-54; T:148-159, 213-235 |
| H26 | Provider errors carry status and number only, never its text. Redirects are refused. A hang-up that meets 404 or an ended call is fine. | T:120-136, 161-205 |
| H27 | Without telephony the three procedures answer 404 "Phone calls are unavailable.". | R:9-12 |

## Access

Procedures: person **and** space of the caller in the `WHERE`; other people of the space, also its owner, see nothing. The web routes have no session: only the signature counts. Tools: H4, H5, H22.

## Transactions and order

Daily check → number → transaction H12 → provider → H14. No provider call in a transaction. Lock order always: person's daily lock, thread, call. The run that was created in H16 is put into the queue in the same transaction.

## Build steps

1. `phone_numbers.rs`. 2. Object-safe trait with boxed futures and a cancellation signal; move provider and emulator to it; limited reading.
3. Repository: create, observe, end, lines. 4. Service with recover. 5. Handlers, web routes, job. 6. Tools with `prepare` (H7).

## Acceptance tests

Emulator and a loopback provider server; cases also from `phone-call-service.postgres.test.ts` and `twilio-telephony.test.ts` of TS.

1. Approved call: rows, sealed columns, card, event, one request to the provider. 2. The same effect twice and at the same time: one call. (H9)
3. 15 calls at once with a limit of 10: 10 reach the provider. (H10) 4. Two first calls at once: one line remains, the other is given back. (H11)
5. What the card showed is what was dialed, although the model's second input differs. (H7) 6. Approval in all three modes, with a rule "always", in a run with outside content. (H8)
7. Every number class of H3. 8. `end`, the callback and recover at the same moment, 50 rounds: one end, one wake run. (H16) In a paused space, also when the pause comes between check and insert: the call and its card are ended, the recover job is gone, no task and no run. (H16, H24)
9. `end` while dialing, before the provider id exists; hang-up fails. (H14, H17) 10. Other member, other space, owner of the space, signed out: all three procedures; other chat for the tool. (H18, H22)
11. Web routes: no, wrong and right signature; changed body; repeated callback; foreign call id; 64 KiB and one more. (H25)
12. Recover: every row of H23. 13. 551st and 601st line. (H20) 14. A late "answered" after hold and after the end. (H15)
15. `TELEPHONY_SPACE_IDS` empty, list, `*`. (H2)

## Traps

- The signature covers repeated fields too. Read the form into a list, not a map; `+` is a space.
- Comparing names for the signature is by code units in TS and by bytes in Rust; equal for the provider's ASCII names.
- The provider may call back before the row has its id. The unknown callback is then lost; recover settles the call.

## Open points

- Deleting a person or a space deletes the line's row, but nobody gives the number back to the provider, in TS neither. It is then no longer counted for H2's limit.
