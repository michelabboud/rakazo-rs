# MSG-8 · Receiving: the webhook address, Slack and Telegram

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-1, MSG-2 (uninstall), MSG-4 (`apply_status`) |
| Grade | **C** (the only check on who may write into chats is the signature). Cases 1 to 6 written by Ari or Opus before the run |
| Size | 2 web routes, 2 platforms; about 1,200 new lines |
| Files you may create or edit | `bins/api/src/messaging_webhooks.rs`, `crates/adapters/src/messaging_receive/{mod.rs,slack.rs,telegram.rs,albums.rs,links.rs}`, `bins/api/tests/messaging_webhooks.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod messaging_receive;` · `app.rs`: merge `messaging_webhooks::router(registry, sink)` outside the RPC router |

**C** = `packages/adapters/src/messaging/chat-sdk-surface.ts`, **N** = `packages/adapters/src/messaging/installed-messaging-surface.ts`, **V** = `packages/adapters/src/providers/messaging/`, **RT** = `apps/api/src/messaging/messaging-runtime.ts`.

## Scope
`ALL /api/v1/messaging/webhook/:provider`, `POST /api/v1/phone/webhook` (an older address for `sendblue`), the common frame around every platform, and the decoding of Slack and Telegram into one event type, with the routing of that event.
Not in it: the other platforms (MSG-9), polling (MSG-13), Teams and Photon (MSG-30), what happens to an event: direct (MSG-10, MSG-11), group (MSG-12), team chat (MSG-14). They implement the sink trait of step 1; in this package a platform whose sink is not there yet answers as rule W9 (failure, so the platform tries again), never with a false success.

## Today in Rust
`messaging_rest.rs`: `verify_slack_webhook`, `verify_telegram_webhook`, `enrich_slack_team_room`, `slack_redelivery_keys`, `telegram_channel_name`, `telegram_accepts_group`, `telegram_group_thread_id`, `telegram_departures`, `constant_time_eq`. `messaging_twa.rs`: `MessagingInboundMessage`, `Departures`, `TelegramSurface::normalize_inbound` (text, mentions, departures; no files, entities or names of replies), `secret_matches`. Extend `MessagingInboundMessage` with the missing fields below instead of a second type.

## Tables
None here. `messaging_installations` through MSG-1; `external_conversations` in W13.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| W1 | Unknown or not connected provider: 404 `{"error":"Unknown provider"}`, before the body is read. Named platforms (`telegram-work`) have their own address. A paused one: 404 `{"error":"Messaging provider paused"}`. | `apps/api/src/messaging/messaging-webhook.ts:10-23`, `packages/adapters/src/messaging/deployment-messaging-surface.ts:233-246` |
| W2 | Body over 256 KiB, declared or counted while reading: 413 `Payload too large`. | C:71-72,570-580,863-879 |
| W3 | The signature is checked over the raw bytes before anything is parsed or looked up. | V`slack/slack-install-provider.ts:111-123` |
| W4 | Slack: `x-slack-request-timestamp` digits only and at most 300 s off; `v0=` HMAC-SHA-256 of `v0:<timestamp>:<body>`, compared in constant time. Else 401 `Invalid webhook`. | V`slack/slack-install-provider.ts:114-123`, N:102-108 |
| W5 | Slack `url_verification`: answer `{"challenge":…}`, after the signature check. | N:109, V`slack/slack-install-provider.ts:133` |
| W6 | Workspace mode: no `team_id` → 400 `Missing workspace`; `app_uninstalled` → remove that workspace's installation, 200 empty; no active installation → 200 empty. Otherwise the event is handled with that installation. | N:109-128 |
| W7 | Telegram: header `x-telegram-bot-api-secret-token` equals the configured secret, in constant time. A webhook post to a bot without a secret is refused. | V`telegram/telegram-messaging.ts:75-126` |
| W8 | The answer waits until the sink has taken the event, so a platform's "delivered" never precedes the stored message. | C:584-601 |
| W9 | Sink failure: 500 `Inbound processing failed`. The same delivery sent again must be processed in full. Repeats of a processed one change nothing (the stored message's nonce decides, not memory). | C:602-612 |
| W10 | Dropped without a trace, with success: the bot's own messages and system messages; group messages on a platform or bot without groups; Telegram channels (`chat.type` `channel`). | C:621-631, V`telegram/telegram-messaging.ts:309-317` |
| W11 | Event fields: `handle` = platform's message id; `from`; `from_label` unless equal to `from`; `channel_name` and `participants` only in groups; `mentions_bot` only in groups; `sent_at` only when the platform gives a valid time; `media_url` = first file with a public address; `attachments` = files only reachable with the platform's credentials. | C:621-670 |
| W12 | Text: plain text of the message; each link whose label is not its address becomes `label (address)`; an unlabelled one just its address. If there are credential files, addresses of the other files are added, one per line. Beyond 8,000 characters per webhook the text is taken as it came. | C:45-69,653-662,752-817 |
| W13 | Routing: event of an installation, not direct → team chat with the channel's bot (W14); no installation, configured team-chat bot, and provider `slack`, not direct → team chat with that bot; all others → direct or group handling. | RT:183-215, `apps/api/src/messaging/team-chat-startup.ts:3-14` |
| W14 | The channel's bot: `external_conversations` for (`slack`, workspace, conversation key) answers with its own bot; if that bot is archived, the row moves to the installation's bot, only if it still names the archived one; no row → installation's bot. | RT:38-65 |
| W15 | Installation events carry: installation id, its space and bot, workspace id; `conversation_key` = `<installation id>:<channel>`; `handle`, `from` and participants prefixed with `<workspace id>:`; thread id with the installation prefix. An event naming another workspace is an error (W9). | N:327-348 |
| W16 | Slack group events: `reply_thread_id` = `thread_ts` or none; `sender_is_bot` for `bot_id` or subtype `bot_message`; `kind` = mention for `app_mention` or a message that mentions the bot, else ambient. Slack sends both events for one mention; both have the same message id. | V`slack/slack-messaging.ts:224-256` |
| W17 | Slack group names: 1 s to look one up (MSG-5 P16), else none. Sizes of files not reported: 2 s. | C:692-735 |
| W18 | Telegram: group name = chat title; topic messages keep their topic, plain replies do not; `left_chat_member` reports who left, or that the bot itself left. `/start <code>` is an ordinary message. | V`telegram/telegram-messaging.ts:221-227,303-344` |
| W19 | Slack mentions of people in text (`<@U…>`) are shown as names where known. Files of an `app_mention` event that carries none are looked up once for the same message. | C:230-254 |
| W20 | Telegram albums: messages with the same chat, topic and `media_group_id` are one message. Collect them until 1 second has passed since the newest, at most the 10 newest. Result: id, sender and time of the message with the highest id; text and links of the first (by id) that has text; files of all in id order; a mention if any mentions the bot; the first reply reference. All webhook answers of the group wait for that one result and share it (W8, W9). | library `@chat-adapter/telegram`, `processIncomingMediaGroup`, read in 4.45.0; TS pins 4.44.0 |
| W21 | Telegram commands: a message whose first entity is a `bot_command` at offset 0 is accepted and dropped, except `/start` followed by text (W18). Nothing is stored and nobody is answered. | V`telegram/telegram-messaging.ts:221-227`; library `parseSlashCommand` |

## Access
The signature is the sender's identity; no session, no cookie is read. Answers never say whether a person, workspace or channel exists (W6).

## Transactions and order
No transaction is open while a platform is asked for names. W14's move is one conditional update.

## Build steps
1. `messaging_receive/mod.rs`: extended event type; trait `InboundSink` with `direct`, `group`, `team_chat`, `status`, each returning a result; `decode(platform, headers, raw body, now) -> Refused(status, text) | Challenge | Events | Uninstalled | Ignore`.
2. `slack.rs`, `telegram.rs`: verification through the existing functions, decoding from the platforms' public event formats. Slack subtypes that are edits, deletions, joins and topic changes are ignored; `file_share` and thread broadcasts are messages.
   `albums.rs`: W20, a map in the process keyed by platform, chat, topic and group id; the first message's task waits and hands the result to the others. Keep it free of HTTP types: MSG-13 uses it too.
3. `links.rs`: W12 for Slack's `<address|label>` form and Telegram's `entities` (offsets count UTF-16 units). No Markdown parser needed.
4. Router: limits, W1 to W9, routing with W13 and W14.
5. Telegram's status route has nothing to report; statuses are only in MSG-9 platforms, but the frame calls `status` after a verified and accepted request.

## Acceptance tests
`bins/api/tests/messaging_webhooks.rs`, fixed clock, recording sink:
1. Slack: valid; changed body; old and future timestamp at 300 and 301 s; missing headers; wrong length signature. (W3, W4)
2. Nothing is looked up or stored for a refused request (recording registry and sink). (W3)
3. Telegram: right, wrong, missing secret; bot without secret. (W7)
4. Challenge with and without signature. (W5)
5. Workspace mode: missing team, unknown team, inactive installation, uninstall then message. (W6)
6. Event naming a second workspace: failure, nothing stored. (W15)
7. 256 KiB and one byte more, with and without declared length. (W2)
8. Sink fails once, the same delivery again succeeds; delivered twice. (W8, W9)
9. Direct and group messages of both platforms, with links, names, a bot's own message, a channel post, a topic, departures. (W10 to W12, W16, W18)
10. Routing table of W13, including a named Telegram bot and a group while groups are off.
11. Archived channel bot moves to the installation's bot; two events at once move it once. (W14)
12. `/api/v1/phone/webhook` equals `/webhook/sendblue`; unknown and paused provider. (W1)
13. Album of three: one event with three files; caption on the second; sink fails once: all three answers 500, sent again: one event. `/help`, `/start`, `/start abc`. (W20, W21)

## Traps
- Do not use the JSON extractor of the web framework: it consumes the bytes the signature covers and answers with its own texts.
- The same Slack message arrives as `message` and `app_mention`, possibly at the same moment.

## Open points
- TS decodes with vendor libraries that are not installed here, so the exact text form of rare elements (Slack blocks without text, Telegram quotes) can differ. Compare with recorded deliveries of a test workspace and a test bot before going live, and say so in the report.
- W19's name lookup needs `users.info`; a failed lookup leaves the id.
