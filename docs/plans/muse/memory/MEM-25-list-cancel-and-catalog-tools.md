# MEM-25 · Tools: list and cancel routines, look up MCP events, and the task catalogue

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1; MEM-18 (views, notice, delete), MEM-32 (`paused_run_errors`), MEM-27 K4 (`model_safe_state`), MEM-28 (`McpEvents`), MEM-11 and MEM-12 (skills), T6 (scratchpad repository). Runs before MEM-23 and MEM-33. |
| Grade | **B**: a model deletes rows, and a list must stay inside the chat's view |
| Size | 4 tools; about 750 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/routines/{mod,target,list,cancel,events,catalog}.rs`, `crates/core/src/routines/tool_view.rs`, `bins/worker/tests/pg_routine_list_tools.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: one `mod` line, one line in the areas block; `crates/core/src/routines/mod.rs`: one module line |

## Scope

`schedule_list`, `schedule_cancel`, `schedule_events`, `task_catalog`. Also what MEM-23 and MEM-33 share with them: whose routines a call reaches (G), the checks before a call (P), the description of a routine's timing (V).

## Today in Rust

None of the four exists. `crates/core/src/routines/schedule.rs` has `format_cron` and `is_one_shot_routine_crons`. `crates/db/src/routines.rs` has a SQL fragment for visibility (`visible_where`, 98) and `delete_visible` (646).

## Tables

`routines`, `bots`, `threads`, `routine_items`, `runs`, `scratchpad_items`, `taught_skills`, `agent_skills`, `steering_messages`, `messages`.

## Behaviour

Paths below `/home/michel/projects/rakazo/packages/adapters/src/`: ST = `tools/schedule-tools.ts`, SV = `tools/schedule-update-view.ts`, RT = `runs/tools/run-tools-tasks.ts`, RQ = `runs/tools/run-tool-request.ts`, TG = `routines/routine-target.ts`, TR = `routines/routine-triggers.ts`, F = `tools/fleet-tools.ts`, TC = `tasks/task-catalog.ts`, D = `tools/builtin-work.tool-definition.ts`.

### Definitions and offer

| Id | Rule | TS |
|---|---|---|
| O1 | Name, description and input schema word for word. `schedule_events` is declared read only. | D 199-205, 381-396, 447-460 |
| O2 | `schedule_list`, `schedule_events`, `task_catalog` are reads: no effect row, may run beside other reads. `schedule_cancel` is a sequential effect. | `runs/tools/run-tool-selection.ts:69-80`; RT 291-306 |
| O3 | Not offered in a run started from a shared channel: all `schedule_*` and `task_catalog`. | `run-tool-selection.ts:376-396` |

### Checks before a call (`prepare`, used by all five `schedule_*` tools)

In this order. P3 to P8 are the checks of TOOL-21 (`checks.rs`) with the texts for routines: call them if that package is merged, otherwise write them here and TOOL-21 takes them over.

| Id | Rule | TS |
|---|---|---|
| P1 | The run came from a shared channel, or it has taken in a steering message whose blocks contain one of kind `channel_message`: code `shared_channel_tool_unavailable`, `This tool is unavailable after a shared-channel message.` Blocks are sealed: open them, then look. | RQ 470-486 |
| P2 | `bot_id` equal to the own bot (trimmed): drop `bot_id` and `bot_name`; the call is about the own routines. | RQ 524-529 |
| P3 | `bot_id` or `bot_name` given for list, update or cancel: the call is about **another bot's** routines. In a private chat: `private_chat_other_bot`, `A private chat reaches only this bot.` | RQ 530-535; TG 8-13 |
| P4 | Another bot's routines, called by a helper: `helper_bot_management`, `Helpers cannot use bot management tools.` | RQ 541-543 |
| P5 | Read `"fleetManagement"` of the own bot now, not from the start of the run. Off: `tool_disabled`, `Bot management is off for this bot, so it reaches only its own routines.` | RQ 544-555 |
| P6 | Run not started by the owner and not of a kind whose approval cards expire: `run_not_owner_started`, `Bot management tools need a run you started.` "Unattended" below means: not started by the owner and of such a kind. | RQ 556-558 |
| P7 | Held for approval, and no allow rule applies: a list when unattended; an update or cancel when unattended or after text from outside. | RQ 559-573 |
| P8 | Not an approved replay: resolve the bot (G2), keep `bot_id` and `bot_name` of the answer in the arguments, so that the card names it and a replay acts on the id. The own bot by name: drop both. Errors: code `bot_management_request_invalid`. | RQ 574-588 |

### Whose routines

| Id | Rule | TS |
|---|---|---|
| G1 | Own bot: in a group, update and cancel reach only routines whose `"threadId"` is the group's chat; a list shows all and marks them (L4). Another bot: all its chats. | TG 18-47 |
| G2 | Active bots of the space only, by `bot_id` or by exact `bot_name`. Texts: both → `Pass bot_id or bot_name, not both.`; none → `Pass bot_id or bot_name.`; `No bot with id "<id>". Call list_fleet for ids.`; `No bot named "<name>". Call list_fleet and pass bot_id.`; `More than one bot is named "<name>". Pass bot_id instead.` If TOOL-21 is merged, use its function. | F 1239-1263 |
| G3 | Visible to the run: shared routines; in a private chat of a bot in private mode only that member's private ones. A run never sees another member's private routine, and a shared or group run sees none. Same rule as MEM-18 V1 with the run's private member instead of the actor. | RT 81-90; `packages/db/src/bots/member-threads.ts` `routineVisibleWhere` |

### List

| Id | Rule | TS |
|---|---|---|
| L1 | Newest `"createdAt"` first, active and inactive. Per routine: `routineId, name, prompt, crons, inChat, active`, `lastRunError` (MEM-32 P5, only when there is one), `nextRunAt` or null, `oneShot`, `model {provider,id}` when both are set, then V1, then L2, then L3, then L4. | ST 1018-1059 |
| L2 | Triggers: `watch` as stored, with its condition merged in; `on` (V2) when it has an event trigger. Conditions that cannot be read: `watch` and `eventFilterError: "The routine's event conditions cannot be read."`, one log line per row. Neither watch nor events: nothing. | TR 235-256 |
| L3 | With a watch: `lastCheck` = MEM-27 K4 of the stored state. Never the raw state. | ST 1050-1052 |
| L4 | In a group: `inThisChat` per routine, and first in the answer `note`: `inThisChat marks the routines this group chat can change; change the others from the bot's own chat.` | ST 1038, 1053, 1061-1062 |

### Description

| Id | Rule | TS |
|---|---|---|
| V1 | `describe_timing`: `timezone`; `schedule` = `format_cron` of each cron, joined with `; `, absent without crons; `nextRun` = local text or null; `endAt` = local text, absent without an end. Local text: `Monday, 2026-12-14 09:00 (UTC+01:00)`, English weekday, 24 hours, `UTC+00:00` for zero. | SV 8-21; `runs/assembly/current-time.prompt.ts:67-89` |
| V2 | `events_view`: `webhook: true`, `git: true`, `chat: "<app name>"`, `email: "owner"|"domain"`; with a condition an object: `{contains?, where?}` for webhook and git, `{app, …}`, `{senders, …}`. Absent triggers are left out. | TR 205-233 |

### Cancel

| Id | Rule | TS |
|---|---|---|
| X1 | Neither `routineId` nor `name` after trimming: `Provide routineId or the exact schedule name to cancel.` An id wins over a name. | ST 1519-1524 |
| X2 | More than one routine of the scope with exactly this name: `More than one schedule is named "<name>". Pass routineId instead.` | ST 1532-1534 |
| X3 | Not found: `Schedule not found.` In a group, when the bot has it elsewhere: `That routine is not this group chat's. Change it from the bot's own chat.` | ST 1535-1546, 1068-1080 |
| X4 | Delete with the whole scope in the statement (space, bot, chat, visibility, id); foreign keys handle its items and runs. No row: `Schedule not found.` Any member's run may cancel what it sees, as in the app. | ST 1548-1550 |
| X5 | After the commit: signal `routines`, MEM-19 `cancel_wakeup`, notice `deleted`. Answer `{ok:true, routineId, name}`. No event in the chat. | ST 1551-1558 |

### MCP events

| Id | Rule | TS |
|---|---|---|
| E1 | No `serverId` after trimming: `{sources}` = MEM-28 `servers`. With `serverId`: `{events}` = `types`. With `event` too: `{inputSchema}` = `schema`. Without MEM-28 in main: `{"sources":[]}`. | RT 237-251 |
| E2 | Errors: a temporary one `{"error":"Could not read MCP events. Try again."}`; one of MEM-28's own texts: that text; anything else is `ToolError::Storage`. | `mcp/events/event-client.ts:409-421` |

### Task catalogue

| Id | Rule | TS |
|---|---|---|
| K1 | `{guidance, tasks, routines, routinesNote?, taughtSkills, skills}`. `guidance`: constant of five lines, word for word. | TC 22-77; `tasks/task-catalog.prompt.ts:5-11` |
| K2 | `tasks`: scratchpad of this chat's view (private member or shared) without done ones: `id, title, status, notes, source:"scratchpad"`. Same order as `scratchpad_list` (MEM-17). | TC 24-29, 56-62 |
| K3 | `routines` and `routinesNote`: the list above for the own bot. | TC 30-35, 63-64 |
| K4 | `taughtSkills`: saved ones visible to this chat; `updatedAt` then `createdAt`, newest first; `id, name, goal, status, source:"taught_skill"`. | TC 36-46, 65-71 |
| K5 | `skills`: MEM-11's list for this person and space: `name, description, source, readOnly`. | TC 47-50, 72-77 |

## Access

All reads go through `RunToolContext::begin_read`. G3 is part of every SQL statement, also the one that counts names (X2) and the one behind X3's second sentence: that sentence is given only for a routine the run may see.

## Transactions and order

Cancel: `begin_write` → delete, `external_effects::complete_in` → commit → X5. A repeated call answers from the effect row and does not delete a newer routine of the same name.

## Build steps

1. `tool_view.rs` (V1, V2) with the cases of `schedule-update-view` and `routine-triggers` tests. 2. `target.rs` (P, G). 3. `list.rs`, `cancel.rs`. 4. `events.rs`, `catalog.rs`. 5. Registration.

## Acceptance tests

1. Each P check with its code and text; P5 switched off after the start of the run. 2. Own id in `bot_id` with management off: works. 3. Private chat: sees only this member's private routines; shared chat and group: none of them; X3 does not reveal one. 4. Group: list marks `inThisChat`, cancel of another chat's routine: X3's second text. 5. Two routines with the same name: X2; one of them private to another member: cancel of the visible one works. 6. Cancel, then the same call replayed after a new routine of that name was made: the new one stays. 7. Unreadable conditions: the list answers. 8. `lastCheck` of a restock watch has no page text. 9. Two bots of the same name; an archived one of that name does not count. 10. Time text for Asia/Kolkata and UTC. 11. Catalogue in a private chat and in a group. 12. A steering message from a channel arrives during the run: the next call gets P1.

## Traps

- "Started by the owner" and "kind whose cards expire" come from TOOL-5's `RunTrust`; do not derive them again.
- `nextRunAt` in the answer is ISO UTC with milliseconds; `nextRun` is the local text. Both are there.

## Open points

None.
