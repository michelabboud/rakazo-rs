# MSG-9 · Receiving: WhatsApp, Sendblue, Linq, Linq WhatsApp and Lark

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-8 |
| Grade | **C** (signature checks, phone numbers as identities). Cases 1 to 5 written by Ari or Opus before the run |
| Size | no new route; 5 platforms; about 1,000 new lines |
| Files you may create or edit | `crates/adapters/src/messaging_receive/{whatsapp.rs,sendblue.rs,linq.rs,linq_whatsapp.rs,lark.rs}`, `crates/adapters/src/messaging_receive/mod.rs` (five match arms), `crates/adapters/tests/messaging_receive.rs` |
| Shared lines | none |

**V** = `packages/adapters/src/providers/messaging/`.

## Scope
Verification, decoding and delivery reports of these five platforms inside the frame of MSG-8.
Not in it: downloading files (MSG-11; here only a file's id, name, type and size are reported), sending.

## Today in Rust
All in `messaging_rest.rs` unless noted: `whatsapp_verify_challenge`, `verify_whatsapp_hub_signature`, `parse_whatsapp_statuses`; `verify_sendblue_webhook`, `sendblue_participants`, `sendblue_roster_at_ms`, `sendblue_group_name`, `sendblue_transport`, `parse_sendblue_statuses`, `encode_sendblue_thread_id`; `verify_standard_webhooks`, `decode_standard_webhook_secret`, `linq_event_owner_phone`, `linq_event_sender_phone`, `linq_sent_at_ms`, `linq_transport`, `parse_linq_statuses`; `parse_linq_whatsapp_statuses`, `linq_whatsapp_sent_at_ms`, `is_whatsapp_recipient_eligible`, `normalize_whatsapp_e164`, `normalize_whatsapp_phone_digits`; `verify_lark_webhook`. `messaging_twa.rs`: `WhatsAppSurface::normalize_inbound`. Missing: Lark's signature, decryption and content.

## Tables
None.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| V1 | WhatsApp `GET`: subscription check with the configured token, answers the challenge as text. `POST`: `x-hub-signature-256` over the raw body with the app secret. | V`whatsapp/whatsapp-messaging.ts:17-53` |
| V2 | WhatsApp: direct only. Image, audio, video, document and sticker become files with the media id; size asked from the media lookup within 2 s; number or numeric text, else unknown. | V`whatsapp/whatsapp-messaging.ts:85-100` |
| V3 | WhatsApp delivery reports are in `entry[].changes[].value.statuses[]`: id and status in upper case; incomplete ones are skipped. One delivery may hold messages and reports. | V`whatsapp/whatsapp-messaging.ts:206-229` |
| V4 | Sendblue: secret header; services iMessage, SMS, RCS only. With a group id it is a group message: roster without the own line, roster time, group name. | V`sendblue/sendblue-messaging.ts:18-37,101-129` |
| V5 | Sendblue posts for outgoing messages (`is_outbound` true) are delivery reports, never messages. | V`sendblue/sendblue-messaging.ts:91-99` |
| V6 | Linq: signed by its secret. A message counts only if it is not a group, not outgoing, the sender is a valid E.164 number, and the receiving line is this connection's. Otherwise ignored with success. Text only; files are dropped. `from` and label = the normalised number. | V`linq/linq-messaging.ts:176-214` |
| V7 | Linq reports: `message.sent`, `.delivered`, `.read`, `.failed`, only for the own line, with transport and, for failed, the code. | V`linq/linq-helpers.ts:120-167` |
| V8 | Linq WhatsApp: Standard Webhooks (`webhook-id`, `webhook-timestamp`, `webhook-signature`, 300 s), either of two secrets. Refused: 401 `Invalid Linq WhatsApp webhook signature`; bad JSON: 400 `Invalid JSON`. | V`linq-whatsapp/linq-whatsapp-webhook.ts:21-65`, V`linq-whatsapp/linq-whatsapp-adapter.ts:169-179` |
| V9 | Only `message.received` with direction `inbound`, a message id and a chat id. Missing customer, customer kind or line → ask `GET <base>/chats/<chat>` (10 s); 404 gives nothing; another failure → 503 `Unable to resolve WhatsApp chat`. | V`linq-whatsapp/linq-whatsapp-adapter.ts:181-217,371-392` |
| V10 | Other line, or customer not eligible → 200 `OK`, nothing passed on. `from` = digits of the number. | V`linq-whatsapp/linq-whatsapp-adapter.ts:219-235` |
| V11 | Text = the `text` parts joined by line breaks. A message with other parts only is passed on with empty text: it renews the reply window (MSG-10 rule D5). No parts at all → ignored. | V`linq-whatsapp/linq-whatsapp-adapter.ts:237-245,407-418` |
| V12 | Lark: bad JSON → 400 `Invalid JSON`. With an encrypt key: `x-lark-signature` = hex SHA-256 of timestamp + nonce + key + raw body, constant time, timestamp 1 to 12 digits and within 300 s; else 403 `Forbidden`. | V`lark/lark-adapter.ts:89-110,317-333` |
| V13 | Lark: `encrypt` field without a configured key → 403; with one: base64, AES-256-CBC, key = SHA-256 of the encrypt key, first 16 bytes are the IV, PKCS#7 padding; failure → 403. | V`lark/lark-adapter.ts:111-121` |
| V14 | Lark: verification token from `header.token` or `token`, constant time, else 403. Then `url_verification` → `{"challenge":…}`; any event other than `im.message.receive_v1`, a group chat, or the bot's own message → `{}`. | V`lark/lark-adapter.ts:122-130` |
| V15 | Lark text: type `text` its text; type `post` the title as `# title`, then one line per row: text, `[text](address)`, `@name`, code blocks unchanged. Mention keys (`@_user_1`) replaced by `@name` as whole words, longest first, not inside code. Other types: empty text. Locale of a post: own content, else `zh_cn`, `en_us`, first. | V`lark/lark-adapter.ts:335-418` |
| V16 | Lark images: key must match `^[\w-]+$`, each once, at most the attachment count limit. The type is known only from the bytes. | V`lark/lark-adapter.ts:165-171,440-459` |
| V17 | Lark sender's name: asked once per person, kept in memory; a failure leaves the id. Sent time = `create_time` in ms. | V`lark/lark-adapter.ts:138-156,233-236` |
| V18 | Delivery reports are applied only after the request was verified and accepted, one after the other, each through `apply_status`. | `packages/adapters/src/messaging/chat-sdk-surface.ts:613-617` |

## Access
Signature first (MSG-8 W3). For V9 the question to Linq goes to the connection's own base address, with the chat id percent-encoded.

## Transactions and order
None.

## Build steps
1. One module per platform, each with `decode`. 2. AES for V13: see Open points. 3. Lark bot id (`bot/v3/info`) is read once at first use and kept. 4. Five match arms.

## Acceptance tests
`crates/adapters/tests/messaging_receive.rs`, signed fixtures built in the test:
1. Each platform: valid, changed body, missing header, wrong secret. Linq WhatsApp with old and new secret. (V1, V4, V6, V8, V12)
2. Time limits at 300 and 301 s for Linq WhatsApp and Lark.
3. Lark encrypted: round trip, broken padding, missing key, wrong token after correct decryption. (V13, V14)
4. Linq: group, outgoing, other line, missing line, sender that is no number. (V6)
5. Linq WhatsApp: ineligible market, not on the list, unknown customer kind, other line; fallback lookup with 200, 404, 500. (V9, V10)
6. Non-text message with empty text; no parts. (V11)
7. Reports of four platforms including an outgoing Sendblue post, one for a foreign line, and one WhatsApp body with a message and two reports. (V3, V5, V7, V18)
8. Sendblue group with roster; the own line not among the participants. (V4)
9. Lark post with title, link, mention in code and outside, two images, one bad key; locale forms. (V15, V16)

## Traps
- WhatsApp signs escaped Unicode as sent: verify the raw bytes, not a re-encoded body.
- Sendblue has no body signature; its check is a shared secret in a header. Keep the comparison in constant time.

## Open points
- **AES-CBC is not among the workspace's direct dependencies** (`aes` is in the lock file through `aes-gcm`, `cbc` is not). Decision needed: allow `aes` (already locked) as a direct dependency of `rakazo-adapters` and write the CBC step by hand, or add `cbc`. Until then an installation with `LARK_ENCRYPT_KEY` answers 403 to encrypted events; Lark without encryption works. Stop and report instead of choosing.
- Linq's message format beyond the fields named here comes from its public documentation.
