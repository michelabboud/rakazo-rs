# TOOL-28 · Tools: groups, sections, and the settings of other bots

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-21 (checks, resolve), TOOL-5 (cards), MEM-23 (`plan_create`, `insert`), TOOL-34 (`switch_bot_computer`; until it is in main `computer` answers `That bot has no computer to change.`), the model package that TOOL-21 uses |
| Grade | C. Cases marked † exist before the run; deep review. |
| Size | 7 bot tools and `update_bot` with `bot_id` · about 1,450 new lines without tests |
| Files you may create or edit | new: `bins/worker/src/run_tools/fleet/{prepare,groups,organize,child_settings,child_instructions,child_model,child_routine}.rs`, `crates/db/src/fleet_groups.rs`, `bins/worker/tests/pg_fleet_children.rs`; edit `bins/worker/src/run_tools/fleet/{mod,definitions}.rs` |
| Shared lines | `crates/db/src/lib.rs`: one module line |

## Scope

`create_group`, `update_group`, `organize_bot`, `set_child_instructions`, `set_child_bot_model`, `create_child_routine`, `update_bot` with `bot_id`.

## Today in Rust

None. Groups and sections have API code (`bins/api`, T4); reuse its repository in `crates/db` where the write already exists there.

## Tables

`chat_groups`, `chat_group_members`, `bot_sections`, `bots`, `threads`, `routines`, `events`, `messages`.

## Behaviour

`FT` = `packages/adapters/src/tools/fleet-tools.ts`, `CS` = `packages/adapters/src/bots/child-bot-settings.ts`, `RQ` = `packages/adapters/src/runs/tools/run-tool-request.ts`. Descriptions and schemas word for word from `builtin-fleet.tool-definition.ts` beside FT: `create_group` 301-315, `update_group` 316-330, `organize_bot` 331-346, `set_child_instructions` 347-364, `set_child_bot_model` 365-383, `create_child_routine` 384-389.

| Id | Rule | TS |
|---|---|---|
| T28-1 | `prepare` resolves every name, member, model and time **before** the card and replaces the arguments with ids (the canonical request). An approved replay runs the stored request and resolves nothing again. Errors: code `bot_management_request_invalid`. | RQ:644-657; FT:122-141 |
| T28-2 | The card shows the complete change. Too long for a card after redaction: `This request is too long to show on the approval card. Shorten it.` | FT:122-141; CS:191-196 |
| T28-3 | Text a person approves may hold no credential (`<field> cannot contain credentials.`) and no invisible character (refused characters and text at the cited function). | FT:1332-1355 and on |
| T28-4 | A bot that this bot may not manage: the refusal at the cited lines. | FT:1142-1154 |
| T28-5 | `create_group`: names and members as cited. A group with the same name and the same members already exists: that one is the answer. | FT:164-200, 792-846 |
| T28-6 | `update_group`: name, members added and taken out; least number of members; event in the group's chat. | FT:202-267, 849-885, 1168-1187 |
| T28-7 | `organize_bot`: section by name or id, made when it does not exist, pin. | FT:711-789 |
| T28-8 | `set_child_instructions`: the card is about the text as it was read. Changed since: the constant `CHILD_CHANGED`. The replaced text is kept as a revision with the reason `Updated by <bot>`. | FT:451-498, 887-932 |
| T28-9 | `set_child_bot_model`: space with a fixed model refused; the model is chosen by name and checked for the person; changed since the card: `That bot's model changed since you approved; ask again.` | FT:269-345, 935-1027 |
| T28-10 | `create_child_routine`: timing, events and limits are MEM-23's `plan_create` with the other bot as target; the write is MEM-23's `insert`. The zone shown on the card is the zone saved. | FT:347-449, 1030-1135 |
| T28-11 | `update_bot` with `bot_id`. Not for another bot: `use_attached_image works only on yourself. Pass artifact_id instead.`; `Change another bot's instructions with set_child_instructions.`; `Change another bot's model with set_child_bot_model.` Own id: `Change your own settings without bot_id.` | CS:45-53, 93-103 |
| T28-12 | Two kinds of change. **Profile** (name, description, switches, colour, picture): as T21-13 and T21-14, no card by itself. **Settings** (reply mode, team chat, memory, tools off, voice, computer): always a card, allow rules apply as TOOL-5 says. Values the bot already has are dropped; nothing left: `That bot already has these settings.` | CS:60-158; RQ:595-619 |
| T28-13 | A model may not send the field `settings` itself: it is removed before `prepare`. Only a stored approved request carries it; if it does not fit the strict schema: `The approved change is incomplete.` | RQ:597-601; CS:269-270 |
| T28-14 | Lines of the card in the cited order. The team chat rules come last, below their own heading. | CS:159-209 |
| T28-15 | Run: the computer switch first, then one write with everything else. | CS:253-310 |

## Access

The person of the run must be allowed to change the target (TOOL-21 `resolve.rs`), checked in `prepare` and again in the writing transaction.

## Transactions and order

Group row before thread row. One transaction per call, except T28-15's computer switch, which is a separate step and is not undone when the write is refused.

## Build steps

1. `prepare.rs` with the card texts as pure functions. 2. Groups and sections. 3. Instructions and model. 4. Routine. 5. `update_bot` with `bot_id`.

## Acceptance tests

1. † Approve, then rename another bot to the approved name: the approved id is changed. 2. † A model sends `settings`: ignored, a card still appears. 3. † Instructions changed between card and approval: refused, nothing written. 4. † Credential and invisible character in every field shown on a card. 5. † The person loses the right to the target between card and approval. 6. Group created twice at once. 7. Last members taken out. 8. Section that does not exist, and one that another person just made with this name. 9. Child routine: zone of the card = zone of the row. 10. Card text longer than the limit. 11. Profile change only: no card; profile and setting together: one card.

## Traps

- Canonical arguments are what the effect row stores. Never store the model's original.
- Redact before measuring the card's length, as TypeScript does.

## Open points

None.
