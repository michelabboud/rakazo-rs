# MTG-12 · A person's voice connections and choices

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-11; MOD-8 (`linked_model_key`: key of a model connection, refresh, allow list); ACC-1 (`space_changes`) |
| Grade | **C** (keys of outside services). Cases 1-8 are written by Ari or Opus before the run; deep review |
| Size | 9 procedures; about 1,300 new lines |
| Files you may create or edit | create `crates/db/src/voice_credentials.rs`, `crates/db/src/voice_preferences.rs`, `bins/api/src/rpc_voice_pg.rs`, `bins/api/src/voice_service.rs`, `bins/api/src/voice_list_cache.rs`, `bins/api/tests/pg_voice_connections.rs` |
| Shared lines | `lib.rs` of db and api: module lines · `pg_procedures.rs`: the nine names of the scope |
| Mount | The nine paths are in `bins/api/src/rpc_voice2.rs` (`build_router`). In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**V** = `apps/api/src/calls/voice.ts`, **A** = `apps/api/src/routes/account.ts`, **D** = `packages/db/src/models/voice-credentials.ts`, **L** = `packages/adapters/src/voice/voice-model-connection.ts`, **J** = `apps/api/src/calls/voice-model-connection.ts`.

## Scope

`voice/catalog`, `status`, `credentials`, `connect`, `disconnect`, `setVoice`, `setSpeechModel`, `voices`, `models`.

Not in it: `voice/prepare`, speaking, transcribing, the deployment's own voice (MTG-13; `status` uses its function `included_voice`, which answers "none" until then); turning the space's own settings on and off (ACC-6).

## Today in Rust

`bins/api/src/rpc_voice2.rs` `Voice2Store` in memory, with plain keys. Contract types in `rakazo_contracts::models`. Reuse `rakazo_auth::secret_seal::{seal_secret, open_secret}`.

## Tables

- `user_voice_credentials`: `id, userId, provider, secretId, createdAt, updatedAt`.
- `user_voice_preferences` (person, key `(userId, credentialId)`) and `space_voice_preferences` (one space, unique `(spaceId, userId, credentialId)`): `voiceId` default `''`, `speechModel` null, `isDefault`, `updatedAt`.
- `space_setting_overrides`: a row with setting `voice` means the space has its own copy.
- `secrets`: `userId`, `spaceId` **null**, kind `voice`, `ciphertext` (secret seal, record id = row id).
- One default per copy: partial unique indexes `user_voice_preferences_default_key` (`userId`) and `space_voice_preferences_default_key` (`spaceId, userId`), both `WHERE "isDefault"`. They are checked at once: take the default from the other rows first, then give it.
- Choices go by cascade with their connection; those of a space also with the membership. `secrets` has no link to the connection: delete the old secret explicitly. A secret of kind `voice` must have `spaceId` null (check).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| D1 | The copy a call works on: the wish in `scope`; else `space` when the space has its own voice settings, else `account`. | D:17-25; `packages/db/src/spaces/space-settings.ts:40-52` |
| D2 | Newest connection of a provider: the order of TS `newestCredentialOrder` (`packages/db/src/models/model-credentials.ts`). The default of a copy: `isDefault`, then `updatedAt`, then credential id, descending. | D:6, 29-51 |
| D3 | Every change first locks the caller's `space_members` row `FOR UPDATE`, then decides the copy, all serializable with repetition on conflict. Two calls from different spaces lock different member rows but may change the same account copy: repeat also on a violation of the two default indexes. | V:524-610; A:778-798; `space-settings.ts:54-67` |
| D4 | `catalog`: MTG-11 V23. For a provider that can use a model connection, and that the model allow list permits: the caller's connections with their names, or the name of the sign-in when there is none. | J:15-48 |
| D5 | `status`: the default connection: `configured`, `ready` (a voice is chosen), `transcribe`, `provider`, `voiceId`. It opens no secret. Without one: the deployment's voice (MTG-13), else all empty. | V:110-119, 271-286; A:725-727 |
| D6 | `credentials`: all of the caller, newest first, with the choice in the copy; for the own server also address, models and vocabulary, read from the secret; `hasKey` and the linked model connection. An unreadable secret still lists the connection. **No key in any answer.** | A:728-750; V:121-173; J:50-79 |
| D7 | `connect`: unknown provider 400 "Unknown voice provider.". A provider without keys stores its own name. A hosted one needs a key of the minimum length (`MIN_VOICE_API_KEY_LENGTH`), 400 "Enter an API key."; without a key and where possible the marker for a model connection is stored instead. | V:186-238, 443-457; L:18-28 |
| D8 | The marker is accepted only in exactly the written form; everything else is a key. It is used only for providers that allow it, with the model allow list, the caller's own connection, and never one with zero data retention. In Rust the key comes from `linked_model_key` with the caller, the provider and the id in the marker. `NotAllowed` → its text; `Missing` → L:84; `RetentionProtected` → L:112; all three are 400 in `connect` and keep their text in D18. `KeyStoreUnavailable`, `Database` and `Temporary`: D10 in `connect`, "other" in D18. | L:30-121 |
| D9 | Speech model: empty → none; else `is_speech_model_id`, 400 "That speech model id is not valid.". | V:240-248, 463-466 |
| D10 | The key is checked with the provider before anything is stored. Refused: 400 with the provider's text, or for a linked connection "<name> didn't accept the Models connection for voice. Paste an API key.". Other failures of the link: 400 "Couldn't use the <name> connection from Models. Try again."; unreadable key store 503. For a link, in this order: the request was cancelled → its cancellation, no text; `KeyStoreUnavailable` → 503 "Service Unavailable"; `Database` → the normal answer for a database error, never this 400; `Temporary`, also a damaged secret → the 400 above. The text inside `Temporary` goes to nobody; only the kind is logged. | V:467-508 |
| D11 | Without a voice in the input, or when the own server or its model changed, the voice list is read and the first voice taken. | V:509-522, 175-184 |
| D12 | Stored in one transaction: new secret row; the provider's newest connection is **updated**, else created; it becomes the default of the copy with voice and model; the old secret goes when nothing else uses it. | V:523-607; D:83-139; `packages/db/src/encryption/credential-secrets.ts:10-38` |
| D13 | Own server changed: other copies of the person whose saved voice the new list lacks get the new voice; copies of spaces only where the space has its own voice settings. | V:564-592 |
| D14 | `disconnect`: every connection of the provider (its choices go by cascade) and all secrets no longer used. None: success. Empty provider 400 "Unknown voice provider.". | V:614-649 |
| D15 | `setVoice`: the named provider's newest connection, else the default one; none: 400 "Connect a voice provider first.". It becomes the default. | A:777-801 |
| D16 | `setSpeechModel`: provider without one 400 "This voice provider has no speech model."; not connected 400 as D15. Does not make it the default. A voice the new model lacks is replaced by its first; a failed list does not stop the change. An unset model on a connection without a choice stores nothing. | V:651-721 |
| D17 | `voices` and `models`: named provider's or the default connection; none: `[]`. 20 s. Cached 2 minutes by the digest of provider, key, model and language; 64 entries, 4 MiB; equal calls at the same time share one request; `setSpeechModel` empties it. | A:802-859; `apps/api/src/calls/voice-catalog-cache.ts:3-72` |
| D18 | Failures while a connection is used: no answer → 503 with MTG-11 V3's text. For a linked connection: key refused → "<name> didn't accept the Models connection for voice. Disconnect and paste an API key."; other → "Couldn't use the <name> connection from Models. Try again.". Own connection: the error as it is. | V:298-343 |
| D19 | `connect`, `disconnect`, `setVoice`, `setSpeechModel` signal `preferences` to the person. | A:767-808 |

Export for others: `load_voice_credential(scope, provider?, copy?)` with key and link (V:345-399), used by MTG-13 and MTG-18.

## Access

Everything is the caller's own: `userId` in every condition, and `secrets` also with `spaceId IS NULL`. `scope: "space"` works only on the current space. A voice connection is never shared with a bot's other users.

## Transactions and order

Read old settings → build the secret → check with the provider → list voices → seal (blocking thread) → transaction → signal. No provider call in the transaction. In the transaction: member row, connection, secret, preferences, old secret.

## Build steps

1. Repositories with D1, D2, D12-D16. 2. `voice_service.rs` with a factory for providers, so that tests can inject them. 3. Cache. 4. Handlers.

## Acceptance tests

1. Connect each kind (hosted, without key, own server, linked): rows, default, raw secret unreadable; the same after `restart()`.
2. The key appears in no answer, log line or error of any call. 3. The provider refuses, is down, times out: nothing stored, text and status.
4. Connect again: one connection row, one secret row, the old one gone; kept when a model connection uses it. (D12)
5. Own settings of a space and of the account side by side; `scope` given and omitted; another space is not changed. (D1, D13)
6. Two `connect` or `setVoice` calls at the same time, 50 rounds: exactly one default per copy; also from two spaces on the account's copy. No error reaches the person. (D3)
7. Another member, another space, a former member, signed out: for all nine procedures.
8. The stored marker of another person's model connection, a key that only looks like a marker, a connection with zero data retention. (D8) With a fake `linked_model_key`: each of its six errors and a cancelled request, in `connect` and while speaking: status, text, nothing stored. (D8, D10, D18)
9. Own server: edit with blank key on the same and on another address. (MTG-11 V16) 10. `setSpeechModel` with and without a fitting voice. (D16)
11. `disconnect` with choices in several spaces. (D14) 12. Cache: shared request, expiry, size, other key. (D17)
13. An unreadable secret: listed, unusable with an error, can be replaced. (D6)

## Traps

- The default of a copy can be missing although connections exist; `status` then answers "not configured".
- Rows written by TS and Rust are mixed: use the same JSON for the own server's secret, field for field.

## Open points

- Until MOD-8 is built, a link is refused with the text of D10 for other failures.
