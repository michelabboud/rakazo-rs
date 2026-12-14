# CON-2 · Giving a bot an MCP server: assignments, approval cards, the run that follows

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1, T5 (run rows), conversation access (in main) |
| Grade | C — a decision on a card gives a bot access |
| Size | about 800 new lines without tests |
| Files you may create or edit | `crates/db/src/mcp_assignments.rs`, `crates/db/src/mcp_cards.rs` (add the decision functions), `crates/db/src/follow_up_runs.rs`, `bins/api/src/rpc_mcp_assignments_pg.rs`, `bins/api/tests/pg_mcp_assignments.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod mcp_assignments; pub mod follow_up_runs;` · `bins/api/src/lib.rs`: `pub mod rpc_mcp_assignments_pg;` · `bins/api/src/app.rs`: mount · `bins/api/src/pg_procedures.rs`: the five names below |

## Scope

`mcp/assignments/all`, `list`, `approve`, `dismiss`, `replace`; the functions `check_card`, `approve_assignment` and `queue_follow_up_run` for CON-6 and CON-11.

Not here: posting a card (CON-18, CON-23), sign-in (CON-6), `mcp/servers/agents` (CON-1).

## Today in Rust

`bins/api/src/rpc_mcp2.rs` answers from memory (`replace` sits in `rpc_registry_fill.rs`, `rpc_misc2.rs` or `rpc_skills2.rs`: find it with `grep -n "assignments/replace"`). Reuse: the run insert of `crates/db/src/routines.rs:700-780` as a pattern for `tasks`, `runs` **and** the worker copy `public.rakazo_runs` (264 ff.), and the API's own enqueue of `run.continue`.

## Tables

- `bot_mcp_servers`: unique `(botId, serverId, userId)`; `allowAllTools` default true; `allowedTools` jsonb default `[]`.
- `messages.blocks` with `{kind:"mcp_approval", name, serverId, transport, endpoint, needsOAuth, status}`; `status` is `pending`, `connected`, `dismissed`.
- `tasks`, `runs`, `public.rakazo_runs`, `events`.

## Behaviour

TS: `R` = apps/api/src/routes/mcp.ts, `C` = apps/api/src/integrations/mcp-approval.ts.

| Id | Rule | TS |
|---|---|---|
| A1 | `all`: the caller's assignments in this space whose bot is not archived and whose server is usable (CON-1 A3), oldest first. | R:786-797 |
| A2 | `list {botId}`: a bot of this space (archived too), else NOT_FOUND; then as A1 for this bot. | R:798-817 |
| A3 | Answer: `{id, botId, serverId, allowAllTools, allowedTools, createdAt, updatedAt}`; entries of `allowedTools` that are not text are left out. | apps/api/src/integrations/mcp-servers.ts:271-291 |
| R1 | `replace {botId, assignments[]}`: bot of this space; number of usable servers found must equal the number sent, so a repeated or unknown server is NOT_FOUND. Then all the caller's assignments of this bot are deleted and the new ones created; for servers that are gone the bot's `connected` cards become `pending`. One transaction. | R:834-906 |
| D1 | Chats a decision covers: with `threadId` only that chat, if it is the bot's shared chat, the caller's private chat with the bot, or a group the bot is in; if the bot left the group, still that group chat, provided the bot belongs to the space and the caller may see its chat. Without `threadId`: the bot's chat, the caller's private chat with it, and group chats where the bot has written. | C:63-125 |
| D2 | The server must be usable by the caller; otherwise no chat is covered. | C:68-75 |
| D3 | A card posted by the run of another member is never changed and never counted. The card named by `messageId` belongs to such a run → FORBIDDEN `Only the person who asked can answer this card.` | C:46-51, 127-162, 197-218 |
| D4 | `messageId` without a matching card, in an uncovered chat, or from another bot → NOT_FOUND. | C:203-214 |
| D5 | A named card that is already answered: nothing changes, not even other open copies. The decision counts as a repeat. | C:257-267 |
| D6 | *Settings approval* (approve without `threadId` and `messageId`): every card that is not `connected` becomes `connected`, also dismissed ones. Any other decision changes only open cards. | C:244-252 |
| D7 | Nothing changed, a dismissed card exists and no connected one → the dismissal stands: approve is refused with NOT_FOUND and creates nothing. | C:268-283; R:102-103 |
| D8 | Nothing changed and the only open card is another member's → D3's refusal. | C:270-280 |
| D9 | Reading, changing and the effect share one SERIALIZABLE transaction; conflicts (40001, 40P01) run it again, 3 attempts in all. | C:247-288; packages/db/src/database/transaction-retry.ts:11-58 |
| P1 | `approve`: first a `threadId` that is another member's private chat → NOT_FOUND. In the transaction: bot in this space, server usable and **enabled**, else NOT_FOUND. Insert the assignment, or leave an existing one exactly as it is. Answer: the assignment. | R:87-135 |
| P2 | If a chat was given and a card really changed, a follow-up run is created in the same transaction. Not if: the bot is archived, no longer in that chat, the group is archived, or it has a run there that holds the chat. | R:121-130; C:321-365 |
| P3 | "Holds the chat": status active except `waiting_input`, and not a routine run whose routine has `inChat` false. | packages/core/src/runs/run-state.ts:10-21; packages/db/src/runs/chat-holding-runs.ts:7-9 |
| P4 | The run: trigger `user`, task and run `queued`, prompt (never shown) `The user just connected the MCP server "<name>" from its approval card, so its tools are available now. Carry on with what they asked for. If nothing is left to do, confirm in one short sentence.`, name as JSON text. | apps/api/src/bots/hidden-turns.prompt.ts:66-68; apps/api/src/integrations/connection-follow-up.ts:5-23 |
| P5 | After the commit `run.continue` is enqueued. A failure there is logged, the answer stays a success: the run row is what counts. | packages/adapters/src/runs/wakeups/wake-run.ts:5-25 |
| X1 | `dismiss`: changes cards only. It never removes an assignment and always answers `{ok: true}` unless D3, D4 or D8 apply. | R:821-833 |

## Access

Every procedure: signed-in member of the space. Only the caller's own assignments are read or written, also by a space owner. Other person's or other space's ids: NOT_FOUND `Resource not found`.

## Transactions and order

Cards are read `ORDER BY "createdAt" DESC` per chat; chats in id order. Within the transaction: thread rows are not locked (SERIALIZABLE does the work). Events are announced and the run is woken only after the commit of the last attempt; nothing of a failed attempt may be announced.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `Tenant`. Row security separates spaces, not people: every statement names `userId` too. Cards in private chats of other members are invisible; do not work around it.
- Assignments: `ON CONFLICT ("botId", "serverId", "userId")`. `updatedAt` of `bot_mcp_servers` has no default: set it on insert and on update from the database clock.
- The run that follows an answer: row in `runs` first, then `public.rakazo_runs`. SQLSTATE `RKZ01` goes through the shared check: `SPACE_PAUSED`, 403, and the card stays as it was.
- Restricted login test: replace and approve work; an assignment of another member is neither read nor changed. One test: paused space.

## Build steps

1. `mcp_cards.rs`: `threads_for_decision(conn, actor, server, bot, thread) -> Vec<ThreadRef>`, `decide_cards(tx, …) -> Decision { assign, resolved, events }`, `check_card(...)`.
2. `follow_up_runs.rs`: `queue_follow_up_run(tx, FollowUp { space_id, user_id, bot_id, thread_id, prompt, trigger, client_nonce, source_message_id }) -> run_id`. The prompt is sealed like every task prompt.
3. `mcp_assignments.rs`, then the handlers.

## Acceptance tests

Must exist before the run: 2, 4, 5, 6, 8.

1. `all` and `list` with an archived bot, a removed server, another person's assignment. (A1–A3)
2. Approve with a card: card `connected`, one assignment, one queued run in `runs` and the worker copy, one `run.continue`; the same call again: no second run, same assignment. (P1–P5, D5)
3. An assignment limited to two tools stays limited after approve. (P1)
4. Member B answers the card of member A's run: FORBIDDEN text, card still open, no assignment. Without `messageId`: the same. (D3, D8)
5. Dismiss and approve at the same moment, 30 rounds: either dismissed and no assignment, or connected with one. (D7, D9)
6. Approve from settings connects the caller's open and dismissed cards in three chats, not member B's. (D6)
7. Bot busy, waiting for input, running a side routine: run created only in the last two. (P2, P3)
8. Private chat of another member as `threadId`, a bot of another space, a disabled server: NOT_FOUND, nothing written. (D1, D2, P1)
9. `replace` with a repeated id changes nothing; with one server less its card becomes `pending`. (R1)
10. The queue is down at P5: success, the run row exists, and the repair job of the worker finds it.
11. Message list with an entry that is not a block: that entry is still there unchanged. (CON-1 C1)

## Traps

- D7's order matters: count `dismissed` and `connected` before the change, over the caller's own cards only.
- sqlx reports 40001 also at COMMIT. The retry must include it.

## Open points

- None.
