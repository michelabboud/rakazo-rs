# MSG-6 · Sending to Linq texting, Linq WhatsApp and Lark

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-5 |
| Grade | **B** |
| Size | no procedure; about 700 new lines |
| Files you may create or edit | `crates/adapters/src/messaging_send/{linq.rs,linq_whatsapp.rs,lark.rs}`, `crates/adapters/src/messaging_send/mod.rs` (three match arms), `crates/adapters/tests/messaging_send_linq_lark.rs` |
| Shared lines | none |

**V** = `packages/adapters/src/providers/messaging/`.

## Scope
The same `ChatSender` actions as MSG-5 for these three platforms. All three are direct only.
Not in it: their webhooks (MSG-9), the stored connection (MSG-1), Lark formatting beyond today's `lark_post_content` (MSG-25).

## Today in Rust
`messaging_rest.rs`: `linq_send_message`, `linq_create_params`, `clamp_linq_idempotency_key`, `is_permanent_linq_send_error`, `linq_transport`, `encode_/decode_linq_thread_id`, `split_linq_reply`; `linq_whatsapp_post_message`, `format_linq_whatsapp_idempotency_key`, `is_permanent_linq_whatsapp_send_error`, `parse_linq_whatsapp_api_error`, `encode_/decode_linq_whatsapp_thread_id`; `lark_post_message_body`, `lark_post_content`, `lark_domain`, `encode_/decode_lark_thread_id`. Use all of them.

## Tables
None.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| L1 | Linq: each message leaves from the connection's own line, also the first one to a person. Base address must be https, else the connection is unusable: `Linq baseUrl must use https://`. | V`linq/linq-messaging.ts:138-149,169-172` |
| L2 | Linq: idempotency key from the row, clamped; one try, 10 s; result may report its transport. A wait time found in headers or body of the error is used. | V`linq/linq-messaging.ts:162-168,243-257,265-271` |
| L3 | Linq thread ids: `linq:<chat>`, also with `:dm` or `:group`, and `linq:pending:<handle>` for a person not written to yet. | V`linq/linq-messaging.ts:273-297` |
| L4 | Linq: 400, 401, 403, 404, 422 are permanent. Receipt is "typing". It only answers: never starts a conversation (`replyOnly`). | V`linq/linq-messaging.ts:237-262`, V`linq/linq-helpers.ts` |
| L5 | Linq WhatsApp: text only, trimmed; empty is a permanent error. `POST <base>/chats/<chat>/messages` with the chat id percent-encoded and an `Idempotency-Key` header. | V`linq-whatsapp/linq-whatsapp-adapter.ts:271-301` |
| L6 | Linq WhatsApp: an accepted answer without an id is a retryable failure. | V`linq-whatsapp/linq-whatsapp-adapter.ts:303-315` |
| L7 | Linq WhatsApp error classes: 429 and 5xx retry; code 2036 and 1000 to 2999 and 4000 to 4999 permanent; 3000 to 3999 retry; otherwise by status 400, 401, 403, 404, 422 permanent. | V`linq-whatsapp/linq-whatsapp-adapter.ts:64-85` |
| L8 | Linq WhatsApp cannot open a conversation: `Linq WhatsApp is reply-only; wait for an inbound customer message before sending.` No receipt, no deletion, no file. Its 24-hour window and recipient check are MSG-4 rule Q2 with MSG-1 rule R20. | V`linq-whatsapp/linq-whatsapp-adapter.ts:163-167,334-350` |
| L9 | Lark: access by a tenant token from app id and secret, taken from the region's host (`open.feishu.cn` or `open.larksuite.com`), kept until shortly before it expires, one request at a time for it. | V`lark/lark-adapter.ts:58-64`, V`lark/lark-messaging.ts:7-13` |
| L10 | Lark send: `im/v1/messages?receive_id_type=chat_id`, `msg_type` `post`, `content` as JSON text, `uuid` = first 32 hex characters of SHA-256 of the idempotency key, so Lark drops a repeat for an hour. | V`lark/lark-adapter.ts:254-291,307-310` |
| L11 | Lark direct thread: create a `p2p` chat with the person's open id; no chat id in the answer → error `Lark did not return a direct chat ID`. Thread reply in a group chat is refused: `Lark group thread replies are not supported`. | V`lark/lark-adapter.ts:242-253,272-275` |
| L12 | Lark answers 200 with a `code`; any code other than 0 is a failure, and none is permanent. | V`lark/lark-adapter.ts:312-316`, V`lark/lark-messaging.ts:51-62` |
| L13 | A Lark request holds at most 28,000 bytes of content, counted in UTF-8 after JSON encoding. | V`lark/lark-messaging.ts:15-24` |

## Access
As MSG-5 P1. Linq connections may be paused (MSG-1 R10): the sender returns the paused error.

## Transactions and order
None. The Lark token request is not made while another part holds a lock.

## Build steps
1. `linq_whatsapp.rs` (smallest, shows the pattern). Percent-encode the chat id: the existing builder does not; do it in the caller or fix the builder with a test.
2. `linq.rs`: address, header names and body come from the public Linq API documentation, because the TS vendor package is not installed here. The base address is the connection's or the documented default.
3. `lark.rs` with an injected clock for the token.
4. Three match arms in `mod.rs`.

## Acceptance tests
`crates/adapters/tests/messaging_send_linq_lark.rs`, loopback server:
1. One text each, exact request; transport of Linq. (L1, L2, L5, L10)
2. The same row sent twice carries the same key, longer keys stay within the limit and differ for different rows. (L2, L5, L10)
3. Every status and code of L4, L7, L12, with and without a wait time: class as stated, one request.
4. `linq:pending:` id for a first message; ids of L3 both ways; malformed ids refused.
5. Accepted without id. (L6) 6. Opening a thread on each. (L8, L11)
7. Lark token: two parallel sends ask once; used until expiry; refused token → asked again once. (L9)
8. Paused connection: no request, error marked paused. 9. Errors contain no key, token, number or text.

## Traps
- `linq` and `linq-whatsapp` are two products with different hosts, keys and error codes.
- Content limits count bytes for Lark, seven-bit units or UTF-16 units for Linq (`split_linq_reply`).

## Open points
- L2 depends on Linq's public documentation for its request; a live check with a test line is required and must be named in the report.
