# MEM-23 · Tool: create a routine

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-25 (`target.rs` P1, `tool_view.rs`), MEM-18 (`ends`, `triggers`, `write`, `notice`), MEM-19 (`schedule_wakeup`), MEM-20 (watch schema, `validate`), MSG-12 (`routine_events`), T4 (key of a bot), TOOL-5 (approval), TOOL-17 (desktop command guard). MEM-26, 27, 28 add watch kinds by themselves. |
| Grade | **C**: what a model writes here runs later with a person's accounts. The tests marked † must exist and fail before the implementation. |
| Size | 1 tool and the readers MEM-33 shares; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/core/src/routines/{tool_timing,tool_events,tool_watch}.rs`, `bins/worker/src/run_tools/routines/{create,create_schema,webhook_key}.rs`, `crates/db/src/bot_webhook_keys.rs`, `bins/worker/tests/pg_routine_create_tool.rs`; edit `bins/worker/src/run_tools/routines/mod.rs`, `bins/api/src/rpc_bots2/pg/credentials.rs` (only `store_webhook_secret`, 276-345) |
| Shared lines | module lines in `crates/core/src/routines/mod.rs` and `crates/db/src/lib.rs` |

## Scope

`schedule_create`. Library for MEM-33 and for `create_child_routine` (TOOL-28): timing from arguments, events from arguments, watch from arguments, `plan_create` and `insert`.

## Today in Rust

No tool. Reuse: `cron_from_preset`, `next_cron_date`, `is_one_shot_routine_cron`, `uneven_interval`, `ONCE_ROUTINE_CRON` (`crates/core/src/routines/schedule.rs`); `wall_time`, `instant_of_wall_time`, `valid_timezone_or_utc` (`crates/core/src/primitives/time.rs`); `is_valid_time_zone` (`crates/contracts/src/account.rs:88`); key of 32 random bytes and the transaction around it: `credentials.rs:276-345`.

## Tables

`routines`, `bots`, `"user"` (`timezone`), `messaging_identities`, `bot_email_addresses`, `secrets`, `threads`, `events`.

## Behaviour

Paths below `/home/michel/projects/rakazo/packages/adapters/src/`: ST = `tools/schedule-tools.ts`, SW = `tools/schedule-watch.ts`, SI = `tools/schedule-intervals.ts`, TR = `routines/routine-triggers.ts`, RT = `runs/tools/run-tools-tasks.ts`, RQ = `runs/tools/run-tool-request.ts`, D = `tools/builtin-work.tool-definition.ts`. TM = `/home/michel/projects/rakazo/packages/core/src/primitives/time.ts`. All errors are `{"error": "<text>"}`.

### Definition

| Id | Rule | TS |
|---|---|---|
| O1 | Description and schema word for word: six branches under `oneOf`, each with its own timing fields, the others only null or blank; `on`, `startAt`, `endAt` only where the cited function allows them. Build it with one function like TS. | D 14-193 |
| O2 | When `create_child_routine` is offered and the bot has teammates, the description has the extra half sentence. | D 183-195; `run-tool-selection.ts:397-402` |
| O3 | TOOL-1's schema check must not refuse what these rules explain better: a call that matches no branch goes on to the rules, which give the text. Register with an object-only schema for the check and the full one for the model. | ST 106-117 |

### Reading the timing (`tool_timing.rs`, pure)

| Id | Rule | TS |
|---|---|---|
| T1 | A value is **given** when it is not null, not missing and not a blank text. `0` and `false` are given. All fields that are not given are dropped first. | ST 107-145 |
| T2 | Repeat fields: `cron, every, unit`. One-time fields: `runAt, delayMinutes, delaySeconds`. Both: `Provide either a repeating schedule or a one-shot time, not both.` None: `Provide cron, every/unit for repeating schedules, or runAt/delayMinutes/delaySeconds for one-shot.` `cron` with `every` or `unit`: `Provide exactly one timing method: cron, or every and unit, not both.` | ST 159-188 |
| T3 | One-time with `startAt`: `startAt is only for repeating schedules.` More than one: `Provide exactly one of runAt, delayMinutes, or delaySeconds for a one-shot schedule.` | ST 189-204 |
| T4 | Delay: a number (a text that is a number counts), finite, not negative: `delaySeconds must be a non-negative number.` / `delayMinutes must be a non-negative number.` Too large for a date: `The delay is too far in the future.` `runAt`: T9, `runAt must be a valid ISO datetime.` Not after now: `One-shot schedules must run in the future. <now>`. Result: the one-time marker and the instant. | ST 205-229 |
| T5 | `<now>` = `It is now <local text of MEM-25 V1> in <zone>.` | ST 291-298 |
| T6 | `startAt`: T9, `startAt must be an ISO date or datetime.`; before now: `startAt is in the past; omit it to start now. <now>`. The first run is the first match at or after it: search from `startAt` − 1 ms. | ST 231-243 |
| T7 | `cron`: trimmed; the one-time marker: `Use runAt, delayMinutes, or delaySeconds for one-shot schedules.`; not five parts: `cron must be a 5-field cron expression.`; minute step `*/0`: `minimum interval is 1 minute`; no date found: `cron must be a valid 5-field cron expression.` | ST 245-262, 309-321 |
| T8 | `every`: whole and above 0, `every must be a positive whole number.`; `unit` `seconds`: `minimum interval is 1 minute`; unknown: `unit must be "minutes", "hours", or "days".`; above 60 minutes, 24 hours, 31 days: the text of SI, which names the nearest intervals that work. Port SI with its cases. Cron from `cron_from_preset`. | ST 264-289; SI 11-35 |
| T9 | Date reader: ISO date, or date and time with `T` or blank, seconds and fraction optional, offset `Z`, `+05`, `+0530`, `+05:30` optional. Real calendar values only. Without an offset: wall clock of the zone; a time skipped by a clock change moves forward by the gap; milliseconds are kept (rounded down). A date alone = 00:00; for an **end** = 23:59:59.999. | TM 12-63 |
| T10 | Zone: given → must be valid, else the text of the contract's time-zone rule. Not given → the account's zone, `UTC` when it is empty or unknown. | ST 416-434, 681-686 |

### Reading the events (`tool_events.rs`, pure)

| Id | Rule | TS |
|---|---|---|
| E1 | `on` as an object or its JSON text: else `on must be an object like {"webhook":true}.` Unknown key: `on takes webhook, git, chat or email, not <key>.` | TR 405-423 |
| E2 | Each trigger is a bare value, or an object with its value (`app` for chat, `senders` for email, none for webhook and git) and `contains`, `where`. Other field: `on.<t> takes [<key>, ]contains and where, not <field>.` Value missing: `on.<t> needs <key> beside its condition.` | TR 343-367 |
| E3 | `contains`: a text or a list of texts. `where`: object of one value or a list of texts, numbers, yes/no. All trimmed, blanks and repeats dropped, names merged after trimming, blank fields left out. Limits and named fields of MSG-12/MEM-18 G2. Texts `on.<t>.contains is up to 10 words or phrases, each at most 200 characters.`, `on.<t>.where is up to 5 fields, each with up to 50 values, like {"subject":["invoice"]}.`, `on.<t>.where takes <names>, not <field>.` A field named `__proto__`: the `where` text. An empty condition is none. | TR 303-341, 369-387 |
| E4 | `webhook`, `git` not yes/no: `on.webhook and on.git are true or false.`; `chat` not a text or over 80: `on.chat is the name of a connected chat app.`; `email`: `on.email is "owner" or "domain".` Blank = absent. A condition on a trigger that is off is dropped. | TR 437-468 |
| E5 | `canonical_events`: only the triggers that are on, in the form of MEM-25 V2; none on → `{}`; not given → not given. This form goes into card, effect and handler. Error before the card: code `schedule_events_invalid`. | TR 473-493; RQ 512-517 |
| E6 | One-time timing with events: `A one-time schedule takes no events (on).` | ST 346-350 |
| E7 | Against the database: bot missing or archived `Bot not found.`; the run's person is not the bot's creator: `Only the bot's creator can start its routines from events.`; chat: no linked app `This bot is not connected to a chat app. The user connects one first.`, another one `This bot's chat app is <name>, not <given>.` (id or display name, ignoring case); email: MEM-18 C5. | TR 511-549; ST 351-357; `packages/core/src/messaging/messaging-providers.ts:116-126` |

### Reading a watch (`tool_watch.rs`)

| Id | Rule | TS |
|---|---|---|
| W1 | With `watch` no other timing field and no `startAt`: `A watch takes no schedule: it checks every watch.everyMinutes minutes (5 to 1440). Call again without <a, b or c>.` | SW 15-25 |
| W2 | JSON text accepted; else `watch must be an object like {"kind":"files","paths":["inbox/"]}.` Schema of MEM-20; its messages joined with `; `. | SW 27-42 |
| W3 | `contains`, `where` as in E3 with the label `watch`; only for an MCP event, or a tool or command with `track`: `watch.contains and watch.where need a tool or command watch with track.` | TR 389-396 |
| W4 | Then MEM-20 `validate` for the kind; its user text is the error. MCP: MEM-25 E2. Not merged yet: MEM-18 C4's text. A database or programming error is never shown: `ToolError::Storage`. | ST 907-923 |

### Create

Order of the rows.

| Id | Rule | TS |
|---|---|---|
| C1 | Before any card and again in the handler: a watch with a command that TOOL-17's desktop command guard refuses gives the guard's text; then C2 to C6 without W4. Code `schedule_create_refused`. A refused call shows no card. An approved replay goes to the handler, which checks all again. | RT 51-78; RQ 518-523; ST 838-888 |
| C2 | `name is required.` `prompt is required.` (after trimming). Name limit 80 as in the app: `name must be at most 80 characters.` | ST 666-670 |
| C3 | Among the bot's active routines, all members' private ones counted: same name (trimmed, ignoring case) in the same scope (this member's private ones; otherwise shared ones with the same chat): `An active routine named "<name>" (<id>) is already scheduled. Do not create it again; update or cancel it to change it.` Then 50 or more: `This bot already has 50 active routines. Cancel one before adding another.` | ST 607-641 |
| C4 | Zone, then events (E), then timing or watch. Only events and no timing: crons empty, no next date; with `startAt`: T3's text. | ST 681-703 |
| C5 | `endAt`: `endAt must be an ISO date or datetime, or "none" to remove the end.`, `none` = no end; then MEM-18 E3 with both changes true. Each of these errors gets `<now>` added. | ST 300-307; `routines/routine-end.ts:55-77` |
| C6 | `inChat` true only when it is exactly `true`; with a watch always false. | ST 821-832, 941-960 |
| C7 | Row: owner = the run's person; chat = the run's chat, or null and `"memberUserId"` in a private chat; `notify` true, active; next date of the timing, for a watch now + 2 s. | ST 739-765, 946-968 |
| C8 | Webhook or git trigger: the bot gets a key when it has none (K1). | ST 360-396 |
| C9 | After the commit: `schedule_wakeup`; event `routine.created` `{name}` in the chat; signal `routines`; notice `created`. Their failure is logged and does not change the answer. | ST 774-806 |
| C10 | Answer: `{ok:true, routineId, name, cron, nextRunAt, oneShot, <MEM-25 V1>, on?, setup?, chatNote?}`; `cron` absent without one. `setup` with webhook or git, `chatNote` with chat: the two constants of `routines/routine-triggers.prompt.ts`. Watch: `{ok, routineId, name, watch (with its condition), endAt?, note, on?, …}`, note `Takes a first reading now, then checks every <n> minutes and runs only when it changes.` | ST 399-406, 807-817, 1003-1013 |

### The key of the bot

| Id | Rule | TS |
|---|---|---|
| K1 | Seal a new key before the transaction. In the routine's transaction, with the bot's row locked FOR UPDATE: a key is there → keep it and drop the new one; else insert the `secrets` row (kind `webhook`, creator, space), set `"webhookSecretId"`, write the same audit and security event as `credentials.rs:230-274`. Move that SQL into `crates/db/src/bot_webhook_keys.rs` and let the API call it. | TR 551-606 |
| K2 | The key never reaches the model, the effect row, a log or the chat. The function returns only whether a key exists now. | ST 380-381; `routine-triggers.prompt.ts:2-3` |
| K3 | No encryption key configured on a server that needs one: `Webhook keys are not available on this server.`, before anything is written. | ST 363-371 |

## Access

`begin_thread_write` on the run's chat: space, membership, run lease. E7 decides about triggers. The approval rules are TOOL-5 T5-4, T5-10 and TOOL-36 P17; this package gives them `asks_events(args)`, `watch_kind(args)` and `names_site(args)` and does not decide itself. `effect_request` = the arguments with the canonical `on`.

## Transactions and order

W4 and sealing first (they may call out) → transaction: thread lock → account row FOR SHARE when the zone is taken from it, and the timing computed again in that zone → bot row FOR UPDATE, C3 again → key → routine → `external_effects::complete_in` → commit → C9. The bot lock makes 50 and "same name" hold when two runs create at once.

## Build steps

1. `tool_timing.rs` with the SI and TS timing cases as tables. 2. `tool_events.rs`, `tool_watch.rs`. 3. `create_schema.rs`. 4. `bot_webhook_keys.rs`. 5. `create.rs`: `plan_create(args, now, zone)` pure, `insert`. 6. `prepare`, registration.

## Acceptance tests

1. † A run whose person is not the creator asks for each of the four triggers: E7's text, no row, no key. 2. † In a private chat: the routine is this member's, no chat stored; no other member's list shows it. 3. † Padding, unknown keys and a condition on a switched-off trigger in `on`: the stored request and the card hold only the canonical form. 4. † The key is in no answer, effect row, message or log line; two creations at the same time make one key; an existing key stays. 5. † An approved request replayed after the creator's right went (bot now someone else's): refused. 6. Every text of T2 to T8, with `0`, `""`, null. 7. SI: 90 minutes, 1440 minutes, 36 hours, 45 days. 8. T9: `2026-02-30`, `+05`, the skipped hour in Berlin, an end date alone. 9. Two runs create the 50th and 51st at the same time: one error. Same name at the same time: one row. 10. Account zone changed between check and insert: next date in the new zone. 11. Crash after the commit, call repeated: one routine. 12. Watch with `cron` and `startAt`: W1 names both. 13. End before the first run; end with a webhook; one-time with an end. 14. Wakeup queue down: the routine exists and MEM-19's tick fires it. 15. Events only: no next date, no wakeup.

## Traps

- C1's check of C3 and the one under the lock are both needed: the first avoids a card, the second decides.
- `Number("")` never happens after T1, but `"10"` is a valid number and `"10m"` is not.
- Serialise `cron` as absent, not null, for an events-only routine.

## Open points

- C2's name limit is not in the TS create path (only in the app and in the update). It is added so that the app can save the routine again.
