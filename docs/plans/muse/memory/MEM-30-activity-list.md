# MEM-30 · The activity list: running and recent work of a space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing beyond main |
| Grade | **B**: shows text of other members' runs, so the filter is the feature |
| Size | 1 procedure; about 400 new lines without tests |
| Files you may create or edit | create `crates/db/src/run_activity.rs`, `bins/api/src/runs_pg.rs`, `bins/api/tests/pg_run_activity.rs`; edit `bins/api/src/rpc_rrsm.rs` (only the `("runs", …)` arms, 212-215, for the PostgreSQL mode) |
| Shared lines | `crates/db/src/lib.rs`, the API's crate root: one module line each; `pg_procedures.rs`: `runs/list` |

## Scope

`runs.list`. `runs.get`, `runs.history` and `runs.cancel` exist only in Rust, not in the contract: they keep answering in memory mode and are **not** added to the list of PostgreSQL procedures.

## Today in Rust

`rpc_rrsm.rs:305` `runs_list` answers from sample data, `rpc.rs:226` is an older fixture: both stay for memory mode. Types: `crates/contracts/src/runs.rs` `RunActivityChatFilter` (214), `RunActivityRow` (235). Constants: `crates/core/src/runs/run_state.rs` `BACKGROUND_RUN_TRIGGERS` (61) and the active statuses.

## Tables

`runs`, `bots`, `threads`, `chat_groups`, `tasks` (`prompt` sealed), `messages` (`blocks` sealed).

## Behaviour

A = `/home/michel/projects/rakazo/apps/api/src/threads/runs.ts`.

| Id | Rule | TS |
|---|---|---|
| R1 | Input `{filter: "active"|"recent", status?, chats?: {bots: id[], groups: id[]}}`. Answer `{runs: […]}`. | `packages/contracts/src/runs/runs-rpc.ts:6-18` |
| R2 | `status` that does not belong to the section (active statuses; or `completed, failed, cancelled`): `[]`. | A 88-91 |
| R3 | Runs of the actor's space whose bot is not archived. | A 93-95 |
| R4 | Chat: a group's; or the shared chat of a bot that is not in private mode; or the actor's **own** private chat while the bot is in private mode. Nothing else, not for owners either. | A 96-107; `packages/db/src/bots/member-threads.ts:50-54` |
| R5 | Never shown: triggers `tickets`, `helper`, `helper_result`. | A 22-28 |
| R6 | `chats`: direct chats of the named bots and chats of the named groups; empty lists give an empty answer. Not sent: all. | A 112-119, 187 |
| R7 | Active: all rows, `"updatedAt"` then id, newest first. | A 132-134 |
| R8 | Recent: per chat (group, else bot) the last finished run by `"completedAt"`, `"updatedAt"`, id; the 20 newest of these in the same order. | A 165-193 |
| R9 | Fields: `runId, botId, botName, groupId, groupName, threadId, status, trigger, notificationsEnabled, promptSnippet, agentMessage, updatedAt`. `browserEgressRoute` only for the actor's own run and only `desktop` or `cloud`, else absent. `notificationsEnabled` = group or the bot's `"notifyOnFinish"`. `updatedAt` = `"completedAt"` in recent when it is set. | A 138-162, 74-79 |
| R10 | `promptSnippet`: white space collapsed, at most 120 characters, else cut to 119 by `truncate_plain_text` and `…`. Triggers `created`, `call_end`: empty. `agentMessage` null. | A 36-49 |
| R11 | Trigger `bot_message`: the first block of kind `bot_message_received` of the source message. Intent `result`, `status`, `fyi` → `update`, else `request`. Snippet `Update from <name>` or `<name> asked`, then `: <text>` when there is text, cut as R10. `agentMessage {fromBotName, kind, text}`, text cut to 120. Name: a usable display name, else `Another agent` in the snippet and empty in the field. | A 50-71; `packages/core/src/bots/display-name.ts:1-25` |
| R12 | No such block, or blocks that cannot be read: `Message from another agent`, `agentMessage {"kind":"unknown"}`. | A 50-57 |
| R13 | A prompt that cannot be opened: the row stays with an empty snippet, one log line with the run id. A key service that does not answer: the call fails as other reads do. | Rust: sealed columns |

## Access

R3 and R4 are in the SQL of both queries. The membership check of the space is the one every procedure has.

## Transactions and order

One read transaction for R8's ids and their rows. Open prompts after it, a data key once per space.

## Build steps

1. `run_activity.rs` with both queries. 2. Preview functions (R10 to R12), pure. 3. Handler, arms.

## Acceptance tests

1. Four members: private chat, shared chat, group, archived bot (R3, R4); a bot that was switched from shared to private and back: the hidden chat's runs are gone. 2. Another space's run never, also when `chats` names its bot. 3. 25 chats with 3 finished runs each: 20 rows, one per chat. 4. `filter: active, status: failed`: `[]`. 5. `chats: {bots: [], groups: []}`: `[]`. 6. Another member's `browserEgressRoute` is absent. 7. Snippets: 120 characters, 121, a surrogate pair at the border, `created`, agent message of each intent, unreadable blocks. 8. `runs/get` in PostgreSQL mode: not served.

## Traps

- `agentMessage` is null, not absent; `browserEgressRoute` is absent, not null.
- Order by `"completedAt" DESC` puts nulls first in PostgreSQL. TS has the same order; finished runs always have a value.

## Open points

None.
