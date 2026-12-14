# MSG-5 · Sending to Slack, Telegram, WhatsApp and Sendblue

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-1 (credentials), MSG-4 (the `ChatSender` trait) |
| Grade | **B** |
| Size | no procedure; about 1,300 new lines |
| Files you may create or edit | `crates/adapters/src/messaging_send/{mod.rs,http.rs,slack.rs,telegram.rs,whatsapp.rs,sendblue.rs}`, `crates/adapters/tests/messaging_send.rs`, `bins/worker/src/messaging_delivery.rs` (remove `EnvProviderCredentials`, use the new sender), `bins/worker/src/messaging_delivery/{port.rs,tests.rs}` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod messaging_send;` · worker `main.rs`: build `MessagingRegistry` and `PlatformSender` instead of `EnvProviderCredentials` |

**V** = `packages/adapters/src/providers/messaging/`, **C** = `packages/adapters/src/messaging/chat-sdk-surface.ts`, **N** = `packages/adapters/src/messaging/installed-messaging-surface.ts`.

## Scope
One component, `PlatformSender`, that turns "thread, text, optional file" into the platform's requests for these four, and offers the other outgoing actions: open a direct thread, show a receipt, delete an own message, link to a message, read recent messages.
Not in it: Linq, Linq WhatsApp, Lark (MSG-6); Teams, Photon (MSG-30); turning Markdown into each platform's formatting and splitting long replies by structure (MSG-25; until then text goes out as it does today, see P9); incoming files (MSG-11).

## Today in Rust
`messaging_rest.rs`: `slack_post_message`, `slack_get_permalink`, `slack_delete_allowed`, `is_slack_message_ts`, `is_slack_permanent_error`, `telegram_send_message`, `whatsapp_send_text`, `sendblue_send_message`, `sendblue_send_group_message`, `decode_sendblue_thread_id`, `sendblue_transport`, `RequestSpec`, size constants, descriptors. `bins/worker/src/messaging_delivery.rs` has `HttpMessagingTransport`, `execute_spec`, `parse_retry_after`: move their logic into `http.rs`.
Wrong today: a Slack thread id `slack:<channel>:<thread ts>` is passed whole as the channel; named Telegram bots, WhatsApp rooms and Slack workspaces cannot be sent to; no files.

## Tables
None directly. Credentials come from `MessagingRegistry`.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| P1 | The thread id decides the platform and the credentials (`resolve_thread` of MSG-1). Slack installation missing or of another space: permanent `Messaging workspace unavailable`. Paused connection: error marked paused, not permanent. | N:130-139,213-243, `packages/adapters/src/messaging/deployment-messaging-surface.ts:169-199` |
| P2 | Every request is sent once. No retry inside the sender; the queue owns retries. Slack and Sendblue requests end after 10 s, others by the queue's 60 s. | V`slack/slack-messaging.ts:51-58`, V`sendblue/sendblue-messaging.ts:43-51`, `packages/adapters/src/messaging/messaging-platform-descriptor.ts:69` |
| P3 | A platform's wait time is used when it is a positive number of seconds and is capped at the shared maximum for retry-after values; anything else is ignored. | C:925-937 |
| P4 | Permanent errors. Slack: `channel_not_found`, `not_in_channel`, `is_archived`, `invalid_auth`, `account_inactive`, `token_revoked`, `cant_delete_message`. Telegram: 403. WhatsApp: code 131047, and a file refused for its size or for being empty. Sendblue: none. Every other failure is retried. | V`slack/slack-messaging.ts:188-200`, V`telegram/telegram-messaging.ts:279-282`, V`whatsapp/whatsapp-messaging.ts:48-50,162-171` |
| P5 | A file over the platform's limit (Telegram 50,000,000 bytes) fails for good before any request: `File is larger than the platform accepts`. | C:354-365, V`telegram/telegram-messaging.ts:287-301` |
| P6 | One file is one message with the row's text as caption. Telegram: PNG, JPEG, GIF or WebP up to 10,000,000 bytes goes as a photo, everything else as a document. | C:672-690 |
| P7 | Broadcast (a thread reply also shown in the channel): Slack only, needs a thread timestamp, no file. Errors, all permanent: `Broadcast replies do not support file attachments`, `Platform does not support broadcasting thread replies`, `Only a thread reply can be broadcast`. | C:366-371, V`slack/slack-messaging.ts:111-118` |
| P8 | The result is the platform's message id, or an empty text when it gives none; Sendblue also reports iMessage, SMS or RCS. | C:385-388, V`sendblue/sendblue-messaging.ts:125-129` |
| P9 | Slack gets the text in `markdown_text`, at most 12,000 characters. Telegram and WhatsApp hold 4,096 UTF-16 units. | V`slack/slack-messaging.ts:165-186`, V`telegram/telegram-messaging.ts:284-298`, V`whatsapp/whatsapp-messaging.ts:198-204` |
| P10 | Opening a direct thread. Sendblue: from the line and the number, no request. Telegram: `<provider>:<address>`. WhatsApp: from phone number id and address. Slack: `conversations.open`; in workspace mode the address is `<workspaceId>:<user>`, its installation is looked up by workspace, and the stored id gets the installation prefix. An address without a workspace there: `Workspace-scoped messaging address required`. | C:394-412, N:141-156, V`sendblue/sendblue-messaging.ts:62-63` |
| P11 | Receipt after a message was taken: Slack an `eyes` reaction on it (`already_reacted` counts as done); Telegram and Sendblue "typing"; WhatsApp nothing. Never fails the caller. | C:414-428, V`slack/slack-messaging.ts:75-82` |
| P12 | Delete: Slack only; the id must match `^\d+\.\d+$`, else permanent `Invalid Slack message timestamp`; `message_not_found` counts as done. Other platforms answer "not supported" (false). | C:450-465, V`slack/slack-messaging.ts:83-90` |
| P13 | Link to a message: Slack only, `chat.getPermalink`; malformed id, or `message_not_found`, `channel_not_found`, `thread_not_found` → none; only an https address is returned. | C:430-448, V`slack/slack-messaging.ts:119-130,202-216` |
| P14 | In workspace mode a stored message id may carry its workspace (`<workspaceId>:<ts>`); remove the matching one, refuse another: `Messaging handle belongs to another workspace`. Ids returned by a send carry none. | N:311-322 |
| P15 | Recent messages before a given one: ask for `limit + 1`, oldest first, return the last `limit` before it; the given one is not on the page → nothing. | C:467-490 |
| P16 | Group name of a Slack channel: `conversations.info`, cached 1 hour per channel, shared while running, a failure is not cached; none for direct chats. | V`slack/slack-messaging.ts:135-163` |
| P17 | Sendblue messages carry the status callback address `<API_URL>/api/v1/messaging/webhook/sendblue` only when `API_URL` is https. | V`sendblue/sendblue-messaging.ts:26-32` |

## Access
The caller passes the space id it acts for, or none for the queue. P1 compares it with the installation's space.

## Transactions and order
No database writes here. Never hold a transaction while calling (the invitation step of MSG-4 is the stated exception).

## Build steps
1. `http.rs`: one client, no redirects, body read up to 1 MiB, errors reduced to status and the platform's short error code. No message text, address, token or request address in an error: Telegram's address contains the token.
2. One module per platform: pure request builders (extend `RequestSpec` with a form or multipart body instead of adding a second type) and an answer reader.
3. File uploads, from each platform's public API documentation: Slack `files.getUploadURLExternal`, upload, `files.completeUploadExternal` with channel and thread; Telegram `sendPhoto` / `sendDocument` as multipart; WhatsApp `POST /<phone number id>/media`, then a message of type image, audio, video or document (limits: images 5 MB, audio and video 16 MB, document 100 MB).
4. `PlatformSender` implements `ChatSender` and P10 to P16 and is constructible in API and worker.
5. Remove `EnvProviderCredentials`; keep its tests by moving them to the new builders.

The host of every request is fixed in code or comes from the operator's own settings; the Slack upload address comes from Slack's answer: require https and a `slack.com` host.

## Acceptance tests
`crates/adapters/tests/messaging_send.rs` against a loopback server that records requests:
1. Text to each platform, direct and group, with the exact method, path, headers and body; named Telegram bot uses its own token. (P1, P8, P9)
2. Slack thread id with and without thread timestamp; installation id; wrong space; removed installation. (P1, P10)
3. Every permanent code, 429 with wait time, absurd wait time, 500, broken JSON, dropped connection: class as stated, exactly one request each. (P2 to P4)
4. Photo at 10,000,000 bytes and one more; document; 50,000,001 bytes without a request. (P5, P6)
5. Slack upload: three requests in order, name with non-ASCII characters; second step failing → retryable and nothing posted.
6. Broadcast with and without thread, with file, on Telegram. (P7)
7. Open thread for each; second use of the stored id makes no request. (P10)
8. Receipt repeated; deletion of a missing message; malformed ids. (P11, P12)
9. Link rules; foreign workspace prefix refused. (P13, P14)
10. History with the given message first, last, absent. (P15) 11. Channel name cache with a test clock. (P16)
12. The text of every error produced above contains none of the tokens used.
In `bins/worker/tests/pg_messaging_delivery.rs` the existing cases must stay green with the new sender.

## Traps
- Telegram: the numeric chat id may be negative; a topic is the third part of the id and goes to `message_thread_id`.
- Slack answers 200 with `ok:false`; Telegram's wait time is in `parameters.retry_after` of the body, not in a header.
- Slack's `ephemeral:` ids are not timestamps; P12's check comes before any request.

## Open points
- TS uses vendor libraries for these requests and they are not installed here, so the exact fields of uploads come from public documentation. A live check with one test workspace and one test bot is needed before this is called done; say in the report that it is missing.
- Telegram "typing" lasts 5 s; TS sends it once per message. Keep that.
