# MTG-18 · The bot's camera page and its voice in a meeting

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-1 (leases), MTG-3 (session rows), MTG-4 (signed address), MTG-12, MTG-13 (speech, consent); MOD-1 and MOD-13 (`AskModel`: a bot's model, one answer without tools, usage stored); billing for `member_has_model_access` |
| Grade | **C** (a page without sign-in, paid calls, other people's words). Cases 1-9 are written by Ari or Opus before the run; deep review |
| Size | 8 web routes; about 900 new lines, 250 of them page text |
| Files you may create or edit | create `bins/api/src/meeting_media/{mod.rs,auth.rs,context.rs,turn.rs,reply.rs}`, the assets `bins/api/src/meeting_media/{page.html,tile.css,bridge.js,audio-worklet.js,mark.webp}`, `bins/api/tests/pg_meeting_media.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod meeting_media;` · `app.rs`: mount `meeting_media::router` when MTG-4's media configuration exists |

**G** = `apps/api/src/meetings/media/meeting-media-bridge.ts`, **M** = `apps/api/src/meetings/media/meeting-media.ts`, **L** = `apps/api/src/meetings/media/app-meeting-media.ts`, **C** = `apps/api/src/meetings/media/meeting-turn-context.ts`, **P** = `apps/api/src/meetings/media/meeting-page.ts`, **U** = `apps/api/src/meetings/media/meeting-audio.ts`, **Q** = `apps/api/src/meetings/media/meeting-reply.prompt.ts`.

## Scope

Under `/api/meetings/media`: `GET` of the page itself, `/tile.css`, `/mark.webp`, `/bridge.js`, `/audio-worklet.js`, `/session`; `POST /status`, `/turn`.

Not in it: making the signed address and the configuration (MTG-4), joining (MTG-5).

## Today in Rust

Nothing of it. Reuse: the signature function of MTG-4, the WAV wrapper of MTG-11, `aes_gcm` as used in `crates/auth/src/content_crypto.rs`.

## Tables

Read only: `meeting_sessions`, `bots`, `"user"`, `spaces`, `space_members`. Writes only through the speech service, `AskModel` (usage) and the lease.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| W1 | Page, style, script, worklet and picture are the texts and bytes of TS without change, with the path and the rate 16,000 filled in. Content types as TS. | P:4-225; `meeting-brand.ts:2-28`; G:86-110 |
| W2 | Headers of the page: no-store, the content security policy of G:90 word for word, microphone only for itself, no referrer. | G:86-94 |
| W3 | The right to a session comes as `Authorization: Bearer <session>.<expiry>.<voice or camera>.<signature>`, in exactly the form of G:59. Expired, wrong signature (constant time) or no open session: 401 without a body. | G:56-78 |
| W4 | An open session: this provider; status scheduled, joining, waiting or joined; not closed, not expired; bot not archived; person not deactivated; space not paused; meetings enabled for the space; the person is still a member. | L:23-66 |
| W5 | Voice needs three things: the configuration now, the mode `voice` in the signed grant, and readiness (W6). | G:70-76 |
| W6 | Ready: the bot's voice can speak, the default connection can transcribe, consent exists for both, and with billing the member may use models. A failure without a code means "try again". | M:190-233; L:19-22 |
| W7 | `/session`: `{botName, voice}`. "Try again" is repeated every 500 ms for at most 3 s, then voice is false. Before `voice: true` the right is checked once more. | G:111-133 |
| W8 | `/status`: body ≤ 256 bytes, `step` microphone or audio, `error` of 1-64 word characters; else 400. One log line; 204. | G:27-30, 134-146 |
| W9 | `/turn`, in this order: right with voice (401); not yet admitted → 204; content type `application/octet-stream` (415); at most 448,000 bytes (413); at least 2 and an even number (400); right again (401); readiness ("try again" 204, no 403); right again with the same person (401); answer; right again (401). | G:147-195; U:1-2 |
| W10 | The whole turn lasts at most 18 s and never beyond the grant. A deadline or a page that went away is a silent 204. | G:155-160, 210-220 |
| W11 | One turn per session at a time: lease `meeting-media:<session>`, 15 s; the renewal hook (MTG-1 L13) says whether the bot is still admitted with voice. Held or lost: no sound. | M:56-69, 112-120 |
| W12 | Order: model first (`bot_model`); without a usable one (`scripted()`, `NoModel`, `Refused`), nothing is transcribed. Then transcription as WAV, at most 2,000 characters; nothing said → no sound. Then the model, then speech in the bot's voice. | M:70-102, 128-143 |
| W13 | The model gets Q:1-18, no tools, no history, thinking off, at most 640 tokens. Answer `{"reply": text or null}`, also inside a code fence; unreadable counts as null; over 420 characters cut with "…". In Rust: `ask` with kind `Answer` and operation id `meeting-voice:<id>`; it stores the usage itself. | M:32-44, 145-187 |
| W14 | Answer: the sound with its type, or 204. Header `x-meeting-context` with what was said; `x-meeting-spoken-context` in addition with the bot's reply, which the page takes over only after it was played. | G:180-209; M:86-101; P:118-133 |
| W15 | This context lives only in the page: the last 1,600 bytes, cut at a character border, AES-GCM, key = HMAC-SHA256 of the signing key over `meeting-media/context/v1`, the grant as additional data, base64url. Missing, too long, changed or of another grant: empty, no error. | C:4-35 |
| W16 | Refused connections and missing consent during a turn: no sound, one log line with the kind only. `AskError::Refused` belongs here. Other errors, also `AskError::Temporary`, go on as errors; `Cancelled` is W10. | M:104-122 |
| W17 | All answers except the fixed files are `no-store`. What was said is stored nowhere and not logged. | G:26; M:49 |

## Access

No account session and no cookie counts here, only W3 and W4, read new for every check. The person, space and bot come from the session row. The speech and model costs go to the person who sent the bot.

## Transactions and order

No transaction of its own. W9's repeated checks are needed, because the provider calls between them take seconds.

## Build steps

1. Copy the assets with `include_str!` and `include_bytes!`; one test compares them with fixed digests. 2. `auth.rs`. 3. `context.rs`. 4. `turn.rs` with injected speech and model. 5. `reply.rs`.

## Acceptance tests

1. Missing, expired, changed, camera-only grant, grant of another session, for all three protected routes. (W3, W5) 2. Each condition of W4 turned off, one by one.
3. Access ends during the upload, the transcription, the model call and the speech: nothing is played. (W9) 4. Exactly at and above each size; odd number of bytes. (W9)
5. Two turns at once: one runs. (W11) 6. No model: no transcription was paid. (W12) 7. Context moved to another grant, changed by one byte, too long; a cut inside an emoji. (W15)
8. No consent, no voice, no transcription; "try again" that recovers within 3 s, and that does not. (W6, W7) 9. Words of the meeting in no log line and no table. (W17)
10. Reply null, fenced, broken, 421 characters. (W13) 11. Deadline during the upload. (W10) 12. Headers and bytes of the five fixed files. (W1, W2)
13. The cases of `meeting-media.test.ts`, `meeting-media-bridge.test.ts`, `meeting-turn-context.test.ts`.

## Traps

- TS stores nonce (12 bytes), tag (16 bytes), then the text (`packages/core/src/node/aes-gcm.ts:7`). The Rust crate puts the tag last: move it. Pages that are open during a change of servers then keep their context.
- The general guard that demands a session must not stand before these routes, and the cross-site check must accept a request without cookies.
- A dropped request future must release the lease.

## Open points

- TS gets a failure text of the runtime ("I hit a problem: …") as an unreadable reply and plays nothing; `AskModel` reports it as `Temporary`, so the page gets an error for that turn. Both play no sound.
