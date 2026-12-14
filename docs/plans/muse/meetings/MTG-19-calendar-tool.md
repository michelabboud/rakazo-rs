# MTG-19 · A bot reads and changes the calendar of the space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-2 (repository), TOOL-1 (tools, section "The contract other areas use"); TOOL-5 for runs that outside text started |
| Grade | **B** (a bot writes for a person; private chats) |
| Size | 1 bot tool; about 250 new lines |
| Files you may create or edit | create `bins/worker/src/run_tools/workspace_calendar.rs`, `bins/worker/tests/pg_workspace_calendar_tool.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs` between `// areas:start` and `// areas:end`: `workspace_calendar::register` |

**T** = `packages/adapters/src/runs/tools/run-tools-collections.ts`, **D** = `packages/adapters/src/tools/builtin-collections.tool-definition.ts`, **S** = `packages/adapters/src/runs/tools/run-tool-selection.ts`, **C** = `packages/db/src/artifacts/calendar.ts`.

## Scope

Tool `workspace_calendar` with its four actions.

Not in it: the rules of the calendar (MTG-2, all of them apply here too), the tools `collections` and `save_collection` (MEM-16), the calendars on the person's phone (MTG-10).

## Today in Rust

The name is in `crates/contracts/src/bots_builtin.rs`. There is no tool.

## Tables

None directly; MTG-2 writes `collections` and `collection_records`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| J1 | Name, description and input schema word for word as D. | D:141-165 |
| J2 | Offered when the lab "calendar" is on, for the deployment or for the owner of the bot; never in a run that a messaging channel started. Otherwise hidden. | S:347, 376-393; `packages/adapters/src/runs/assembly/run-assembly-records.ts:351-353` |
| J3 | Arguments: `action` range, create, update, delete, default range; title 1-200 trimmed, notes at most 4,000; times as in the contract; `ends_at` and `notes` may be null; `status` planned, done, cancelled. Wrong: "Invalid arguments for workspace_calendar.". | T:66-78, 205-207 |
| J4 | Missing values: "Calendar range requires from and to ISO-8601 timestamps.", "Creating a calendar entry requires title and starts_at.", "Updating a calendar entry requires record_id.", "Deleting a calendar entry requires record_id.". | T:210-213, 221-224, 240-243, 260-262 |
| J5 | Answers: `{entries}`, `{entry}`, `{entry}`, `{ok:true}`. | T:219, 238, 258, 264 |
| J6 | Actor: the run's space, the bot, and the person: the member of the private chat, else the run's person. Outside a private chat the bot sees only what belongs to the whole space. | T:29-37 |
| J7 | In a private chat it writes only private entries: create makes them in the member's private calendar; changing a shared one: "Private chats can only modify private calendar entries". | T:236; C:366-373, 423-425, 485-487 |
| J8 | Created entries carry the bot as creator, no person. An omitted status is `planned`, an omitted all-day false. | T:225-237; C:389-390 |
| J9 | Update changes only the arguments that are present; `null` clears the end or the notes. | T:244-257; C:430-446 |
| J10 | One effect row per call, for all four actions. No approval in the owner's own runs. In a run started by a webhook TOOL-5's general rule asks, also for `range`. | `packages/core/src/runs/action-approval.ts:195-216` |
| J11 | A repeated step creates nothing twice: the record's id is made from `effect_key` (SHA-256 of `workspace_calendar:<key>`, formed as a UUID). TS has no such key. | new |
| J12 | After a write the signal `collections` to the space. | C:394, 458, 496 |

## Access

The space and person come from the run, never from an argument. A record of another space, or a private one of another member, is "Calendar entry not found". Membership and the run's lease are checked by `begin_read` and `begin_write`.

## Transactions and order

Writes run in the transaction of `begin_write` when MTG-2's functions accept one; finding or creating the calendar comes before it. The signal goes out after the commit.

## Build steps

1. `register` with the `ToolSpec` (`Effect`, `Sequential`, `Listed`) and `offer` by J2. 2. Parse into an enum with one variant per action; tell "absent" and "null" apart. 3. Call MTG-2. 4. Map its errors with a client text to `Refused` with that text; everything else to `Failed`.

## Acceptance tests

1. Create, range, update, delete from a run: rows, creator, answers. (J5, J8) 2. Private chat: entry is private, another member's bot run does not see it, a shared entry is refused. (J6, J7)
3. A run outside a private chat does not see a member's private entry. (J6) 4. The same effect twice, and after a stop between commit and answer: one record. (J11)
5. Every text of J3 and J4. (J3, J4) 6. `notes: null` and no `notes`. (J9) 7. Lab off, messaging run: not offered, and refused when called anyway. (J2)
8. A record of another space; a record of another collection. 9. A run whose lease is lost writes nothing. 10. One signal per write, none after a refusal. (J12)

## Traps

- Titles and notes are text of people. They are data in the answer, also when they look like instructions.
- `range` has the 186-day limit of MTG-2 with its text.

## Open points

- None.
