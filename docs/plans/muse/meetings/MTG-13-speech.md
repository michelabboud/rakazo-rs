# MTG-13 · Speaking and dictation, and what the operator pays for

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-11, MTG-12; BIL-10 (A8, the plan's speech allowance); BIL-14 (V1-V5, the rows of `speech_costs`); ACC-7 (`is_allowed` for consent); MOD-1 and MOD-13 (`AskModel` for the spoken summary; without one P2 speaks the full text) |
| Grade | **C** (the operator's money, sharing of audio). Cases 1-9 are written by Ari or Opus before the run; deep review |
| Size | 1 procedure, 2 web routes; about 900 new lines |
| Files you may create or edit | create `crates/core/src/deployment_voice.rs`, `bins/api/src/speech_service.rs`, `bins/api/src/voice_http.rs`, `bins/api/src/speakable.rs` (moved copy, see step 1), `bins/api/tests/pg_speech.rs`; edit `bins/api/src/rpc_voice_pg.rs` (`prepare`, `included_voice`) |
| Shared lines | `lib.rs` of core and api: module lines · `app.rs`: mount `voice_http::router` · `pg_procedures.rs`: `voice/prepare` |
| Mount | `voice/prepare` is in `bins/api/src/rpc_voice2.rs` (`build_router`). The two web routes are new. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**V** = `apps/api/src/calls/voice.ts`, **O** = `apps/api/src/voice/`, **S** = `packages/db/src/speech/costs.ts`.

## Scope

`voice/prepare`; `POST /api/voice/speak`; `POST /api/voice/transcribe`; the deployment's own voice (`DEPLOYMENT_VOICE`); consent checks for speech; admission and settlement through BIL-14; `transcribe_inbound` for the messaging area.

Not in it: granting consent (ACC-7), the repository for `speech_costs` (BIL-14, `crates/db/src/billing/speech_cost.rs`), the plan itself (BIL-10), live calls. The rules P15 to P20 are written here because they are tested here through the routes; BIL-14 implements P15, P16, P17 and P20.

## Today in Rust

`bins/api/src/rpc_voice2.rs`: `speakable`, `to_utterances` and their helpers are complete and tested; `prepare` uses them on sample data. The two web routes do not exist.

## Tables

- `speech_costs`: `id, userId, spaceId, organizationId, callId` null, `provider, operation, model, unit, units` null, `billableUnits` jsonb, `observedModel, observedUnit, accountedMicros, reservedMicros, costMicros` null, `microsPerUnit, pricingSource, pricingVersion, providerRequestId` null, `confirmationSource, confirmationReference` unique null, `state` (`pending`, `estimated`, `unresolved`, `confirmed`).
- `ai_data_consents`: key `(userId, spaceId, recipientKey)`, `version`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| P1 | `prepare`: no connection or no voice → `{ready:false, utterances:[]}`. Else the text as sentences (12 to 320 characters). | V:723-757 |
| P2 | With a bot id and `VOICE_SUMMARY_MIN_CHARS` set, a longer reply is first summed up by the bot's model: 5 s, 8,000 characters in, cut by `SUMMARY_MAX_CHARS`, kept for the last 200 replies per person and bot; In Rust: `bot_model`, then `ask` with kind `Setup`, operation id `speech-summary:<id>`, thinking off; `ask` stores the usage itself. `scripted()`, no model, any error, or an empty text: the full text. | V:745-757; `apps/api/src/calls/speech-summary.ts:9-104` |
| P3 | Voice used: the input's, else the bot's, else the connection's. The bot must be in the space: else 404. No connection or voice: 409 with the two texts of `NoVoiceConfigured`. | V:401-421; `packages/adapters/src/voice/voice-factory.ts:35-47` |
| P4 | `speak`: "Nothing to speak."; over 2,000 characters "That utterance is too long to speak.". 60 s. | V:773-777, 89 |
| P5 | `transcribe`: provider without it 400 "This voice provider does not transcribe audio. Use on-device dictation instead."; empty or over 8 MiB "That recording is empty or too large."; blank input "Recording is empty.". | V:834-842; O`http-audio-input.ts:18-22` |
| P6 | Consent with a personal connection: the recipient (provider, or the own server's address for this operation) must be allowed by this person in this space in the current version; else 403 with code `AI_CONSENT_REQUIRED`. | V:778-789, 828-833; O`credential-consent.ts:6-29` |
| P7 | Recipient key: SHA-256 hex of the JSON `["voice", provider, address or ""]`. `scripted` needs no consent. | `packages/adapters/src/models/ai-consent.ts:26-49` |
| P8 | Web routes: requests from another origin 403 "Request origin is not allowed."; signed out 401 "Unauthorized"; body over the limit 413 "Request body is too large." (speak 16 KiB, transcribe room for 8 MiB as base64 + 1 KiB). A body that is not a JSON object counts as empty. | V:918-936, 967-972, 89-91; O`http-audio-input.ts:3-16` |
| P9 | `speak` answers with the audio, its type, `no-store`, and `x-voice-id` only when another voice was used. `transcribe` answers `{text}`, also when it is empty. `callId` cut at 200. | V:937-965, 973-992 |
| P10 | Errors: unknown 404 "Resource not found"; no connection 409; account problems 402 when the credit is spent, else 403, **never 401**, with their code; known client errors with their status; anything else 502 "Voice request failed. Try again." and a log line with route, kind, status and reason only. | O`http-errors.ts:13-76` |
| P11 | `DEPLOYMENT_VOICE`: strict JSON as O`deployment-config.ts:9-40`; the provider, its address, both models and the units must fit together. Wrong: the server does not start, with one fixed text and no detail. | O`deployment-config.ts:44-88` |
| P12 | Units a provider does not report, or tokens, or speech not priced by characters, need `allowUnmeteredUsage: true`. | O`deployment-config.ts:72-80` |
| P13 | It is used only when the person has no default connection, no provider was named, and the **account's** copy applies; and only for operations the allowance still pays. `status` shows the same. | V:250-286, 357-379 |
| P14 | Consent for it: every recipient of the operation; a separate transcription address is its own recipient. Missing: 403 "Review voice data sharing before continuing.", code `AI_CONSENT_REQUIRED`. | O`deployment-consent.ts:9-61` |
| P15 | Allowance: limit of the organization's plan minus all `accountedMicros` since its period began, over all its spaces; no plan limit → unlimited; unknown space → nothing. | S:18-45 |
| P16 | **Before** the provider is asked: under the advisory lock of `speech:<organization>` (joined) the highest price of one request must fit, else 429 "Speech allowance unavailable."; then a row `pending`, reserved and accounted with that price. | S:47-84; O`operator-cost.ts:20-33` |
| P17 | After success the row is settled once: model and unit as agreed and not tokens → cost = units × price, rounded up with decimal arithmetic, `estimated`, accounted with the cost. Else `unresolved`, and the reservation stays. | S:86-141 |
| P18 | Characters are counted by us, in Unicode characters of the text sent. | O`operator-cost.ts:54-67` |
| P19 | A failed, aborted or interrupted request leaves the row `pending` with its reservation. Nothing is repeated. A settlement that fails is logged with the row's id; the person still gets the result. | O`operator-cost.ts:31-51` |
| P20 | `confirm(id, {cost, source, reference})` for the operator: once; the same evidence again is fine, other evidence 409; zero only with evidence. No route yet. | S:143-185 |
| P21 | `transcribe_inbound(owner, audio, type)`: text, or none when too large, not connected, not supported or without consent; costs as above. | V:862-916 |

## Access

The person, space and member check of the general guard, also on the two web routes. P3's bot query has the space in its condition. Consent belongs to person **and** space.

## Transactions and order

Consent → admission (own transaction, committed) → provider → settlement (own transaction, row locked, only from `pending`). The lock of P16 is never held during the provider call.

## Build steps

1. Move `speakable` and `to_utterances` without change into `speakable.rs`, used by both files; their tests move along. 2. `deployment_voice.rs`: parse and check.
3. Compare BIL-14's `admit_speech` with P16: person, space, `callId`, provider and operation must reach the row. If one is missing, stop and report. 4. `speech_service.rs`: `prepare`, `synthesize`, `transcribe`, `transcribe_inbound`. 5. Web routes.

## Acceptance tests

1. Speak and transcribe with a personal connection; no `speech_costs` row. 2. Missing consent, consent of another person, another space, an old version, another server address: 403, and the provider was not called. (P6, P7, P14)
3. Deployment voice: row before the call, settled after it. (P16, P17) 4. 20 calls at once with room for 5: exactly 5 reach the provider. (P16)
5. Provider fails, the client goes away, the process stops between: the reservation counts against the next call. (P19)
6. Usage with another model, another unit, tokens, missing, above the reservation. (P17) 7. Rounding with prices like 0.1 and 0.07. (P17)
8. Two spaces of one organization share the allowance; another organization does not. (P15) 9. A person with their own space settings never uses it. (P13)
10. Web routes: every status and text of P8-P10, limits exactly at and one above. 11. Every wrong form of `DEPLOYMENT_VOICE`; the value is in no message. (P11, P12)
12. Summary: used, too slow, failed, remembered. (P2) 13. Bot of another space, former member, signed out.
14. The cases of `apps/api/src/voice/deployment-speech.postgres.test.ts` and `packages/db/src/speech/costs.postgres.test.ts`.

## Traps

- Multiply as `numeric` in SQL from the text form of the price, as TS does; `f64` rounds whole results up.
- 401 from this route signs people out in the apps. P10 is therefore exact.
- The base64 reader of TS skips foreign characters; a strict one would refuse recordings that work today.

## Open points

- If BIL-10 or BIL-14 is not in main, leave the deployment's voice out: `DEPLOYMENT_VOICE` then refuses to start with "Hosted voice is not available in this build.". It must never run without the allowance.
