# ACC-22 · The two reminder mails after a plan starts, and the hourly referral mail

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-21 (templates, copy, link), BIL-2 (`grant_model_credit`), BIL-9 (`BillingEvents`), ACC-9 (`ProductEvents`), ORG-1 (role names) |
| Grade | **C** (one of the mails gives money): acceptance tests 1 to 8 and 13 to 15 exist before the run |
| Size | 1 job, 1 scheduler, 1 hook, 1 hourly run; about 700 new lines without tests |
| Files you may create or edit | create `crates/db/src/lifecycle_mail.rs`, `crates/adapters/src/email/lifecycle.rs`, `bins/api/src/lifecycle_mail.rs`, `bins/worker/src/jobs/lifecycle_mail.rs` (or beside the other job files of the worker), `bins/worker/tests/pg_lifecycle_mail.rs`, `bins/api/src/referral_mail.rs`, `bins/api/tests/pg_referral_mail.rs`; edit `crates/db/src/product_emails.rs` (two functions), `crates/adapters/src/email/templates.rs` (one template) |
| Shared lines | `crates/db/src/lib.rs`, `crates/adapters/src/email/mod.rs`, `bins/api/src/lib.rs`: module lines · worker: registration of `email.lifecycle` · the place where the API builds its `BillingEvents`: `plan_started` calls the scheduler · `bins/api/src/lib.rs`: `mod referral_mail;` · the start and the stop of the API: one line each for the hourly run |

## Scope

The job `email.lifecycle`; `schedule_lifecycle_mail`; what `BillingEvents::plan_started` does. Kinds: `model-credit`, `agent-import`. The hourly run that sends the referral mail (kind `referral-day1`) and its template.

Not in it: invitation codes and their reward (BIL-9), deciding that a plan started (BIL-9, S4), the operator command that queues the credit mail again (BIL-20; it calls the scheduler).

## Today in Rust

Nothing. Reuse: `crates/db/src/queue.rs` `PgJobQueue` (replace key, queue name, time due, attempts; `enqueue_in` public from MOD-3), `mailer::configured_email_provider`, `LifecycleEmailKind` in `crates/contracts/src/account.rs` (953) and its event (1177).

## Tables

- `user`: `id`, `email`, `name`, `locale`, `emailVerified`, `marketingEmailOptOutAt`, `deactivatedAt`. `member`: `organizationId`, `userId`, `role`. `spaces`: `organizationId`, `isDefault`, `deletingAt`.
- `user.createdAt` for the referral mail.
- `email_sends`: key (`userId`, `kind`), `sentAt`.
- `billing_accounts` of the organization: `status`, `creditAmountCents`; model credit account: `mode`, `balanceMicros`; model connections of the organization; `user_model_credentials`: `userId`; `agent_imports`: `userId`. Take the exact table names from the base schema and the BIL packages.

## Behaviour

TS: **S** = `apps/api/src/email/lifecycle-email.ts`, **P** = `apps/api/src/billing/plan-start-emails.ts`, **A** = `packages/adapters/src/email/lifecycle-email.ts`, **R** = `packages/db/src/account/product-email-sends.ts`, **J** = `packages/adapter-kit/src/background-jobs.ts`.

**Scheduling (API)**

| Id | Rule | TS |
|---|---|---|
| P1 | On `plan_started(organization, live)`, first `model-credit`: only when this server uses model credits, the plan is an own-key plan and its monthly credit is absent or 0. Then `agent-import`: always. | P:39-46 |
| P2 | Due: start of the period + 24 h (`model-credit`) or + 48 h (`agent-import`); no start known → now + that. Is the result not in the future → now + that. | S:9-12; P:53-57 |
| P3 | To the organization's owner, looked up inside the attempt; none → nothing. Three attempts, waits from 250 ms doubling with jitter; then one log line. A failure never stops the billing sync. It runs after the sync's transaction. | P:27-38 |
| P4 | A kind whose copy is off (ACC-21 D3), or with no mail provider for the worker, is not queued. The local emulator counts only when API and worker are one process. | S:51; `apps/api/src/email/email.ts:52-57` |
| P5 | The message is written now, in the person's saved language, with the unsubscribe link; the job carries it. Account gone → nothing. | S:52-67 |
| J1 | Job: payload `{kind, organizationId, userId, message: {subject, text, html?, headers?}}`, replace key `email.lifecycle:<kind>:<user>:<organization>` (queuing again moves the one job and replaces its message), queue `email.lifecycle:<user>` (one after the other), 5 attempts. | J:251-261, 936-948 |

**Sending (worker)**

| Id | Rule | TS |
|---|---|---|
| W1 | The steps in this order; a "stop" ends the job without an error: kind on in this worker, else stop → recipient (W2), else stop → still wanted (W3), else stop → credit (W4) → claim (W5) → send (W6). A worker without a mail provider or without any copy acknowledges the job and sends nothing. | A:114-143; `apps/worker/src/index.ts:197-213` |
| W2 | Recipient: the address is confirmed, no opt-out, not deactivated, an owner (role of ORG-1) of that organization, the organization's default space is not being deleted, the address has a valid form. The address of **now** is used, not one from the job. | A:77-98 |
| W3a | `model-credit` is wanted when: the organization has a billing account with status `trialing` or `active` and no monthly credit; the owner has no model credential and the organization no model connection; and the credit account's mode is `byok`, or it is neither `byok` nor `credits` and its balance is 0 or less (no account: mode absent, balance 0). | A:37-60; `packages/db/src/billing/billing.ts:9-13` |
| W3b | `agent-import` is wanted when: status as in W3a, and the owner has no row in `agent_imports`. | A:63-74 |
| W4 | Only `model-credit`: `grant_model_credit(organization, owner, now)` of BIL-2. `ineligible` → stop. Newly given → product event `model_credit_granted`. Given before → go on. | A:119-128 |
| W5 | Claim, one transaction: `user` row `FOR NO KEY UPDATE`, time with `clock_timestamp()`; no row → stop. A row of this kind → stop. Another product mail within the last 24 h (any kind, `welcome` too) → queue the same job again for the latest one + 24 h, and stop. Else insert with that time. | R:11-38; A:129-134 |
| W6 | Send after the commit. A failure is logged as `lifecycle email delivery failed` with the kind, without the address, and is **not** repeated: the claim stays. Success → product event `lifecycle_email_sent {email: <kind>}`. | A:135-142 |
| W7 | Errors before W5's commit (database, grant) go to the queue and are tried again; that is safe, because the grant counts once per organization and the claim once per person and kind. | A:119-121 |

**Referral mail (API, hourly)**

TS: **F** = `apps/api/src/email/referral-email.ts`, **H** = `apps/api/src/http/hourly-sweep.ts`.

| Id | Rule | TS |
|---|---|---|
| R1 | The run exists only when a mail provider is configured, billing is on, referrals are enabled (BIL-9 F1), and the copy `referral` is on (ACC-21 D3). | `apps/api/src/app.ts:628-640`; `apps/api/src/billing/referrals.ts:33` |
| R2 | Once at start, then every hour. A tick while the last run still works is skipped. Stopping ends the timer and waits for the running pass; it takes no further person. Every API process may run it: W5's claim decides. | H:3-34 |
| R3 | Candidates: account created 24 h to 72 h ago, both ends included; address confirmed; no opt-out; a membership with the role owner; no row `referral-day1`; no product mail of any kind in the last 24 h (exactly 24 h ago is allowed). Oldest account first, then by id, at most 100 in one pass. Older accounts never get it. | F:22-46 |
| R4 | `owner` is one whole entry of the comma-separated role list, with blanks removed: `admin, owner` counts, `not-owner` does not. An address without a valid form is passed over without a claim. | F:49-53 |
| R5 | One person after the other, never side by side: build the mail, then claim with W5's function (kind `referral-day1`, gap 24 h), then send after the commit. `Skip` and `NotBefore` → nothing; a later pass tries again while R3 holds. | F:47-68 |
| R6 | A failure for one person is logged, without the address, and the next one follows. After a claim the mail is never sent again. A failed candidate query is logged; the next hour tries again. | F:69-71; H:17-21 |
| R7 | Template `referral`, with ACC-21's blocks: greeting; one paragraph `body` with `{weeks}` = `INVITED_TRIAL_WEEKS`, blank, link `link` → `<web origin>/app`, blank, `afterLink`; `signature`. Unsubscribe link and headers (ACC-21 U1, Y4). Language: the saved one, else `en`. | `packages/auth/src/referral-email.tsx:10-35`; F:55-60 |

TS does not check `deactivatedAt` in R3, although W2 does for the other two mails. Rust checks it here too (`deactivatedAt IS NULL`); say so in the report.

## Access

No request of a person reaches this job. The worker reads person and organization from the payload and checks both again in W2.

## Transactions and order

BIL-2's grant is its own transaction and comes before the claim: a mail never announces a credit that was not given. Between the two the process may stop; the retry finds the grant ("given before") and goes on. No transaction is open while a mail is sent.

## Build steps

1. `product_emails.rs`: `claim(pool, user, kind, gap) -> Claim { Claimed, Skip, NotBefore(DateTime) }`.
2. `crates/db/src/lifecycle_mail.rs`: `recipient`, `wanted(kind, …)`, `organization_owner`.
3. `crates/adapters/src/email/lifecycle.rs`: the payload type and `due_after_start` (P2) as a pure function.
4. `bins/api/src/lifecycle_mail.rs`: the scheduler and the hook. 5. The worker's job, with the provider as a trait object.
6. Template `referral`; `product_emails.rs`: `referral_candidates(pool, now, limit)`; `referral_mail.rs`: `pass(deps, now)` and `spawn(deps, stopping)`. `pass` takes the time as an argument, so the tests need no waiting.

## Acceptance tests (PostgreSQL)

1. Own-key plan without a model: at + 24 h one mail and one credit entry; at + 48 h the second mail. (P1, P2, W1)
2. The job twice at once, and once more later: one credit entry, one mail. (W4, W5)
3. Stopped after the credit and before the claim, then again: one credit entry, one mail. (W7)
4. A model was connected in the meantime; the plan ended; opt-out; address not confirmed; no longer owner; space being deleted; deactivated: no mail, no credit, job done. Seven cases. (W2, W3)
5. `grant_model_credit` says `ineligible`: no mail, no row in `email_sends`. (W4)
6. `welcome` was sent 20 h ago: the job is due 4 h later, the credit is given once; then the mail goes. (W5)
7. The provider fails: claim stays, no second attempt, one log line, no product event. (W6)
8. The person changes the address after scheduling: the mail goes to the new one. (W2)
9. Plan started twice (two syncs): one job per kind, the later due time of the later call. (J1)
10. Due times: start 3 days ago; start in the future; no start. (P2)
11. Copy missing: not queued by the API, dropped by the worker. The queue fails three times: the sync succeeds. (P3, P4, W1)
12. A job written by TypeScript (payload as a fixture) is handled.

`bins/api/tests/pg_referral_mail.rs`:

13. One pass over these accounts, all 24 h old unless said: plain owner; role `admin, owner`; last product mail exactly 24 h ago — these three get the mail. Not: 1 ms younger than 24 h; 1 ms older than 72 h; opt-out; address not confirmed; `member`; `not-owner`; address `invalid@`; product mail 1 ms less than 24 h ago; deactivated. No row for any of the nine. (R3, R4; `apps/api/src/email/referral-email.postgres.test.ts`)
14. Two passes at once and a third one later: one mail. (R5)
15. The provider fails for the first of two persons: the second one gets the mail; the next pass sends nothing to the first. (R6)
16. 101 candidates: 100 in the first pass, the last one in the second. (R3)
17. Each condition of R1 missing: no run is started. A tick during a slow pass is skipped; stopping waits for the mail in work and sends no other. (R1, R2)
18. The mail in `en` and `he`: text with `2` weeks, the link, both headers, no `{`. (R7)

## Traps

- W5 moves a job by queuing it under the same replace key from inside its own handler. The queue must keep the new job when the running one is acknowledged: write that test first.
- The gap counts from the latest mail, not from now.

## Open points

- BIL-20's command queues `model-credit` for organizations that started earlier; it uses P4 and P5 with a due time of its own.
