# BIL-4 · What a member used: list, summary, breakdown, and the bot's own usage tool

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area; BIL-2 (`billing/system.rs`); TOOL-1 for the tool only |
| Grade | **B** one large statement across a member's spaces |
| Size | 3 procedures · 1 tool body · about 1,000 new lines |
| Files you may create or edit | new `crates/db/src/billing/usage_reads.rs`, `crates/db/src/billing/usage_breakdown.sql`, `crates/db/src/billing/routine_run_health.rs`; `crates/db/src/billing/mod.rs` (module lines); new `bins/api/src/rpc_usage_pg.rs`; new `bins/worker/src/run_tools/read_usage.rs`; new `bins/api/tests/pg_usage_acceptance.rs`, `bins/worker/tests/pg_read_usage.rs` |
| Shared lines | `bins/api/src/lib.rs`: `mod rpc_usage_pg;` · `app.rs`: on the PostgreSQL branch merge `rpc_usage_pg::router_pg(pool)` before the billing router · `pg_procedures.rs`: `usage/list`, `usage/summary`, `usage/breakdown` · `bins/worker/src/run_tools/mod.rs`: one line `read_usage::register(…)` |

## Scope
`usage/list`, `usage/summary`, `usage/breakdown`, and the function behind the bot tool `read_usage`.

Not here: `usage/limits` (BIL-5), writing usage (BIL-3), `billing/computerUsage` (BIL-10), the general registration and gating of tools (runs and tools plan).

## Today in Rust
- In memory: `bins/api/src/rpc_billing2.rs` `complete_sums` (:2977) and `breakdown_sums` (:3041) compute the same null rules over a vector. They are private and typed on `UsageRow`; use them as a reference, do not move them.
- Types exist in `crates/contracts/src/billing.rs`: `UsageRecord`, `UsageSummary`, `UsageBreakdownInput`, `UsageBreakdown` and their parts.
- `rakazo_core` has `valid_timezone_or_utc` (shape check only). `jiff` is available in the db crate.

## Tables
Read: `usage_records` (columns in BIL-3), `space_members` (`userId`, `spaceId`), `user.timezone`, `bots` (`id`, `name`, `spaceId`), `bot_deletions` (`id` = bot id, `name`), `runs` (`id`, `spaceId`, `userId`, `botId`, `routineId`, `delegatedFromRunId`, `status`, `createdAt`, `startedAt`, `completedAt`), `routines` (`id`, `name`, `spaceId`, `userId`, `botId`).

## Behaviour
TS: `C` = `apps/api/src/routes/content.ts`, `B` = `packages/db/src/billing/usage-breakdown.ts`, `T` = `packages/adapters/src/billing/read-usage.ts`, `H` = `packages/db/src/runs/routine-run-health.ts`. Media kinds are `image` and `video`.

| Id | Rule | TS file:line |
|---|---|---|
| U1 | `list`: the caller's own rows in the current space with `fundingSource = 'customer'`, newest first, at most 100. Every field of the contract is present; unknown numbers are `null`. | `C:137-171` |
| U2 | `summary`: the same rows without a limit. `runs` = number of different values of `parentRunId`, else `runId`, without NULL. | `C:188-232` |
| U3 | A sum (input, output, total tokens, cost) is `null` unless every row has the figure. Media rows are excused for the three token fields; for the cost only media rows without a cost are excused. All rows counted but none has a value (media only) → `null`. No rows at all → 0. | `C:233-251` |
| U4 | `models`: one entry per provider and model with the same rules for its own group, sorted by total tokens descending (null as 0), then by calls descending. | `C:252-265` |
| B1 | `breakdown` input: `spaceId?`, `botId?` (null = every bot), `provider?`, `model?` (both at least 1 character), `range` `today`, `7d`, `30d` (default) or `all`. | `packages/contracts/src/billing/usage.ts:52-60` |
| B2 | Rows: own `customer` rows in all spaces the caller is a member of now, or only in `spaceId`. A space the caller is not a member of gives the empty answer, not an error. | `B:84-104` |
| B3 | Time zone: the user's, an unknown one counts as UTC. Days are local days; the window is today and the 0, 6 or 29 days before it. `all` starts at the local day of the first matching row (filters applied), else today. | `B:58-67`, `B:115-141` |
| B4 | Day borders are computed in Rust as instants and passed as an array; the database gets no time zone name. Rows later than "now" of the request are left out. | `B:141-146`, `B:165-185` |
| B5 | `totals`: no calls → exactly `{runs:0, modelCalls:0, inputTokens:0, outputTokens:0, totalTokens:0, costUsd:0}` without the two optional fields. Otherwise runs, calls, the sums with the null rule, `tokensPartial` (true when some rows lack a total but at least one has it; then the sum of the known ones is shown) and `unpricedCalls` (rows without a cost, media included). | `B:235-256` |
| B6 | Null rule here: a sum is shown when every row has the figure or is media, else `null`. A complete group without any value is `null` in `models`, `bots`, `routines` and 0 in `overTime`. | `B:46-56`, `B:258` |
| B7 | `cachedTokens` of a model: a zero counts as measured only when the row's total is known; a value above 0 always; media is excused. | `B:178-181` |
| B8 | `overTimeUnit` = `month` when the range is `all` and the window is longer than 60 days, else `day`. `overTime` has one point per day or per month (`YYYY-MM-01`) in order, with zeros for quiet days; a null in one day makes that month null. No rows → empty list. | `B:259-286` |
| B9 | `modelOptions` and `bots` ignore the `provider`, `model` and `botId` filters; `totals`, `models`, `routines`, `overTime` obey them. `bots` leaves out rows without a bot; name from `bots`, else `bot_deletions`, else null; `deleted` when the bot row is gone. Order: total tokens descending (null as 0), calls descending. | `B:185-188`, `B:210-225` |
| B10 | `routines`: each run is assigned to the routine that started it, or that started the run it was delegated from, following at most 16 steps of the caller's own runs in the visible spaces. Everything else is one entry with `id`, `name`, `botName` null, always last. Order: total tokens, calls, id. | `B:189-198`, `B:226-231` |
| T1 | Tool `read_usage`, arguments `days` 1–30 (default 7) and `bot_id` (1–128 characters, optional). Wrong arguments → `{error: "Pass days from 1 to 30 and an optional bot_id."}`. | `read-usage.tool-definition.ts:6-13` |
| T2 | Refusal `Usage is available only in a conversation with the owner.` unless the run was started by the owner, is not from a messaging channel, is in the member's own chat, and no outside message was received. | `T:31-38` |
| T3 | Own chat: no group; the thread's member is the run's user, or the thread has no member and the bot belongs to the user. A routine run also needs a routine written by that user. | `T:46-71` |
| T4 | Another `bot_id` is resolved as for the fleet tools; its error text is returned. | `T:77-83` |
| T5 | Reads the breakdown for the run's space, the bot and `days`, and the routine health since the same local midnight, at most 20 routines. | `T:84-97` |
| T6 | Answer fields, order and rounding exactly as in TS: `days`, `bot_id`, `totals`, `daily`, `top_models_by_calls`, `top_models_by_cost`, `top_bots_by_cost` (5 each; by cost: known costs descending, unknown last), `routines` (at most 20), `routines_complete`. A routine without recorded calls has `cost_usd` 0. | `T:108-201` |
| T7 | Routine health: own routines of the space, runs since the start (by `startedAt`, else `createdAt`); failures = failed and cancelled; slowest = completed or failed only, in milliseconds; order failures, runs descending, id; `complete` is false when there were more than the limit. | `H:18-51` |

## Access
All three procedures need a signed-in member of the current space. `list` and `summary` show only the caller's own rows, also to an owner. `breakdown` never shows another person's rows. The breakdown reads across spaces and therefore uses the system context; user id and the member's spaces are conditions inside the statement.

## Transactions and order
Read only. The whole breakdown is one statement and so one snapshot; the membership and first-day reads before it are separate, as in TS.

## Build steps
1. `usage_reads.rs`: `list(&Tenant…)`, `summary(…)`. Check U1–U4.
2. `usage_breakdown.sql`: the TS statement with bind parameters. Optional filters as `($n::text IS NULL OR u.provider = $n)`. `breakdown(pool, user, input, window_days)` and `usage_window_start`.
3. `routine_run_health.rs`. 4. `rpc_usage_pg.rs`. 5. `read_usage.rs` with `pub async fn read_usage(pool, run: &ToolRun, args: serde_json::Value) -> serde_json::Value`.

## Acceptance tests
`bins/api/tests/pg_usage_acceptance.rs`:
1. 101 rows → 100, newest first; another member's, another space's and operator rows are absent (U1).
2. Summary with one row without total → `totalTokens` null, `costUsd` known; plus an image without cost → cost still known; only images → tokens null, cost null or the sum; no rows → zeros (U3). Check that the answer contains the key with `null`.
3. Runs: parent and child count once (U2).
4. Breakdown over two spaces, then with one `spaceId`, then with a space of which the caller is a former member → empty (B2).
5. Time zone Pacific/Auckland: a row at 11:30 UTC falls on the next local day; a day with a clock change has the right borders (B3, B4).
6. `all` over 61 days → months, over 60 days → days (B8). Quiet days are zeros.
7. Filters leave `bots` and `modelOptions` complete (B9). A deleted bot keeps its name.
8. Routine chain: a run delegated twice from a routine run counts for the routine; a deleted routine falls into the null entry, which is last (B10).
9. Partial total: `tokensPartial` true with the known sum (B5). 10. Signed out → 401 shape of the example area. 11. Restart: same answer.
`bins/worker/tests/pg_read_usage.rs`: 12. each refusal of T2 and T3. 13. `days` 0 and 31 → T1. 14. A full answer compared field by field with a fixture made from TS `read-usage.postgres` test data (T6). 15. 21 routines → 20 and `routines_complete: false` (T7).
Invariants with concurrency and repeats (numbers = the tests above): none for money, the package only reads. Every sum comes from one statement, so a row written meanwhile is in all parts of an answer or in none.

## Traps
- `UsageTotals` and `UsageSummaryModel` in the Rust contracts leave out `totalTokens` and `costUsd` when they are `None`. TS sends `null`, and the web needs the key in `models`. Build the answer so that the key is there; do not change the contract types in this package, report it.
- `SUM` of INTEGER is BIGINT, of DOUBLE is DOUBLE; TS casts to double precision. JSON numbers without a fraction must come out as `12`, not `12.0`.
- The three fields `tokensPartial`, `unpricedCalls` and the zero object follow B5 exactly; a present `tokensPartial: false` is right when there are calls.
- `valid_timezone_or_utc` accepts names that do not exist. Resolve with `jiff`; on failure use UTC.

## Open points
- `read_usage` registers with `access: ReadOnly`, `order: Parallel`, no `prepare`, no `recover`; reads go through `ctx.begin_read()`'s membership check first. If TOOL-1 is not in main, test the function directly and leave the shared line out.
