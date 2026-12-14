# TOOL-21 · Tools: own settings, creating and archiving bots, seeing the other bots

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-5 (approval), TOOL-39 (`RunFacts`); MOD-12 or the package that owns "choose a model by name" (model part of T21-12); ORG-22 (`bot_lifecycle::archive`); T4 |
| Grade | C: a model changes what a bot is allowed to do. Cases marked † exist and fail before the run; deep review. |
| Size | 4 bot tools, the shared checks of all bot-management tools · about 1,450 new lines without tests |
| Files you may create or edit | new: `bins/worker/src/run_tools/fleet/{mod,checks,resolve,own_settings,spawn,archive,list,definitions}.rs`, `crates/core/src/bots/{settings_patch,instructions_page}.rs`, `crates/db/src/bot_updates.rs`, `bins/worker/tests/pg_fleet_tools.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `pub mod fleet;` and one line between `// areas:start` and `// areas:end`; `crates/core/src/bots/mod.rs` and `crates/db/src/lib.rs`: module lines |

## Scope

`update_bot` without `bot_id`, `spawn_bot`, `archive_bot`, `list_fleet`; the checks that every bot-management tool passes before its card (also used by TOOL-28, MEM-23, MEM-25). `update_bot` **with** `bot_id` is TOOL-28: leave the arm `Refused{"bot_management_request_invalid"}` until then.

## Today in Rust

None of the tools is offered. The API already creates and updates bots (`bins/api`, lane T4); the worker cannot call the API crate, so the write goes to `crates/db/src/bot_updates.rs`. If `crates/db` already has a function that creates a bot with its thread, use that one and add only the provenance fields.

## Tables

`bots` (`parentBotId`, `spawnKey` unique with `spaceId`, `fleetManagement`, `instructions`, `disabledBuiltinTools`, settings columns), `threads`, `messages`, `tasks`, `runs`, `events`, the versions of instructions that `writeBotInstructions` keeps (`packages/db`; T4 may have its Rust form, reuse it), `computers` (read).

## Behaviour

`RF` = `packages/adapters/src/runs/tools/run-tools-fleet.ts`, `FT` = `packages/adapters/src/tools/fleet-tools.ts`, `RQ` = `packages/adapters/src/runs/tools/run-tool-request.ts`, `CB` = `packages/adapters/src/bots/child-bots.ts`, `UP` = `bots/update-bot-patch.ts`, `OS` = `bots/own-bot-settings.ts`, `AV` = `bots/bot-avatar.ts` beside it. Descriptions and schemas word for word from `packages/adapters/src/tools/builtin-fleet.tool-definition.ts`: `spawn_bot` 157-191, `update_bot` 192-284, `list_fleet` 285-300, `archive_bot` 390-406.

### Checks (`checks.rs`, `prepare` of every bot-management tool, in this order)

| Id | Rule | TS |
|---|---|---|
| T21-1 | A bot that archived itself may only finish its reply. Every other tool: code `bot_archived`, `You are archived, so no more tools can run. Send your reply.` Repeating the archive of itself is allowed. | RQ:451-453 |
| T21-2 | Private chat and another bot: `private_chat_other_bot`, `A private chat reaches only this bot.` | RQ:531-535 |
| T21-3 | Call made by a helper: `helper_bot_management`, `Helpers cannot use bot management tools.` | RQ:541-543 |
| T21-4 | Read `"fleetManagement"` of the own bot **now**. Off: `tool_disabled`, `This tool is disabled for this bot.` (for routines: the text of MEM-25 P5). | RQ:544-555 |
| T21-5 | "Unattended" = not started by the owner and of a kind whose approval cards expire. Not started by the owner and not unattended: `run_not_owner_started`, `Bot management tools need a run you started.` | RQ:556-558 |
| T21-6 | A card is needed, and saved allow rules do not apply: for `list_fleet` with `bot_id` when unattended; for every write when unattended or after the run received text from outside. | RQ:559-573 |
| T21-7 | T21-3 to T21-6 hold for: the write tools of TOOL-28, `archive_bot`, `update_bot` with `bot_id`, `list_fleet`, and other bots' routines. Not for `spawn_bot` and own settings. | RQ:536-541 |

### `update_bot` on itself

| Id | Rule | TS |
|---|---|---|
| T21-10 | Arguments that repeat the present value are dropped first, with the comparison rules of the cited function ("true"/"false" as text, names of the model in any case, `default`, offset 0). | UP:178-233 |
| T21-11 | Nothing left, or only `instructions_offset`: it is a **read**. Answer: own settings. At most 10,000 characters of JSON. If the whole does not fit, instructions come in pages of at most 8,000 characters, the largest page that fits, never ending inside a surrogate pair, with `instructionsLength`, `instructionsOffset`, `instructionsNextOffset`; the rules for team chat are left out of a page. No room for even one character: `Your settings are too large to read your instructions: shorten your description.` Arguments that were given but not applied: the note of UP:240-249 (8 fields, 60 characters each). | RF:364-390; OS:44-172; UP:236-249 |
| T21-12 | Models listed in a read: per provider at most 15, all together at most 4,000 characters, one per provider in turn; the rest counted as `more` and `moreProviders`. | OS:40-110 |
| T21-13 | Texts and limits of name, description, switches: the cited lines. Settings `replyMode, teamChatAmbientEnabled, teamChatRules, memoryScope, disableTools`: checked with the contract type of `bots.update`; the error is `<field>: <message>`. `disableTools` only adds; names already off are ignored. | UP:25-65, 107-153 |
| T21-14 | Avatar: `artifact_id` first, then `use_attached_image` (last picture of the message that started the run), then `color`. Picture: rotated as its data says, cut to 256×256 in the middle, WebP at 90, as a data address; texts of AV. | AV:13-75 |
| T21-15 | Voice and model: OS:241-312, with the space's fixed model read first. | OS:175-312 |
| T21-16 | Order: settings are written first; instructions last, in their own transaction that locks thread, then run. Base text unknown or changed: the two constants of the cited lines, word for word. A changed setting in between: `Your settings changed meanwhile; read them and try again.` | RF:97-155, 391-455 |
| T21-17 | After a settings change: card `Settings updated` in the chat, event `bot.updated`. The result is the one of RF:455-468. | RF:434-468 |
| T21-18 | Whether a change of own instructions waits for the person: `prepare` sets it as at RF:314-328. | RF:314-328 |

### `spawn_bot`

| Id | Rule | TS |
|---|---|---|
| T21-20 | `computer_mode` other than empty, `team`, `dedicated`: `computer_mode must be "team" or "dedicated".` Name empty: `Bot name is required.` Description and instructions are cut to the contract's limits, not refused. | RF:193-245; CB:98-113 |
| T21-21 | The bot belongs to the person of the run. `parentBotId` = this bot (origin only, gives no rights), `notifyOnFinish` true, `spawnKey` = effect key. First message: system, `meta`, `Created by <name>`. | CB:110-124 |
| T21-22 | The same `spawnKey` again: the existing bot is the answer, with `duplicate: true`. A space that does not allow new bots: its text as the error. | CB:125-146 |
| T21-23 | With a prompt: user message (its `runId` is the calling run), task and run with trigger `spawn`, nonce `spawn:<spawnKey>`, in one transaction; then wake. Found again by the nonce. | CB:148-229 |
| T21-24 | Card `child_bot` in the calling chat with event `bot.spawned`; result as cited. | RF:193-245 |

### `archive_bot`

| Id | Rule | TS |
|---|---|---|
| T21-30 | `confirm_name` empty: `confirm_name is required. Refusing to archive.` Search: the space, by `bot_id` or by the exact name, archived ones included. None: `That bot is not in this space. Refusing to archive.` or `This space has no bot named "<name>". Refusing to archive.` Several: `More than one bot is named "<name>". Pass bot_id as well as confirm_name.` Name differs: `confirm_name must exactly match the bot's name. Refusing to archive.` | CB:67-75, 284-313 |
| T21-31 | The person of the run must be allowed to change that bot: checked before anything stops, and again in ORG-22's transaction under the row lock. | CB:314-326, 400 |
| T21-32 | Archiving itself keeps the running run; from then on T21-1. Card `child_bot` with state archived and event `bot.archived`. | RF:54-95; CB:318-321 |

### `list_fleet`

| Id | Rule | TS |
|---|---|---|
| T21-40 | Without `bot_id`: at most 200 bots, 100 groups, 100 sections and 60,000 characters in all, only what the person of the run may see. With `bot_id`: that bot, its instructions in pages of 200 lines or the unit at the cited lines. Unknown: the constant `NOT_FOUND`. | FT:500-708 |

## Access

`resolve.rs`: bot, group and section are found only inside the run's space and only where the person may see them (FT:1142-1296). A name that fits several is refused with the list of the cited text. A bot in private mode of another person does not exist for this run.

## Transactions and order

Thread before run before bot. No archive inside the tool's own transaction: ORG-22 has its own.

## Build steps

1. Core: patch, dropping of equal values, pages, with unit tests. 2. `checks.rs`, `resolve.rs`. 3. `list_fleet`. 4. Own settings. 5. Spawn. 6. Archive.

## Acceptance tests

1. † Each refusal T21-1 to T21-5 in its order, and the switch turned off in the middle of a run. 2. † A routine's run asks for a write: a card although an allow rule exists. 3. † `disableTools` cannot turn a tool on. 4. † Archive: plain member, owner, creator; right lost between check and lock. 5. The same spawn twice, also two at once: one bot, one run. 6. Read page by page until the end: the pages joined are the instructions, with emoji at the page border. 7. Own instructions changed by the person after the run read them: refused. 8. Update that repeats every value: a read, no event. 9. `list_fleet` at each limit.

## Traps

- `archive_bot` by name also finds archived bots: this is how an interrupted archive is finished.
- "The bot's creator", "the run's person" and "the bot that made it" are three things. Rights come only from the person.

## Open points

- `"fleetManagement"` default and who may set it: `bots.update` of the API; not changed here.
