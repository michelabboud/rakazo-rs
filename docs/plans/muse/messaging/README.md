# Messaging, mail and notifications

30 packages: 1 × A, 14 × B, 15 × C. For every C package the numbered tests it names are written by Ari or Opus before the run, and a deep review follows. Three packages wait for an owner decision (25, 29, 30), one for a decision of the meetings area (23, with MTG-15).

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [MSG-1](MSG-1-platform-registry.md) | Which chat platforms are connected, with which credentials | C | 900 | example area |
| [MSG-4](MSG-4-outbound-queue.md) | Outgoing queue: files, invitations, late answers, delivery status, sweep | B | 900 | example area |
| [MSG-2](MSG-2-slack-workspaces.md) | Connecting Slack workspaces | C | 1,000 | MSG-1 |
| [MSG-3](MSG-3-chat-accounts.md) | Linked chat accounts, link codes, memberships, agent connections | C | 1,300 | MSG-1, 2 |
| [MSG-5](MSG-5-send-slack-telegram-whatsapp-sendblue.md) | Sending: Slack, Telegram, WhatsApp, Sendblue | B | 1,300 | MSG-1, 4 |
| [MSG-6](MSG-6-send-linq-lark.md) | Sending: Linq, Linq WhatsApp, Lark | B | 700 | MSG-5 |
| [MSG-7](MSG-7-replies.md) | Passing answers on to linked chats and groups | B | 1,200 | MSG-4, 5 |
| [MSG-8](MSG-8-webhooks-slack-telegram.md) | Receiving: the address, Slack, Telegram | C | 1,250 | MSG-1, 2, 4 |
| [MSG-9](MSG-9-webhooks-whatsapp-sendblue-linq-lark.md) | Receiving: WhatsApp, Sendblue, Linq, Lark | C | 1,000 | MSG-8; Lark with encryption: decision |
| [MSG-10](MSG-10-direct-messages.md) | A person writes to their bot | C | 1,050 | MSG-3, 4, 8, ORG-11, ORG-34 |
| [MSG-11](MSG-11-inbound-files-and-order.md) | Files in direct messages, order of messages | B | 1,400 | MSG-9, 10, PAG-4 |
| [MSG-12](MSG-12-groups-and-chat-routines.md) | Group chats, routines started by a chat message | B | 950 | MSG-10 |
| [MSG-13](MSG-13-telegram-polling.md) | Telegram without a public address | B | 450 | MSG-1, 8 |
| [MSG-14](MSG-14-team-chat-intake.md) | Team chat: a channel message starts a run | B | 1,200 | MSG-2, 5, 8, 10, 11, 12 |
| [MSG-15](MSG-15-team-chat-overheard.md) | Team chat: messages nobody addressed to the bot | B | 750 | MSG-14, models area, BIL-3 |
| [MSG-16](MSG-16-team-chat-answers.md) | Team chat: answers, questions, delegated answers | B | 600 | MSG-7, 14 |
| [MSG-17](MSG-17-team-chat-tools.md) | Three team chat tools | C | 750 | TOOL-1, MSG-4, 5, 14 |
| [MSG-18](MSG-18-mailbox.md) | Mailbox: reading, state, labels | A | 900 | T3, ORG-1 or MEM-1 |
| [MSG-19](MSG-19-sending-mail-and-email-tools.md) | Sending mail, four email tools | C | 1,100 | MSG-18, TOOL-1 |
| [MSG-20](MSG-20-inbound-email.md) | Email to a bot: route, saving, what it starts | C | 1,100 | MSG-11, 12, 18 |
| [MSG-21](MSG-21-push-registrations.md) | Phones that want notifications | C | 450 | T3 |
| [MSG-22](MSG-22-notifications-and-expo.md) | Notifications through Expo, members' messages, receipts | B | 1,100 | MSG-21, TOOL-8 |
| [MSG-23](MSG-23-live-status-card.md) | Live status card on the lock screen | C | 900 | MTG-15 (HTTP/2), MSG-21, 24 |
| [MSG-24](MSG-24-notification-stream.md) | Signals and alerts into open apps, one shared listener | B | 900 | ORG-1 |
| [MSG-25](MSG-25-chat-formatting.md) | Formatting and splitting per messenger | B | 1,100 | **decision**; MSG-4, 5, 6 |
| [MSG-26](MSG-26-channel-settings.md) | A channel's settings, answering its questions in the app | C | 550 | tools area (card answers) for one of four |
| [MSG-27](MSG-27-bots-messaging-bots.md) | Bots writing to other bots and into groups (two runs) | B | 1,400 | TOOL-1, 2, MSG-11 |
| [MSG-28](MSG-28-agent-connections.md) | Bots of different people: ask, answer, use a connection | C | 700 | TOOL-1, 5, MSG-3, 4, 27 |
| [MSG-29](MSG-29-reading-raw-email.md) | Reading and checking a raw email | C | 900 | **decision**; MSG-20 |
| [MSG-30](MSG-30-teams-and-photon.md) | Microsoft Teams, iMessage through Photon | C | 900 + | **decision**; MSG-1, 4, 5, 8 |

Independent lines: **a** 1 → 2 → 3 · **b** 4, then 5 → 6 → 7 once 1 is done · **c** 8 → 9, 8 → 10 → 11 and 12 → 14 → 15, 16, 17 · **d** 18 → 19 · **e** 21 → 22 · **f** 24 → 23 · **g** 27 → 28 · 13 any time after 8, 26 any time.

First runs at the same time: 1, 4, 18, 21, 24, 26. The shortest way to a working chat: 1, 4, 5, 2, 3, 8, then ORG-11 and ORG-34, 10, 7.

Never at the same time (same files): 8, 9, 13's decoding changes (`messaging_receive/`); 5, 6, 25 (`messaging_send/`, `messaging_rest.rs`); 7, 16 (`messaging_delivery/mirror.rs`); 21, 23 (`rpc_push_pg.rs`); 10, 11, 12, 14 (the sink); 24 and anything in `threads_stream/pg.rs`; 22 and TOOL-8 (`run_turn/notify.rs`).

## Where everything is

| Procedure, route, job, tool | Package |
|---|---|
| `messaging/installations/{list,start,complete,setBot,remove}` | MSG-2 |
| `messaging/status`, `link/start`, `identities/{setBot,unlink}`, `channels/{list,respond,leave}`, `connections/{list,respond,revoke}` | MSG-3 |
| `mail/{mailboxes,threads,thread,setThreadState}`, `mail/labels/{list,create,delete,setOnThread}` | MSG-18 |
| `mail/send` | MSG-19 |
| `notifications/registerPush`, `unregisterPush` | MSG-21 |
| `notifications/followWorkActivity`, `registerWorkActivityStarts` | MSG-23 |
| `notifications/subscribe` | MSG-24 |
| `notifications/registerCallPush` | handed over: MTG-15 |
| `notifications/subscribeCalls`, `declineIncomingCall` | handed over: MTG-14 |
| `externalConversations/{updatePolicy,botChoices,asks,answer}` | MSG-26 |
| `bots/{emailAddress,emailAddresses,claimEmailAddress}` | already work (`PgBots2Store`) |
| Route `/api/v1/messaging/webhook/:provider`, `/api/v1/phone/webhook` | frame, Slack, Telegram: MSG-8; WhatsApp, Sendblue, Linq, Lark: MSG-9; Teams, Photon: MSG-30 |
| Route `/api/v1/messaging/install/slack/callback` | MSG-2 |
| Route of inbound email | MSG-20, its reader MSG-29 |
| Product e-mails: unsubscribe routes (GET, POST), job `email.lifecycle`, welcome mail | handed over: account area (ACC-21, ACC-22) |
| Job `messaging.send` | works for plain text; MSG-4 completes it |
| Job `messaging.reply` | works for one case; MSG-7 completes it |
| Jobs `messaging.deliver`, `messaging.progress` | MSG-7 |
| Job `messaging.inbound_settle` | MSG-11 |
| Job `messaging.credential-cleanup` | MSG-2 (values stored here need nothing; a remote store: MOD-18) |
| Jobs `team_chat.engage`, `team_chat.ambient` | MSG-14, MSG-15 |
| Job `push.receipt` | MSG-22 |
| Tools: share a reply, link a message, delete a post in a team chat | MSG-17 |
| Tools `message_bot`, `handoff_to_bot`, `post_to_group` | MSG-27 |
| Tools `connect_agent`, `respond_agent_connection`, `message_agent` | MSG-28 |
| Tools `read_email`, `delete_email`, `claim_email_address`, `send_email` | MSG-19 |
| Telegram polling, Slack and Telegram decoding | MSG-13, MSG-8 |
| Hosted numbers (`phone/webhook` of Sendblue, Linq numbers) | address: MSG-8; messages: MSG-9; sending: MSG-5, 6 |
| Push: Expo | MSG-22 · APNs for the live card: MSG-23 · APNs for ringing: MTG-15 · browser: the app shows what MSG-24 delivers |
| Chat alerts | published by TOOL-8 and MSG-22, delivered by MSG-24 |

## What works today

- `messaging.send` for text to a linked direct chat on Slack, Telegram, WhatsApp, Sendblue, Linq, Lark through `crates/adapters/src/messaging_rest.rs` and `messaging_twa.rs`; the queue table, its states and its repeats.
- `messaging.reply` for a finished run whose thread is a linked direct chat.
- Signature checks for Slack and Telegram exist as functions, without a route in front of them.
- The three address procedures of bots. Everything else of this scope answers from the in-memory router, or is missing.

## Handed over

| What | To |
|---|---|
| Ringing, call tools, call stream | MTG-14, MTG-15 |
| `message_user`, progress text; `run_subagent`; `request_takeover` | TOOL-9; tools area; computers area |
| Returning a delegated answer to the asking bot (uses `message_bot` of MSG-27) | tools area |
| Reading workspace files for attachments, "earlier files" of a chat | tools area; MSG-19 and MSG-27 name what waits for it |
| Judge model of MSG-15, speech to text of voice messages | models area, calls area |
| Remote secret stores, `secret.cleanup` | MOD-3, MOD-18 |
| Calling MSG-21's session functions at sign-out, password change, account deletion | sign-in area |
| Calling `remove_for_bot` (MSG-2) at bot removal; `list_for_spaces` (MSG-26) | ORG-22; ORG-8 |
| Calling the sweeps of MSG-4 and MSG-14 on each pass | TOOL-14 |
| The general hook and GitHub routes; they reuse `inbound_routines.rs` of MSG-12 | routines area |
| Operator commands for messaging settings; email limits per account | operations area |

## Owner decisions

| Decision | Waits | Recommendation |
|---|---|---|
| Markdown parser and character segmentation | MSG-25 | yes, after the dependency check; the rest works without |
| Parser for email (MIME), DKIM with DNS, HTML to text | MSG-29, so receiving email at all | yes; own code here would be the wrong saving |
| HTTP/2 for Apple | MSG-23, MTG-15 | yes: it needs a feature of the HTTP client already in use |
| AES-CBC for Lark with an encryption key | part of MSG-9 | yes, small; until then such a Lark app is refused with a clear message |
| Teams, Photon, Photon's gRPC stream | MSG-30 | Teams yes; Photon by webhook only |
| Image library for the bot's picture | one field of MSG-22 | no; the phone draws its own |
| Live checks with a test workspace, test bot and test number | release of 5, 6, 8, 9, 13 | needed: the vendor libraries TypeScript uses are not in the repository |
