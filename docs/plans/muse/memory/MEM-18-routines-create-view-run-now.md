# MEM-18 · Routines: rules, views, create, delete, run now, and the row in the chat

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (`rakazo_db::space_changes`), MEM-24 (`expand`), MSG-12 (`rakazo_core::routine_events`) |
| Grade | **B**: scheduling data that other processes read |
| Size | 5 procedures and one shared library; about 1,350 new lines without tests |
| Files you may create or edit | create `crates/core/src/routines/{triggers,ends,view}.rs`, `crates/db/src/routines/{notice,home_chat,write}.rs`, `bins/api/src/routines_pg/{mod,create,views,test_run}.rs`, `bins/api/tests/pg_routines.rs`; edit `bins/api/src/rpc_rrsm.rs` (only `dispatch_routines_pg`: each arm of this package calls `routines_pg`), `bins/api/src/routine_conversations.rs` (only `create` and `test_run`) |
| Shared lines | module lines in `crates/core/src/routines/mod.rs`, `crates/db/src/routines.rs`, and the `bins/api` crate root |

## Scope

`routines.list`, `routines.listForMentions`, `routines.create`, `routines.remove`, `routines.testRun`. Plus the library that MEM-19, 20, 23, 25 and 31 use: trigger rules, end rules, home chat, notice in the chat.

Not here: `update`, `pause`, `resume` (MEM-31); `history`, `stopRun` (already served); `mcpEventServers`, `mcpEventTypes` (MEM-28).

## Today in Rust

- `rpc_rrsm.rs` `pg_routines_list` (1694), `pg_routines_list_for_mentions` (1751), `pg_routines_create` (1789), `pg_routines_remove` (2102), `pg_routines_test_run` (2194), `routine_from_record` (1558), `strict_next` (1617). They read and write the database but leave out V3 to V8, C3 to C9, N1 to N4 and T3 to T6.
- `strict_next` refuses a date equal to the end. The rule is "later than the end" (E1).
- Storage: `crates/db/src/routines.rs` `RoutineRepository`. Cron dates: `rakazo_core::routines::schedule`, `rakazo_db::routines::next_run_at_ms`.

## Tables

`routines` (columns: `/home/michel/projects/rakazo/packages/db/prisma/schema.prisma:2005-2060`; `prompt` is **not** sealed), `bots`, `threads`, `chat_group_members`, `space_members`, `tasks` (`prompt` sealed), `runs`, `messages`, `events`.

## Behaviour

Q = `/home/michel/projects/rakazo/apps/api/src/routines/routines.ts`, R = `apps/api/src/routes/routines.ts`, RC = `packages/contracts/src/routines/routine.ts`, TR = `packages/adapters/src/routines/routine-triggers.ts`, E = `routine-end.ts`, N = `routine-notice.ts`, TH = `routine-thread.ts`, OC = `routine-owner-computer.ts` beside TR.

### Library

| Id | Rule | TS |
|---|---|---|
| E1 | `run_before_end(next, end)`: `None` when `next > end`; equal is kept. | E 17-19 |
| E2 | A routine **repeats** when it has crons that are not the one-time marker, or a watch. It has **ended** when it has an end, is active, has no next date and repeats. | E 13-15, 21-27 |
| E3 | `end_error(routine, end_changed, next_changed, now)`, first match: one-time `A one-time routine ends once it runs.`; does not repeat `Only a repeating schedule or a watch can have an end date.`; has a webhook, Git, chat or email trigger `A routine with webhook, Git, chat or email triggers can't have an end date.`; end changed and not after now `The end date must be in the future.`; end or next date changed and next date later than the end `The end date is before the next run.` No end: no error. | E 29-47 |
| E4 | The end keeps its wall clock when the zone changes; milliseconds stay. A wall clock that a clock change skips moves forward by the gap (`packages/core/src/primitives/time.ts:20-56`). | E 49-53 |
| G1 | `triggers.rs`: which trigger kinds a row has; a condition (`eventFilters`) is allowed only for a kind the row has, and for a watch only when it is an MCP event, or a tool or command with tracked fields. Texts: constants `ROUTINE_EVENT_FILTER_NEEDS_TRIGGER`, `ROUTINE_EVENT_FILTER_NEEDS_TRACK`. | RC 137-196 |
| G2 | Limits of a condition: `contains` at most 10 phrases of 200 characters; `where` at most 5 fields with at most 50 values; email, chat and git accept only their named fields, with the text at the cited line. Use MSG-12's types; add only what it lacks. | RC 49-135 |
| H1 | Home chat of a routine. **Bot in private mode:** the stored group chat while that group is not archived and the bot is a member; else the private chat of `"memberUserId"`, or of `"userId"` when that is null; it is created when missing. **Bot in another mode:** a private routine has none; else the stored chat when it is this bot's or such a group's; else the bot's shared chat. `None` = no chat now. `routine_claim.sql` already holds this rule for the clock; keep both equal and test them against the same cases. | TH 10-67 |
| K1 | Done by database triggers on every `UPDATE` of `routines`; no Rust code repeats it. (a) `"computerPromptHash"` becomes null when the statement leaves it as it was and `name`, `prompt`, `"userId"` or `"botId"` changes, `"inChat"` is true or a watch is set. (b) `"failurePaused"` becomes false when `active` goes from false to true. (c) A new `"userId"` deletes the routine's `routine_items` and sets `"rememberItems"` false. Read a row back with `RETURNING` after the write, so that an answer shows what the triggers did. | `packages/db/prisma/schema.prisma:2019-2022, 2046` |

### Views

| Id | Rule | TS |
|---|---|---|
| V1 | Visible: routines of the bot in the actor's space that are shared, or private and the actor's own. An unknown or foreign bot: the same `NOT_FOUND` as `bots.get`. | R 207-215; Q 318-328 |
| V2 | `listForMentions`: for each requested bot that exists and is not archived: `{botId, routines}`. Others are left out without an error. | R 179-203 |
| V3 | `editable` = the owner is the viewer. `canUseInboundTriggers` = the bot's creator is the viewer. | Q 248-315 |
| V4 | `runsAs {name, isViewer}`: name of the owner as a member of the space; empty when it contains the e-mail address; then the display name, else `Member`. Null when the owner is no longer a member. | Q 248-315 |
| V5 | `useComputer`: only for the viewer's own routine while a computer is paired (`paired_since`, ACC-13) and no refusal other than changed text applies (MEM-31 A3). Value = approved hash is set and there is no refusal. Absent otherwise. Until ACC-13 is in main the field is absent. | Q 193-246 |
| V6 | `scheduleDelayed`: active and `nextRunAt` more than 5 minutes ago. | `packages/core/src/routines/routine-dispatch.ts` |
| V7 | Provider name in its canonical form. A stored field that cannot be read never fails the list: `emailSenders` → null, `eventFilters` → `{}`, `watch` and `watchState` → null, with one log line naming table, column and id. | Q 111-167 |
| V8 | `watchState` never contains the `mcp` part (cursor, seen ids). | `packages/contracts/src/routines/routine-watch.ts:187-209` |
| V9 | `includeActiveRuns`: `activeRunId` = newest active run of the routine in a chat the viewer may see. | R 216-231 |

### Create

Order of the checks is the order of the rows.

| Id | Rule | TS |
|---|---|---|
| C1 | Input as RC 248-320: name 1–80, crons non-empty texts, `messageProvider` 1–50 of `[a-z0-9._-]`, model provider 1–80 trimmed, model id 1–200; defaults `notify` true, `active` false, `inChat` false, zone `UTC`. Issues and texts at the cited lines. | RC 248-320 |
| C2 | Crons that mix the one-time marker with others: `A one-time schedule can't be combined with other schedules.` Active and one-time: `One-shot schedules must be created from chat.` Inactive and one-time is accepted. | Q 40-51; R 257 |
| C3 | Webhook, GitHub or email trigger by someone else than the bot's creator: `FORBIDDEN`, `Only the bot's creator can add a webhook, GitHub, or email trigger to its routines.` | R 259-269 |
| C4 | A watch is validated by its kind: MEM-20 `validate`, MEM-26, MEM-28. A kind whose package is not in main yet: `BAD_REQUEST` `This change trigger is not available on this server.` | R 72-106, 270 |
| C5 | Email trigger: server receives no mail → `This server doesn't receive email.`; bot without address → `Choose an email address for this bot first.` | TR 281-293 |
| C6 | Model: both or neither; usable for this person (MOD-10's check for a routine's model). | R 274 |
| C7 | Next date: crons that repeat are parsed even when inactive, `Enter a valid cron expression.`; active → first date after now, inactive → null; watch and active → now + 2 s. | Q 53-63, 99-109 |
| C8 | `inChat` is false for a watch. `"memberUserId"` = actor when the bot is in private mode. `"threadId"` null. | Q 65-97 |
| C9 | End: E3 with both changes true. | R 281-288 |
| C10 | After the commit: event `routine.created` `{name}` in the bot's chat; signal `routines`; notice `created`. | R 289-297; Q 330-350 |

### Delete and run now

| Id | Rule | TS |
|---|---|---|
| D1 | Any member who sees the routine may delete it. Not found: the isolation answer, 404. One `DELETE`: foreign keys remove its `routine_items` and set `runs."routineId"` to null. Notice `deleted`. | R 656-674; `schema.prisma` `RoutineItem`, `Run.routine` |
| T1 | Access first: routine visible, bot readable, a private routine only while the bot is in private mode, bot has a chat. | Q 353-367 |
| T2 | Chat: the routine's group when H1 gives one, otherwise the bot's chat for this actor. | Q 374-388 |
| T3 | Nonce `routine-run:<user id>:<client nonce>`. An existing run of this space, user, routine and nonce is the answer, whatever chat it is in. | Q 394-422; R 676-697 |
| T4 | Prompt = the stored prompt with the actor's skills expanded (MEM-24 `expand`). | R 698-699 |
| T5 | One transaction: look for the nonce again, task (queued, prompt sealed), check that the bot's chat is still open, read the routine's model **now**, run with trigger `routine`, `routineId`, model pin with `modelPinned` true when a model is set, `lastRunAt` unchanged. | Q 425-460 |
| T6 | Then `run.continue` with key `run:<id>`. Answer `{runId, groupId}`. If the insert fails because of the nonce, answer the run found by T3. | R 700-715 |

### Notice in the chat

| Id | Rule | TS |
|---|---|---|
| N1 | System message in the routine's stored chat, or else H1; no chat → nothing. One block `{kind:"routine_event", change, name, webhook?}`; name cut to 200 UTF-16 units. | N 107-124 |
| N2 | `webhook: true` only when the routine has the webhook trigger and is active, the change is neither `deleted` nor `disabled`, and the bot has a `"webhookSecretId"`. The key itself never enters the message. | N 82-91 |
| N3 | Message and event `thread.message.created` in one transaction under the thread lock; then the thread signal. | N 125-145 |
| N4 | It never fails the change that caused it: log and go on. | N 93-105 |

## Access

As V1. Run now uses the actor's accounts, not the owner's.

## Transactions and order

The database is the clock (MEM-19 W1). Enqueue `routine.wakeup` only through MEM-19's helper when it exists; nothing here depends on a job. Changes first, then event, signal, notice.

## Build steps

1. Core: `ends.rs`, `triggers.rs`, `view.rs` with unit tests. 2. `home_chat.rs`, `write.rs`, `notice.rs`. 3. `routines_pg/views.rs`, `create.rs`, `test_run.rs`. 4. Dispatch arms. 5. Move existing tests, do not copy.

## Acceptance tests

1. Next date equal to the end: accepted; one millisecond later: the last text of E3. 2. Every text of E3 in its order. 3. Condition for a trigger that is not there; for a tool watch without tracked fields. (G1) 4. Three viewers of one routine: owner, creator of the bot, plain member → V3, V4. 5. Row with an unreadable watch and unreadable conditions: list answers, values of V7. 6. MCP state never contains a cursor. 7. A member creates a routine with a webhook on another's bot: `FORBIDDEN`, no row. 8. Creation writes one event, one message with a `routine_event` block; a private bot's routine writes it in the member's private chat only. 9. Any member who sees a routine deletes it; a private one of someone else: 404 and it stays. (D1) 10. Run now twice with the same nonce, at the same time too: one run, one task. 11. The group is archived between the two calls: the second call still answers the first run. 12. Model changed between read and insert: the run has the new model. 13. H1 against `routine_claim.sql` with the same five cases. 14. K1 through the repository's own writes: a new name, prompt, owner, `inChat` and watch each leave the hash null, a new schedule keeps it; switching on clears `failurePaused`; a new owner leaves no items.

## Traps

- Lengths in the contract are UTF-16 units, not bytes.
- `activeRunId` is absent, not null, when nothing runs.
- `rpc_rrsm.rs` also serves the in-memory mode. Leave that path as it is.

## Open points

None.
