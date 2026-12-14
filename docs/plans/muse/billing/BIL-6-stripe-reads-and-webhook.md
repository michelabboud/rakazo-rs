# BIL-6 · The payment provider client, part 1: transport, signed events, reads

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing in the database. Can run beside BIL-1 |
| Grade | **C** money and a secret key. Tests are written from the TS test files before the run |
| Size | 0 procedures · about 1,300 new lines |
| Files you may create or edit | new `crates/adapters/src/billing/mod.rs` (trait, types, errors), `crates/adapters/src/billing/stripe_client.rs` (transport, form encoding), `crates/adapters/src/billing/stripe_webhook.rs`, `crates/adapters/src/billing/stripe_reads.rs`; new `crates/adapters/tests/stripe_reads.rs`, `crates/adapters/tests/support/stripe_emulator.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod billing;` |

## Scope
The async trait every billing package uses, the Stripe REST transport with retries, the check of signed events, and every read: price, subscriptions, credit purchases, plan payments, first payment, customer of a payment. Also the in-process Stripe stand-in the tests use, with the read endpoints.

Not here: writes (checkouts, plan changes, seats, cancel, portal, account credit) and the offline `BillingEmulator` for development (BIL-7); the route that receives events (BIL-9); refunds by the operator (BIL-20).

## Today in Rust
No Stripe code. `bins/api/src/rpc_billing2.rs:~228` has a synchronous `BillingProvider` trait with a fake; it belongs to memory mode and stays. Use the new trait only on the PostgreSQL path. Available crates in `rakazo-adapters`: `reqwest` (rustls), `hmac`, `sha2`, `base64`, `serde_json`, `tokio`.

## Tables
None.

## Behaviour
TS: `S` = `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`, `I` = `packages/adapter-kit/src/interfaces.ts`, `K` = `packages/adapter-kit/src/billing.ts`.

### Trait and types
| Id | Rule | TS file:line |
|---|---|---|
| T1 | `#[async_trait]`-free trait object: methods return boxed futures as other adapter traits in this crate do. Methods and their doc comments: all of `BillingProvider`; the optional ones return `Err(Unsupported)`, and `capabilities()` says which exist: `trials`, `portal`, `model_credits`. | `I:735-805` |
| T2 | Types with the fields of TS: price, credit purchase, plan payment, subscription snapshot, checkout requests, own-key plan. | `K:14-124` |
| T3 | Errors as an enum with the TS texts: `Billing customer no longer exists`, `The card was not charged`, `An earlier checkout has already completed`, `No monthly credit subscription`, and `Request { message, type, status }`. | `packages/adapter-kit/src/billing-errors.ts:2-35` |

### Transport
| Id | Rule | TS file:line |
|---|---|---|
| H1 | Base `https://api.stripe.com`; headers `Authorization: Bearer <key>`, `Stripe-Version: 2026-09-30.endive`, `Accept: application/json`; a body is `application/x-www-form-urlencoded`. 30 s per attempt; a redirect is an error; at most 8 MiB of answer. | `S:32-37`, `S:941-967` |
| H2 | Form encoding: nested keys `a[b][0][c]=…`, arrays with index, null and missing values left out, booleans and numbers as text. | `S:1116-1128` |
| H3 | Every POST has an `Idempotency-Key`: a new UUID per call, the same for all attempts of that call; a caller may give a fixed one. GET and DELETE have none. | `S:950` |
| H4 | At most 2 retries. `stripe-should-retry: true` → retry, `false` → no; without it 409, 429 and ≥ 500 are retried. | `S:973-976`, `S:994-999` |
| H5 | Pause before a retry: `retry-after` seconds when above 0, else 500 ms × 2^attempt, at most 5 s. A connection error or timeout is not retried. | `S:1001-1005` |
| H6 | 2xx with an unreadable or too large body → `Invalid Stripe response`. | `S:968-971` |
| H7 | Error body with code `resource_missing` and param `customer` → customer-not-found error. Otherwise `Stripe request failed (<status>)` plus `: <message>` when there is one, with every occurrence of the secret key replaced by `[redacted]`; keep `type` and `status`. | `S:977-986` |
| H8 | Lists: `limit=100`, `starting_after=<last id>`, until `has_more` is false or a page is empty. | `S:736-748` |
| H9 | Configuration from `STRIPE_SECRET_KEY`, `STRIPE_WEBHOOK_SECRET`, `STRIPE_PRICE_ID` (each trimmed): none set → no provider; one of the first two missing → error `Stripe billing is partially configured; set <names, comma separated>`; the price id is optional. | `S:1210-1231` |

### Signed events
| Id | Rule | TS file:line |
|---|---|---|
| W1 | Header `stripe-signature`: comma list of `key=value`. `t` must be a number within 300 s of now, both directions, else not authentic. | `S:1173-1176` |
| W2 | Signature: lower-case hex HMAC-SHA256 of `<t>.<raw body bytes>`; any `v1` value that matches, compared in constant time, is enough. | `S:1177-1185` |
| W3 | Authentic but not JSON → `Ignored`. | `S:1187-1192` |
| W4 | Types that count: `checkout.session.completed`, `checkout.session.async_payment_succeeded`, `customer.deleted`, `invoice.paid`, `invoice.payment_failed`, `charge.refunded`, `charge.dispute.created`, `charge.dispute.closed`, `charge.dispute.funds_withdrawn`, `charge.dispute.funds_reinstated`, and every type starting with `customer.subscription.`. Others → `Ignored`. | `S:1136-1147`, `S:1193-1194` |
| W5 | Customer: the object's id when the object is a customer, else its `customer` (text or object with `id`). Found → `Customer(id)`. Otherwise an object `dispute` with a text `charge` → `Payment(charge)`. Otherwise `Ignored`. | `S:1195-1207` |

### Reads
| Id | Rule | TS file:line |
|---|---|---|
| R1 | `get_price`: needs the price id, else `Legacy subscription price is not configured`. Amount, currency, interval, interval count. | `S:164-176` |
| R2 | Subscriptions of a customer: `status=all`, expand `data.default_payment_method` and `data.latest_invoice`, all pages. The tolerant variant answers an empty list for a deleted customer. | `S:911-939` |
| R3 | Status: `trialing`, `active`, `past_due`, `incomplete`, `unpaid`, `paused` stay; everything else is `canceled`. "Grants access" = trialing or active. "Holds" = those plus past_due, unpaid, paused. | `S:1008-1018`, `S:1046-1055` |
| R4 | Which subscription counts: newest (`created`) that grants access, else newest that holds, else newest. | `S:1025-1034` |
| R5 | Snapshot fields from the first item; period from the item, else the subscription; `cancelAtPeriodEnd` when the flag is set or `cancel_at` is a date; `seats` = quantity or 1; no item → `Stripe subscription has no items`. | `S:1057-1091` |
| R6 | `paidAt`: the latest invoice is paid with a total above 0. When none and the status does not grant access: the earliest paid invoice with a total above 0 (R9). | `S:760-768`, `S:1067-1072` |
| R7 | Own-key plan: metadata `rakazo_plan = byok`. Interval `year` or else `month`; price = unit amount × quantity; tier from the price's lookup key `rakazo_byok_<tier>_…`, a key without a known tier is `standard`. | `S:1081-1088`, `S:1236-1249` |
| R8 | `creditAmountCents` from metadata `rakazo_credit_cents` when it is a held amount (contract `is_held_amount`). Card fingerprint, cancellation reason (known value, any other text → `other`), trimmed comment. | `S:1074-1077`, `S:1089-1109`, `S:1251-1254` |
| R9 | `first_payment_at`: earliest `paid_at` among paid invoices with a total above 0. | `S:770-784` |
| C1 | `list_credit_purchases`: charges, completed sessions and paid invoices of the customer, all pages. Charges count when they have a payment intent, are `usd`, paid and captured. | `S:484-560` |
| C2 | For each charge with the dispute mark, read its disputes one after another. Net paid = amount − refunded − lost disputes, at least 0. Disputed = min(net paid, sum of disputes in `needs_response` or `under_review`). Several charges of one intent add up. | `S:561-588` |
| C3 | A session counts when mode is `payment`, status `paid`, currency `usd`, it has a held credit amount, `amount_total` equals it, and it has an intent. Purchase id = session id; grant(x) = min(amount, x). | `S:589-608` |
| C4 | An invoice counts when the subscription metadata has a held amount, currency `usd`, reason `subscription_create`, `subscription_cycle` or `subscription_update`, and paid above 0. Net and disputed are the sums over its paid payments. | `S:609-633` |
| C5 | Its credit lines: lines of type `subscription_item_details` for that same subscription (all pages when the invoice shows only a part). None → `Monthly credit invoice has no service period`. Expiry = latest period end. Credit value = sum of line amounts minus their discounts, at least 0. | `S:622-646` |
| C6 | grant(x) = floor(min(credit value, paid) × min(x, paid) / paid), in 128-bit integers. | `S:647-655` |
| C7 | Purchase: `amount = grant(net)`, `disputed = amount − grant(net − disputed net)`, the field is left out when 0. | `S:1156-1164` |
| L1 | `list_plan_payments(customer, since)`: paid invoices and charges created since then (whole seconds). Only own-key invoices with an amount above 0. Amount = paid − taxes, at least 0. `reversed` when the invoice has payments and every one was fully refunded or lost a dispute. | `S:657-733` |
| X1 | `customer_for_payment(charge)`: the charge's customer id or none. | `S:865-870` |

## Access
None: an adapter. The secret key lives only in the client; `Debug` prints neither key nor webhook secret.

## Transactions and order
No database. Callers must not hold a transaction. Reads in C1 run in parallel, disputes one by one.

## Build steps
1. `mod.rs`. 2. `stripe_client.rs` with an injected base address, clock and sleep. Check H1–H9. 3. `stripe_webhook.rs`. Check W1–W5. 4. Stand-in server as an `axum`-free request function `Fn(Request) -> Response` behind a small trait, mirroring `stripe-emulator.ts`. 5. `stripe_reads.rs`.

## Acceptance tests
`crates/adapters/tests/stripe_reads.rs`. Use the fixtures of TS as JSON, one test per title:
1. `stripe-billing.test.ts` :52, :149, :158, :287, :294, :316, :329, :342 (read half), :368, :381, :401, :419, :435, :529, :540, :555, :567, :579, :593, :605, :616, :625.
2. `stripe-credits.test.ts` :379, :421, :467, :537, :696 and the table after it, :878.
3. `stripe-plan-payments.test.ts` :26, :72.
Added here:
4. Signature with a timestamp 301 s old and 301 s ahead → not authentic; 299 s → accepted (W1).
5. One changed byte in the body, a body with bytes that are not UTF-8, a second signature with another secret next to the right one (W2).
6. The same event twice gives the same result: the parser keeps no state; the guarantee that a repeat grants nothing is BIL-2 P6 and BIL-9.
7. A connection that breaks in the middle of a POST is not sent again (H5).
8. The key does not appear in any error text, `Debug` output or captured log line.
Invariants with concurrency and repeats (numbers = the tests above): only a signed event inside the time window is accepted (4, 5); a repeated event gives the same answer and has no effect of its own (6); a write whose answer is lost is never sent again with a new key (7).

## Traps
- The signature covers the raw bytes. Take `Bytes`, never a re-encoded string.
- `disputed` on a charge stays true after a dispute is won: only the status of each dispute counts. `warning_*` statuses count for nothing.
- C6: multiplying two `i64` overflows; use `i128`.
- Amounts sold today (`is_request_amount`) and amounts once sold (`is_held_amount`) are two lists. Reads use the second.
- The API version text must be sent exactly; field paths (`parent.subscription_details`) depend on it.

## Open points
- Address and redirect rules: the host is fixed and not chosen by a user, so a plain client without redirects is used instead of `safe_http`.
