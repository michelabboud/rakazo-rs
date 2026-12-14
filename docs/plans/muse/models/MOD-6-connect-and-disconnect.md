# MOD-6 · Connecting and disconnecting a model provider

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-2, MOD-3, MOD-4, MOD-19; MOD-7 for step 1 of disconnect (until then a port that does nothing); MOD-11 for the trial call (until then the port passes) |
| Grade | **C** keys are received, sent and deleted. Tests by Ari or Opus before the run |
| Size | 5 procedures · about 1,300 new lines |
| Files you may create or edit | new `crates/contracts/src/model_connect.rs`; new `crates/db/src/model_connections/{save,remove,pins}.rs`; new `bins/api/src/models_pg/{connect,probe,disconnect,connect_steps}.rs`; new `crates/contracts/tests/model_connect.rs`, `bins/api/tests/pg_model_connect.rs`; edit `bins/api/src/models_pg/default_model.rs` (only the `ModelPins` value) |
| Shared lines | `crates/contracts/src/lib.rs`: `pub mod model_connect;` · `mod` lines in `model_connections/mod.rs` and `models_pg` · `rpc_models_pg.rs`: five arms · `pg_procedures.rs`: five procedures |

## Scope

`/rpc/models/connect`, `/probeOpenAiCompatible`, `/probeCatalog`, `/disconnectPreview`, `/disconnect`, and `save_connection`, which MOD-7 (sign-in), MOD-17 (local CLI) and the key import of the skills area also call.

Not here: `probeCli` and connecting with `cli: true` (MOD-17); waking held routines (routines area, through a port).

## Today in Rust

`bins/api/src/rpc_models2.rs`: `validate_connect_input` (791) is pure: reuse it. The rest is for memory mode. MOD-2 has the requests, MOD-4 the format and rows.

## Tables

`user_model_credentials`, `user_model_preferences`, `secrets`, both role tables, `bots` (`modelProvider`, `modelId`, `modelCredentialId`, `archivedAt`), `routines` (`modelProvider`, `modelId`, `active`), `user` (`modelConnectStarts`, `pendingCreditsConnect`).

Deleting a row of `user_model_credentials` makes the database delete its `user_model_preferences`, `space_model_preferences`, `user_model_role_choices` and `space_model_role_choices` rows in all Spaces and set `bots."modelCredentialId"` to null. Write no statement for these. No foreign key leads to `secrets`: the secret row stays until code deletes it (C12, D5). A new secret row needs the user first and `organizationId` and `spaceId` null.

`space_model_role_choices`, `bots` and `routines` of other Spaces are hidden in the tenant context: D1, D3 and the whole transaction of D4 and D5 run on ORG-1's `system_tx::begin`, with the member's id in every statement.

## Behaviour

`P` = `apps/api/src/models/model-credentials.ts`, `B` = `packages/adapters/src/models/model-connect.ts`, `R` = `apps/api/src/routes/models.ts`, `N` = `apps/api/src/bots/model-pins.ts`.

**What is stored** (`build_secret(input, previous, options)`, pure)

| Id | Rule | TS |
|---|---|---|
| B1 | A previous secret that can not be read counts as absent. | `B:307-315` |
| B2 | Compatible server: address by MOD-2 (`Base URL is required…`, https rule). Same address as before: omitted key, headers, protocol, limits, capabilities, enabled models are kept. Another address: nothing is kept except settings of models that stay enabled. | `B:98-188` |
| B3 | `maxTokens` and `maxImagesPerPrompt`: null clears, absent keeps (same address). Output not below window → `Maximum output tokens must leave room for input`. | `B:115-133, 357-364` |
| B4 | `supportsImages` true or false adds or removes the model in `visionModelIds`; the list is written only when the field was sent or a list existed, and never when the previous secret was unreadable. | `B:134-141`, `packages/adapters/src/models/model-vision.ts:56-72` |
| B5 | Enabled models: own model first, then the sent or kept list. More than 500: the own model is left out of the stored list. `listedModels` only for enabled ids. | `B:142-187, 366-372` |
| B6 | `openai-codex` with a key, or without any saved sign-in: `ChatGPT subscription sign-in is required for this provider.` | `B:231-233, 254-257, 287-289` |
| B7 | Key trimmed; shorter than 8: `API key must contain at least 8 characters`; characters a header can not carry are refused with the text of MOD-2. Without a key the saved one, the saved sign-in or the saved CLI connection stays, with the new limits. | `B:226-291` |
| B8 | Cloudflare: account and gateway id, kept when absent, checked by MOD-1 C18; texts `Cloudflare AI Gateway needs an account ID and a gateway ID.` and `Cloudflare Workers AI needs an account ID.` Vertex: project and region, `vertexRoutingForConnect`. | `B:238-239, 317-341`, `packages/adapters/src/models/endpoints/google-vertex-routing.ts:8` |
| B9 | `zeroDataRetention` only for a provider that has it, else 400 `This provider cannot restrict data retention.` (`DATA_RETENTION_UNSUPPORTED`), before anything else happens. | `packages/adapters/src/models/endpoints/data-retention.ts:7-39` |

**`connect`**

| Id | Rule | TS |
|---|---|---|
| C1 | Allow list first, then B9. Target: `credentialId` null → a new one; absent → the provider's newest (older apps); an id → that one, else 404 `Connection not found`. | `P:94-116, 513-518` |
| C2 | `cli: true` for a provider without CLI → 400 `This provider does not support local CLI connections.`; a CLI provider without `cli` and without a saved connection → 400 `This provider connects through the local CLI.` | `P:519-529` |
| C3 | Read the previous secret. Unreadable: go on only when a key was sent. | `P:537-559` |
| C4 | Compatible: check the key (MOD-2), read the model list once for its details; no answer keeps the old details. | `P:593-617` |
| C5 | Other providers, when a key was sent or Vertex routing changed: check the key (MOD-2), then one trial call to the model (sent, else the provider's default): system text `Reply with OK.`, user text `OK?`, one tool `noop` `Does nothing.` without parameters, output 1,024, no retry, 15 s. Success = the first answer headers; stop there. Refused only for kinds auth, access, model, key, credit, spending, with that kind's text, and "context" with `MODEL_REQUEST_LIMIT_ERROR`. Anything else passes. | `P:618-653`, `packages/adapters/src/models/model-connect-check.ts:9-74` |
| C6 | Every failure of C3 to C5 is 400 with the failure's text, after all keys and header values sent or saved are hidden in it (MOD-2 `safe_message`). If one of these header values is shorter than 8 characters, only `Invalid model connection`. | `P:470-501, 654-658` |
| C7 | Compatible or CLI, existing connection: D3 for models that are dropped. | `P:659-690` |
| C8 | Save: the own model = sent, else the default for this sign-in kind (first recommended, else first offered), else the environment's. For a ChatGPT sign-in MOD-2's account default. A model this sign-in can not call → 400 with MOD-1 C25's text, unless the live list has it. | `P:147-201`, `packages/adapters/src/models/model-selection.ts:151-164` |
| C9 | In the transaction: a named connection that is gone → 404; the secret id or text differs from what was read in C3 → 409 `Model credentials changed; retry.` New secret row (new id, `kind` `model`, `spaceId` null), then the connection: new: label = sent or provider, with ` 2`, ` 3` … while another label of the member is the same (case-insensitive, trimmed); existing: new `secretId`, `updatedAt`, keeps its label; `supportsImages` only when sent. | `P:118-125, 230-297` |
| C10 | Main model: unless `makeDefault` is false (or `keep_existing_default` and there is one): write the main primary of the copy for `scope` (MOD-19 L1), level as sent, clamped to the model; absent keeps. A CLI connection that runs chat with a model it no longer offers is always repaired. | `P:298-333` |
| C11 | The connection's own model and level are stored when it became main or does not run the main model; a CLI connection that runs it stores the main's. | `P:334-348` |
| C12 | Delete the old secret row unless another connection uses it (MOD-3 S16, S7). | `P:350-357` |
| C13 | After the commit: drop the provider's live list, wake the member's routines that a refused account holds (port, not awaited), publish `preferences`, answer the connection as in MOD-4 P1. | `P:374-387`, `R:332-341` |
| C14 | Measurement: only while the member has no model chat can run: `modelConnectStarts` + 1 and `pendingCreditsConnect` null, with the events started, connected, failed (kind only). A failure here never fails the call. | `apps/api/src/models/model-connect-analytics.ts:38-144` |

**Probes**

| Id | Rule | TS |
|---|---|---|
| K1 | `probeOpenAiCompatible`: allow list for `openai-compatible`. Without a key or without headers, and not a preset with a public list: take the saved key and headers of the member's connection for *exactly this* normalized address (the named one; else the preferred, then newest first), both from one connection. Sent values win. A problem here is ignored. | `R:347-401`, `B:55-81` |
| K2 | Then MOD-2's list. `{models:[ids]}`. A refusal → 400 with C6's treatment and fallback `Could not list models`. | `R:402-413` |
| K3 | `probeCatalog` `{provider, apiKey ≥ 8}`: allow list, MOD-2 L10. Nothing is stored. | `R:415-427` |

**Disconnect**

| Id | Rule | TS |
|---|---|---|
| D1 | `disconnectPreview`: unknown connection → `{mainModel:false, otherChoice:false, usedBy:[], usedByTotal:0}`. Else: does it serve a main primary, or another role row, in the account's or any Space's copy (D4's rows); `usedByTotal` = the member's unarchived bots plus active routines of unarchived bots that name the provider, in Spaces they belong to; the first 3 names (bots by name, then routines) only when this is the provider's last connection. | `N:185-237` |
| D2 | `disconnect`: first end open sign-ins of this provider (MOD-7 O14), then one transaction. | `R:754-763` |
| D3 | Dropping models (C7, MOD-19 P13): pins are unarchived bots, routines of unarchived bots, account role rows and role rows of Spaces with their own list, in all Spaces of the member. The replaced main primary does not count. A pin dangles when it names this connection, or no other connection would serve it. → 400 `In use by {names}. Pick another model for them first.`; names unique, role rows together as `backup models` at the end. | `N:19-166` |
| D4 | Removed role rows, in the account's and every Space's copy: rows of these connections (the database does this with the connection); when no connection of the provider is left, also rows of the provider without connection and without offering (two `DELETE` statements, for this member only, before the connections are deleted). Positions of the rows that stay are not changed. | `N:168-183`, `R:778-794` |
| D5 | Delete the connections (one, or all of the provider without `credentialId`), then their secrets by MOD-3 S16, in this order. Preferences and bots' `modelCredentialId` follow by the foreign keys. An unknown id does nothing and answers `{ok:true}`. Bots and routines keep their model names. | `R:764-809` |
| D6 | After the commit: drop live lists, publish `preferences`. | `R:810-817` |

## Access

Signed-in member; all rows by `userId` = caller, across their Spaces. Another person's `credentialId`: 404 for connect, the empty preview, and no effect for disconnect. Key values never come back.

## Transactions and order

All checks and the seal before the transaction. Transaction of C9 to C12 and of D4 and D5: take MOD-19 T1's locks (member row, then user row) first, READ COMMITTED; at most 3 repeats after a serialization or deadlock error. Violation 23503 of a key on (`credentialId`,`userId`) during the save: 409 `Model credentials changed; retry.` If the save fails after sealing: MOD-3 S15. A cancelled request (client gone) stops before the transaction; a started transaction runs to its end in its own task.

## Build steps

1. `model_connect.rs`: B1 to B9 with all texts. 2. `save.rs`: `save_connection(pool, store, SaveConnection) -> Saved`. 3. `pins.rs` (also the real `ModelPins` of MOD-19 P13, put in place of the empty one in `models_pg/default_model.rs`), `remove.rs`. 4. Handlers; ports `TrialCall`, `SignIns`, `HeldRoutines`, `ConnectEvents` with do-nothing versions.

## Acceptance tests

`crates/contracts/tests/model_connect.rs`: B1 to B9, one table of input, previous, expected text or error; the coordinator supplies expected stored texts made with TS.

`bins/api/tests/pg_model_connect.rs` with a local provider server:
1. New key, key check ok: rows, `isDefault`, sealed text opens only with the secret's id; after a restart the same.
2. Second connection `credentialId: null`: label `… 2`; the first stays main with `makeDefault:false`.
3. Replace a key: new secret row, old one deleted, label kept; a second connection sharing the old secret keeps it.
4. Server answers 401 and repeats the key in its text: 400 without the key. Short header value: the fixed text.
5. Trial call: 402 refuses, 429, 500 and a timeout pass; only the first headers are read.
6. Two replacements of one connection at once: one wins, the other 409, no orphan secret row.
7. Compatible server: changed address does not send the old key (the server records headers); same address does. `probe…` alike, also with two saved connections of different addresses.
8. Address rules of MOD-2 hold for connect and both probes, also after a redirect.
9. Drop an enabled model that a bot in another Space of the member uses: 400 with its name; a bot of another member does not matter. `setDefault` that replaces an own model which a bot in another Space uses: the same refusal (MOD-19 P13).
10. Disconnect one of two, then the last: role rows (account, and two Spaces), preferences, `bots."modelCredentialId"` and `secrets` as D4 and D5; the rows of another member of the same Spaces stay; the preview before each names what the disconnect removes.
11. `setRole` and `disconnect` in parallel 20 times: no row with a missing connection.
12. Other member's `credentialId`, signed out, provider outside the allow list (no request was made).

## Traps

- Absent, null and empty are three things for `credentialId`, `maxTokens` and `thinkingLevel`.
- A key is trimmed before its length is checked, but a saved key is taken as it is.
- Do the allow-list check before the first request, or a refused provider still receives the key.

## Open points

- TS counts a pin only roughly between check and save (its own comment, `P:660-662`). With the locks above the role rows are exact; bots and routines stay as in TS.
