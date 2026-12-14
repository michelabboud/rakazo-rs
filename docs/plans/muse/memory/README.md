# Memory, skills, collections, pins and routines

32 packages: 2 × A, 21 × B, 9 × C. For every C package the tests it marks with † (or names by number) are written before the run and must fail first; a deep review follows. B packages with a deep review after the run: MEM-19, MEM-20, MEM-29 (chat retention). There is no MEM-22: GitHub's address is part of MEM-21.

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [MEM-1](MEM-1-sidebar-pins.md) | Sidebar pins; the signal "something changed in this space" | A | 450 | example area |
| [MEM-24](MEM-24-skill-documents.md) | Reading and writing SKILL.md, skill mentions in text | B | 1,100 | nothing |
| [MEM-30](MEM-30-activity-list.md) | Activity list: running and recent work | B | 400 | nothing |
| [MEM-2](MEM-2-collections.md) | Collections and their records | A | 1,200 | MEM-1 |
| [MEM-3](MEM-3-memory-documents.md) | Memory documents, suggestions, budget, export | B | 1,500 | MEM-1 |
| [MEM-4](MEM-4-memory-service-connections.md) | Live memory services: connection, two services | C | 1,350 | CON-3 |
| [MEM-5](MEM-5-honcho-hindsight.md) | Honcho and Hindsight | B | 1,400 | MEM-4 |
| [MEM-6](MEM-6-serenity.md) | Serenity | B | 600 | MEM-4, CON-3 |
| [MEM-7](MEM-7-memory-settings.md) | Memory settings | C | 900 | MEM-1, 3, 4 |
| [MEM-8](MEM-8-conversation-learning.md) | Finished turns to the memory service, removal after a clear | B | 900 | MEM-4, 5, TOOL-8 |
| [MEM-9](MEM-9-memory-in-runs.md) | What a run reads from memory | B | 600 | MEM-3, 4, TOOL-1 |
| [MEM-14](MEM-14-memory-tools.md) | Eight memory tools | B | 1,100 | MEM-3, 4, 9, TOOL-1 |
| [MEM-10](MEM-10-history-compaction.md) | Summarising a long conversation | B | 700 | MEM-4, 8; BIL-13 |
| [MEM-15](MEM-15-history-tools.md) | Searching and reading earlier messages in a run | C | 1,300 | TOOL-1, 3 |
| [MEM-16](MEM-16-collection-tools.md) | Tools for collections | B | 400 | MEM-2, TOOL-1 |
| [MEM-17](MEM-17-scratchpad-and-ticket-tools.md) | Scratchpad and ticket tools, what a run is told | B | 1,200 | T6, MUSE1, MEM-9, TOOL-1 |
| [MEM-11](MEM-11-agent-skills.md) | Skills in settings | B | 1,100 | MEM-1, 24, CON-1 |
| [MEM-12](MEM-12-taught-skills.md) | Teaching a bot by showing it | B | 1,500 | T2, TOOL-2, MEM-8 |
| [MEM-13](MEM-13-skills-in-runs.md) | Skills in a run, four skill tools | B | 800 | MEM-11, 12, 24, TOOL-1 |
| [MEM-18](MEM-18-routines-create-view-run-now.md) | Routines: rules, list, create, delete, run now, row in the chat | B | 1,350 | MEM-1, 24, MSG-12 |
| [MEM-19](MEM-19-routines-come-due.md) | A routine comes due: one run per occurrence | B | 1,100 | MEM-18, 24 |
| [MEM-32](MEM-32-after-a-routine-run.md) | After the run: try again, wait longer, pause, clean up | B | 850 | MEM-19, TOOL-8, 14 |
| [MEM-28](MEM-28-mcp-events.md) | Events of MCP servers | C | 1,000 | CON-1, 3, 5 |
| [MEM-20](MEM-20-watches.md) | Watches: check, compare, run on change; HTTPS, MCP | B | 1,300 | MEM-18, 19, MSG-12; MEM-28 for `mcp` |
| [MEM-31](MEM-31-routines-update.md) | Changing a routine; the owner's own computer | C | 900 | MEM-18, 20, ACC-13 |
| [MEM-21](MEM-21-bot-webhooks.md) | Webhook and GitHub addresses of a bot | C | 750 | MEM-18, MSG-12 |
| [MEM-27](MEM-27-restock-page-reader.md) | Reading a product page | B | 1,250 | MEM-20 |
| [MEM-26](MEM-26-watches-of-computers-and-apps.md) | Watches of files, commands, app tools | C | 900 | MEM-20, TOOL-15, 17, 20, PAG-11, CON-7, 10, 17 |
| [MEM-25](MEM-25-list-cancel-and-catalog-tools.md) | Tools: list, cancel, MCP events, task catalogue | B | 750 | TOOL-1, MEM-18, 32, 27, 28, 11, 12, T6 |
| [MEM-23](MEM-23-create-routine-tool.md) | Tool: create a routine | C | 1,200 | MEM-25, 18, 19, 20, TOOL-5, 17 |
| [MEM-33](MEM-33-update-routine-tool.md) | Tool: change a routine, with the card | C | 900 | MEM-23, 25, 31, 28, TOOL-5, ACC-3 |
| [MEM-29](MEM-29-check-ins-and-chat-retention.md) | Daily check-ins, parking, how long chats are kept | B | 800 | TOOL-14, 1, T6 |

Independent lines: **a** 1 → 2 → 16 · **b** 1 → 3 → 9 → 14 · **c** 4 → 5, 6, 7, 8 → 10 · **d** 24 → 11 → 13, 12 → 13 · **e** 24 → 18 → 19 → 20 → 27, 26, 31, and 19 → 32 · **f** 25 → 23 → 33 · alone: 15, 17, 21, 28, 29, 30.

Can start today: MEM-1, MEM-24, MEM-30. The shortest way to routines that work from the app: 1, 24, MSG-12, 18, 19, 20, 31, 32. Until MEM-19 and MEM-20 are in, a due routine with a watch would start a plain run.

MEM-1 runs first of all: ORG, MTG and PAG packages use its signal function.

Never at the same time (same files): 1 and 2 with each other or with PAG-4, PAG-6, PAG-19 (`artifacts_pg.rs`; MEM-1 before PAG-4; whoever of them runs last removes the `fallback` field); 18, 31 and 33 (`crates/db/src/routines/write.rs`); 18 and 31 (`routines_pg/mod.rs`, `rpc_rrsm.rs`), 30 with them (`rpc_rrsm.rs`); 25, 23, 33 (`run_tools/routines/mod.rs`).

## Where everything is

| Procedure, route, job, tool | Package |
|---|---|
| `pins/{list,pin,reorder,unpin}` | MEM-1 |
| `collections/{list,get,create,update,archive}`, `collections/records/{list,save,archive,activities,relations}` | MEM-2 |
| `memory/{list,update,remove,suggestions,reviewSuggestion,budget,exportMarkdown}` | MEM-3 |
| `memory/{providers,providerConfig,connectProvider,updateProvider,disconnectProvider,setDefaultScope}` | MEM-7 |
| `agentSkills/{list,get,create,update,remove}` | MEM-11 |
| `skills/{list,get,start,appendEvent,snapshot,stop,updateDraft,save,testRun,remove}` | MEM-12 |
| `routines/{list,listForMentions,create,remove,testRun}` | MEM-18 |
| `routines/update` (and `pause`, `resume`, Rust only) | MEM-31 |
| `routines/{mcpEventServers,mcpEventTypes}` | MEM-28 |
| `routines/{history,stopRun}` | already work |
| `runs/list` | MEM-30 |
| `runs/{get,history,cancel}` | Rust only, not in the contract: memory mode, not served with PostgreSQL |
| `POST /api/v1/bots/:botId/webhook`, `POST /api/v1/bots/:botId/github` | MEM-21 |
| job `routine.wakeup` | MEM-19 |
| job `routine.retry` | MEM-32 |
| job `skill.teaching-expire` | MEM-12 |
| job `history.compact` | MEM-10 |
| jobs `memory.purge-history`, `memory.retain-turn` | MEM-8 |
| passes: ended routines, retry notices | MEM-32 |
| passes: check-ins, parking, chat history retention | MEM-29 |
| tools `remember`, `save_memory`, `recall_memory`, `forget_memory`, `reflect_memory`, `read_memory_archive`, `delete_shared_memory`, `suggest_team_learning` | MEM-14 |
| tools `search_history`, `read_history` | MEM-15 |
| tools `collections`, `save_collection` | MEM-16 |
| tool `workspace_calendar` | handed over: MTG-19 |
| `scratchpad_{list,add,update,complete,remove}`, `board_tickets`, `ticket_{get,create,update,comment}` | MEM-17 |
| `skill_{read,create,update,delete}` | MEM-13 |
| `schedule_create` | MEM-23 |
| `schedule_update` | MEM-33 |
| `schedule_list`, `schedule_cancel`, `schedule_events`, `task_catalog` | MEM-25 |
| triggers: cron and once | MEM-19 |
| triggers: files, command, app tool | MEM-26 |
| triggers: web address, MCP event / restock | MEM-20 / MEM-27 |
| triggers: webhook, Git | MEM-21 |
| triggers: Slack and other chats / team chat / email | handed over: MSG-12 / MSG-14 / MSG-20, 29 |

## Already works

`routines/history` and `routines/stopRun` in PostgreSQL (`bins/api/src/routine_conversations.rs`); the claim of due cron routines without the rules of MEM-19 (`bins/worker/src/routines.rs`); cron arithmetic (`crates/core/src/routines/schedule.rs`); the key of a bot and its rotation (`rpc_bots2/pg/credentials.rs`); archive, restore and copy of routines with their bot (T4). `routines/{list,create,update,remove,testRun}` read and write the database, but leave out rules: MEM-18 and MEM-31 say which. Everything else of this area answers from sample data.

## Handed over

| What | To |
|---|---|
| Waiting for an approval, its card, its expiry, replay after it | TOOL-5, 6, 11, 37 |
| Tool `routine_items` and its retention | TOOL-25 |
| Tool `create_child_routine` (uses MEM-23's `plan_create` and `insert`) | TOOL-28 |
| `list_fleet`, checks of bot management, finding a bot | TOOL-21 |
| Chats that wait for a busy bot | ORG-14 |
| Moving routines when the account's zone changes | ACC-3 |
| Pairing and unpairing a computer (triggers clear the routines' approvals) | ACC-13 |
| Scratchpad and ticket procedures | T6, MUSE1 |
| Charging a summary | BIL-13 |
| `pages/pin` (writes the same table) | PAG-1 |
| Calendar collections (call `ensure_system`) and the tool `workspace_calendar` | MTG-2, MTG-19 |
| Copying an earlier file into the bot's folder (MEM-15 B5) | computer package |
| Health of routine runs in the usage view | BIL-4 |
| `availability/*` | CON-9 |

## What other packages must do or know

1. **The database does part of the work** (`00-common.md`, "The database schema"). Foreign keys remove child rows; MEM-18 K1 lists what the triggers on `routines` do. The advisory locks that are left in these packages guard something no index covers: a limit, an order, a name across spaces, a key with null.
   The rule for a paused space (SQLSTATE `RKZ01`) in `00-common.md` applies here to MEM-12, 17 to 21, 29 and 32, with the shared check.
2. **Clearing.** `threads/clear`, removing a group (ORG-10 names MEM-4 or MEM-7; it is **MEM-8**) and deleting a bot for good call MEM-8's purge. Computer control calls MEM-12 N4 (`record_input`) and, when a lease ends, F5.
3. **Back-off and retries of routines are in MEM-32.** TOOL-8 says they exist in `bins/worker/src/routines.rs`; they do not. TOOL-8 and TOOL-39 call MEM-32 H1 to H3; MOD-4 and MOD-6 call B6 when a model connection is saved.
4. TOOL-14's open passes belong to MEM-32 and MEM-29; its dead-job pass must leave `routine.retry` rows alone until MEM-32 R6 has told the person.
5. `space_hold.rs::hold_if_paused` (MEM-8) is the one answer for jobs in a paused space; MTG-5 needs the same.
6. The space signal (MEM-1) and ORG-1's signals are one module: whoever comes second uses the first.
7. `find`/`replace` edits: MEM-14 and PAG-14 both port them; whoever comes second uses the first.
8. `release-watch.ts` in TS is a helper for evaluations; it is not ported.

## Decisions taken here

- The database scan is the clock of all routines; `routine.wakeup` only makes it faster (MEM-19 W1). A lost job never loses a routine.
- A paused watch shows a fixed sentence instead of an internal error text (MEM-20).
- A routine from a tool checks name and limit again under the bot's lock (MEM-23); TS checks them once.
- Chat history retention is here, because it changes the same cursor as compaction.
