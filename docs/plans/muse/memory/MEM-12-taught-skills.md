# MEM-12 · Teaching a bot by showing it

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T2 (computer status, boot, control; `bins/api/src/rpc_computer2/`), TOOL-2 (`rakazo_db::run_history`: message and event writing), MEM-8 (`space_hold`) |
| Grade | **B**: a job, outside calls to a computer, several locks |
| Size | 10 procedures and one job; about 1,500 new lines without tests |
| Files you may create or edit | create `crates/core/src/teaching.rs`, `crates/db/src/taught_skills.rs`, `crates/db/src/taught_skills/{read,recording,finish,card}.rs`, `bins/api/src/rpc_taught_skills_pg.rs`, `bins/worker/src/teaching.rs`, `bins/api/tests/pg_taught_skills.rs`, `bins/worker/tests/pg_teaching.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod teaching;` · `crates/db/src/lib.rs`: `pub mod taught_skills;` · `bins/api/src/lib.rs`: `mod rpc_taught_skills_pg;` · `bins/api/src/app.rs`: mount for `BtsStore::Postgres` · `bins/api/src/pg_procedures.rs`: the 10 names · `bins/worker/src/lib.rs`: `mod teaching;` · `bins/worker/src/dispatch.rs`: register `skill.teaching-expire` · in `bins/api/src/rpc_computer2/` one call where a control lease ends (F5) and one in `computer/input` (N4) |

## Scope

`skills/list`, `get`, `start`, `stop`, `appendEvent`, `snapshot`, `updateDraft`, `save`, `testRun`, `remove`; the job `skill.teaching-expire`; the function every release of a computer calls. Not here: how a run uses a taught skill (MEM-13), taking and giving back control itself (T2).

## Today in Rust

In memory: start, stop, updateDraft, save, testRun in `bins/api/src/rpc_skills2.rs` (806-958), list and get in `rpc_rrsm.rs`, appendEvent, snapshot, remove in `rpc_registry_fill.rs` (342-344). Pure functions that are right but private: `build_playbook_from_recording` (220), `redact_sensitive_text` (147), `describe_pointer`, `describe_scroll`, `format_skill_run_prompt` (400). Copy them to `crates/core/src/teaching.rs` with a `test: bool` argument for the last one; leave the old ones.

## Tables

`taught_skills`: `id`, `"spaceId"`, `"botId"`, `"userId"` (teacher, later the last editor), `"memberUserId"` null (set when taught on a member's own computer of a private bot), `name` default `''`, `goal`, `status` (`recording`, `drafting`, `draft`, `saved`), `recording` jsonb `{events, snapshots, controlLeaseId?}`, `playbook` jsonb, `"startedAt"`, `"expiresAt"`, `"stoppedAt"`, `"createdAt"`, `"updatedAt"`. Not sealed. One recording per bot (per member on a private bot): unique index `taught_skills_bot_member_recording_key` on `("botId", COALESCE("memberUserId", ''))` `WHERE status = 'recording'`. Its violation is 409 `A teaching session is already active` (A 426-431).

## Behaviour

A = `/home/michel/projects/rakazo/apps/api/src/bots/taught-skills.ts`, B = `packages/adapters/src/bots/teaching-session.ts`, R = `packages/db/src/bots/teaching-recordings.ts`.

### Who sees and changes what

| Id | Rule | TS |
|---|---|---|
| V1 | Visible: skills of this space with `"memberUserId"` null, and the caller's own member skills while the bot is in private mode. Else 404. | A 73-89; `packages/db/src/bots/member-threads.ts:61-68` |
| V2 | `stop`, `appendEvent`, `snapshot`: the caller must also be `"userId"`; else 404. | A 314, 451, 465 |
| V3 | `updateDraft`, `save`, and `remove` of a skill that is not recording: own member skill, or a shared bot, or the bot's creator or a space owner; else 403 `Only this bot's creator or a Space owner can change this bot's settings.` | A 95-107; `member-threads.ts:171-209` |
| V4 | Only the teacher receives the recording; everyone else gets `{events: [], snapshots: []}`. `controlLeaseId` is part of the stored recording and of the teacher's answer, as in TS. | A 345-357; B 81-89 |
| V5 | When someone else edits or saves, `"userId"` becomes theirs and the stored recording is emptied. | A 347-349, 489-499 |

### Starting

| Id | Rule | TS |
|---|---|---|
| B1 | `goal` 1 to 4,000. The bot must be found for this member and not archived; the member's own computer row is created if a private bot needs one. | A 376-380 |
| B2 | A recording already exists for this bot and member scope: 409 `A teaching session is already active`. | A 381-387 |
| B3 | The computer is free: another person's live control → 409 `Someone else is using this computer`; a run of another person on this computer (status active, and not a background helper unless it uses the computer now) → 409 `The computer is working for someone else`. | A 216-240; `packages/core/src/runs/run-state.ts:186-193` |
| B4 | The teacher's own runs on this bot (same condition) are cancelled: status `cancelled`, `"completedAt"`, saved state of the run cleared, computer execution leases of these runs expired, their `thread.progress` events deleted. | A 144-165 |
| B5 | A computer that is the person's own machine: 400 `Teaching needs a graphical sandbox computer, not a desktop host`. A computer that does not run is started through T2; still not running: 400 `Computer must be running to teach`. | A 167-208 |
| B6 | B3 again, then control is taken through T2's takeover; the lease id is kept. | A 242-252 |
| B7 | One transaction: lock the bot row, lock the computer row, its `"controlLeaseId"` is still ours (else 409 `Could not take control of the computer`), B2 again, insert: status `recording`, `"expiresAt"` = start + limit, recording with the lease id, playbook built from the goal alone. | A 396-425 |
| B8 | Limit: `TEACH_RECORDING_TTL_MS`, a number of at least 1,000, else 600,000. | `packages/core/src/skills/teach-recording.ts:1-6` |
| B9 | Then: job F6; a snapshot (N3); event `skill.teaching.started {skillId, goal}` in the bot's shared chat if it has one. | A 432-442 |

### Recording

| Id | Rule | TS |
|---|---|---|
| N1 | Every procedure on one skill first ends it if its time is over (F4). | A 315, 371, 452, 466 |
| N2 | `appendEvent`: only while `recording`, else 400 `Teaching session is not recording`. A sensitive event loses `key` and `text` before it is stored. An event equal to a stored one is not added again. Row lock; nothing is written after `"expiresAt"`. | A 446-462; B 159-182, 235-255; `teach-playbook.ts:23-29` |
| N3 | `snapshot`: ask the computer for its active window, without an open transaction; text = window title, or `screen captured`. No computer or a failure: no change. Adds a snapshot and an event `{at, kind: "snapshot", summary}`. | B 184-208, 616-629 |
| N4 | `record_input(scope, input)` for `computer/input`. Finds the teacher's recording on this bot. Input names a `skillId` that is not it: `stale`. None: `idle`. Over time: end it, `stale`. Otherwise check the row under lock, type into the computer without a transaction, then add the event under a second lock. Input marked sensitive with a `skillId` checks once more right before typing. | B 524-614 |
| N5 | How an input is typed: a scroll as an action without a new picture; a single character as text; a named key through the table in `teach-recording.ts:37-65`; everything else as it is. | B 470-515 |
| N6 | The input route: `stale` → answers ok without typing; `recorded` → ok; `idle` → the normal input path. | `apps/api/src/routes/computer.ts:470-520` |

### Ending

| Id | Rule | TS |
|---|---|---|
| F1 | `stop`: draft or saved already → release control if it is still the recorded lease, answer the skill. Not `recording` or `drafting`: 400 `Teaching session is not active`. Else a last snapshot, F2 with reason `stopped`, cancel the job. | A 308-338 |
| F2 | One transaction under the row lock: add the snapshot, build the playbook from goal, events and snapshots, status `draft`, `"stoppedAt"`; in the chat of F3: event `skill.teaching.stopped {skillId, reason}`, a bot message with one block `{kind: skill_draft, skillId, name, goal, playbook, status: draft}`, its event `thread.message.created`, event `skill.draft.created {skillId, name}`. `name` = name or the first 80 units of the goal. | R 37-101 |
| F3 | Chat: the member's chat with this bot for a member skill, else the bot's shared chat. No chat: only the row changes. | R 17-30 |
| F4 | Over time: as F1 with reason `expired`. A skill that is no longer recording: release its lease if it still holds; if it is a draft without a card in the newest 100 bot messages, post the card once (`skill.draft.created` with this id does not exist yet). | B 319-400, 444-468 |
| F5 | `draft_recordings_of_lease(tx, space, lease)`: every recording whose stored lease is this one is finished as F2 with `stopped`, in the transaction that ends the lease. Whoever ends it: also another member's lesson. Call it in T2's release, replace, stop, reset, update and expiry of control. | R 107-142 |
| F6 | Job `skill.teaching-expire {skillId}`, key `skill.teaching-expire:<id>`, due at `"expiresAt"`; runs F4; missing skill: done; paused space: `hold_if_paused`. | `packages/adapter-kit/src/background-jobs.ts:519-521, 572-579`; `runs/wakeups/background-job-handlers.ts:413-415` |
| F7 | Releasing: only if the computer's control is held by a person for this bot under exactly the recorded lease. Afterwards the computer's sleep is planned as T2 does after a release. | B 257-304 |

### After the recording

| Id | Rule | TS |
|---|---|---|
| E1 | `updateDraft`: status `draft` or `saved`, else 400 `Skill is not editable yet`. Writes the playbook and a non-blank name; status stays. | A 479-506 |
| E2 | `save`: else 400 `Finish recording before saving`. Name: given, else stored, else first 80 units of the trimmed goal. Event `skill.saved {skillId, name}` in the chat of F3. | A 508-539 |
| E3 | Both update the newest card of this skill among the newest 100 bot messages of F3's chat (name, playbook, status) and append `thread.message.updated`. | A 254-302 |
| E4 | `testRun`: `saved` or `draft`, else 400 `Skill must be saved or drafted first`; archived bot 404. Private bot: the caller's own chat, created if missing. Prompt: the given one, else the run text with the sentence `This is a safe test run. Do not send, spend, delete, or publish anything.` A task and a run, both `queued`, trigger `skill`, user = caller; wake the run. Answer `{runId}`. | A 541-581; `teach-playbook.ts:230-248` |
| E5 | `remove`: someone else's live recording: 409 `Someone else is teaching this skill`. Delete the row first; for a recording then cancel the job and release control. | A 583-602 |
| E6 | `list`: V1, newest `"updatedAt"` first. | A 361-367 |
| E7 | `teaching_holds_chat(space, user, bot)`: a recording of this bot that is the caller's, or any when the bot is not private. `threads/send` and ending a call answer 409 `Stop teaching first`. | A 113-138 |

## Access

Members of the space. Procedures check the bot as `bots/get` does.

## Transactions and order

Lock order: bot, computer, taught skill, thread. No call to a computer inside a transaction. Starting is a chain: if B7 fails after B6, give the control back under its lease before answering.

## Build steps

1. `teaching.rs` (pure): sanitising, playbook, run prompt, key table, TTL.
2. `taught_skills.rs`: reads; `recording.rs`: insert, append, check; `finish.rs`: F2, F4, F5; `card.rs`: E3. Message blocks and events through TOOL-2's functions, so that they are sealed.
3. API handler; the computer behind the trait T2 uses, so tests use its fake.
4. Job and the calls in T2's files. Put E7 into `threads/send` only if its file is free; else name it in the report.

## Acceptance tests

1. Start on a stopped fake computer: it boots, control is held, one recording, the job is due at `"expiresAt"`. (B5 to B9)
2. Two starts at once: one recording, the other 409, and the control of the winner is untouched. (B2, B7)
3. Another person's run on a bot that shares the computer: 409, and no run was cancelled. (B3, B4)
4. Ten equal events and one other: two stored. A sensitive key: neither key nor text is anywhere in the row. (N2)
5. Stop: draft, one card, three events in order; a second stop changes nothing. (F1, F2)
6. The process dies after F2 and before the release: the job later releases control, and there is still one card. (F4)
7. The clock passes `"expiresAt"`: append answers 400 and the skill is a draft with reason `expired`. (N1, F4)
8. Computer control ended by T2's release: the lesson is a draft in the same commit. (F5)
9. A second member reads a saved skill without its recording; after their edit the stored recording is empty. (V4, V5)
10. A member skill of a private bot: another member gets 404; its card is in the teacher's own chat. (V1, F3)
11. Test run: exactly one queued run with the safety sentence, and it is woken. (E4)
12. Paused space: the job comes back later without using up attempts. (F6)

## Traps

- The order in E5 matters: releasing first would turn the recording into a draft and post a card.
- The lease in the recording is the only link to the control. Never release "the current control of the bot".
- `drafting` is never written any more, but old rows have it.
- `"expiresAt"` is compared with the server clock of the process in TS; use the database clock for both comparison and due time.

## Open points

1. The control lease itself lapses when the viewer stops its heartbeat. T2 has no periodic check for that; until it exists, the job of F6 is what ends such a lesson.
