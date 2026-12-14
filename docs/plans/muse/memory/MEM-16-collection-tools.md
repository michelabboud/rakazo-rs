# MEM-16 · Tools for collections

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-2, TOOL-1 |
| Grade | **B**: writes by a model, several records in one transaction |
| Size | 2 tools; about 400 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/collections.rs`, `bins/worker/tests/pg_run_collection_tools.rs`; edit `crates/db/src/collections.rs`, `crates/db/src/collection_records.rs` only to add `*_in(&mut Transaction, …)` forms of existing writes |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `mod collections;` and one line between `// areas:start` and `// areas:end` |

## Scope

`collections`, `save_collection`. Not here: `workspace_calendar` (MTG-19).

## Today in Rust

No tool. MEM-2 has the repository with a bot actor.

## Tables

None beyond those of MEM-2.

## Behaviour

T = `/home/michel/projects/rakazo/packages/adapters/src/runs/tools/run-tools-collections.ts`, D = `packages/adapters/src/tools/builtin-collections.tool-definition.ts`, L = `run-tool-selection.ts` beside T. Names, descriptions and schemas: copy D 3-166.

| Id | Rule | TS |
|---|---|---|
| O1 | Both are offered when the lab `collections` is on in the deployment's labs or the labs of the **bot's creator** (not of the run's user). None in a messaging channel run, in a run that only made a bot, or in a routine on its owner's own computer. | L 320, 347-348, 370, 376-395; `assembly/run-assembly-records.ts:246-254, 351-354` |
| O2 | Actor: space of the run; user = the private chat's member, else the run's user; bot = the run's bot; `space_only` outside a private chat; `private_writes_only` in a private chat. | T 29-37 |
| O3 | `collections` is read only and parallel. `save_collection` is a sequential effect. | L 55-89 |
| C1 | `collections`: arguments T 39-44, else `Invalid arguments for collections.` With `collection_id`: `{collection, records}` (MEM-2 C4, C14-C17). Without: `{collections}` (C3), other fields ignored except `include_archived`. | T 81-101 |
| W1 | `save_collection`: arguments T 46-64, else `Invalid arguments for save_collection.` | T 103-105 |
| W2 | With `collection_id` and at least one of name, icon, fields, views: update (MEM-2 C10). With none of them and no records: `Provide schema fields (name/icon/fields/views) or records to save.` | T 108-127 |
| W3 | Without `collection_id`: name and fields are needed, else `Creating a collection requires name and fields.` Create; in a private chat for the member only. | T 128-141 |
| W4 | Records, 1 to 50, one after the other in the given order. Only `record_id` and `archived`: set the archived state. Else save (values default `{}`, `unarchive` when `archived` is false), and then archive when `archived` is true. | T 143-197 |
| W5 | Answer: `collection` only when the collection was created or changed; `records` only when records were given, in order. | T 199-202 |
| E1 | The repository's own errors (MEM-2) are the tool's error with their text. | T 81-202 |

## Access

The actor of O2, checked by the repositories in SQL. A bot in a group or shared chat never sees a member's private collection; a bot in a private chat reads shared ones and writes only private ones (`Private chats can only modify private collections`).

## Transactions and order

- `save_collection` is **one** transaction: collection, all records and TOOL-1's effect receipt. TS commits each record alone, so a failure in the middle leaves the first ones and a repeat makes new ones. Here an error in record 7 saves nothing and names it: `Record 7: <text>`.
- The key conflict retry of MEM-2 (`records/save`) repeats the whole tool transaction once.
- Lock order inside: collection row, then records in the given order.
- Signal `collections` once after the commit.

## Build steps

1. Add the `_in` forms and let the existing functions call them. No change in behaviour; the tests of MEM-2 stay green.
2. The two `ToolSpec`s.

## Acceptance tests

1. Offer table for the lab and the run kinds of O1.
2. Shared chat: a member's private collection is absent from the list and 404 by id. Private chat: own private and shared collections are listed; writing a shared one gives the fixed text. (O2)
3. Every fixed text once. (C1-W5)
4. Create with 3 records, one linked to another by id in a second call; answer shape of W5.
5. Record 2 of 3 is invalid: no collection, no record. (Transactions)
6. Crash after the commit, the step runs again: one collection, same answer.
7. Two runs save the same key at once: one record with both values.
8. Archive only, save with `archived: false` on an archived record, save with `archived: true`. (W4)
9. Stored `values` are sealed.

## Traps

- `icon: null` clears, a missing `icon` keeps.
- The answer may be long: the general cut of TOOL-3 applies, there is no own limit.

## Open points

None.
