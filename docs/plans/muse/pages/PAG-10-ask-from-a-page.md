# PAG-10 · A page asks its bot

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1, PAG-9 (`with_app`, `still_authorized`), sending as a person and reading public tasks on PostgreSQL (both in main), T5 (run settlement), ACC-7 |
| Grade | **B** (a stream over events, a message sent once). Deep review after the run |
| Size | 1 streaming procedure, 1 HTTP route; about 500 new lines without tests |
| Files you may create or edit | create `bins/api/src/pages_pg/ask.rs`, `bins/api/tests/pg_page_ask.rs`; edit `bins/api/src/pages_pg/mod.rs`, `bins/api/src/pages_pg/app_routes.rs` (one route) |
| Shared lines | `pg_procedures.rs`: `pages/ask` |

## Scope

`/rpc/pages/ask` for the signed-in owner and `POST /api/v1/page-app/ask` for an installed app: one question is sent into the page's chat as its owner, and the answer comes back on the same stream.

Not in it: how a run works; notifications of a page (`notify` is a client matter).

## Today in Rust

- Memory only: search `pages_ask` in `bins/api/src/rpc_pages2.rs`.
- Sending as a person: `bins/api/src/store_pg.rs` (the send that `/rpc/threads/send` uses, with `clientNonce`, `expectedThreadId`, `mentions`). Reading a task: `crates/db/src/public_tasks.rs`. The answer text: search `task_answer` or the port of `openai-compat.ts` in `bins/api/src`.
- Event stream of a conversation and its heartbeat: the handler of `threads/stream` in `bins/api/src`. Use its event source, do not write a second one.

## Tables

`pages` (`botId, groupId, memberUserId, currentVersion, title`), `page_versions.abilities`, `threads` (`memberUserId`, event counter), `messages` (`clientNonce, runId, seq`), `runs`, `tasks`. This package writes only through the send function.

## Behaviour

`Q` = `apps/api/src/content/page-ask.ts`.

| Id | Rule | TS |
|---|---|---|
| A1 | Input `{pageId, text, clientNonce}`: text trimmed, 1 to 2,000; nonce 8 to 100. The app route takes `{text, clientNonce}` and its own page. | packages/contracts/src/artifacts/page-abilities.ts:35-45 |
| A2 | The page must be the caller's own in the present space (for an app: the app's): else 404. | Q 36-47 |
| A3 | The page has a group or a bot, and its **current** version's abilities contain `ask`: else 403 "This page can't ask its bot.", code `PAGE_ASK_NOT_ALLOWED`. | Q 48-53 |
| A4 | Consent for the chat's model **and** memory recipients: else 403, message and code `AI_CONSENT_REQUIRED`. | Q 54-56 |
| A5 | The chat is found as for a normal send. A page made in a private chat asks only in a conversation of the same private member: else 409 chat-moved. | Q 58-66 |
| A6 | The event position of the conversation is read **before** the message is sent. | Q 67-68 |
| A7 | Text = `[<title>](page:<pageId>)` + line break + the question; `\`, `[` and `]` in the title get a backslash. | Q 72; packages/core/src/messages/page-links.ts:207-225 |
| A8 | Send with nonce `page-ask:<clientNonce>`, `expectedThreadId` = the chat found in A5; in a group the page's bot is mentioned when the page has one. All rules of a normal send hold (limits, paused space, no usable model). | Q 69-77 |
| A9 | The same nonce again sends nothing and follows the same task. | Q 69, 79-83 |
| E1 | First event: `{"kind":"working"}`, right after the send. | Q 78 |
| E2 | Whose task is it: the run of the sent message when it is the caller's, else the task the send named when it is the caller's. Neither: `{"kind":"failed","message":"The bot is busy with someone else's request."}` and end. | Q 79-87; apps/api/src/threads/thread-send.ts:104-130 |
| E3 | When the question joined a running turn, the task's text **before** the message's number is remembered and left out of the answer. | Q 89-93; apps/api/src/bot-access/openai-compat.ts:53-59 |
| E4 | While the task is `working`: follow the conversation's events from A6. After each event of the kinds `thread.message.created`, `thread.message.updated`, `thread.ask`, `thread.choice`, `run.started`, `run.waiting_input`, `computer.takeover.requested`, `run.completed`, `run.failed`, `run.cancelled` the task is read again. Any status other than `working` ends the wait. | Q 94-111; thread-send.ts:91-102 |
| E5 | No such event for 20 s: another `{"kind":"working"}`. | Q 103-107; apps/api/src/routes/shared.ts:226 |
| E6 | At most every 10 s, before an event is given out, the session or app token is checked again. No longer valid: the stream ends with the not-signed-in error. | shared.ts:229, 286-291 |
| E7 | After 10 minutes: failed, "The bot is still working. Its answer will be in the chat." | Q 15, 95, 112-121 |
| E8 | `failed` or `cancelled`: failed, "The bot couldn't answer." Otherwise the answer = the replies, then an open question of the bot, with an empty line between; trimmed; at most 20,000 UTF-16 units: `{"kind":"answer","text"}`. Empty: failed, "The bot didn't reply." | Q 119-128 |
| E9 | The caller went away: nothing more is sent. The bot goes on working. | Q 115 |
| R1 | App route: body at most 16,384 bytes; else or when invalid 400 `{"error":"Invalid question"}`. | apps/api/src/content/page-app-routes.ts:232-235 |
| R2 | The app has no `ask` approved: 403 `{"error":"Asking is not allowed for this app"}`, before A2 to A4. | page-app-routes.ts:236-237 |
| R3 | The first event is waited for before the answer starts, so every refusal of A2 to A8 is a normal HTTP error through `with_app`. | page-app-routes.ts:238-247 |
| R4 | `application/x-ndjson; charset=utf-8`, one JSON object per line, with `no-store` and `no-referrer`. | page-app-routes.ts:248-267 |

## Access

| | May |
|---|---|
| `pages/ask` | the page's owner in the page's space. A reader with a grant: 404 |
| app route | the app's token with `ask` approved and used by the current version |

## Transactions and order

No transaction is open while the stream waits. The order is: A2, A3, A4, A5, A6, send, then E1. The send commits before the first event is written.

## Build steps

1. `ask.rs`: `pub fn ask(state, owner, input, authorized) -> impl Stream<Item = Result<PageAskEvent, RpcError>>`; a pure `outcome(task, earlier) -> PageAskEvent` with unit tests.
2. The RPC form: the same stream format as `threads/stream`.
3. The app route with R1 to R4.

## Acceptance tests

Runs are made by SQL or by the test worker, as in the existing public task tests.

1. Question, run completes: `working`, then the answer; the message text with the escaped title `a [b] \c`. (A7, E1, E8)
2. The same nonce twice, also at once: one message, both streams get the answer. (A9)
3. Page without `ask`, page without chat, page of another person, reader with a grant, page in another space. (A2, A3)
4. Consent missing for the memory service only: 403. (A4)
5. The bot moved from private to shared chat: 409, no message. (A5)
6. Group: the page's bot is mentioned. (A8)
7. The run finishes between send and follow: the answer still comes. (A6)
8. The question joins a running turn with earlier text: only the new text. (E3)
9. Another member's run holds the chat: "busy". (E2)
10. Failed, cancelled, empty, waiting for the person with a question: each text of E8.
11. Wait limit set to a short test value: E7; the run is not cancelled.
12. No events: a heartbeat. The session is revoked: the stream ends. The caller goes away: the follow task ends. (E5, E6, E9)
13. App route: R1 to R4; removal of the app while waiting.

## Traps

- The worker's own copy of a run and the row in `runs` change at different moments. Decide "finished" only through the public task reading.
- `task.output` may be shortened by compaction: take the remembered prefix away only when the new text really starts with it.
- A waiting stream must not hold a place in the request limit of normal calls if the API has one for streams; look at how `threads/stream` is mounted.

## Open points

- Which function answers A4 on PostgreSQL comes from ACC-7. Until it is in main, this package cannot be connected.
