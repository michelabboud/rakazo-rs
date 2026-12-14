# BIL-5 · How much of their own model subscription a member has left

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area; the models package that opens a stored model sign-in and refreshes an expired one |
| Grade | **C** opens sealed sign-ins and sends their access token to a fixed provider address |
| Size | 1 procedure · 2 provider readers · about 650 new lines |
| Files you may create or edit | new `crates/adapters/src/plan_limits.rs`; new `crates/db/src/billing/plan_limit_credentials.rs`; `crates/db/src/billing/mod.rs` (module line); new `bins/api/src/rpc_plan_limits_pg.rs`; new `bins/api/tests/pg_plan_limits_acceptance.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod plan_limits;` · `bins/api/src/lib.rs`: `mod rpc_plan_limits_pg;` · `app.rs`: merge its `router_pg` before the billing router · `pg_procedures.rs`: `usage/limits` |

## Scope
`usage/limits`: for each subscription sign-in of the caller (ChatGPT, Claude) the share of the session, week or month allowance that is used, read from the provider and cached per sign-in.

Not here: connecting, refreshing or retiring sign-ins (models plan); the other usage procedures (BIL-4); `billing/computerUsage` (BIL-10).

## Today in Rust
- In memory: `rpc_billing2.rs` answers `usage/limits` from the store. Contract types `PlanLimits`, `PlanLimitsInput`, `PlanLimitsStatus`, `PlanLimitWindow` exist in `crates/contracts/src/billing.rs`.
- `crates/auth/src/secret_seal.rs:84` `open_secret(key, record id, ciphertext)`. No parser for the stored model secret JSON was found; the models plan owns it.

## Tables
- `user_model_credentials`: `id`, `userId`, `provider`, `label`, `secretId`, `createdAt`.
- `secrets`: `id`, `userId`, `spaceId`, `ciphertext` (sealed; the record id is the additional data).
- Opened secret of a sign-in: `{"kind":"oauth","reconnectRequired"?:true,"credential":{"type":"oauth","access":string,"refresh":string,"expires":number in ms,"accountId"?:string,…}}`. Anything else is an API key.

## Behaviour
TS: `L` = `packages/adapters/src/billing/plan-limits.ts`, `P` = `packages/adapters/src/billing/plan-limits-providers.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| L1 | Input may be absent. `refresh`, `credentialId`, `includeUnavailable` are optional. | `packages/contracts/src/billing/usage.ts:153-162` |
| L2 | Rows: the caller's model credentials whose provider has an allowance reader (the ChatGPT sign-in provider and `anthropic`) and is allowed by `RAKAZO_MODEL_PROVIDER_ALLOWLIST` (comma list, trimmed, lower case, unset or blank = all). Order: created first. The sign-ins belong to the user, not to a space. | `L:187-201` |
| L3 | The secret must belong to the caller and have no space (`userId = caller`, `spaceId IS NULL`). Missing, unreadable, an API key, or marked `reconnectRequired` → that sign-in is left out without an error. | `L:203-223` |
| L4 | Token expired (`expires <= now`) → start the refresh of the models area in the background (not awaited) and answer from the cache. | `L:224`, `L:80-88` |
| L5 | Cache key `<user id>:<secret id>`, in process memory, at most 512 entries, the oldest written is dropped. | `L:25`, `L:225-227`, `L:163-170` |
| L6 | A cached reading is used until 60 s after a good read, or 15 s after a failed one. With `refresh` (and no `credentialId`, or this one) only the 15 s pause applies. | `L:21-22`, `L:89-92`, `L:229-231` |
| L7 | Two requests for one key at once share one provider call. | `L:93-94`, `L:146-149` |
| L8 | A good read with windows → `ok`, `fetchedAt` = now. A good read without windows → `unavailable`, `fetchedAt` null, no windows. | `L:99-120` |
| L9 | A failed read: the last good one is younger than 30 minutes → `stale` with its windows and its time; else `unavailable`. The provider's error text is dropped. | `L:121-145` |
| L10 | From the cache: no windows or 30 minutes old → `unavailable`; marked stale or 60 s old → `stale`; else `ok`. | `L:152-161` |
| L11 | `unavailable` entries are left out unless `includeUnavailable` is true. Answer: `credentialId`, `name` (`Claude` or `ChatGPT`), `label`, `status`, `fetchedAt`, `windows`. | `L:233-246` |
| P1 | Request: GET, 10 s, at most 64 KiB, JSON, a redirect is an error, a non-2xx status is an error. | `P:7-8`, `P:71-88` |
| P2 | Claude: `https://api.anthropic.com/api/oauth/usage`, `authorization: Bearer <access>`, `anthropic-beta: oauth-2025-04-20`. `five_hour` → `session`, `seven_day` → `week`; a null or missing window is skipped; other keys are ignored. | `P:91-108`, `P:130-137` |
| P3 | ChatGPT: `https://chatgpt.com/backend-api/wham/usage` with `authorization`, `chatgpt-account-id`, `originator: rakazo`. The account id is `credential.accountId`, else the claim `chatgpt_account_id` in the access token's payload, inside `https://api.openai.com/auth` first. None → the read fails. | `P:139-153`; `runtime/pi/models/model-auth-resolution.ts:140-151` |
| P4 | ChatGPT windows `rate_limit.primary_window` and `secondary_window`: length up to 86,400 s → `session`, up to 8 days → `week`, longer → `month`; no valid length → skipped; two windows of one period → the fuller one. A missing `rate_limit` is an error. | `P:64-69`, `P:111-127` |
| P5 | Percent must be a number ≥ 0, else the read fails; above 100 counts as 100. Reset time: seconds since 1970 or a date string; else now + `reset_after_seconds` when above 0; else null. | `P:26-62` |

## Access
Signed-in member. Only the caller's own sign-ins, also for an owner. No id of another person can be given: an unknown `credentialId` only means that nothing is refreshed.

## Transactions and order
Two reads, then the provider calls without a database connection held. All sign-ins are read in parallel; the answer keeps the row order.

## Build steps
1. `plan_limits.rs`: pure parsers P2, P4, P5. 2. `PlanLimitsReader { read_snapshot(key, provider, credential, refresh) }` with an injected clock and HTTP function. Share a running call with `tokio::sync` (a map of `Arc<OnceCell>` or a broadcast), never by holding a lock over the call. 3. `plan_limit_credentials.rs`: L2, L3. 4. Handler.

## Acceptance tests
Unit tests in `plan_limits.rs` with a fake provider, one for each title in `plan-limits.test.ts:34-235`. `bins/api/tests/pg_plan_limits_acceptance.rs`:
1. Two sign-ins and one API key → two plans in creation order (L2, L3, L11).
2. Five requests at once → one provider call per sign-in (L7).
3. Good read, provider fails after 61 s → `stale`; after 30 minutes → left out, and with `includeUnavailable` an entry with `windows: []` (L9–L11).
4. `refresh` within 15 s → no second call; with another `credentialId` the first sign-in is not read again (L6).
5. Expired token → one refresh is started, the answer does not wait for it (L4).
6. Another member and the owner of the space do not see the sign-in. 7. Signed out. 8. The allow list without `anthropic` → no Claude plan, no call (L2).
9. A reconnect writes a new secret id → the old reading is not shown (L5). 10. Restart → empty cache, one new call.
Invariants with concurrency and repeats (numbers = the tests above): no money. Parallel requests cause one provider call and at most one refresh for a sign-in (2, 5).

## Traps
- The access token and the account id never appear in a log, an error or a test name.
- The cache is per process on purpose. Do not write readings to the database.
- `status: "ok"` is always sent by TS; keep the field.

## Open points
- The stored sign-in parser and `refresh` belong to the models plan. If that package is not merged, stop: do not write a second parser.
- Provider id of the ChatGPT sign-in: take the constant the models package uses (`CHATGPT_OAUTH_PROVIDER` in TS), do not invent it.
