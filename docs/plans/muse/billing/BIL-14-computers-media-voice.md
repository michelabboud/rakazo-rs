# BIL-14 · Limits on computers, generated media and hosted voice

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-3 (`media_charge.rs`), BIL-10 (`allowance.rs`, `media_balance.rs`, `computer_sizes.rs`), T2 (`rpc_computer2/pg_lifecycle.rs`, `pg_usage.rs`) |
| Grade | **C** money and concurrency. Tests 1–17 exist before the run |
| Size | 0 procedures · about 850 new lines |
| Files you may create or edit | new `crates/db/src/billing/{computer_start,media_price,speech_cost}.rs`; `crates/db/src/billing/mod.rs` (module lines); new `crates/db/tests/pg_paid_work_limits.rs`; `bins/api/src/rpc_computer2/pg_lifecycle.rs` (only: the checks W2–W5 and the size in the start call); new `bins/api/tests/pg_computer_allowance.rs` |
| Shared lines | `crates/contracts/src/runs.rs` (or the file that holds run errors): `COMPUTER_ALLOWANCE_USED_ERROR` if it is missing |

## Scope
Three gates that other areas call before they spend the deployment's money: starting a computer, generating an image or a video, speaking or listening with the deployment's voice provider. The computer gate is connected here to boot and reset. The other two are repository functions with a fixed contract.

Not here: model calls (BIL-13); the numbers behind the limits and what the billing page shows (BIL-10); the media tools and their jobs (tools area calls M1–M5); speech procedures and calls (MTG-11, MTG-13, MTG-14 call V1–V5); the idle loop that puts a computer to sleep, which Rust does not have (it calls W6 when it is built).

## Today in Rust
- `crates/adapters/src/computers.rs:535` `bills_while_running(kind)`; `computer_providers.rs` `descriptor(kind)` with `runs_on_user_machine` and `sized_usage`. Nothing reads them before a start.
- T2 `pg_lifecycle.rs`: `claim_lifecycle` writes the claim, `run_lifecycle` starts the machine outside the transaction, `settle_lifecycle` stores the result; `pg_usage.rs`: `start_usage`, `end_usage`.

## Tables
`computers` (`size`, `runningSize`, `runningSizeSince`, `runningSince`, `kind`, `spaceId`, `userId`), `computer_runs`, `spaces` (`computerSize`, `organizationId`), `user` (`computerSize`), `media_charges` (BIL-3), `external_effects` (held images and videos), `speech_costs` (`userId`, `spaceId`, `organizationId` nullable, `callId`, `provider`, `operation`, `model`, `unit`, `units`, `billableUnits` JSONB, `observedModel`, `observedUnit`, `reservedMicros`, `accountedMicros`, `costMicros` BIGINT, `microsPerUnit` DOUBLE, `pricingSource`, `pricingVersion`, `providerRequestId`, `state` default `pending`, `confirmationSource`, `confirmationReference` unique, timestamps).

## Behaviour
TS: `S` = `packages/db/src/billing/sandbox-allowance.ts`, `X` = `packages/adapters/src/computers/sandbox/sandbox-allowance.ts`, `L` = `packages/adapters/src/computers/computer-lifecycle.ts`, `I` = `packages/adapters/src/computers/computer-idle.ts`, `G` = `packages/adapters/src/media/media-usage.ts`, `Q` = `packages/adapters/src/media/media-queued.ts`, `C` = `packages/db/src/speech/costs.ts`, `N` = `packages/adapters/src/runs/lifecycle/run-fail.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| W1 | `plan_computer_start(computer)` → size and trial. Size: the computer's own when not `standard`, else the space's, else its owner's, else `standard`; then limited to what the plan allows (BIL-10). Trial = subscription status `trialing`. Missing computer → `standard`, false. | `S:370-410` |
| W2 | `allowance_used_up(space, kind, own_connection)`: hour price of the kind is 0, or the member's own provider account pays → false. Space gone → false. No plan limit → false. Else used ≥ limit (BIL-10). | `X:61-73` |
| W3 | Checked before a machine is created or started, after the size is planned. A computer that already runs and answers keeps running; the check is not made for it. Used up → error code `SANDBOX_ALLOWANCE_USED`, text `No computer hours left.` | `L:294, :299-361` |
| W4 | The kind in W2 is the kind the start will use, not the kind stored on the row. | `L:351-361` |
| W5 | The start was allowed because of an own connection, and the started machine does not use it → check again with `own_connection = false`; used up → same error, and the machine just started is removed by the release path. | `L:598-608` |
| W6 | `computer_must_sleep(computer)` = W2 for the idle loop: true means that no run, background work, coding agent, takeover or control keeps it up. | `I:530-556` |
| W7 | Start of a stretch of running time: store the size the machine reports, else `standard` when the kind is billed by size, else NULL, with the same time as `runningSince`. A reconnect without a new start changes neither size nor time. | `L:656-664` |
| W8 | The API answers with `FORBIDDEN` and the text of W3. A run that needs the computer fails with the same text: no retry of the job, a warning in the log and not an error, and a routine backs off (the run packages read the code). | `apps/api/src/rpc-errors.ts:143-147`; `N:110-124, :196-204, :250-283` |
| M1 | `price_media(space, kind, prices, input_images, held_by)`: image = image price × (1 + pictures sent in); video = video price. 0 or less → nothing to charge. | `G:43-56` |
| M2 | Space gone → `Media generation is unavailable.` No balance plan (billing off) → nothing to charge. Trial → `Image and video generation is unavailable during a trial. It starts with the paid plan.` Limit 0 → `Image and video generation needs a paid plan. The owner can subscribe in Billing.` Less left than the price → `Not enough media balance left this month for this image.` (or `video`). | `G:57-69`; `packages/adapters/src/media/media-usage.prompt.ts` |
| M3 | Used = charged since the period began + work not finished: each video still running at its price, each image held for at most 10 minutes. Rules for both in BIL-10 `media_balance.rs`. | `G:23-35`; `Q:7, :19-73` |
| M4 | Two checks for an image: one before, one after its own hold is stored, with that hold left out and compared with 0. Two images started together cannot both pass when only one fits. | `G:37-67` |
| M5 | A charge is stored when the file is attached, in that transaction, with source `media:<job id>`; a repeat charges nothing (BIL-3 M1). A connection of the member's own is never priced or charged. | `packages/adapters/src/media/media-video-poll.ts:116`; `G:71-84` |
| M6 | A medium whose single price is above one month's balance is not offered while billing is on. | `G:86-123` |
| V1 | `speech_remaining(org, limit)`: limit minus the sum of `accountedMicros` of the period, never below 0. | `C:23-45` |
| V2 | `admit_speech(org, model, unit, max_request_micros, limit)`: one transaction; advisory lock `hashtextextended('speech:' || org, 0)`; not enough left → `TOO_MANY_REQUESTS`, `Speech allowance unavailable.`; else a row with reserved = accounted = the maximum, state pending. Returns its id. | `C:48-84` |
| V3 | `settle_speech(id, usage)`: lock the row; only a pending one. Model and unit match and the unit is not tokens → accounted = the price rounded up, state `estimated`. Otherwise the maximum stays, state `unresolved`. | `C:87-141` |
| V4 | `confirm_speech(id, micros, evidence)`: the same evidence again changes nothing; other evidence → `Speech cost already confirmed with different evidence`. | `C:144-185` |
| V5 | Only the deployment's own voice provider is counted. Order: consent, admit, work, settle; a failed settle is logged and the maximum stays. Characters are Unicode code points. | `apps/api/src/voice/operator-cost.ts:13-67` |

## Access
All functions take ids the caller has already checked. The computer procedures keep T2's rules. Organization tables are read in the system context.

## Transactions and order
W2 is read outside the claim transaction and before the machine call. When it refuses, the claim is settled as a failed start through T2's normal path, so the computer does not stay in `booting`. V2 is one transaction under the lock. No transaction is open during a machine, media or voice call.

## Build steps
1. `computer_start.rs` (W1, W2, W6). 2. `media_price.rs` (M1, M2, M4, M6) over `media_balance.rs`. 3. `speech_cost.rs` (V). 4. The hook in `pg_lifecycle.rs`: after `claim_lifecycle`, before `boot_with_outcome`; size and trial into the start call; W7 in the settle step. Check each with its cases.

## Acceptance tests
TS: `packages/db/src/billing/sandbox-allowance.postgres.test.ts`, `packages/adapters/src/computers/sandbox/sandbox-allowance.test.ts`, the tests beside `G`, `Q`, `C`.
`pg_computer_allowance.rs`: 1. Allowance used → boot answers the W3 text; the supervisor is not called; the computer is bootable again after a grant. 2. Allowance left → started with the planned size. 3. A running computer answers boot as today although the allowance is used. 4. Reset with a used allowance → refused, the old state is usable. 5. A kind that does not bill → starts. 6. Own connection → starts; connection lost at the start → W5, the new machine is released. 7. Plan change from the larger to the standard size → the next start uses `standard`, the running stretch keeps its rate. 8. Another space's computer → T2's not-found. 9. Signed out → `UNAUTHORIZED`. 10. Restart between claim and start → T2's recovery, no second usage row.
`pg_paid_work_limits.rs`: 11. W1 table: computer, space, owner, plan limit, trial. 12. M2, each text. 13. Balance for one image, two at once with M4 → one passes. 14. `media:<job>` charged from five connections → once; after the charge the hold no longer counts, so the sum stays the same. 15. Twenty `admit_speech` at once with room for three → exactly three rows. 16. Settle twice, settle with another model, settle after confirm. 17. Two organizations do not share an allowance.
Invariants with concurrency: used + held never exceeds the limit (media, speech); one charge per job; one usage stretch per start.

## Traps
- `used ≥ limit` refuses at exactly the limit; media compares `left < price`, so an exact fit passes.
- W3 must not be evaluated inside `claim_lifecycle`'s transaction: the allowance sum reads many rows while the computer row is locked.
- T2 reaps a failed start only through `release_lost_claim`; do not add a second removal.
- M4's second check runs with 0, not with the price: its own hold is already left out.

## Open points
- Rust has no provider that reports "own connection" for a start. Pass `false` until the computer provider area supplies it, and report that W5 is then only tested with a fake.
- If T2 is not merged when this starts, build steps 1–3 and stop before step 4.
