# MTG-17 · The voice on a telephone call

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-16, MTG-13 (consent), MTG-1; **the coordinator's decision on WebSockets** (see Open points) |
| Grade | **C** (an AI speaks to outsiders with private facts). Cases 1-9 are written by Ari or Opus before the run; deep review |
| Size | 1 WebSocket route, 1 outside live service; about 1,300 new lines |
| Files you may create or edit | create `crates/core/src/realtime_voice.rs` (trait), `crates/core/src/call_agent.rs` (instructions, tools, replies), `crates/adapters/src/voice/openai_realtime.rs`, `bins/api/src/phone_call_bridge.rs`, `bins/api/src/phone_call_media.rs`, `bins/api/tests/pg_phone_call_bridge.rs`, `crates/adapters/tests/openai_realtime.rs`; edit `crates/adapters/src/voice/{mod.rs,openai.rs}` |
| Shared lines | `lib.rs` of core and api: module lines · `app.rs`: mount the socket route when telephony is configured · API `main.rs`: `bridge.drain()` before the database closes, and `set_bridge_ready(true)` in API and worker |

**B** = `packages/adapters/src/phone-calls/phone-call-bridge.ts`, **O** = `packages/adapters/src/providers/voice/openai/openai-realtime.ts`, **P** = `packages/adapters/src/phone-calls/call-agent.prompt.ts`, **D** = `packages/adapters/src/phone-calls/call-agent.tool-definition.ts`, **W** = `packages/adapters/src/phone-calls/twilio-wire-format.ts`, **V** = `apps/api/src/phone-calls/phone-call-voice.ts`.

## Scope

`GET /api/phone-calls/media` as a WebSocket; the live session with OpenAI; the call agent with its five tools; handing a call from one process to another.

Not in it: rows, limits, callbacks and recovery (MTG-16, whose service is used for every change).

## Today in Rust

`TwilioMediaCodec` in `crates/adapters/src/telephony.rs` reads and writes the messages. There is no WebSocket in the workspace and no live session.

## Tables

`phone_calls`, `leases` through MTG-16 and MTG-1. Name of the person: `"user".name`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| B1 | The socket takes messages up to 64 KiB. The first valid message must be `start` within 10 s, else close 1008. Until the agent is ready up to 500 messages are kept and then handed over in order. | B:52-56, 92-149 |
| B2 | `start` carries call id and token. Unknown call or wrong token (SHA-256, constant time): close 1008. **Nothing is read, written or opened before this check.** | B:151-165, 231-232; `phone-call-service.ts:159-164` |
| B3 | Ended call: hang up, close 1000. No provider id yet: it is stored. `dialing`: becomes `connected` now. | B:166-185 |
| B4 | One holder: lease `phone-call:<id>`, 30 s, ten attempts 500 ms apart. The renewal hook (MTG-1 L13) checks that the call still exists (no row: `Ok(false)`, and after the lease is gone hang up; a database error is `Err`) and moves the recover job 45 s ahead. | B:186-229 |
| B5 | The live session uses the owner's **own** default connection, never the deployment's, with consent for both directions; the bot's voice is not used. Not possible: hang up and end as `failed` with the outcome "The call could not start because the voice connection was unavailable.". | V:13-42; B:390-427 |
| B6 | Instructions: the text of P word for word, with name, goal, facts and language. The person's name, else "the person I work for". | P:16-48; B:273-276 |
| B7 | A call that someone has already spoken on is resumed: the last 40 lines plus every message of the person, `<` replaced, and the hold sentence when on hold. | P:24-32; B:277-279 |
| B8 | Audio goes both ways unchanged (G.711 μ-law, base64). When the other side begins to speak the queued audio is cleared. On hold nothing is sent and nothing written down. | B:299-325 |
| B9 | `press_keys`: 1-32 of `0-9*#`, spaces removed; note "Pressed …". `wait_on_hold`, `person_answered`: state and card. `ask_user`: question on the card, at most 300 characters, with a notification to the person. Replies as P:60-69. | B:327-362, 385-387; `phone-call-service.ts:529-563`; D:3-54 |
| B10 | `end_call`: store the outcome first, then 2.5 s for the goodbye, hang up, end as `completed`. | B:363-384 |
| B11 | Messages of the person reach the agent only as system messages "From <name>: …", each once, in order; the question on the card goes away. Read on a signal and every 15 s. A call that ended or disappeared stops the session. | B:429-467; P:50-53 |
| B12 | One minute before the limit: the text P:56-57. | B:469-471 |
| B13 | `stop` of the provider, a closed socket, a lost lease or a closed session ends the carrying. The row is settled by callback or recovery. | B:286-289, 319-323, 480-499 |
| B14 | Shutdown: each live call is released, then pointed at another process with a new token (`redirect`). New sockets during shutdown are handed on at once. | B:269-270, 473-479, 500-515 |
| B15 | OpenAI: `wss://api.openai.com/v1/realtime?model=gpt-realtime-2.1`, 15 s to open, 4 MiB per message, no redirects; `session.update` exactly as O:130-155; ready with `session.updated`. Voice from the list, else `marin`. | O:15-34, 62-68, 84-86, 115-156 |
| B16 | Events of O:167-213. The error text of the service is never logged, only type and code. An error before "ready" fails the opening. | O:158-239 |
| B17 | A refused handshake gives MTG-11 V3's classes. Closing waits 5 s, then cuts. | O:104-127 |

## Access

The token of the row is the only right to the socket; it is new after each hand-over. Everything else is read with the ids of the row, never with values from the socket.

## Transactions and order

None of its own. Lease → session → subscription → first read of messages → audio. At the end: audio off, subscription closed, running tools finished, session closed, lease released, then hand over.

## Build steps

1. `call_agent.rs` with a test of the exact text. 2. `openai_realtime.rs` against a loopback server. 3. Socket route. 4. Bridge with an injected session factory. 5. Signal: `NOTIFY` on the channel `rakazo_phone_calls` with the call id (MTG-16 `say` and `end` send it). 6. Shutdown.

## Acceptance tests

Emulator wire format and a fake live session; cases also from `phone-call-bridge.postgres.test.ts:129-222`.

1. No start, wrong token, token of another call, an old token after a hand-over, an ended call. (B1-B3) 2. Nothing is opened before the token is checked. (B2)
3. A conversation: audio both ways, clear, transcript, outcome, one wake run. 4. Hold: silence, no lines, resume. (B8, B9)
5. A question and its answer, two answers at once, an answer while the phone still rings. (B11) 6. Words of the other side never become system messages. (B11)
7. Two sockets for one call: one holder. (B4) 8. Shutdown in the middle: the second process goes on with the earlier lines. (B7, B14)
9. No connection, no consent, session refused, session lost. (B5, B13) 10. The space, the bot or the call is deleted during the call. (B4)
11. Time warning and time limit. (B12) 12. Live client: handshake refused, no `session.updated`, unreadable event, cut line. (B15-B17)
13. No facts, transcript text or keys in the logs.

## Traps

- The order of tool calls and audio matters: `keys` and `clear` go through the same sender as the audio.
- A lease that is lost must stop the audio at once; two agents on one line talk over each other.
- The route must stay reachable on the address for inbound requests only (TS `handleInboundUpgrade`, `apps/api/src/phone-calls/app-phone-calls.ts:42-61`).

## Open points

- **WebSockets need new packages**: the `ws` feature of axum for the route and a client (`tokio-tungstenite` with rustls). Neither is in `Cargo.lock`. The coordinator adds them, after the check of new dependencies, before this package starts.
