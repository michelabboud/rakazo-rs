# BIL-17 · A bot asks to buy something: the request, the wait, the wake-up, the card

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-15, BIL-16, MOD-3, TOOL-1, TOOL-2 (run history), TOOL-8 (wake a run); BIL-13 (`billing/sweep.rs` pattern) |
| Grade | **C** money and single-use cards. Tests 1–24 exist before the run |
| Size | 2 tools · 1 job · 1 sweep · about 1,250 new lines |
| Files you may create or edit | new `crates/db/src/purchases/{mod,rows,service,settle,fill,redactions}.rs`; new `bins/worker/src/run_tools/purchases.rs`; new `bins/worker/src/jobs/purchase_poll.rs`; new `crates/db/tests/pg_purchases.rs`, `bins/worker/tests/pg_purchase_tools.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod purchases;` · `bins/worker/src/run_tools/mod.rs`: `purchases::register(…)` · worker job registration: `purchase.poll` · `bins/worker/src/main.rs`: one line that spawns the sweep J9 |

## Scope
Tools `request_purchase` and `purchase_status`; job `purchase.poll`; the sweep that finds lost polls; the values for `browser_act` `fill_card` and `fill_pay_token`; hiding used cards and tokens in later runs.

Not here: the wallet itself (BIL-16), the limit (BIL-15), `paid_request` and the click that pays (BIL-18), typing into a page (the page browser package calls F1–F6).

## Today in Rust
Nothing writes `purchases`. Inputs exist in `crates/contracts/src/billing.rs:390-420`; check every rule of B1 against them and report a difference instead of weakening it. `rakazo_core::approvals` already lets both tools run without a card: the wallet's owner approves in the wallet.

## Tables
`purchases`: `id`, `operationKey` unique, `spaceId`, `userId`, `botId`, `threadId`, `threadGeneration`, `provider`, `remoteId`, `merchantName`, `merchantUrl`, `amount` INTEGER, `currency`, `status`, `approvalUrl`, `nextPollAt`, `wokenStatus`, `credentialType` (`card`, `pay_token`, `http_payment`), `merchantAccountId`, `paymentChallenge`, `requestCiphertext`, `cardCiphertext`, `tokenCiphertext`, timestamps. Also `payments` (BIL-15), `threads` (`historyCompactionGeneration`), `tasks`, `runs`.

## Behaviour
TS: `V` = `packages/adapters/src/payments/purchase-service.ts`, `J` = `packages/adapters/src/payments/purchase-poll.ts`, `Z` = `packages/contracts/src/billing/payments.ts`, `D` = `packages/adapters/src/tools/builtin-services.tool-definition.ts`. `pending` means status `pending_approval` or `needs_action`.

| Id | Rule | TS file:line |
|---|---|---|
| B1 | Input of `request_purchase`, unknown fields refused: `merchantName` 1–200; `merchantUrl` HTTPS, at most 2,048, no user name or password; `merchantAccountId` optional `^[A-Za-z0-9_]{1,128}$`; `amount` whole 1–100,000,000; `currency` three letters, stored lower case; `reason` 100–1,000. Texts are trimmed. Errors go to the model as `{"error": "<path>: <message>; …"}`. | `Z:18-52`; `V:197-203` |
| B2 | Tool names, descriptions and schemas: copy from the cited lines. Both are offered only when the run's user has a connected wallet of the configured provider. `purchase_status` is read only. | `D:132-171`; `packages/adapters/src/runs/tools/run-tool-selection.ts:112, :331` |
| B3 | No provider → `No wallet is available.` With `merchantAccountId` the kind is `pay_token`, else `card`; a kind the wallet cannot do → `The user's wallet can't pay with a pay token. Use the card instead.` | `V:49, :212-228` |
| C1 | The operation key is the effect key of the call. A purchase with it → answer that purchase, no provider call, no count. It must have the same space and user, else an internal error. | `V:250-253, :340-344` |
| C2 | Count the amount with `record_payment` (BIL-15), `site` = host of `merchantUrl`. Refused → its text as `{"error"}`; the wallet is not asked. | `V:254-266` |
| C3 | Ask the wallet through `with_wallet_credential`, idempotency key = operation key, limit 150 s. | `V:267-287`; `packages/adapters/src/secrets/secret-cleanup.ts:47-53` |
| C4 | `Rejected` or `Disconnected` → release the count. Any other failure keeps it, because the purchase may exist. `Disconnected` → `The user's wallet is not connected. Ask them to connect it in Settings, then try again.`; `Rejected` → its message; others are errors of the tool. | `V:288-294, :114-118` |
| C5 | After the answer: BIL-15 C6 with the status. Then one transaction: insert, or keep the row that exists for the key. `threadGeneration` = the chat's generation now; `wokenStatus` = the status answered; `nextPollAt` = now + 5 s when pending, else NULL. | `V:295-334` |
| C6 | After the commit a pending purchase gets its job (J1). A queue failure is only logged. | `V:336, :390-398` |
| V1 | Answer of both tools: `id`, `status`, `merchantName`, `merchantUrl`, `amount`, `currency`, `approvalUrl` only while pending, `card` only when approved and known: `brand`, `last4`, `expMonth`, `expYear`, `billingAddress`. Never the number or the security code. `next`: the text for the status or, when approved, for the kind; copy from the lines. Approved card without details → `Call purchase_status for the card details.` | `V:55-106` |
| S1 | `purchase_status` input `{id}` 1–100, else `A purchase id is required.` Found only for the same space, user and bot, else `Unknown purchase.` | `V:171-174, :187-195` |
| S2 | Pending or approved → read the wallet (errors as C4 without releasing); other statuses answer from the row. | `V:175-183` |
| S3 | A new status is written only from an allowed earlier one: `needs_action` from `pending_approval`, `approved`; `approved` from `pending_approval`, `needs_action`; `completed`, `expired`, `canceled`, `failed` from all three; `denied` from `pending_approval`, `needs_action`. `wokenStatus` = the new status, `nextPollAt` = kept or now when pending, else NULL. Not written → answer the row as it is. Written → BIL-15 C6 and, when pending, the job. | `V:346-387` |
| J1 | Job `purchase.poll`, payload `{purchaseId}`, replace key `purchase.poll:<id>`, due at `nextPollAt`. | `packages/adapter-kit/src/background-jobs.ts:910-917` |
| J2 | The job runs for the purchase's space and user. The space is paused → the job is put back for 10 minutes and the attempt does not count. | `packages/adapters/src/runs/wakeups/background-job-handlers.ts:74-97, :175-191, :484` |
| J3 | Nothing to do: no provider, another provider, no row, `nextPollAt` NULL. Not pending any more → settle with the stored status. Older than 35 minutes → settle as `expired` without asking. | `J:31-45` |
| J4 | Ask the wallet, 30 s. `Rejected` → settle `failed`. Other failures, also `Disconnected` → due again in 30 s where `updatedAt` is unchanged, and the job. | `J:46-74` |
| J5 | Settle, one transaction. Lock the chat row where space, user and generation still match. `attached` = that row, the membership and the bot (not archived, same owner) all exist. | `J:81-113` |
| J6 | Update the purchase where `updatedAt` is unchanged: status, `approvalUrl` when given, `nextPollAt` = now + 5 s while pending else NULL. Not updated → stop, nothing else is written. Then BIL-15 C6 in the same transaction. | `J:114-131` |
| J7 | Wake when attached, the status is `approved`, `denied`, `expired`, `needs_action`, `canceled` or `failed`, and it is not `wokenStatus`; then `wokenStatus` = status. Run and task: status `queued`, trigger `purchase`, prompt `Purchase <id> is <status>. Use purchase_status to continue.`, `clientNonce` `purchase-wake:<id>:<status>`. A run with that nonce in the space exists → no second one. | `J:20-28, :119, :132-163`; `packages/adapters/src/runs/wakeups/wakes.prompt.ts:5-7` |
| J8 | After the commit: wake the run, then the next job. Not attached: no wake, but polling goes on until the purchase ends, so the count is released. | `J:115-118, :165-168` |
| J9 | Sweep: every 30 s under the lease of the worker's sweeps: up to 100 purchases of the configured provider with `nextPollAt <= now`, oldest first → J1 without a due time. | `J:170-182` |
| F1 | `card_fill(run, purchase, field)`: no provider → B3 text; S1's `Unknown purchase.`; not approved → `The purchase is not approved. Check purchase_status.`; another kind → `This purchase pays without a card. Check purchase_status.` | `V:415-429` |
| F2 | `expiry` → `MM/YY`; `postal_code` → trimmed, empty → `This card has no billing postal code.` Both from a fresh read that must be approved; nothing to hide. | `V:430-446` |
| F3 | `number`, `cvc` → revealed for this call only; no code → `This card has no security code.` The number is sealed once on the purchase (F5). Returns value, origin of `merchantUrl`, texts to hide. | `V:447-460` |
| F4 | `pay_token_fill`: other kind → `This purchase has no pay token. Check purchase_status.`; approved only; sealed once as a JSON list. Returns token, origin, `merchantAccountId`, texts to hide. | `V:466-498` |
| F5 | Seal once: only when the column is NULL. Record ids `purchase-card:<id>`, `purchase-token:<id>`. The value that lost a race is cleaned up with MOD-3. | `V:500-529` |
| F6 | `load_redactions(space, user, bot)`: cards and tokens of purchases created in the last 7 days, opened with their record ids; a value that cannot be opened is skipped with a warning. Forms of a card number: as given, digits only, groups of four with spaces and with hyphens, and 4-6-4/4-6-5 with both. They are added to the run's secrets before the first model request. | `V:531-575`; `packages/adapters/src/secrets/vault/vault-redaction.ts:77-84` |

## Registration (contract of TOOL-1)
| Tool | access | prepare | recover |
|---|---|---|---|
| `request_purchase` | Effect | B1, B3 only; **no** card, `mandatory` false: the person approves in the wallet itself (`packages/core/src/runs/action-approval.ts:45-46`) | none; the operation key C1 is `ToolCall.effect_key` |
| `purchase_status` | ReadOnly | none | none |

`offer` = B2. Card numbers and tokens go into `ctx.secrets` before any use.

## Access
A purchase belongs to space, user and bot together; another bot of the same person gets `Unknown purchase.` Ids from the model are used only with all three. A former member's purchase is polled to its end and wakes nobody.

## Transactions and order
Count → wallet → release if known unpaid → row → job. No transaction is open while the wallet is asked. Locks in settle: chat → purchase → payment → task and run. The count is inside BIL-15's own transaction, before the wallet is asked, so two waiting requests cannot both fit.

## Build steps
1. `rows.rs` (C5, S3, J6). 2. `service.rs` (B, C, V, S). 3. `settle.rs` with job and sweep (J). 4. `fill.rs`, `redactions.rs` (F). 5. Tools and registration. Use the offline wallet of BIL-16 throughout.

## Acceptance tests
TS cases: `packages/adapters/src/payments/purchase-service.test.ts:87-480`, `purchase-poll.test.ts`.
`pg_purchases.rs`: 1. Request → row, one count, one job, answer without card. 2. The same effect key from eight connections → one row, one count, one purchase at the wallet. 3. Limit 100: two requests of 60 at once → the wallet is asked once. 4. Wallet refuses → count released, no row. 5. Wallet times out → count stays; the repeat with the same key returns the purchase the wallet made. 6. Crash after the wallet answered, before the row → the repeat stores it once. 7. Approved by the poll → one task, one run, one wake. 8. Poll and `purchase_status` at once → one of them writes, at most one wake. 9. The same poll job delivered five times → one run. 10. `approved` → `needs_action` → `approved` → one run per status. 11. An old `pending` read after `approved` changes nothing. 12. Denied → count released once; approved keeps counting. 13. Chat cleared, bot archived, member removed → no run, polling goes on, expiry releases. 14. 35 minutes → `expired` without a wallet call. 15. Wallet disconnected → retry in 30 s; connected again → settles. 16. Job lost → the sweep repairs it. 17. Paused space → held, no wallet call. 18. Another bot, another member, another space → `Unknown purchase.` 19. F1–F4 with each text. 20. Two fills at once → one sealed value, the other cleaned up. 21. A card used eight days ago is not loaded; an unreadable one does not stop the run.
`pg_purchase_tools.rs`: 22. Without a connected wallet the tools are not offered. 23. Neither result, message, effect row nor log contains the number, the code or a token. 24. B1 errors.
Invariants: one purchase and one count per operation key; one wake per purchase and status; a released payment is never counted again by a late poll.

## Traps
- The generation is compared with the value of the moment of the request, not read again.
- C5's `ON CONFLICT DO NOTHING` returns no row: read the existing one.
- `updatedAt` is written by hand in every update and compared at milliseconds.
- A purchase whose space was deleted has no row; a job for it ends quietly.

## Open points
- The page browser's `browser_act` is planned in the tools area; until then F1–F5 have no caller.
