# MOD-7 · Signing in to a model subscription

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-2 (`ModelHttp`), MOD-3, MOD-4, MOD-6 (`save_connection`, `ConnectEvents`) |
| Before the run (coordinator) | recorded answers of each provider's pages in `bins/api/tests/fixtures/model_sign_in/` (made-up tokens) |
| Grade | **C** sign-in and tokens. Tests by Ari or Opus before the run |
| Size | 5 procedures · about 1,400 new lines |
| Files you may create or edit | new `crates/adapters/src/models/sign_in/{mod,anthropic,chatgpt,copilot,xai,poll}.rs`; new `crates/db/src/model_sign_ins.rs`; new `bins/api/src/models_pg/sign_in.rs`; new `crates/adapters/tests/model_sign_in.rs`, `bins/api/tests/pg_model_sign_in.rs` |
| Shared lines | `crates/adapters/src/models/mod.rs`: `pub mod sign_in;` · `crates/db/src/lib.rs`: `pub mod model_sign_ins;` · `rpc_models_pg.rs`: five arms · `pg_procedures.rs`: five procedures · `bins/api/src/main.rs`: `model_sign_ins.shutdown().await` before the pool closes |

## Scope

`/rpc/models/beginOAuth`, `/submitOAuthCode`, `/completeOAuth`, `/finishOAuth`, `/cancelOAuth`. (`/rpc/analytics/modelSignInStep` is ACC-9; it reads the row written here.) Four providers: `openai-codex`, `github-copilot`, `xai` (code to type elsewhere), `anthropic` (link, then a pasted code).

Not here: refreshing a saved sign-in (MOD-8); member sign-in to Rakazo.

## Today in Rust

`bins/api/src/rpc_models2.rs` simulates the flow in memory; keep for memory mode. Contract types `ModelOAuthBegin`, `CompleteOAuthOutput`, `ModelOAuthSignInMode`, constant `MODEL_SIGN_IN_EXPIRED_ERROR` in `crates/contracts/src/models.rs`.

## Tables

`model_oauth_sessions`: `id` (uuid, given to the app as `loginId`), `spaceId`, `userId`, `provider`, `scope`, `ciphertext`? (only for the pasted code; sealed locally with the row id, MOD-3 `ephemeral`), `status` `pending`|`saving`|`connected`|`failed`, `error`?, `result` JSON?, `leaseExpiresAt`?, `surface`?, `connectNumber`?, `leftAt`?, `createdAt`. The row goes with its Space (foreign key); `userId` has no foreign key, so the statements carry the user.

All times here are compared and written by the database: `clock_timestamp()` in SQL for O4, O6, O8, O13, O14, O17 and O18, for example `"leaseExpiresAt" = clock_timestamp() + interval '30 seconds'`. The process clock only drives timers. O17 returns the state as a column of the query.

Row security shows rows of the current Space only. O4's removal of old rows, O4's removal of rows with the same scope and O14 run on ORG-1's `system_tx::begin`; O14 keeps `"userId"` and the provider in the statement.

`scope` = JSON `[userId,spaceId,provider,credentialId or null]`, written exactly like `JSON.stringify` (no spaces).

## Behaviour

TS files are in `packages/adapters/src/runtime/pi/models/`: `O` = `pi-oauth.ts`, `W` = `pi-oauth-rows.ts`, `E` = `pi-oauth-ended.ts`. `R` = `apps/api/src/routes/models.ts`.

The row is the truth. In TS the waiting side also lives in memory; here only the polling task of a code sign-in does.

| Id | Rule | TS |
|---|---|---|
| O1 | `beginOAuth`: allow list; the target connection is fixed now (MOD-6 C1); measurement starts (MOD-6 C14, method `oauth`). Another provider: the text of `O:261`. | `R:443-476`, `O:259-263` |
| O2 | The provider must give a link or code within 30 s, else `Subscription sign-in did not start. Try again.` A verification address that is not https: `Authorization URL must use HTTPS.` | `O:393-402, 1253-1257` |
| O3 | Start failures that mean "try later" (429, 5xx, no connection, the provider's `request_failed`) → 503 `Service Unavailable`; others are a generic error. Event `model_connect_failed` with kind only. | `R:491-504`, `packages/adapter-kit/src/model-errors.ts:106, 186` |
| O4 | Before the new row: delete all rows older than 60 minutes (all Spaces). Insert; `leaseExpiresAt` = now + 30 s for a code, null for a link. Then delete older rows with the same `scope` and user, except `saving`; waiting ones are reported as `replaced`. | `O:480-507` |
| O5 | Answer: `{loginId, provider, mode:"device-code", userCode, verificationUri, expiresInSeconds}` (15 min when the provider says nothing) or `{…, mode:"auth-url", verificationUri, expiresInSeconds: 900}`. | `O:337-356, 421-425` |
| O6 | Code sign-in: a task polls (P rules) and renews the lease every 10 s with `WHERE status IN ('pending','saving')`. No row changed while pending → stop without a word. A failed renewal is logged and tried again. | `O:610-642` |
| O7 | Link sign-in: the sealed text has the verifier and the request's fields (TS names: `provider, credentialId, modelId, thinkingLevel, makeDefault, settingsScope, label, codePage, verifier`). | `O:453-479` |
| O8 | `submitOAuthCode` (code 1 to 8,192, trimmed): the row must be the caller's in this Space, `pending`, without lease, at most 15 min old. Take it by one `UPDATE … SET "leaseExpiresAt" = now + 30 s` with these conditions. Taken by someone else → `{ok:true}`. Then a task exchanges the code; answer `{ok:true}` at once. | `O:516-607` |
| O9 | No such row: 400 with the row's error if failed, else `Sign-in session not found. Start sign-in again.`; a code sign-in: `This sign-in is not waiting for a pasted code.` | `O:525-535`, `R:506-514` |
| O10 | Provider agreed: `UPDATE status='saving', lease WHERE status='pending'`; no row → stop, store nothing. Then save (O11). Then `connected` with `result` = the connection as MOD-4 P1 shows it, lease null; or `failed` with the text. Writing the outcome is tried 3 times (250 ms, 500 ms). | `O:644-710, 847-881` |
| O11 | Save = MOD-6 `save_connection`: secret `{kind:oauth, credential, …kept settings}` (MOD-4 F11), the secret it replaces pinned; label = email in the token (below), else the sent label, else the provider's name; a new connection whose model was left at the key default gets the subscription's model and level. A refusal keeps its text; anything else is `Could not save the sign-in. Try again.` | `R:123-177`, `O:688-697`, `packages/adapters/src/models/model-selection.ts:170-180` |
| O12 | Provider refused or failed: `failed` with one of: `This code expired. Start again.`; `Sign-in was declined. Start again.`; `That code did not work. Start again.`; `Sign-in is unavailable right now. Try again in a minute.`; `Sign-in failed. Start again.` Never the provider's words. | `E:66-104` |
| O13 | Time is up (the code's, or 15 min for a link): `failed` with the expired text, only while `pending` (a link only while no lease). | `O:731-765` |
| O14 | Disconnect calls `retire(user, provider, credential?)` in all Spaces: delete rows that are not `saving` (with a credential: those whose `scope` ends in `,"{id}"]`); wait while a row is `saving` with a live lease, polling every 250 ms. Tasks of this process for these rows are cancelled; with a credential also those that named no connection. | `O:1085-1139`, `W:43-45` |
| O15 | `completeOAuth`: pending; `{status:"ready"}` when connected (row stays); `{status:"error",error}` then the row is deleted. | `R:515-520`, `O:884-894` |
| O16 | `finishOAuth`: pending → 409 `Sign-in has not finished yet.`; error → 404 with the text; connected → the stored connection. The row is deleted in both last cases. | `R:521-530`, `O:896-908` |
| O17 | How a row reads: lease in the past while pending or saving → error `Sign-in was interrupted. Start sign-in again.`; no lease and older than 15 min → the expired text; no row → O9's text. | `O:911-962` |
| O18 | `cancelOAuth` `{loginId, reason?}`: `left` on a waiting code sign-in with a live lease only sets `leftAt` and it goes on; otherwise delete unless `saving`. Always `{ok:true}`. | `O:982-1024`, `W:55-73` |
| O19 | Shutdown: code sign-ins of this process become `failed` with the interrupted text; a save under way is finished first; a link stays for the next process. | `O:1190-1219` |
| O20 | After O5 the event `model_connect_code_issued`; at the end once `model_connect_ended` with reason, class, duration. A left one ends as `left`, except refused and save failed. | `apps/api/src/models/model-connect-analytics.ts:146-206`, `W:93-97` |
| O21 | After a save: event `model_connected` with flow (`device_code` or `paste_code`) and duration; publish `preferences`. | `R:158-170` |

**Providers** (client ids are public identifiers of these programs; bodies at most 64 KiB; 30 s a request; redirects off)

| Id | Rule | TS |
|---|---|---|
| P1 | Anthropic link: `https://claude.ai/oauth/authorize` with, in order, `code=true, client_id, response_type=code, redirect_uri, scope, code_challenge, code_challenge_method=S256, state`. `state` = the verifier (32 random bytes, base64url). Redirect address: the code page when `codePage`, else the loopback one. | `pi-anthropic-oauth.ts:5-48` |
| P2 | Pasted text: a URL (query `code`, `state`), or `code#state`, or a query with `code=`, or the bare code. A state that differs → class `invalid_code`. | `pi-anthropic-oauth.ts:50-59, 118-144` |
| P3 | Exchange: JSON to `https://platform.claude.com/v1/oauth/token`; needs access, refresh, positive `expires_in`. `expires` = now + that − 5 min. | `pi-anthropic-oauth.ts:61-107` |
| P4 | ChatGPT: code request (8 s, 3 tries), poll with interval (default 5 s, at least 1 s, `slow_down` + 5 s), 403 and 404 mean "not yet" unless the code is `access_denied` or `expired_token`; transient failures keep waiting; 15 min in all. | `pi-chatgpt-device-code.ts:13-206` |
| P5 | ChatGPT exchange: form; 3 tries, only after an answer that says the provider failed, never after a timeout. The account id must be in the token. `expires` = now + `expires_in` (no 5 min off). | `pi-chatgpt-device-code.ts:208-279`, `model-auth-resolution.ts:111-151` |
| P6 | xAI: form `client_id` `b1a00492-073a-47ea-816f-4c329264a828`, scope `openid profile email offline_access grok-cli:access api:access`, `referrer=pi` to `https://auth.x.ai/oauth2/device/code`; show `verification_uri_complete` if given, else `verification_uri` (https). Wait one interval, then poll `https://auth.x.ai/oauth2/token` with the grant `urn:ietf:params:oauth:grant-type:device_code`. `authorization_pending`; `slow_down` (interval of the answer, else + 5 s); `access_denied` or `authorization_denied` → declined; `expired_token` → expired; else failed. Life 3,600 s if absent; − 5 min. | pi-ai 1.7.0 `auth/oauth/xai.js` (in this row; nothing to open) |
| P7 | GitHub Copilot: always github.com. Form `client_id` `Iv1.b507a08c87ecfe98`, `scope=read:user` to `https://github.com/login/device/code`; poll `https://github.com/login/oauth/access_token` (form, `Accept: application/json`, `User-Agent: GitHubCopilotChat/0.35.0`) as P6. The GitHub token is the *refresh* value; then one refresh as MOD-8 A3. | pi-ai `auth/oauth/github-copilot.js` (in this row), `O:333-334` |
| P8 | Copilot after that: for each model id of the account's list whose policy is `unconfigured`, which the cards know and which is selectable: `POST {base}/models/{id}/policy` `{"state":"enabled"}`; failures ignored, a lasting 429 ends the loop; successful ids join `availableModelIds`. | pi-ai, same file |
| P9 | Email in a token: payload `https://api.openai.com/profile`.`email`, else `email`, only with an `@`. The token is only decoded, for a label. | `model-auth-resolution.ts:196-211` |

## Access

Signed-in member. A row is found only by id **and** user **and** Space of the session; another member, another Space and an unknown id all read as "not found" (O9, O17). `cancel` and the step answer `{ok:true}` for them without an effect.

## Transactions and order

O4 is one transaction. All state changes are single conditional updates; the number of changed rows decides. Between O10's `saving` and the outcome the connection is saved in MOD-6's own transaction. No request to a provider inside a transaction. The tasks are owned by one struct with a cancellation map; a request that ends does not end its task.

Begin and disconnect of one user and provider: an advisory lock for (user, provider) in O4's and O14's transactions. After taking it, O4 checks again that a named target connection still exists.

## Build steps

1. Providers as pure request builders and parsers plus `poll.rs` with an injected clock; `trait SignInProvider`. 2. `model_sign_ins.rs`: one function for each conditional update. 3. `sign_in.rs`: `struct ModelSignIns { pool, store, http, tasks }`; six handlers; `retire`; `shutdown`. 4. Log line "model sign-in lifecycle" with id, stage, provider, flow, elapsed, reason, class (`model-sign-in-log.ts:28-45`), nothing else.

## Acceptance tests

`crates/adapters/tests/model_sign_in.rs`: P1 to P9 against recorded answers; P2 with every form; P4 with 502 in the middle, `slow_down`, 403 then success; P5 one request after a timeout.

`bins/api/tests/pg_model_sign_in.rs` with a local provider:
1. Code flow to the end: `completeOAuth` pending → ready; `finishOAuth` gives the connection once, then 404.
2. Link flow started on one `ModelSignIns`, submitted on a second one (two API processes): works; submitted on both at once: one exchange, both `{ok:true}`.
3. The process dies while polling (drop it without shutdown): after 30 s the interrupted text. With shutdown: at once.
4. Second begin for the same connection: the first reads as not found; for `credentialId:null` after one for a named connection: both live.
5. Cancel while pending: the provider agrees later, nothing is stored. Cancel while saving: the connection is stored. `left`: goes on and connects.
6. Disconnect while waiting and while saving: at the end no connection exists.
7. Expired code, declined, unavailable, wrong state: O12's texts; the provider's text with a marker word appears neither in an answer nor in the log.
8. Renewing a connection keeps its name, `maxTokens` and model settings; another account's email as label only for a new one.
9. Another member and the same member in another Space can not read, submit or cancel the sign-in.
10. 8,193 characters, blank code, unknown provider, provider outside the allow list (no request made), signed out.
11. Sealed row text opens only with the row's id and is gone after the end.

## Traps

- `connected` rows must survive until `finishOAuth`: the app asks `completeOAuth` first.
- A code can be used once. After a timeout of the exchange do not try again.
- `leaseExpiresAt IS NULL` means "waiting for a pasted code", not "dead".
- `result` goes to the app as it is: build it from the same function as `credentials`, so no token can be in it.

## Open points

- While TS and Rust API processes share the database, a link started in one can be finished in the other: the sealed JSON must keep TS's names.
- TS reports some ends only from memory when the store fails; here such an end is only logged.
