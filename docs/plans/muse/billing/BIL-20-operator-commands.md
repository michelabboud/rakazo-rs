# BIL-20 · Commands for the operator: caps, allowances, grants, cancellation, refund

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-3 (creates `rakazo_admin`), BIL-3 (cap), BIL-7, BIL-8, BIL-9, BIL-10 (allowance), BIL-11 (cancel), BIL-12 (grants), ORG-1 (organization change signal; `audit_events` for an organization without a space). Only for part 5: ACC-9 (`ProductEvents`) and ACC-22 (lifecycle e-mails) |
| Grade | **C** gives money back and ends plans. Tests 1–22 exist before the run |
| Size | 7 commands on `rakazo_admin` · about 950 new lines |
| Files you may create or edit | new `bins/api/src/admin/{caps,access,cancel,refund,backfill}.rs`; edit `bins/api/src/admin/{mod,args}.rs` (add 7 commands); new `crates/adapters/src/billing/stripe_invoice_refund.rs`; new `crates/db/src/billing/invoice_credits.rs`; new `bins/api/tests/pg_admin_billing.rs` |
| Shared lines | `crates/adapters/src/billing/mod.rs` and `crates/db/src/billing/mod.rs`: one module line each |

## Scope
Adds 7 billing commands to `rakazo_admin` (created by OPS-3): `credit-cap`, `computer-allowance`, `access grant`, `billing cancel`, `billing refund`, `billing analytics-backfill`, `billing model-credit-requeue`.

Not here: creating the `rakazo_admin` program itself (OPS-3), or the other commands added by ACC-25, ORG-20, and OPS-4..8.

## Today in Rust
- `rakazo_admin` and `bins/api/src/admin/{mod,args,account}.rs` come from OPS-3 (`P1`–`P8` there handle usage, `--json`, error formatting, account lookup, and signal shutdown).
- `bins/cli` is the client for users. It talks to the public API and must not get database access.

## Tables
Read: `"user"`, `member`, `organization`, `billing_accounts`, `model_credit_accounts`, `model_credit_entries`, `model_credit_lots`, `model_connections`. Written through other packages: caps (BIL-3), grants (BIL-12), billing rows (BIL-9). Written here: `computer_allowance_grants` (`organizationId`, `amountCents`), `billing_audit_events`, `audit_events`.

## Behaviour
TS folder `apps/api/src/cli/`: `A` = `admin.ts`, `C` = `admin/commands.ts`, `T` = `admin/account-target.ts`, `M` = `model-credit-cap.ts`, `L` = `computer-allowance.ts`, `G` = `admin/access-grant.ts`, `B` = `admin/billing-commands.ts`, `Y` = `admin/billing-analytics-backfill.ts`, `Q` = `admin/model-credit-requeue.ts`. `R` = `packages/adapters/src/providers/billing/stripe/stripe-invoice-refund.ts`.

**Program**

| Id | Rule | TS file:line |
|---|---|---|
| P1 | `rakazo_admin <command words> <arguments> [--flags]`. The first words choose the command. Unknown command, unknown flag, wrong number or form of arguments → usage text with every command on stderr, exit 2, **before** settings are read or the database is opened. | `C:53-87`, `A:22-26` |
| P2 | `--json` everywhere: stdout is one line of JSON; without it the text. Both end with one newline. | `C:89-91` |
| P3 | A refusal named in this file, or one that a billing function returns for the user → its text on stderr, no more, exit 1. Any other error → its chain on stderr, exit 1; no key, no connection string. | `A:61-64` |
| P4 | An account is named by e-mail, compared without case. Not exactly one → `No single account has that email`. An organization is named by id, form `^[A-Za-z0-9_-]{1,128}$`. | `T:9-30`, `B:12` |

**Caps and computers**

| Id | Rule | TS file:line |
|---|---|---|
| K1 | `credit-cap set <email> <total-usd>`, `credit-cap clear <email>`, `credit-cap status <email>`. Amount `^(0\|[1-9][0-9]{0,4})(\.[0-9]{1,6})?$`, at most 10,000 dollars, converted to millionths by text, never through a float. First the exact lower-case e-mail, then P4. | `M:6-37` |
| K2 | `set` and `clear` use BIL-3 C2. All three print `Cap: none` or `Cap: $<6 decimals>`, `Recorded committed (including holds): $…`, `Remaining: unlimited by cap` or `Remaining: $…`, `Usage before per-user credit journaling is excluded.` JSON: `capMicros`, `committedMicros`, `remainingMicros` as text or null. | `M:38-45` |
| L1 | `computer-allowance grant <organization-id> <extra-usd>`, `computer-allowance status <organization-id>`. Amount with at most 2 decimals, 0.01 to 10,000. Unknown organization → `No organization has that id`. | `L:6-34` |
| L2 | The plan of BIL-10 is read first; none → print `Computers are not limited on this deployment.`, write nothing, exit 0. | `L:35-39` |
| L3 | Grant: in one transaction the grant row and one journal row, source `computer-allowance:<grant id>`, kind `computer_allowance_granted`, `organizationId`, `details {"amountCents", "by": "operator"}`. Then read the plan again. | `L:40-43`, `packages/db/src/billing/sandbox-allowance.ts:302-325` |
| L4 | Text: `Allowance this period: $<2 decimals> (extra granted: $…)`, `Period began: <iso>`, `Resets: <iso>` or `Resets: no scheduled reset`. | `L:44-48` |

**Access grant**

| Id | Rule | TS file:line |
|---|---|---|
| G1 | `access grant <email> <months> [tier]`: months 1–12, tier one of the own-key tiers. Create the grant with BIL-12 G3 for the account's stored e-mail, without a creator, with the tier. | `G:15-42` |
| G2 | The account owns exactly one organization → BIL-12 P1 for it now. When applied: send the organization change signal and wait for it. | `G:43-72` |
| G3 | Not applied → `<plan> grant saved. It applies the next time the account's owner opens billing.` Applied → `<plan> free until <iso>.` `<plan>` = `Own-key plan`, or `Own-key <tier name> plan`. The time comes from the free tier row, or without a tier from `byokFreeUntil`. | `G:77-84`, `G:92-94` |
| G4 | Counting: with a tier, when the active free tier (BIL-8 `active_free_tier`) is this one; without, when the mode is `byok` and no subscription takes precedence (`has_billing_access` or `needs_billing_portal`). Not counting adds: without tier ` It counts only while the organization uses its own key without a subscription.`; with tier ` An existing subscription takes precedence.`, else when the mode is not `byok` ` These benefits apply when using your own API key.`, else ` A higher free tier currently applies.` | `G:73-91` |
| G5 | JSON `{grantId, organizationId, freeUntil, counting, tier?}`, the two middle ones null when not applied. | `G:95-104` |

**Cancel**

| Id | Rule | TS file:line |
|---|---|---|
| X1 | `billing cancel <email> [<organization-id>] [--confirm]`. No provider → `Billing is not configured`. Organizations with a billing row that this account owns (BIL-8 `owned_billing_accounts`); none → `This account owns no billing organizations`. | `B:14-24`, `B:40-47` |
| X2 | A given id that is not among them → `This account does not own that billing organization`. None given and several → `Choose an organization ID: <ids joined with ", ">`. | `B:56-68` |
| X3 | Without `--confirm` nothing changes: `Organization <id>. Subscription status: <status or none>. Add --confirm to end subscriptions and expire open checkouts immediately.`; JSON `{organizationId, subscriptionStatus, cancelAtPeriodEnd, confirmed: false}`. | `B:70-81` |
| X4 | With it: audit event `billing.subscriptions.cancel_requested`; BIL-11 `cancel_organization_subscriptions(org, stored customer)`; audit event `billing.subscriptions.canceled`; `Subscriptions ended and open checkouts expired.` Audit actor: type `system`, label `operator`, no space. An audit row that cannot be written is logged as an error and the command goes on. | `B:82-98` |

**Refund**

| Id | Rule | TS file:line |
|---|---|---|
| R1 | `billing refund <email> [<invoice number or id>] [--full] [--confirm]`. Invoice form as P4's id. `--confirm` without an invoice → usage, exit 2. | `B:26-38` |
| R2 | Look the invoice up for each owned billing customer (N1, preview). None given and several found → `Choose an invoice: <numbers or ids joined with ", ">`. Not exactly one → `No single paid invoice matches that number or id for this account`, or without a given one `This account has no paid invoices`. | `B:108-127` |
| N1 | Provider function `refund_invoice(customer, reference?, confirm, amount?)`. Paid invoices of the customer. With a reference: number or id equal; without: the newest with an amount above 0. None → nothing. Several, or another customer → `CONFLICT` `The invoice does not identify a single billing payment`. | `R:44-64` |
| N2 | Exactly one paid invoice payment, with a payment intent, same invoice, currency and full amount, above 0 → else `CONFLICT` `The invoice must have one payment for its full amount`. | `R:66-79` |
| N3 | Its charge: paid, captured, not disputed, same customer, amount and currency, payment method `card` → else `CONFLICT` `The invoice must match a settled, undisputed card charge`. | `R:81-99` |
| N4 | `creditPurchaseId`: only in the preview look for the checkout session of the payment intent; mode `payment` → its id, else the invoice id. | `R:101-117` |
| N5 | Something is refunded already: exactly one refund `pending` or `succeeded`, marked `metadata.rakazo_operator_refund = "1"` or for the whole charge, equal to the refunded total, and equal to `amount` if one is given → that refund is the result, nothing is sent. Else `CONFLICT` `This charge has a previous refund. Review it in billing.` | `R:118-139` |
| N6 | Amount = given, else the charge; not 1…charge → `BAD_REQUEST` `The refund must be more than zero and at most the charge`. Preview → state `refundable`. | `R:140-146` |
| N7 | `POST /v1/refunds` with charge, amount, reason `requested_by_customer`, the mark. The idempotency key is new for every confirmation and the same for retries of one request (BIL-6). Other amount in the answer → `CONFLICT` `The refund amount needs review in billing`; status other than `succeeded` or `pending` → `CONFLICT` `The refund needs review in billing`. | `R:147-167` |
| R3 | Credits of the invoice: no credit account → none. Balance from BIL-2 `unexpired_credit_account`. Purchase entry = journal source `purchase:<creditPurchaseId>` of the same organization. `bought` = its amount or 0; lot with the same id: `used`, `expired` (past its time: amount − used). Spending since the purchase entry (without one: since the invoice date) of entries with a `callId`, summed by model, positive only, largest first, model null = `unknown`. `known` = no purchase, or a lot, or amount 0. | `B:265-313` |
| R4 | Plan, whole numbers only. Not `--full` and not `known` → `This purchase's credit use is not recorded yet. Add --full to refund the whole charge.` `boughtCents = bought / 10000` down; `usedCents = min(used, bought) / 10000` up; `kept` = 0 with `--full` or `boughtCents` 0, else `usedCents × paid / boughtCents` up. `kept >= paid` → `This invoice's credits are all used, so nothing is left to refund. Add --full to refund the whole charge.` Refund = paid − kept. | `B:322-339` |
| R5 | Balance after: `remaining = (boughtCents × kept / paid, down) × 10000`; `expiredAfter = max(0, expired − (bought − remaining))`; `balance − max(0, bought − used − expired) + max(0, remaining − used − expiredAfter)`, with `used` cut to `bought`. | `B:340-352` |
| R6 | Confirm, all under the checkout lease of the organization (BIL-8): the account still owns this organization with this customer, else `The billing account changed. Preview the refund again.`; compute R3 and R4 again, unless the preview already found a refund; audit event `billing.invoice.refund_requested` (target invoice, `refundMinor`, `keptMinor`); N with confirm and the amount (already refunded: with `--full` the whole amount, else none); no result or still `refundable` → `The refund could not be confirmed. Preview the refund again.`; audit event `billing.invoice.refund_result` (`refundId`, `status`, `amountMinor`, `currency`). | `B:136-184` |
| R7 | After the request was attempted, also when it failed: `sync(customer)` and the partner sale report (BIL-9), outside the lease, each failure only logged. | `B:185-197` |
| R8 | Output: the lines of `B:199-262` and `B:364-370`, word for word and in that order. After a refund, a failure to read credits or the subscription never hides the outcome. | `B:199-262`, `B:355-370` |

**Repeats of old data**

| Id | Rule | TS file:line |
|---|---|---|
| Y1 | `billing analytics-backfill [--dry-run]`: no sender → `Product analytics is not configured` (not for a dry run). Pages of 200 by `organizationId`; for each with an owner (BIL-8) the person property `billingCustomerId`; `flush` after each page. Text `Set` or `Would set` ` the billing customer id for <set> of <accounts> billing accounts; <n> have no owner.`; JSON `{dryRun, accounts, set, withoutOwner}`. | `Y:8-61` |
| Y2 | `billing model-credit-requeue <started-after> [<started-before>] [--dry-run]`, ISO times. Without the text of the model-credit e-mail → `This deployment has no copy for the model-credit email`. Billing rows with `subscribedAt` in [after, before), an own-key price, no monthly amount, and an organization without `model_connections`; per owner one e-mail job, due now. Text and JSON of the cited lines. | `Q:16-75` |

## Access
Whoever can start a program on the server with the API's settings. No role check, no network port. All queries run in `rakazo_db::system_tx` (`00-common.md`), because they cross spaces.

## Transactions and order
Refund: lease → checks → audit request → provider → audit result → lease released → sync. No database transaction is open during a provider call. Preview and confirm are two separate program starts; confirm trusts nothing of the preview but the invoice id the operator types.

## Build steps
1. Wire the 7 commands into OPS-3's `bins/api/src/admin/{mod,args}.rs`, reusing OPS-3's account/org parsers and `--json` formatting. 2. `caps.rs`. 3. `access.rs`, `cancel.rs`. 4. `stripe_invoice_refund.rs` against BIL-7's emulator, `invoice_credits.rs`, the plan R4/R5 as pure functions, `refund.rs`. 5. `backfill.rs`: Y1 and Y2, only when ACC-9 and ACC-22 are in main; otherwise leave the two commands out of the table and say so in the report.

## Acceptance tests
TS cases: `model-credit-cap.postgres.test.ts`, `computer-allowance.postgres.test.ts`, `admin/access-grant.postgres.test.ts`, `admin/billing-commands.test.ts`, `admin/billing-analytics-backfill.test.ts`, `admin/commands.test.ts`.
1. Each usage error → exit 2 and no database connection. 2. `--json` is one parsable line. 3. Two accounts whose e-mails differ only in case: `credit-cap` takes the exact one, `access grant` refuses. 4. Cap `0`, `0.000001`, `10000`, `10000.000001`, `01`, `1.`. 5. A hold of a running call counts as committed. 6. Allowance: grant row and one journal row; a repeat is a second grant. 7. Server without limits → L2, no row. 8. Access grant: one, none and two owned organizations. 9. Each text of G4. 10. Cancel preview sends only reads. 11. Cancel confirm twice → second one ends without an error, nothing charged.
Refund: 12. 20.00 paid, 20.00 bought, 5.00 used → refund 15.00, kept 5.00. 13. Used 5.000001 → kept one cent more. 14. The numbers of `admin/billing-commands.test.ts:30-95`: 10.00 paid → refund 9.68, kept 0.32. 15. All used; unknown use; both with `--full`. 16. The same confirm twice, one after the other → one refund at the provider, same result shown. 17. The same confirm three times at once → one refund, the others report it or the N5 conflict. 18. Answer lost after the provider refunded → the next confirm reports that refund. 19. Earlier refund by hand → conflict, nothing sent. 20. Checkout running for the same organization → the refund waits for the lease; ownership moved meanwhile → refused. 21. Credit used between preview and confirm → the new use is kept. 22. `sync` fails after the refund → the outcome is printed, exit 0.
Invariants: one refund for one charge, whatever is repeated; never more than the charge; the audit row of an attempt is written before the provider is asked and the one of a known outcome after it; a grant and its journal row exist together or not at all.

## Traps
- `refund --confirm` must not retry with the same idempotency key in a later start: the provider would repeat an old error (N7).
- R6 passes no amount when the preview already found a refund without `--full`; passing the charge there turns a correct repeat into a conflict.
- `currency` other than `usd` is printed as `<n> minor units of <CODE>`.

## Open points
- Product name: TypeScript starts `node dist/cli/admin.js`, `model-credit-cap.js` and `computer-allowance.js`. Here they are one program; the guide `docs/self-host-billing.md` names the old ones. The coordinator decides whether the image gets small scripts with the old names.
