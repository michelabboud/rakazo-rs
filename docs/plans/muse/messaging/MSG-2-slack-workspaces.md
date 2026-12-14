# MSG-2 · Connecting Slack workspaces

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-1 |
| Grade | **C** (stores a workspace credential, binds it to a person and a space). Cases 2 to 9 written by Ari or Opus before the run |
| Size | 5 procedures, 1 web route, 1 job; about 1,000 new lines |
| Files you may create or edit | `crates/db/src/messaging_installations.rs`, `crates/adapters/src/slack_install.rs`, `bins/api/src/messaging_installations_pg.rs`, `bins/worker/src/messaging_credential_cleanup.rs`, `bins/api/tests/pg_messaging_installations.rs` |
| Shared lines | `lib.rs` of each crate: one `mod` line · `app.rs`: merge `messaging_installations_pg::router` in PostgreSQL mode, and the callback route · `pg_procedures.rs`: the five names · worker `main.rs`: register `messaging.credential-cleanup` |

**I** = `packages/adapters/src/messaging/messaging-installations.ts`, **S** = `packages/adapters/src/providers/messaging/slack/slack-install-provider.ts`, **R** = `apps/api/src/routes/messaging.ts`.

## Scope
`messaging/installations/{list,start,complete,setBot,remove}`, `GET /api/v1/messaging/install/slack/callback`, job `messaging.credential-cleanup`, and the repository functions `remove_workspace(provider, workspace_id)` (called by MSG-8 when Slack reports an uninstall) and `remove_for_bot(bot)` (called by bot deletion).
Not in it: receiving Slack events (MSG-8), sending (MSG-5), changing bot deletion itself (bots area; see Open points).

## Today in Rust
`bins/api/src/rpc_messaging2.rs` answers the five from memory; its router stays for memory mode. Output structs to reuse: `rakazo_contracts::integrations::{MessagingInstallationsStatus, MessagingInstallationSummary, MessagingBotChoice, MessagingStartInput, MessagingCompleteInput, MessagingSetBotInput, MessagingInstallationRefInput}`. Sealing: `rakazo_auth::secret_seal::{seal_secret, open_secret}`. Workspace mode and active rows: MSG-1.

## Tables
`messaging_install_sessions`: `id` text primary key (digest of the state), `provider`, `spaceId`, `userId`, `botId`, `expiresAt`.
`messaging_installations`: see MSG-1; also `createdAt`, `updatedAt`. `id` is 16 random bytes as hex. `ciphertext` is sealed with the row's own id as record id.
`external_conversations`: `provider`, `workspaceId`, `externalKey`, `botId`. `messaging_identities`: `provider`, `spaceId`, `dmThreadId`.

## What the database does itself
- `messaging_installations`, `messaging_install_sessions` and `external_conversations` point at their bot and space with cascade. `messaging_identities` and `agent_connections` have no key to the bot: nothing removes them by itself.
- So `remove_for_bot` (I23) must run before the bot row is deleted, in the same transaction. After the deletion the cascade has already taken the channels that I23 gives back to the installation's bot.
- `messaging_identities.installationId` also cascades. I22 still deletes the identities first: older rows have no `installationId`, only the `dmThreadId` prefix.
- `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| I1 | Workspace mode off: `list` answers `{available:false, installations:[], personalLinkAvailable:false}` and the other four answer `BAD_REQUEST` without a message. | R:24-57 |
| I2 | "Own bots" everywhere below: bots the caller owns, not archived, in a space that is neither paused nor being deleted and of which the caller is a member. | I:24-31 |
| I3 | `start` with `botId`: one of the own bots in any space, else `NOT_FOUND` `Bot not found`. Without: the caller's oldest unarchived bot in the current space by `createdAt`, then `id`; none → the same error. | I:50-59,79-87 |
| I4 | `start` makes a state of 32 random bytes in base64url (43 characters), stores only its SHA-256 hex digest as `id`, with the bot's space, the caller, the bot and expiry now + 10 minutes. Before that it deletes the caller's expired sessions. Only the address leaves the server. | I:60-76, `packages/adapters/src/secrets/credential-digest.ts` |
| I5 | Address: `https://slack.com/oauth/v2/authorize` with `client_id`, `scope` (the 15 scopes, comma-joined, in TS order), `redirect_uri` = `<API_URL>/api/v1/messaging/install/slack/callback`, `state`. | S:17-33,49-58, `packages/adapters/src/messaging/messaging-composition.ts:41` |
| I6 | `complete` input: `state` ≤ 64, `code` ≤ 4096 characters. State must match `^[A-Za-z0-9_-]{43}$` and code be non-empty. | `packages/contracts/src/integrations/integrations-rpc.ts:322-324`, I:91-92 |
| I7 | `complete` needs a session with that digest, of this caller and this provider, not expired; then the conditional delete of that session is the claim. Nothing deleted → refused. | I:94-107 |
| I8 | After the claim, before calling Slack: the bot is still an own bot of the session's user in the session's space and the user is still a member; else refused. | I:109-116 |
| I9 | Exchange: `POST https://slack.com/api/oauth.v2.access`, form fields client_id, client_secret, redirect_uri, code; 15 s; answer read up to 64 KiB. | S:60-79 |
| I10 | Slack answers `ok:false` with `invalid_code` or `code_already_used`, or an organisation-wide install → refused. Not 2xx, `ok` false otherwise, no token, no team id, or a `refresh_token` present → server fault, not a refusal. Missing team name → `Slack`. | S:80-99 |
| I11 | Every refusal in `complete` is `BAD_REQUEST` with message `Bad Request`; no detail. | R:39-45 |
| I12 | The workspace already has a row of another user or another space → refused. Same user and space → update token, name, owner address and bot. | I:118-128,150-174 |
| I13 | `ownerAddress` = `<workspaceId>:<authed user id>`, or null. | I:130-132, `packages/adapters/src/messaging/installed-messaging-surface.ts:324-326` |
| I14 | The update also compares the previous `botId` and `ciphertext`; no row matched → refused, so a disconnect or a second reconnect in between is not undone. | I:152-170 |
| I15 | Two first installs of one workspace: the unique key decides; the loser is refused. | I:175-201 |
| I16 | `list`: the caller's installations in every space they are still a member of, `createdAt` ascending, each with `botName` and `bots` = own bots in that installation's space (`{id,name}`, by name, id). | I:212-247 |
| I17 | `list.bots`: all own bots, the current space's first, then by space name; `spaceName` only when they span more than one space. | I:232-255 |
| I18 | `personalLinkAvailable`: another user's active installation exists in the caller's current space, and the caller is a member of it. | I:260-276 |
| I19 | `setBot`: own installation in a space the caller is a member of, else `NOT_FOUND` `Workspace not found`; same bot → ok without a write; new bot must be the caller's, unarchived, in the installation's space, else `Bot not found`. | I:282-299 |
| I20 | `setBot` updates only while the old bot is still set (otherwise server fault `Workspace connection changed; try again`) and moves the channels in the same transaction. | I:300-307 |
| I21 | Moving channels: `external_conversations` of that provider and workspace, answered by the old bot, whose `externalKey` starts with `<installationId>:`, get the new `botId`. Nothing else changes. | I:427-443 |
| I22 | `remove`: own installation only; unknown id → still `{ok:true}`. One transaction deletes the identities of that space and provider whose `dmThreadId` starts with `<provider>~<installationId>:` and then the row, comparing the ciphertext. Channels stay. | I:311-318,343-371 |
| I23 | `remove_for_bot`: the user's installations in the bot's space: answered by this bot → removed as I22; otherwise channels answered by this bot return to the installation's bot. | I:320-332 |
| I24 | Callback route: 302 to `<web origin>/messaging/slack/callback` with the query unchanged. It reads no session and writes nothing. | `apps/api/src/messaging/messaging-webhook.ts:26-32` |
| I25 | Job payload `{installationId, ref}`, both non-empty: delete a remote secret entry that the installation no longer holds. An inline sealed value needs nothing: finish. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:325-333`, `packages/adapters/src/secrets/secret-cleanup.ts:225-234` |

## Access
All five need a signed-in caller. Every query carries the caller's user id; `start`, `list` and `setBot` also carry the membership. `remove` needs only ownership (a person who left the space can still disconnect what they connected, I:311-315). A row of someone else answers as an unknown id.

## Transactions and order
`complete`: (a) session read and claim, (b) access check, (c) Slack call with no transaction open, (d) seal, (e) one transaction for create or compare-and-update plus moving channels. A failure after (a) uses up the session; the person starts again, as in TS. `remove`: identities first, then the installation.

## Build steps
1. Repository with one function per rule group; the claim and both compare-and-update statements are single SQL statements whose affected-row count decides.
2. `slack_install.rs`: address builder and exchange over an injected base address, fixed host in production, no redirects followed, bounded body, result enum `Refused | Fault | Installed{workspace_id, workspace_name, token, owner_id}`.
3. Handlers: thin; map `Refused` to I11.
4. Callback route in the same handler module, outside the RPC router.
5. Job handler: parse payload strictly; inline reference or row still holding it → done; remote reference → retryable error, until the secret store exists.

## Acceptance tests
`bins/api/tests/pg_messaging_installations.rs`, Slack replaced by a loopback server:
1. Workspace mode off: I1 for all five.
2. Start → complete → list shows it with names; the server is rebuilt and list is the same; the stored session id is not the state in the address and `ciphertext` does not contain the token. (I3 to I9, I16)
3. Complete by another signed-in user with the same state; with an expired session; a second time; with a malformed state; with no code: each `BAD_REQUEST` `Bad Request`, no Slack call, no row. (I6, I7, I11)
4. Between start and complete the bot is archived, or the person leaves the space: refused before Slack is called. (I8)
5. Each Slack answer of I10 gives a refusal or a server fault as stated; the error text holds nothing from Slack.
6. Same workspace from another space, and by another user: refused; row unchanged. Same person, same space, another bot: row moved, its channels moved, other workspaces' channels not. (I12, I21)
7. Two completes for one new workspace at once: one succeeds, one refused, one row. (I15)
8. Reconnect whose row is removed while Slack answers: refused, no row comes back. (I14)
9. setBot: bot of a paused space, teammate's bot, archived bot, bot of another space → `Bot not found`; another user's installation → `Workspace not found`; former member → `Workspace not found`. (I19)
10. remove: identities of this installation gone, identities of other providers and spaces kept, channels kept; unknown id and another user's id → ok and nothing deleted. (I22)
11. list ordering and `spaceName` with one and with two spaces; `personalLinkAvailable` true for a teammate, false for the owner and after the owner's bot is archived. (I16 to I18)
12. remove_for_bot both branches, followed by the deletion of the bot row: the channels given back are still there. (I23) 13. Callback keeps the query; signed out works. (I24) 14. All five signed out: unauthorised. 15. Job: malformed payload rejected, inline reference done. (I25)

## Traps
- `bots` in the settings list is filtered by ownership, not by what the space shows: shared spaces also hold teammates' bots.
- Escape `_` and `%` if you use `LIKE` for the two prefix rules, or use `starts_with`.
- A lost answer after a commit must not look like "nothing saved": do not delete anything in the error path.

## Open points
- Bot deletion on PostgreSQL (`store_pg.rs` `remove_bot`) must call `remove_for_bot`; before it deletes the bot row and in the same transaction; this package provides it and does not edit that file. The bots area wires it.
- Enterprise-wide installs and rotating tokens stay refused, as in TS.
