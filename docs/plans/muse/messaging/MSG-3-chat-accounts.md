# MSG-3 · Linked chat accounts, group memberships and agent connections

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-1 (platform list, addresses), MSG-2 (workspace rows) |
| Grade | **C** (a link code ties a phone or chat account to a person). Cases 3 to 8 and 12 to 15 written by Ari or Opus before the run |
| Size | 10 procedures; about 1,300 new lines |
| Files you may create or edit | `crates/db/src/messaging_accounts.rs`, `crates/db/src/messaging_connections_agents.rs`, `bins/api/src/messaging_accounts_pg.rs`, `bins/api/tests/pg_messaging_accounts.rs` |
| Shared lines | `crates/db/src/lib.rs`: two `pub mod` lines · `app.rs`: merge `messaging_accounts_pg::router` in PostgreSQL mode · `pg_procedures.rs`: the ten names |

**R** = `apps/api/src/routes/messaging.ts`, **D** = `packages/db/src/messaging/messaging.ts`.

## Scope
`messaging/status`, `messaging/link/start`, `messaging/identities/{setBot,unlink}`, `messaging/channels/{list,respond,leave}`, `messaging/connections/{list,respond,revoke}`, plus the repository functions `redeem_link_code` and `provision_identity` that MSG-10 calls.
Not in it: receiving a code from a phone (MSG-10), creating group memberships (MSG-12), asking for a connection (MSG-28), sending the confirmation (MSG-4; here the row and its job are written).

## Today in Rust
- `bins/api/src/rpc_messaging2.rs` serves all ten from memory; stays for memory mode. Types: `rakazo_contracts::integrations::{MessagingStatus, MessagingStatusInput, MessagingLinkedIdentity, MessagingLinkableBot, MessagingChannelBot, MessagingLinkStartOutput, MessagingChannelMembership, MessagingAgentConnection, MessagingChannelRespondInput, MessagingConnectionRespondInput, MessagingSetBotInput}`.
- `crates/db/src/messaging_outbound.rs`: `MessagingOutboundRepository::record_in` with `NewOutboundRow` writes the confirmation in an open transaction.
- Adding a member, a person's first space and a new bot on PostgreSQL exist or arrive with the spaces and bots areas; `provision_identity` must call them, never copy them.

## Tables
`messaging_identities` (unique `provider`+`address`, unique `botId`+`userId`), `messaging_link_codes`, `messaging_channels`, `messaging_channel_members` (`status` invited, approved, declined, left), `agent_connections` (`status` pending, approved, declined, revoked; `requestVersion`), `bots` (`conversationMode`), `space_members`, `spaces`, `"user"` (`name`), `external_conversations`, `messaging_installations`, `messaging_outbound`.

## What the database does itself
- `messaging_identities` is unique twice: (`provider`, `address`) and (`botId`, `userId`). Both can decide A12, A15 and A25. Read the constraint's name and map each to the answer in its rule; only a conflict on (`provider`, `address`) means that another first contact won.
- `messaging_identities` has no foreign key to bot or person; `agent_connections` and `messaging_link_codes` have none at all. No unique key on `messaging_link_codes.userId`: lock L1 is what keeps one code per person.
- Inserting a `member` fires a trigger that adds the person to the organization's default space (id `default-space-member:<member id>`). A25 must not insert a second membership for that space: read what is there first. If the default space is created after the member, no trigger adds it and the code does.
- `space_members` needs the matching `member` row and the space of the same organization; tests insert organization, person, member, space in that order.
- `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| A1 | `status` lists the caller's identities in all spaces, `createdAt` ascending. An identity: id, provider, address, `displayName` only when not empty, `verified`, botId, `botName` (empty text if the bot is gone), `workspaceSpaceId` only when it came through an installation. | R:59-66,536-563 |
| A2 | Linkable bots: not archived, in a space the person belongs to, and either owned by them or private (`conversationMode = 'private'`). | D:217-223 |
| A3 | Only with `includeLinkableBots`: `linkableBots` by name, id, without bots that one of the caller's identities already uses, with `spaceName`; and `hasWorkspaceBot` = one of the linkable bots is in the current space and owned by the caller. | R:67-82,153-166 |
| A4 | `providers` and `addresses` come from the registry at the time of the call; `openSignup` from configuration. `enabled` = at least one platform, or Slack workspace mode. | R:83-84,139-149 |
| A5 | `channelBots`: pairs of bot and provider, without duplicates. First the configured server-wide channel bot, only if the caller owns it and it is not archived, for each mounted provider it serves except the workspace provider. Then every pair found in `external_conversations` of the current space whose bot the caller owns and is not archived, for mounted providers. Omitted when empty. | R:85-94,107-138,167 |
| A6 | For the workspace provider a conversation counts only if an installation of this space has its `workspaceId` and its `externalKey` starts with `<installationId>:`. `workspaceProviders` is `["slack"]` in workspace mode, else omitted. | R:95-124,168 |
| A7 | `link/start`: the bot must be linkable by the caller, in any space; else `NOT_FOUND`. | R:172-183 |
| A8 | A shared bot that has any identity, or a private bot with an identity of this caller: `BAD_REQUEST` `That bot is already linked to a chat app; unlink it first.` | R:184-201 |
| A9 | Code: 8 characters from `ABCDEFGHJKMNPQRSTVWXYZ23456789`, random without bias; valid 10 minutes; shown as `XXXX-XXXX`. One code per person: a new one deletes the earlier ones under lock L1. A request whose caller has gone while waiting for the lock writes nothing. | D:277-285,305-327 |
| A10 | Output `code`, `expiresAt` in ISO form, and `shared:true` only for a shared bot in a space with more than one member. | R:211-216 |
| A11 | Redeeming: unknown code, expired, other space than the one given, or paused space → no match. The bot is no longer linkable → refused. Deleting the code row is the claim. | D:357-372,229-245 |
| A12 | An address already linked to another person → no match, and the code is spent: the deletion commits. Already linked to the same person → its bot, space, private thread, installation and, if given, name change. Otherwise a new identity. Confirmation is written in the same transaction under key `link:<code row id>`. A unique conflict → refused. | D:373-425 |
| A13 | `lastInboundAt` only moves forward. | D:189-211 |
| A14 | Text is a code when, after removing `/start ` (or `/start@name `), upper-casing and removing spaces and dashes, exactly 8 characters `A-Z0-9` remain. | D:291-298 |
| A15 | `setBot`: own identity, else `NOT_FOUND`; identity from an installation whose space is not the current one → `BAD_REQUEST` `Pick a bot in the space this Slack workspace is connected to.`; bot linkable and in the current space, else `NOT_FOUND`, checked again under a row lock; identity gets bot and space; bot already has this person's identity → `BAD_REQUEST` `That bot is already linked to a chat app.` | R:220-268 |
| A16 | `unlink`: deletes the caller's own identity, else `NOT_FOUND`. | R:269-277 |
| A17 | `channels/list`: memberships of the caller's identities, `updatedAt` descending; `memberCount` counts invited and approved members. | R:280-289,491-494,565-583 |
| A18 | `channels/respond`: own membership in state invited, conditional update to approved or declined; `channels/leave`: own membership in state approved, conditional update to left. Anything else `NOT_FOUND`. | R:290-335 |
| A19 | `connections/list`: connections in which the requesting or the target bot is owned by the caller, `updatedAt` descending. | R:338-353,516-525 |
| A20 | For an outgoing connection that is not approved the other side is shown only as `agent` and `owner`. Otherwise its bot name and the first word of the owner's display name. | R:585-629 |
| A21 | `connections/respond`: only the target's owner, only while pending, else `NOT_FOUND`. Accepting also requires that both bots exist, are not archived, and are in one space or both allow messages from other spaces; else `FORBIDDEN`. The check holds both bot rows, locked in id order, until commit. | R:354-402, `packages/db/src/spaces/cross-space-communication.ts:4-26` |
| A22 | Accepting writes, in the same transaction, a direct message to the requesting bot's shared identity, if it has one: key `command:connected:<connectionId>`, replacing an earlier row with that key, text `Your connection request was accepted. Your agents can now message each other.` Its send job is queued with it. Nothing is written when the requester's platform only allows replies (`replyOnly`, today `linq`). | R:403-442 |
| A23 | `connections/revoke`: owner of either bot, whatever the state, updated to revoked only if the state is still the one read; else `NOT_FOUND`. The same transaction deletes the invitation row with key `connect:<requesterBotId>:<targetBotId>` if it is pending, waiting for a retry, or marked sent without a provider handle. | R:445-485 |
| A24 | A bot's shared identity: of the bot's owner, and only if the bot is not private. | D:251-275 |
| A25 | First contact (`provision_identity`): an existing identity answers with its bot's thread. Otherwise create, in this order, the person, a membership, a bot and the identity. The address must match `^[^\s]{1,128}$`; the user id is SHA-256 hex of the JSON array `[provider,address]` plus `-msg`; email `msg-<first 32 hex>@messaging.invalid`, not verified; name = the sender's display name or `<Provider> <last 4 characters>`; bot `Assistant`, description `Personal agent for <address> (<provider>), auto-created on first message.`, `notifyOnFinish` true. Membership: the person's first by `createdAt`, `id` in a space not being deleted, else a new first space; bot: one they already have there, not archived, else the new one. These steps are separate transactions, and each reuses what an interrupted attempt left. Two first messages at once: the unique key (`provider`, `address`) decides and both get the winner's bot and thread. An error names the provider, never the address. | D:36-182 |

## Access
Signed-in caller for every procedure. A foreign, unknown or already handled id answers `NOT_FOUND` alike. Identities and linkable bots are looked up in all the caller's spaces (A1, A2, A7); channel rooms only in the current one (A5). A former member's bots and private bots of that space disappear from A2 with the membership.

## Transactions and order
- L1: `pg_advisory_xact_lock(hashtextextended('messaging-link-code:<userId>', 0))`, then delete, then insert.
- A11: bot row `FOR SHARE` first, then the code row, then the identity. Switching a bot to shared chats takes the bot row before codes and identities; keep the order.
- A15: bot row `FOR SHARE`, then the identity. A21: both bots `FOR NO KEY UPDATE` by id, then the connection.
- The registry call in `status` may ask Telegram for its name: do it outside any transaction.

## Build steps
1. `messaging_accounts.rs`: identities, linkable bots, codes, redemption, provisioning, memberships.
2. `messaging_connections_agents.rs`: A19 to A24.
3. Display-name rule: use the shared helper if one exists on main; otherwise a private function with exactly `packages/core/src/bots/display-name.ts:5-25`.
4. Handlers; conditional updates decide by affected-row count.

## Acceptance tests
`bins/api/tests/pg_messaging_accounts.rs`:
1. Status: identities of two spaces in order, optional fields absent when not applicable; same after a restart. (A1, A4)
2. Linkable bots: own, private of a colleague, archived, already linked, space just left. (A2, A3)
3. Code start, restart, redeem: identity bound to code owner, bot and space; second redemption of the same code finds nothing. (A9, A11, A12)
4. Two starts at once leave one code row; the later one works. (A9)
5. Two redemptions of one code from two addresses at once: one identity. (A11)
6. Redemption at 10 minutes plus 1 ms, in a paused space, for another installation's space: nothing changes. (A11)
7. Address of another person: their link unchanged, and the code is used up. (A12)
8. Bot became shared, archived, or the person left the space after the code was issued: refused. (A11)
9. Already linked: shared bot by anyone, private bot by caller, private bot linked only by a colleague (allowed). (A8)
10. setBot in every branch of A15; unlink own and foreign. (A15, A16)
11. Channel bots: two providers, a disconnected workspace's rooms, rooms of an earlier installation, unmounted provider, colleague's bot. (A5, A6)
12. Channel invitation answered twice at once, after leaving, by another person: one change, the rest `NOT_FOUND`. (A18)
13. Connection accept with both flags, one flag, archived requester; a flag switched off at the same time. (A21)
14. Accept writes exactly one message row and one send job; accept again after a new request replaces it. Requester without identity, or on a reply-only platform: no row. (A22)
15. Revoke and accept at once: one wins; a revoke from stale state leaves a newer request alone; the invitation row disappears only in the states of A23.
16. Names hidden for an outgoing pending connection, shown after approval. (A20)
17. Two first contacts from one address at once: one person, one identity, and both answers name the same bot and thread; exactly one membership of the first space. (A25)
18. Each procedure signed out: unauthorised.

## Traps
- "Linkable" is wider than "owned" (private bots of colleagues). `connections` and `channelBots` use owned only.
- `BAD_REQUEST` with the sentence in A8, but `NOT_FOUND` without a message in A7: keep the difference.
- The link code is stored in plain form by TS and compared as text; TS and Rust share the table, so keep it. Never log it.

## Open points
- A25 needs "create a person's first space" and "create a bot with a thread" inside one call path on PostgreSQL. If these functions are not on main when this runs, leave `provision_identity` out, say so in the report, and MSG-10 treats open sign-up as switched off until then.
