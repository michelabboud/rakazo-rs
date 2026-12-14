# ACC-7 · Which services may receive a person's data

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1, ACC-5 (`settings_scope`); complete only with the models plan, MEM-4/MEM-7 (memory provider), PAG-3 (page recipient) |
| Grade | **C** (consent decides where data goes): acceptance tests 1 to 8 exist before the run |
| Size | 4 procedures; about 900 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/ai_recipient.rs`, `crates/db/src/ai_consent.rs`, `bins/api/src/rpc_ai_consent_pg.rs`, `bins/api/src/ai_recipients.rs`, `bins/api/tests/pg_ai_consent_acceptance.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod ai_recipient;` · `crates/db/src/lib.rs`: `pub mod ai_consent;` · `bins/api/src/lib.rs`: `mod rpc_ai_consent_pg; mod ai_recipients;` · `rpc_account_pg.rs` `dispatch` and `pg_procedures.rs`: the four procedures |

## Scope

`/rpc/aiConsent/status`, `/rpc/aiConsent/allow`, `/rpc/aiConsent/decline`, `/rpc/aiConsent/revoke`, and the three read functions that other areas need: `is_allowed`, `allowed_keys`, `declined_keys`.

Not in it: refusing a call or skipping a model because of a missing consent. The apps ask before sending; the worker, voice, pages and meetings read the tables at their own places (`packages/adapters/src/models/model-ai-recipient.ts:76-82`, `apps/api/src/voice/credential-consent.ts:19`, `apps/api/src/voice/deployment-consent.ts:31`, `packages/adapters/src/pages/page-revision.ts:189`). Those areas use this repository.

## Today in Rust

`bins/api/src/rpc_account.rs` answers from four fixed recipients. Right and to be moved to `crates/adapters/src/ai_recipient.rs`: `ai_privacy_url` (900), `ai_recipient_name` (921), `ai_recipient` (966), `consent_scope` (1035). That crate does not know `rakazo-contracts`: the function takes the use as `&str` and returns its own struct `Recipient { key, name, detail, privacy_url }`; `rpc_account.rs` keeps a thin wrapper under the old name. Change while moving:
- The origin comes from `reqwest::Url` (no new dependency), not from `url_origin` (950): default ports vanish, the host is in lower case, an unreadable address gives no origin.
- Names of chat models come from the model catalog (provider name), else the provider id.

Contract types: `rakazo_contracts::account` (`AiConsentStatus`, `AiRecipient`, `AiDataUse`, `AI_DISCLOSURE_VERSION` = `2026-11-12`).

## Tables

`ai_data_consents`: key (`userId`,`spaceId`,`recipientKey`), `version`, `grantedAt`. `ai_data_declines`: the same key, `version`, `declinedAt`. The recipient list itself is never stored.

Read for the list: `bots` (`modelProvider`, `modelId`, `modelCredentialId`, `thinkingLevel`, `archivedAt`), `routines` (`modelProvider`, `modelId`, `thinkingLevel`, `active`, `userId`, `botId`), `user_model_preferences`, role choices, credentials, voice preferences, `deployment_settings`.

## Behaviour

TS: **C** = `apps/api/src/account/ai-consent.ts`, **K** = `packages/adapters/src/models/ai-consent.ts`.

**A recipient**

| Id | Rule | TS |
|---|---|---|
| K1 | Key = SHA-256 hex of the JSON array `[use, provider, endpoint]`; `endpoint` is the full configured address or the empty string. `use` is `model`, `voice` or `memory`. Provider `scripted` is no recipient. Provider `local` without an address uses the local runtime's base address. | K:26-39 |
| K2 | Name = provider name; with an endpoint ` (<origin>)` after it. Path, query, user information and secrets of an address are never shown. | K:33, 42, 51-64 |
| K3 | `detail` is `Forwards to model providers` for `openrouter` and `vercel-ai-gateway`, else empty. `privacyUrl` from the fixed table, else absent. | K:7-23, 44-47 |
| K4 | `allowed`: a consent row of the present version exists. A recipient that is needed anywhere is required: it has neither `optional` nor `declined`. One that only helpers or backups use carries `optional: true` and `declined`. | C:158-168 |

**`status`** — input, all optional: `botId`, `groupId`, `routineId`, `pageId`, `uses`, `voiceOperation` (`synthesize`, `transcribe`), `settingsScope`.

| Id | Rule | TS |
|---|---|---|
| S1 | `pageId`: the answer has only the recipient of that page's revision (none when the page has none or is not the caller's to see), with the scope that contains the page id. | C:45-64 |
| S2 | `scope` = SHA-256 hex of JSON `[userId, spaceId]` or `[userId, spaceId, pageId]`. `version` = the disclosure version. `privacyUrl` = `PRIVACY_POLICY_URL`, else the fixed address `AI_PRIVACY_URL`. | C:342-354, 59-61 |
| S3 | `uses` default `model`, `memory`, `voice`. With `AGENT_RUNTIME=scripted` there are no model recipients. | C:65-68 |
| S4 | With `botId` or `groupId`: only that bot or the bots of that group; the target is resolved with the visibility rules of a conversation, an unknown one is 404 as there. Without: every bot of the space that is not archived. | C:69-75, 102-117 |
| S5 | Model recipients, required: the model that would run for each bot, for each active routine of the caller with an own model (and for `routineId` also when paused), and, without a target, for the account's main model. | C:118-134, 177-213 |
| S6 | Model recipients, optional: every connected model preference; the image connection; a role choice for `main` at a position above 0. All other role choices with a credential are required. The team chat's judge model, when configured, is required. | C:214-260 |
| S7 | The deployment's model counts only when this account can run on it. | C:170-176 |
| S8 | The same provider, model, secret and connection are one entry; it is optional only when every mention was optional. Order of first mention. | C:261-278 |
| S9 | Voice: with `uses` or `voiceOperation` given only the default voice connection, else all of the chosen settings copy. No default one: the deployment's voice, for speech and transcription as it offers them. A server of its own is disclosed by its address; for `transcribe` the transcription address when it has one; without `voiceOperation` both. | C:135-143, 280-309 |
| S10 | Memory: the space's effective memory provider with its base address. | C:144-146, 310-317 |
| S11 | Cloud agents, when `model` is among the uses: each target bot's own connection and the deployment's; without a target all that any bot may use. Offline providers are left out. | C:318-341 |

**The writes**

| Id | Rule | TS |
|---|---|---|
| W1 | `allow {scope, version, keys 1..200, pageId?, settingsScope?}`: the list is computed again with the same `settingsScope` and `pageId`. `scope` or `version` differ, or a key is not in it: 409 `CONFLICT` `AI data sharing changed. Review it again.` Nothing is written. | C:356-379; `packages/contracts/src/account/account-rpc.ts:52-63` |
| W2 | Then in one transaction: declines of these keys are deleted; each key gets a consent row of the present version, `grantedAt` now. Answer: the list with these keys `allowed`. | C:380-408 |
| W3 | `decline {scope, version, keys 1..200, botId?, groupId?, routineId?}`: the list for that target; every key must be optional in it, else W1's conflict. Rows in `ai_data_declines`, upserted. An existing consent row stays. Answer `{ok:true}`. | C:412-456 |
| W4 | `revoke {key}`: null = all. Deletes consents and declines of the caller in this space. Unknown keys: no error. Answer: `status` without a target. | `apps/api/src/routes/account.ts:130-142` |

## Access

Every member, for themselves in the present space. Consent in one space does not count in another. No role sees or sets another person's consent.

## Transactions and order

`status` only reads; the single queries need no common snapshot. `allow` and `decline` compute the list first, outside the transaction, then write. `revoke` deletes both tables in one transaction. Two `allow` calls at once both succeed (upsert).

Reading a credential's address needs the sealed secret. An unreadable one discloses the provider without address (`model-ai-recipient.ts:66-73`); it is no error.

## Build steps

1. `ai_recipient.rs`: the move, plus unit tests that compare three keys with values computed by the TS function (write the hex strings into the test).
2. `ai_consent.rs`: `allow`, `decline`, `revoke`, `rows(conn, user, space) -> (allowed, declined)`, `is_allowed(conn, user, space, key)`, `declined_keys(conn, user, space)`; all compare the version.
3. `ai_recipients.rs`: `pub(crate) trait RecipientSource { async fn recipients(&self, actor, query, &ListContext) -> Result<Vec<Found>, RpcError> }`, `Found { provider, use_, base_url, optional }`, one implementation for each of: models, voice, memory, cloud agents, page. This package writes the collector (K4, S8, order: models, image, judge, voice, memory, cloud agents), the bot and routine selection of S4 and S5, and the source for the **deployment's** model. The other sources are connected when their area has the rows: say in the close-out which ones are still empty.
4. **An incomplete list must be visible.** Until every source is connected, `status` logs one line at start with the names of the missing ones, and `pg_procedures.rs` keeps the four procedures out of the allow list unless the coordinator decides otherwise.
5. `rpc_ai_consent_pg.rs`.

## Acceptance tests

1. Two members, two spaces: allow in one space changes only `allowed` there and only for that person; after a restart too.
2. `allow` with another person's scope, an old version, a key that is not listed: 409 with the text, no row. (W1)
3. `decline` of a required key: 409. Of an optional one: `declined:true`; a later `allow` of it removes the decline. (W2, W3)
4. A recipient that is optional for one bot and required for another: no `optional` key. With `botId` of the first only: optional. (K4, S4)
5. `revoke` with a key, with null: both tables; other spaces untouched; the answer lists all with `allowed:false`. (W4)
6. A row with an older version counts as neither allowed nor declined. (K4)
7. A custom server with user information, path and query in its address: none of it in the answer, only the origin; two addresses on one origin are two keys. (K1, K2)
8. A paused routine with its own model: not listed; listed with its `routineId`; another member's routine never. (S5)
9. An archived bot's model is not listed. A bot the caller cannot see: 404. (S4)
10. 201 keys and 0 keys: validation answer. Signed out: 401.
11. `AGENT_RUNTIME=scripted`: no model recipient. (S3)

## Traps

- The key is computed over the **full** address, the shown name only over its origin. Do not normalise the address before hashing: TS does not, and stored keys would no longer match.
- `JSON.stringify` writes non-ASCII characters and `/` unescaped; `serde_json` does the same. No spaces.
- `optional` and `declined` are absent, not false, for a required recipient.
- `allow` checks against the list **without** a target; `decline` with the target it was shown for.

## Open points

- Four of the five sources belong to other plans. Until they are in main this package is a correct frame with a short list; that is why step 4 keeps it out of the allow list.
