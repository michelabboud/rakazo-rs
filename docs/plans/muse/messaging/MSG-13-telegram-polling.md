# MSG-13 · Telegram without a public address: polling

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-1 (mounted platforms), MSG-8 (decoding, albums, the sink) |
| Grade | **B** (a loop against an outside service, start and stop order) |
| Size | no procedure; about 450 new lines without tests |
| Files you may create or edit | create `bins/api/src/telegram_polling.rs`, `bins/api/tests/telegram_polling.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod telegram_polling;` · the API's start and stop: one call each |

**T** = `packages/adapters/src/providers/messaging/telegram/telegram-messaging.ts`. **RT** = `apps/api/src/messaging/messaging-runtime.ts`. **LIB** = the library `@chat-adapter/telegram`, read in version 4.45.0 (TypeScript pins 4.44.0; it is not part of the repository).

## Scope

A server without a public HTTPS address cannot receive webhooks. For each mounted Telegram bot the API process asks Telegram whether a webhook is registered, and if not, fetches the messages itself.

Not in it: decoding and what happens to a message (MSG-8, MSG-10 to MSG-12); sending (MSG-5); Teams and Photon (MSG-30).

## Today in Rust

Nothing polls. A bot without a webhook receives nothing. `crates/adapters/src/messaging_rest.rs` has the Telegram request helpers MSG-5 extends; use the same client and the same hiding of the token in errors.

## Tables

None. The place in the queue lives at Telegram (the offset) and in memory.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| Y1 | Only the API process polls. The worker and command line tools never do: Telegram serves one `getUpdates` per bot and answers the other with 409. | T:119-126; `packages/adapters/src/messaging/messaging-platforms.ts:79-91` |
| Y2 | At start, per bot: `getWebhookInfo`, 30 s limit. A `url` that is not blank → webhook mode, no polling. The call failed → webhook mode, with a warning. No url → polling. The webhook is never deleted by the server. | LIB `resolveRuntimeMode`, `fetchWebhookInfo` |
| Y3 | Start does not hold up the server. If the start of the messaging platforms fails, it is tried again after 2 s and after 10 s, then given up with an error log `messaging surface initialize failed`. | RT:221-249 |
| Y4 | Request: `getUpdates` with `offset` (absent at first), `limit: 100`, `timeout: 30`, `allowed_updates: ["message","edited_message","channel_post","edited_channel_post","callback_query"]`. The HTTP limit is `timeout` + 30 s. | LIB `pollingLoop`, constants |
| Y5 | Each update goes through the same decoding and sink as a webhook of this bot; no secret is needed. Edits, callbacks and channel posts decode to nothing and count as done. | LIB `processPollingUpdates`; MSG-8 W10 |
| Y6 | Updates of one batch run at the same time, except that an album (MSG-8 W20) is one unit. The next request is sent after the batch is finished, with `offset` = highest update id + 1, or that of the oldest update that still fails (see Transactions). | LIB `pollingLoop` |
| Y7 | An update whose processing failed is kept and tried again after 1 s, doubling to at most 30 s, while polling goes on. Repeats are harmless: the message's nonce decides (MSG-10). | LIB `pollingLoop` (`retry`) |
| Y8 | A failed request: again after 1 s, doubling to at most 30 s; a `retry_after` from Telegram is respected if longer. A success resets it. A 409 is treated the same and logged as a warning that another process polls this bot. | LIB `pollingLoop` |
| Y9 | Stop: first the retries of Y3 end, then every loop is cancelled, also inside a waiting request; after that no update is taken. Only then are direct messages that are still settling handed over (MSG-11). A later send does not start polling again. | RT:250-269; `packages/adapters/src/messaging/chat-sdk-surface.ts:504-523` |
| Y10 | The bot token is part of Telegram's request address: no log, error or trace contains the address. | T:210-213 |

## Access

As for a webhook: the updates come from Telegram over the bot's own token, the sink applies the same rules. Nothing here trusts a field more than MSG-8 does.

## Transactions and order

None of its own. An update is acknowledged to Telegram by the next request's `offset`, so Y7 holds failed updates in memory only.

TypeScript keeps failed updates and the offset in its chat state store across restarts. Here a restart during a retry would lose the update. To avoid that, do not advance `offset` past the oldest update that still fails: keep the set of ids that are done and skip them when they come again. If the oldest failing update is older than 10 minutes, log an error with its id, give it up and advance. Telegram returns the same batch at once in that state: wait the retry delay of Y7 between requests.

## Build steps

1. `telegram_polling.rs`: `struct Poller` per bot with injected client, clock and sink; `start(platforms, sink, shutdown)`; the mode check of Y2.
2. A small pure type for the bookkeeping (`offset`, done ids, failing ids with their next try) with unit tests; the loop only drives it.
3. Wire start after the router is serving and stop before the hand-over of Y9.

## Acceptance tests

`bins/api/tests/telegram_polling.rs` with a local HTTP server as Telegram and injected time: 1. webhook registered, call failing, none registered (Y2). 2. two batches: exact offsets and request fields (Y4, Y6). 3. the sink fails twice for the middle update: the others are stored once, the offset stays until it is through (Y7). 4. after a restart the failing update comes again and the finished ones are not stored twice. 5. given up after 10 minutes. 6. 409, 429 with `retry_after`, connection lost (Y8). 7. an album in one batch and split over two batches (Y6). 8. stop during a waiting request ends within a second and takes nothing more (Y9). 9. two named bots poll separately. 10. captured logs never contain the token (Y10).

## Traps

- During a rolling restart two API processes poll for a moment; both see 409 now and then. That is expected.
- A long poll holds its connection for 30 s: do not use a client with a shorter overall limit.
- The clock of the host can step back: delays use a monotonic clock.

## Open points

- The rule to give up after 10 minutes is new; TypeScript keeps trying without end while later updates go on. Mention it in the report.
- Live check with a test bot that has no webhook, before release.
