# MOD-4 · Saved model connections: the stored format, and which connection serves a model

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-1, MOD-2, MOD-3; MEM-1 (`space_changes::publish`); ACC-5 (`settings_scope`) |
| Grade | **C** stored keys are opened here. Tests by Ari or Opus before the run |
| Size | 3 procedures · about 1,500 new lines. Two commits: steps 1-2, then 3-5 |
| Files you may create or edit | new `crates/contracts/src/model_secret.rs`; new `crates/db/src/model_connections/{mod,rows,choose,serve}.rs`; new `bins/api/src/rpc_models_pg.rs`, `bins/api/src/models_pg/{credentials.rs,credential_dto.rs}`; new `crates/contracts/tests/model_secret.rs`, `bins/api/tests/pg_model_connections.rs` |
| Shared lines | `crates/contracts/src/lib.rs`: `pub mod model_secret;` · `crates/db/src/lib.rs`: `pub mod model_connections;` · `bins/api/src/lib.rs`: `mod rpc_models_pg; mod models_pg;` · `bins/api/src/app.rs`: the mount of `rpc_models_pg` beside the other PostgreSQL mounts · `pg_procedures.rs`: the three procedures |

## Scope

`/rpc/models/credentials`, `/rpc/models/rename`, `/rpc/models/saveModelSettings`. The stored secret's format, the rows of a connection, the choice of the connection that serves a provider and model, and the settings a model runs with on it. MOD-5 to MOD-12 call these.

Not here: adding or removing a connection (MOD-6), role lists (MOD-19), sign-in and token refresh (MOD-7, MOD-8), live lists (MOD-2).

## Today in Rust

- `bins/api/src/rpc_models2.rs`: in memory; stays for memory mode. Pure `usable_model_id` (70): move it to `model_secret.rs` and call it from there.
- `bins/worker/src/run_context/model_settings.rs`: reads part of the format. MOD-10 replaces it; do not edit it here.
- `crates/contracts/src/models.rs`: `ModelCredential`, `ModelSettings`, `ModelSettingsSave`, `ModelCredentialAuthKind`, the constants, `canonical_pi_provider_id`, `stored_pi_provider_ids`, `model_output_leaves_input_room`.

## Tables

- `user_model_credentials`: `id`, `userId`, `provider`, `label`, `secretId`, `supportsImages` bool default false, `createdAt`, `updatedAt` (no default). Unique (`id`,`userId`).
- `user_model_preferences`: key (`userId`,`credentialId`), `modelId`?, `thinkingLevel`?, `createdAt`, `updatedAt`. The connection's own model.
- `secrets`: `id`, `userId`, `spaceId` null for a model connection, `kind` = `model`, `ciphertext` sealed with the row id.

A connection belongs to the account: the same in every Space. 
Foreign keys: the user for all three tables; a preference also by (`credentialId`,`userId`) on the connection, so it goes with it. `secretId` has none. Check on `secrets`: for the kind `model` the owner is `userId`, with `organizationId` and `spaceId` null. Tests insert the user, then the secret, the connection, the preference.

`save_preference` is `INSERT … ON CONFLICT ("userId","credentialId") DO UPDATE` and sets `updatedAt`. Violation 23503 of `user_model_preferences_credentialId_userId_fkey` means the connection was removed meanwhile: 404 `Connection not found`.

## Behaviour

TS: `A` = `packages/adapters/src/models/`, `D` = `packages/db/src/models/model-credentials.ts`, `P` = `apps/api/src/models/model-credentials.ts`, `R` = `apps/api/src/routes/models.ts`.

**Stored format** (`A model-secret.ts`)

| Id | Rule | TS |
|---|---|---|
| F1 | Text that does not start with `{` after trimming, text that is no JSON, or JSON without a known `kind`: an API key, taken literally and untrimmed. | `model-secret.ts:153-162, 270` |
| F2 | `openai_compatible`: `baseUrl` (required, trimmed), `apiProtocol` (a bad value is corrupt), `headers` (checked by `parseModelHeaders`, `packages/contracts/src/models/model-headers.ts:52`; bad is corrupt), `apiKey`, `reasoning`, `thinkingLevel` (null allowed; a bad one is dropped), `maxTokens`, `contextWindow`, `visionModelIds`, `enabledModelIds`, `maxImagesPerPrompt` (1 to 1000), `listedModels`, `cacheCapabilities`, `models`. | `:163-210` |
| F3 | `api_key`: `key` (required, not empty), `zeroDataRetention` (only `true`), `maxTokens`, `accountId`, `gatewayId`, `projectId`, `region` (trimmed, empty dropped), `cacheCapabilities`, `contextWindow`, `models`. | `:211-232` |
| F4 | `cli`: `maxTokens`, `enabledModelIds`, limits, `models`. | `:233-243` |
| F5 | `oauth`: with `reconnectRequired: true` only `maxTokens` and `models`; else `credential`. Older: the bare credential `{type:"oauth",…}`. A credential needs the strings `access` and `refresh` and a number `expires`; every other field is kept as it is. | `:116-128, 244-269` |
| F6 | Numbers outside 1 to 2,147,483,647 or with a fraction are dropped, not errors. Lists keep only non-blank strings. An entry of `models` that fails the settings check is dropped; an *empty* entry is kept. | `:29-71, 136-151` |
| F7 | Corrupt: `Stored model credential is corrupt. Connect the provider again.` | `:21-22` |
| F8 | Write: a sign-in without limit or settings is the bare credential; a key without any extra is the bare key; else the object with the fields in the order of TS, absent fields left out. | `:273-349` |
| F9 | Values to hide in texts: key; API key and header values of 8 or more characters; access and refresh token; none for `cli` and for a sign-in that must be renewed. | `:351-365` |
| F10 | Who pays: `oauth` and `cli` → `subscription`, `api_key` → `api_key`, `openai_compatible` → `custom_endpoint`, none → `deployment`; metered credits → `credits`. | `:367-381` |
| F11 | Settings kept when a sign-in is renewed or replaced: `maxTokens` and `models`. | `:53-62` |

**Settings of one model**

| Id | Rule | TS |
|---|---|---|
| G1 | The model's own entry (also an empty one) replaces all. Else the values of the whole connection: `maxTokens`, `contextWindow` (not for sign-ins), and for a compatible server `reasoning`, images = true by G3, `maxImagesPerPrompt`. | `A model-settings.ts:53-71` |
| G2 | For a model the cards know (MOD-1), image input, reasoning and level are removed from the result. For an unknown one on a compatible server the gaps are filled from what the server listed; before that images and reasoning count as true, but on a private or loopback host only the listed values. If the output limit then came from the list, not from the settings, it is at most 32,768 for a reasoning model, else 4,096. | `A model-settings.ts:16-51` |
| G3 | Sees images: the id is in `visionModelIds`; or that list is absent, the row has `supportsImages`, and the id is the connection's own model. | `A model-vision.ts:29-53` |
| G4 | Models a connection enables, its own model first: own + `enabledModelIds`, unique, usable ids only. | `A model-selection.ts:638-645` |
| G5 | Store settings: replace the trimmed id's entry. Empty settings remove it, unless the connection has values of its own (limit, window, reasoning, image count, or no or a non-empty `visionModelIds`): then the empty entry is stored. | `A model-settings.ts:77-99` |

**Which connection**

| Id | Rule | TS |
|---|---|---|
| H1 | For a provider (compare by `stored_pi_provider_ids`): the preference whose `modelId` equals the asked id; else the most recently saved preference (`updatedAt`, then credential id, both descending); else the newest connection (`updatedAt`, `createdAt`, `id` descending). A connection whose secret cannot be read is not skipped. | `D:93-154, 240-308` |
| H2 | A pinned connection id: exactly that one (right user and provider) or none. A *preferred* id (a bot's): that one if it exists, else H1. | `A model-selection.ts:677-695`, `D:311-331` |
| H3 | Provider `openai-compatible` with a model id, and H1's choice neither has it as own model nor enables it: the other connections of this provider, newest first; take the one that enables the id; else stay with H1's choice. | `A model-selection.ts:696-734` (open `selectCompatibleModelCredential`) |
| H4 | Order of candidates for a new main model: connections whose own model is this id (only these, if any); else latest preference, then connections without another own model, then the rest. | `D:171-226` |
| H5 | Among ready candidates the first wins, but if it holds another model that only some sign-ins can call, the next ready one is taken. | `A model-selection.ts:425-456` |
| H6 | Can a connection run a model by its sign-in: CLI → only listed ids, else `Choose a model offered by this local CLI connection.`; else MOD-1 C25 with its text, but a ChatGPT sign-in whose live list has the id is ready. Result: ready, rejected with text, or unreadable; and the ciphertext it was read from. | `A model-selection.ts:401-423, 564-632` |
| H7 | Does a connection serve a model: card known and not restricted → yes; restricted → H6 is not "rejected"; unknown to cards and to live lists → yes; else its live list has it. | `A model-selection.ts:73-149` |
| H8 | Check of a choice: no connection → `Connect that model provider first`; unusable id, or an unknown model → `Unknown model for that provider`. Known = a card, a live listed model, for CLI an enabled id; for `openai-compatible` a saved preference with this id, a secret without `enabledModelIds`, or an enabled id. | `A model-selection.ts:1085-1154` |
| H9 | Ready for a run: connection found, secret readable, not waiting for a new sign-in, address allowed (MOD-2 `check_url` and the https rule), H8 passes, H6 is ready. | `A model-selection.ts:737-803` |
| H10 | Levels a model may use: catalog model → its levels, unknown id → no check; `openai-compatible` → the server's levels for an enabled id, else only `off`; no connection → `["off"]`. | `A model-selection.ts:969-1047`, `A model-connect.ts:392-408` |

**Procedures**

| Id | Rule | TS |
|---|---|---|
| P1 | `credentials`: all connections of the member, newest first, each as `ModelCredential` (field by field: `model-connect.ts:410-511`). A secret that cannot be opened or parsed lists the connection without its secret fields, `hasKey: false`. A key store that does not answer → 503 `Service Unavailable` for the whole call. Never a key, header value or token in the answer; header *names* are shown. | `A model-credential-list.ts:18-108`, `R:184-194` |
| P2 | The connection that runs the member's main model (as applied in this Space; MOD-19 `member_main_model`) has `isDefault: true` and shows the main model and its level; its own model stays in `enabledModelIds`. `preferenceRank` = place among the preferences, newest first, from 0. | `A model-credential-list.ts:46-87` |
| P3 | `rename` `{credentialId, label}`: label 1 to 80 after trimming. Updates the label and `updatedAt`. Unknown → 404 `Connection not found`. | `R:738-750` |
| P4 | `saveModelSettings` `{credentialId, modelId, settings}`: unknown connection or secret row gone → 404 `Connection not found`. Not-empty settings for an id that a compatible connection with a list does not enable → 400 `Unknown model for that connection`. Output or window set, and output (else the card's) not below window (else the card's) → 400 `Maximum output tokens must be below the context limit.` More than 200 models with settings, and more than before → 400 `Too many models on this connection have their own settings`. | `P:390-440`; defaults `packages/core/src/models/model-settings-form.ts:177` |
| P5 | After P3 and P4: publish on `preferences:<userId>` the kind `preferences`. Answer `{ok:true}`. | `R:732-749` |

## Access

Signed-in member; every row by `userId` = caller, in the same statement. Another person's connection and an unknown id give the same 404. A connection is the member's in every Space they belong to.

## Transactions and order

`saveModelSettings` and every later change of a stored secret use one function: read the row → open (outside a transaction) → change → seal with the same record id → `UPDATE secrets SET ciphertext = new WHERE id AND "userId" AND ciphertext = old`. No row changed: read again, at most 5 times, then 409 `Model credentials changed; retry.` This replaces the TS lock (`model-credential-refresh.ts:335-366`) and is safe beside a token refresh, which uses the same rule (MOD-8). Publish after the commit.

## Build steps

1. `model_secret.rs`: `enum StoredModelSecret`, `parse(&str) -> Result<_, CorruptModelSecret>`, `serialize(&self) -> String`, `kept_settings`, `values_to_hide`, `billing`, `usable_model_id`. A manual `Debug` without values. `OAuthCredential { access, refresh, expires: f64, extra: serde_json::Map }` with the field order of the input kept (`preserve_order` is not available: keep a `Vec<(String, Value)>`).
2. `choose.rs` (pure): H1, H4, H5, G4 over plain structs; `serve.rs`: G1 to G3, G5, H6 to H8, H10 with the catalog and the live answers passed in as a small trait `ModelFacts`, because `crates/db` does not know `crates/adapters`. The API and the worker implement it once in `models_pg` and MOD-10.
3. `rows.rs`: `list(pool, user)`, `find(pool, user, provider, model)`, `by_id`, `connected(pool, store, facts, user, provider, model, Pin)`, `update_secret(pool, store, user, secret_id, f)`, `save_preference(tx, …)`.
4. `credential_dto.rs` and the handlers.
5. `rpc_models_pg.rs`: one `dispatch(path, …)` in the manner of the guide; the later packages add their arm here.

## Acceptance tests

`crates/contracts/tests/model_secret.rs`:
1. One stored text of each kind made by TS (the coordinator supplies a fixture file with made-up keys) parses, and serializes to the same bytes. (F1-F8)
2. Each of F6's bad values is dropped; each of F2, F3, F5's missing parts is corrupt. `Debug` of every kind shows no value.

`bins/api/tests/pg_model_connections.rs`:
3. Four connections of two providers with preferences at different times: H1 and H4 give the order worked out by hand for: exact own model, other model, no model.
4. Two compatible servers, the older enables model `m`: asked for `m` → the older; asked for `x` → the newest. Pinned to the newer with `m` → `Unknown model for that provider`. (H2, H3, H8)
5. `credentials` with one damaged secret: both connections listed, the damaged one without details. With the store unavailable: 503. (P1)
6. The main model's connection shows the main model; after a restart of the API the same. (P2)
7. `saveModelSettings`: set, clear, clear with connection-wide values (empty entry stays), the four refusals with exact text, 200 and 201 models. (P4, G5)
8. Two `saveModelSettings` for different models at the same moment: both are stored. One beside a token update of the same row: both survive. (order)
9. Rename and settings from another member of the same Space, and by the signed-out caller: 404 and 401. The same member in their second Space sees the same list.
10. The full answer of `credentials` and the log of all tests contain none of the sealed values.

## Traps

- `{` in a key: only text that *starts* with `{` is tried as JSON.
- An empty entry in `models` means "use the card", not "nothing saved".
- `updatedAt` decides which connection wins. Only `rename`, `connect` and label or image changes touch it; `saveModelSettings` changes `secrets` only.
- A preference without a model id still counts for H1's second step.

## Open points

- `credentials` with the option `runnable` (only usable connections) is for the bot tool that lists models; `rows.rs` offers it as a parameter, the tools area calls it.
- TS opens all secrets at once. Use at most 4 in parallel: each scrypt costs memory.
