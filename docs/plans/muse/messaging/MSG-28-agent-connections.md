# MSG-28 · Bots of different people: request, answer and use a connection

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-5 (approval), MSG-3 (connection rows, shared identity), MSG-4 (queue, invite rows), MSG-27 (bot message core) |
| Grade | **C** (two spaces, approval): cases 1 to 12 are written before the run |
| Size | three tools; about 700 new lines |
| Files you may create or edit | `crates/db/src/agent_messages.rs`, `bins/worker/src/run_tools/agent_connections.rs`, `bins/worker/tests/pg_agent_connections.rs` |
| Shared lines | `crates/db/src/lib.rs`, `bins/worker/src/run_tools/mod.rs`: one module line each |

**A** = `packages/adapters/src/bots/agent-connections.ts`.

## Scope
`connect_agent`, `respond_agent_connection`, `message_agent`. Not in it: the list and the buttons in the app (MSG-3), the answer YES or NO by text message (MSG-10), messages inside one space (MSG-27), the approval card's machinery (TOOL-5; this package supplies its content).

## Today in Rust
The rows and their checks from MSG-3; `recordIn`/replace of MSG-4; `bot_messages.rs` of MSG-27 (hop, blocks, wake prompt, message plus run).

## Tables
`agent_connections`: unique (`requesterBotId`, `targetBotId`); `status` pending, approved, declined, revoked; `requestVersion`; `updatedAt`. `messaging_identities` unique (`provider`, `address`) and (`botId`, `userId`). `messaging_outbound` for the invitation.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; treat `RKZ01` for the other bot's space as MSG-27 does.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.
- `agent_connections` has no foreign keys: a connection survives its bots. Treat one whose bot is gone as not connected; MSG-2 says what bot deletion removes. `updatedAt` has no default here: every insert and update sets it from the database clock.
- `messaging_identities` is also unique on (`botId`, `userId`).

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| G1 | Definitions word for word. | `packages/adapters/src/tools/builtin.tool-definition.ts:105-152` |
| G2 | Offered only if all hold: the bot has a messaging identity that is the shared one of its creator; the bot's `crossSpaceCommunication` is on; the run's person is the bot's creator; not a run of the owner's computer routine, not a member's private chat, not a background run, not trigger `created`, not a helper. | `packages/adapters/src/runs/tools/run-tool-selection.ts:171-187`, `run-assembly-capabilities.ts:866-878` |
| G3 | Connect, checks: address after trim, else `address is required`; own shared identity, else `only chat-linked agents can use agent connections`; target by (own platform, address) with a shared identity, not archived, G4 allowed; every one of these failing gives the same `no agent can be reached at that address`. Itself: `a bot cannot connect to itself`. | A:69-102 |
| G4 | "Allowed between two bots": both rows read and locked `FOR NO KEY UPDATE` in id order; both exist and are not archived; and they are in one space or both have `crossSpaceCommunication` on. Checked before, and again inside each transaction. | `packages/db/src/spaces/cross-space-communication.ts:4-28` |
| G5 | Already approved or pending: `{ok, status}`, nothing changes. | A:104-114 |
| G6 | In one transaction: G4 again; existing row locked: approved or pending → that status; other status than read → `connection changed; try again`; else `pending` and `requestVersion` + 1. No row: insert pending. If the insert hits the unique key, the transaction ends and the row is read again outside: approved or pending is the answer, else `connection changed; try again`. | A:134-206 |
| G7 | Invitation, same transaction: key `connect:<requester>:<target>`, kind `dm`, replaced as a whole, to the target identity; text word for word with the first name of the requester's creator (`Someone` if empty) and the bot's name, both cleaned as labels. A platform that does not allow unasked messages: no invitation, and an old row under the key is deleted. Sent after commit. | A:116-129,169-211 |
| G8 | Answer, what is approved: before the approval card the newest pending request to this bot is read, and the arguments become `accept`, `connection_id`, `connection_version`, `requester_name`, `requester_address`, `requester_provider`. None, or the requester has no shared identity: refusal code `no_pending_connection_request`, `no pending connection request`. Fields the model sends under these names are dropped. | A:216-242, `packages/adapters/src/runs/tools/run-tool-request.ts:658-675` |
| G9 | Always a person's decision, also where rules or the mode would allow the tool; never "always allow". Card: `Approve connection with “<name>”?` or `Decline …`, detail `<platform name>: <address>`, actions `Allow once`, `Deny`. | `packages/adapters/src/runs/tools/run-tool-gate.ts:454-457`, `packages/adapters/src/approvals/approval-ask.ts:158-181` |
| G10 | After approval exactly the stored id and version are answered: row must be pending with that version and this bot as target, else `no pending connection request`. Accepting needs G4. Update only where still pending with that version; zero rows: `connection request is no longer pending`. Answer `{ok, status: approved or declined}`. An approved call without the three requester fields: code `connection_request_not_pending`. | A:253-285, `run-tool-request.ts:668-674` |
| G11 | Message, checks: text trimmed and cut to 8,000 with `…`, secrets removed; `message is required`; `address is required`; identities as G3; itself `a bot cannot message itself`; an approved connection in either direction, else G3's general text; hop limit (MSG-27 B7). Private chat: MSG-27 B21's sentence. | A:300-343,526-541, `packages/adapters/src/runs/tools/run-tools-messaging.ts:421-437` |
| G12 | Target archived, without a chat or with private chats: `that agent is not available`. | A:345-358 |
| G13 | Transaction: key `agent-message:<effect key>` in the target chat → already sent; both threads locked in id order; target bot `FOR SHARE` and checked again; G4; source run `running`, else `source run is no longer active`; connection row `FOR UPDATE` and `approved`, else `connection is no longer approved`. | A:364-397 |
| G14 | Writes as MSG-27 B14, B15, B19, B20 without intent, return link, files and unread mark. The message, task and run belong to the target identity's space and person; the wake prompt says that the reply is always shown. | A:361,399-471 |
| G15 | Answer `{ok, botId, name, note}` with `Sent to <name>. Delivery is async; a reply wakes you later as a new message.` or the "already sent" note; a unique violation counts as already sent. | A:473-515 |

## Access
This is the one place where a run writes into another person's space. What permits it: the approved connection (locked in the transaction), both switches, and the run being the creator's own. Both bots' rows are locked while a message is delivered, so switching the setting off waits. The target's space and person come from its identity row, never from an argument. All reasons why an address cannot be reached share one text.

## Transactions and order
Threads in id order → target bot → both bots in id order (G4) → source run → connection. Revoking (MSG-3) waits for the connection's lock.

## Build steps
1. `agent_messages.rs`. 2. Tools with `offer` and, for the answer, `prepare` (`args`, `card`, `mandatory`). 3. One line in `mod.rs`.

## Acceptance tests
`bins/worker/tests/pg_agent_connections.rs`:
1. Offer table of G2, one condition missing at a time.
2. Unknown address, other platform, archived, switch off at the target: one identical text. (G3)
3. First request: row, invitation, sent after commit. (G6, G7)
4. Declined earlier: reopened, version higher, invitation replaced. (G6)
5. Two first requests at once: one row. (G6)
6. Revoked between read and lock: not reopened. (G6)
7. Platform without unasked messages: no invitation, old one gone. (G7)
8. Two pending requests: newest on the card; a newer one arriving after the card: the approved answer still goes to the one shown. (G8, G10)
9. Requester asks again after the card (version + 1): no longer pending. (G10)
10. With "full access" and with an allow rule a person is still asked. (G9)
11. Message in both directions; without connection; revoke at the same time: either delivered before, or refused. (G11, G13)
12. Rows in the target space carry the target's person; the sender's chat has its own copy only. (G14)
13. Same key twice; hop 101; switch turned off meanwhile. (G11, G13, G15)

## Traps
- `prepare` runs again when the approved call is replayed: then keep the stored arguments and do not read the newest request.

## Open points
None.
