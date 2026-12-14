# MEM-21 · The two addresses that start a bot's routines: webhook and GitHub

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-18, MSG-12 (`routine_events`, `inbound_routines::deliver`), T4 (merged: the key is stored and opened in `bins/api/src/rpc_bots2/pg/credentials.rs:276-388`) |
| Grade | **C**: requests without a session, proved by a key. The tests marked † must exist and fail before the implementation. |
| Size | 2 web routes; about 750 new lines without tests |
| Files you may create or edit | create `bins/api/src/bot_webhooks/{mod,target,signature,payload,github}.rs`, `bins/api/tests/pg_bot_webhooks.rs` |
| Shared lines | the API's router: one `.merge(bot_webhooks::router(state))`; the crate root: one module line |

## Scope

`POST /api/v1/bots/:botId/webhook`, `POST /api/v1/bots/:botId/github`. Not here: creating and rotating the key (T4), incoming mail (MSG-20), chat apps (MSG-8, MSG-12).

## Today in Rust

Neither route exists. Reuse: the key ring (`rakazo_db` sealed values), `hmac`, `sha2`, `subtle` or the comparison function the API already uses for bearer tokens, MSG-12's delivery. A bounded body reader exists in `public_api.rs`; take it only if it counts bytes while reading.

## Tables

`bots` (`webhookSecretId`, `conversationMode`, `archivedAt`), `secrets` (`kind`, `userId`, `spaceId`, `ciphertext`), `"user"."deactivatedAt"`, `spaces`, `threads`, `routines`; written through MSG-12: `messages`, `tasks`, `runs`, `events`.

## Behaviour

WH = `/home/michel/projects/rakazo/apps/api/src/webhooks/webhook.ts`, WI = `webhook-inbound.ts`, WS = `webhook-signature.ts`, GH = `github-webhook.ts` beside it.

### Both routes, in this order

| Id | Rule | TS |
|---|---|---|
| W1 | Read the body, at most 64 KiB, counted while reading; do not reserve memory from `content-length`. More: 413 `{"error":"Payload too large"}`. This comes before any lookup. | WH 43-54; GH 233-245 |
| W2 | Target: bot exists, not archived, has its chat and a `webhookSecretId`; its creator's account is active; the secret has kind `webhook` and the creator's user and space. | WI 225-260 |
| W3 | Open the secret, then read `webhookSecretId` again: changed → no target. Cache: 30 s, 1,000 bots, the one used longest ago goes first; key = secret id and ciphertext; one decryption for callers at the same time. | WI 142-223, 262-274 |
| W4 | Key service not reachable: 503 `{"error":"Service unavailable"}`. A text that can never be opened: no target. | WH 56-64; WI 193-202 |
| W5 | No target, no proof, wrong proof: always the same 401 `{"error":"Unauthorized"}`. | WH 66-82 |
| W6 | Paused space: 200 `{"ok":true,"ignored":true}`. | WH 83-86 |
| W7 | Candidates: active routines of this bot and space with this trigger whose owner is the bot's creator; private ones only when the bot is in private mode and the target chat is the creator's own. Last changed first. None: ignored as in W6. | WI 308-325; WH 89-117 |
| W8 | Conditions are applied first, then at most 5 are kept. None left: ignored. An unreadable condition starts nothing (MSG-12 W4). | WH 119-131; `INBOUND_ROUTINE_MAX` in `packages/core` |
| W9 | Deliver through MSG-12 with source `webhook` or `github`, the creator's chat (shared, or their own in private mode) checked again inside the transaction. Answer `{ok, messageId, runId, seq}` as given back. Space being deleted: 409 `{"error":"Space deletion in progress"}`. | WI 276-306, 327-440 |

### Webhook

| Id | Rule | TS |
|---|---|---|
| P1 | Proof A: `Authorization: Bearer <key>`, compared in constant time. | WH 78 |
| P2 | Proof B, only when A fails: headers `webhook-id`, `webhook-timestamp`, `webhook-signature` if `webhook-signature` is present, else the three `svix-` ones. All three needed. Timestamp 1 to 12 digits, at most 300 s away from now in both directions. HMAC-SHA256 over `<id>.<timestamp>.` and the raw bytes, keyed with the bytes of the key's text (not decoded). Signatures are separated by one space, `v1,` + base64; every one is compared. | WH 68-82; WS 1-42 |
| P3 | Payload: empty → `{}`; JSON when the content type says so or the text starts with `{` or `[`: an object as it is, another value as `{data}`, broken JSON as `{text}`; else `{text}`. | WI 74-94 |
| P4 | Condition text: raw body, newline, then the payload as JSON, or for a form `key=value` per line. Fields: dotted paths into the payload, or all values of a form key. Form only with that media type and when the text does not start with `{` or `[`. | WI 96-140 |
| P5 | Prompt: MSG-12's untrusted payload with the label `[Inbound Event: <event>]`; `event` from the payload if it matches `[a-z0-9._-]{1,100}` in any case after trimming, else `webhook`. | `apps/api/src/messaging/inbound-delivery.prompt.ts:3-21` |
| P6 | Key against repetition, the first that is not empty: the signed id (only with proof B); headers `idempotency-key`, `x-idempotency-key`, `webhook-id`, `svix-id`, trimmed; the whole raw body when `payload.id` or `payload.event_id` is a text; else none. | WH 133-144 |

### GitHub

| Id | Rule | TS |
|---|---|---|
| G1 | Only `x-hub-signature-256`: `sha256=` and 64 lower-case hex digits, HMAC-SHA256 over the raw bytes, constant time. No bearer key here. | GH 18-29, 256-259 |
| G2 | Media type form: the field `payload` is the body. Then P3. | GH 290-298 |
| G3 | Event name: header `x-github-event` if it is in the list of 23, else `event`. Actions: the list of 21, else left out. | GH 31-90, 132-134 |
| G4 | The prompt contains only the metadata of the cited lines: ids that are safe whole numbers, seven yes/no values, five hashes of 7 to 64 hex digits. Text: `githubEventMetadataPrompt`. Nothing a person wrote in the event reaches the prompt. | GH 92-158, 224-226; `inbound-delivery.prompt.ts:44-58` |
| G5 | Condition fields `action`, `repository`, `pull_request`, `from`, `branch`, `result`, with the order of sources at the cited lines. They are used for the condition only. | GH 160-222 |
| G6 | Key against repetition: the whole text of the body as received. | GH 319-320 |

## Access

The key is the only proof. The run uses the creator's accounts, therefore W7.

## Transactions and order

W1 to W8 without a transaction; W9 is MSG-12's transaction. No write before the proof.

## Build steps

1. `signature.rs`, `payload.rs`, `github.rs`: pure, with tables of cases. 2. `target.rs` with the cache. 3. Routes. 4. Documentation of the two addresses where the API's other addresses are listed.

## Acceptance tests

1. † Unknown bot, archived bot, bot without key, deactivated creator, wrong key, wrong signature, missing timestamp: status, body and headers of the answers are the same. 2. † 64 KiB passes; 64 KiB + 1, with a false or missing `content-length`: 413, also for an unknown bot, and no query was made. 3. † Key rotated between decryption and the second read: 401. 4. † Signature 299 and 301 s old, 301 s ahead; second of three signatures valid; `svix-` headers; body with bytes that are not UTF-8. 5. † A routine of another member with a webhook flag in the database: not started. 6. † GitHub: bearer key only → 401; upper-case hex → 401; form body signed over the form bytes → accepted. 7. † Title, body and login from an event are not in the prompt. 8. The same signed id with another `idempotency-key` header: one run. 9. Same body twice with `id`: one run; without any id: two. 10. Six routines match: five run in one turn; a seventh that does not match does not take a place. 11. Paused space: ignored, nothing written. 12. Private mode: the run is in the creator's private chat. 13. Key service away: 503, and the next request tries again. 14. Conditions on a nested field, on a form key, on a pull request number.

## Traps

- Keep the raw bytes; check signatures before decoding.
- The same answer for W5 includes its order: a target that is missing must not be answered before the body was read.
- Never write a key, a signature or a body into a log.

## Open points

None.
