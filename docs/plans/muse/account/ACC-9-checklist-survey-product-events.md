# ACC-9 · Getting-started checklist with its credit, signup survey, product events and experiments

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1, ACC-3; BIL-2 (`grant_onboarding_reward`) |
| Grade | **C** (the checklist grants money): acceptance tests 1 to 6 exist before the run |
| Size | 4 procedures, 1 outbound sender; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/product_events.rs`, `crates/adapters/src/experiments.rs`, `crates/contracts/src/survey_text.rs`, `crates/db/src/onboarding_progress.rs`, `bins/api/src/rpc_onboarding_progress_pg.rs`, `bins/api/tests/pg_onboarding_progress_acceptance.rs`; edit `bins/api/src/rpc_me_pg.rs` (the two experiment fields), `bins/api/src/rpc_onboarding_pg.rs` (rule N1 of ACC-8) |
| Shared lines | `crates/adapters/src/lib.rs`, `crates/contracts/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: the module lines · `rpc_account_pg.rs`: field `events: ProductEvents` in `AccountPg`, and the four procedures in `dispatch` · `bins/api/src/main.rs` and `bins/worker/src/main.rs`: create the sender, flush it at shutdown · `pg_procedures.rs`: the four |

## Scope

`/rpc/onboarding/checklist`, `/rpc/onboarding/signupSurvey`, `/rpc/analytics/screen`, `/rpc/analytics/modelSignInStep`. The sender for product events (`ProductEvents`) and the experiment split, for every area.

Not in it: the ledger itself (BIL-2); the calls of `capture` in other areas (list under Open points); the two admin commands that send old data again.

## Today in Rust

- Contracts are complete: `crates/contracts/src/account.rs` `OnboardingChecklist` (242), `SignupSurvey` (356), `signup_survey_asks_team_size` (311), `AnalyticsScreenInput` (851), `AnalyticsModelSignInStepInput` (931), `AnalyticsPersonProperties` (962), `AnalyticsEvent` (1001). Use these types; they are the list of what may leave the server.
- In memory: the handlers in `bins/api/src/rpc_account.rs`, and `forward_analytics_event` (about 407) with two variables of its own. TS does not know them. PostgreSQL mode must not call that function; leave it for memory mode.
- Crates present: `hmac`, `sha2`, `reqwest` in `crates/adapters`.

## Tables

- `signup_surveys`: `userId` key, `reason`, `use`, `teamSize`, `source`, all null allowed, `createdAt`.
- Read: `"user".createdAt`; `spaces` (`isDefault`, `createdByUserId`, `organizationId`); the billing row of the organisation as BIL-8 reads it; `messages` + `threads`; `connections` (`spaceId`,`userId`,`status`); `routines`; `bots`; `model_credit_entries.source`.
- Written for money: only by BIL-2.

## Behaviour

TS: **L** = `apps/api/src/account/onboarding-checklist.ts`, **R** = `apps/api/src/routes/onboarding.ts`, **S** = `packages/contracts/src/account/signup-survey.ts`, **A** = `packages/adapters/src/analytics/product-analytics.ts`, **X** = `packages/adapters/src/analytics/experiments.ts`.

**Checklist**

| Id | Rule | TS |
|---|---|---|
| L1 | Eligible: the space of the session is a default space, this person created it, and the account is at most 30 days old (30 × 24 h, the limit included; compare with the database clock). Not eligible: `{eligible:false, creditsEnabled:false, totalRewardCents:0, earnedRewardCents:0, steps:[]}`. | L:15, 43-59 |
| L2 | Four steps, always in this order: `first_message` (a message with role `user` written by this person in any chat of the space), `connect_app` (an own connection of this space with status `connected`), `create_routine` (an own routine in the space), `second_bot` (at least 2 own bots in the space, archived ones count). | L:61-77, 99-111 |
| L3 | `creditsEnabled`: billing is configured, the space has an organisation, and its billing row is eligible by BIL-2's rule (access, not cancelling). | L:79-84 |
| L4 | Only when credits are enabled: the four sources `grant:onboarding:<user>:<step>` are read once. A step that was credited stays complete, also after the app was disconnected or the bot removed. | L:86-111 |
| L5 | Each complete and not yet credited step is granted, one after the other in the order of L2, 200 cents each, through `grant_onboarding_reward`. An error is logged (`grant onboarding checklist reward`), the next step is tried and the answer is still given. | L:113-125; `packages/contracts/src/account/onboarding-checklist.ts:13-18` |
| L6 | Result `granted` → product event `onboarding_checklist_reward_granted {step, rewardCents}`. `already-granted` and `ineligible` → no event. | L:126-132 |
| L7 | `rewardCents` of a step is 200, or 0 without credits. `totalRewardCents` = the sum; `earnedRewardCents` = the sum over complete steps, also when a grant failed. | L:136-153 |

**Survey**

| Id | Rule | TS |
|---|---|---|
| V1 | Input, all optional: `reason` trimmed ≤ 2,000, `source` trimmed ≤ 500 UTF-16 units, `use` `personal`, `work`, `both`, `teamSize` `1`, `2-10`, `11-50`, `51-200`, `201+`. Empty input is allowed and means skipped. | S:3-20 |
| V2 | Stored by upsert on the account: blank text → null; `teamSize` only when `use` is `work` or `both`, else null. A second save replaces all four answers and keeps `createdAt`. | R:31-42; S:23-25 |
| V3 | Only with billing configured: event `signup_survey_answered` with `skipped` (all four are null), and the given answers; `reason` and `surveySource` as V4. Its identity is the account id and the **first** `createdAt`, so a second save is the same event. Then person properties `signupSurveyReason`, `signupSurveySource` when at least one text is there. | R:43-61; S:84-107 |
| V4 | Text for events: trimmed; split into runs of `[\p{L}\p{N}._%+@-]` and the rest; a run that is an e-mail address, dots at its end aside, becomes `[redacted-email]` plus those dots; then cut to the maximum. The stored row keeps the original text. | S:63-81 |
| V5 | Answer `{ok:true}`. | R:62 |

**Screens and sign-in steps**

| Id | Rule | TS |
|---|---|---|
| W1 | `analytics/screen {screen, surface}`: exactly these two keys, 13 screens, 4 surfaces, else the validation answer. Event `screen_viewed`. Answer `{ok:true}` also without a sender. | `apps/api/src/routes/account.ts:144-148`; `packages/contracts/src/account/analytics.ts:18-44` |
| W2 | `analytics/modelSignInStep {loginId (1 to 64), step}` with step `page_opened` or `code_copied`. The pending sign-in of **this** person with that id, and only when it was measured from its begin, gives `model_connect_page_opened` or `model_connect_code_copied`. Unknown id, another person's id, or an error while looking it up: nothing. Answer always `{ok:true}`. | `apps/api/src/routes/account.ts:149-157`; `apps/api/src/models/model-connect-analytics.ts:168-183` |

**Sender** `ProductEvents`

| Id | Rule | TS |
|---|---|---|
| P1 | `ANALYTICS_PROVIDER` absent, empty or `none`: off, silently. `emulator`: one log line per event, and off when `NODE_ENV` is `production`. `posthog`: needs `ANALYTICS_KEY` and `ANALYTICS_PSEUDONYM_SECRET` (trimmed, not empty); `ANALYTICS_HOST` default `https://us.i.posthog.com`, https only, without user, query or fragment. Anything else: off with the one warning of the cited lines; the server starts. | A:11-35 |
| P2 | `POST <host>/batch/`, JSON `{api_key, batch}`, 3 s, no redirect followed. Any failure: the warning `Product analytics delivery failed.` and the batch is gone. Never log the answer, the body or the key. | A:36-64 |
| P3 | The first waiting event starts a timer of 1 s; then all waiting events go in one batch. One delivery at a time. 256 events wait at most; a further one is dropped. | A:40-45, 68-72, 76 |
| P4 | `distinct_id` = `product:` + hex HMAC-SHA256(secret, `user:<user id>`). The account id itself, an e-mail and a name never leave the server. | A:66-67 |
| P5 | Event: `event`, `distinct_id`, `uuid`, `timestamp`, `properties` = the event's fields, then `$feature/<experiment>` for each tag, `source: "product"`, `$geoip_disable: true`, `$process_person_profile: false`. | A:83-100 |
| P6 | `uuid` random; with an identity `{id, at}` it comes from hex HMAC-SHA256(secret, `<event name>:<id>`): characters 0-8, 8-12, `4`+13-16, `a`+17-20, 20-32, joined with `-`; `timestamp` = `at`. | A:80-89 |
| P7 | `set_person_properties`: event `$set` with `properties {$set, source, $geoip_disable}`. `alias_visitor`: event `$identify` with `$anon_distinct_id`. | A:102-128 |
| P8 | `flush()` sends what waits and returns when it is done; API and worker call it at shutdown, at most 3 s. | A:40-65, 129 |
| E1 | Experiments: `signup-survey-order` (`payment-first`, `survey-first`), `onboarding-walkthrough` (`classic`, `walkthrough`). `EXPERIMENTS` is a comma list of running keys; unknown ones are ignored. Not running: the first variant. Running: first byte of SHA-256(`<key>:<subject>`) modulo the number of variants. | `packages/contracts/src/experiments.ts:10-13`; X:7-31 |
| E2 | While one runs, these events carry its tag for the event's person: `account_created`, `screen_viewed`, `signup_survey_answered`, `checkout_opened`, `subscription_started`, `subscription_first_paid`, `run_completed`. For `signup-survey-order`, `account_created` only with the surface `web` or `desktop`. | X:35-73 |
| E3 | The two fields of rule M9 in ACC-3 now read E1 with the user id as subject. | `apps/api/src/routes/shared.ts:113-124` |

## Access

Signed in. All rows are the caller's own; the checklist reads only the space of the session and grants only to the caller in the organisation of that space. A member who is not the creator of the space is never eligible.

## Transactions and order

The checklist's reads need no common snapshot. Each grant is its own transaction (BIL-2). Nothing is sent to the collector inside a transaction, and no answer waits for it.

## Build steps

1. `product_events.rs`: `#[derive(Clone)] pub struct ProductEvents` with `from_env(get: impl Fn(&str) -> Option<String>) -> Self`, `off()`, `capture(user, AnalyticsEvent as JSON value, identity, tags)`, `set_person_properties`, `alias_visitor`, `flush`. `crates/adapters` does not know `rakazo-contracts` unless MOD-1 has added it: without it take `(name: &str, fields: serde_json::Map)` and let the caller build them from the contract type.
2. `experiments.rs`, pure, and the wrapper for E2.
3. `survey_text.rs` (V4), with the cases of `packages/contracts/src/account/signup-survey.test.ts` if it exists.
4. `onboarding_progress.rs`: `progress(pool, actor) -> Progress`, `save_survey(...) -> created_at`.
5. Handlers. W2 takes `pub(crate) trait PendingSignIns { async fn measured(&self, user, login_id) -> Option<SignInFacts>; }`; default: none.

## Acceptance tests

1. New account in its own default space: all steps open. One message, a routine, a second bot that is then archived: those steps are complete. (L2)
2. Credits enabled: the first read grants each complete step once (400 cents for two steps, checked in the ledger), the second read grants nothing. (L5, L7)
3. Two reads at the same moment: one ledger entry for each step. (L5)
4. Credited step, then the connection is removed: still complete, no new entry. (L4)
5. Team space, space created by another person, account of 30 days and 1 second: not eligible, no ledger entry. Exactly 30 days: eligible. (L1)
6. Billing cancelling: `creditsEnabled` false, all rewards 0, no entry. A failing grant: 200, the next step is still granted. (L3, L5)
7. Survey: `personal` with a team size stores null; a second save replaces the answers, `createdAt` stays; empty save is a row of nulls; 2,001 characters refused. (V1, V2)
8. Fake collector: the second save has the same `uuid` and `timestamp`; text `mail a.b@c.org.` goes out as `mail [redacted-email].`; the row keeps it. Without billing nothing goes out. (V3, V4)
9. Fake collector: ten captures in a second are one request; no request contains the user id, e-mail or name; `distinct_id` and `uuid` equal a fixture computed with Node. (P3-P6)
10. Collector that answers 500, redirects, or never answers: calls stay fast, one warning, no key in the log. 300 events while it hangs: 256 kept. (P2, P3)
11. Each bad setting of P1: server starts, sender off. (P1)
12. E1 against a fixture of 20 subjects computed with Node. (E1)
13. `modelSignInStep` with another person's id: `{ok:true}`, no event. Extra key in `screen`: refused. (W1, W2)

## Traps

- L5 runs on a read. Two open tabs are the normal case: rely on BIL-2's unique source, not on a check before it.
- Events are built from the contract type only. Never pass an input object through.

## Open points

- Callers in other areas, to be added there: sign-up and sign-in (`packages/auth/src/index.ts:899, 988, 1001`), messages (`apps/api/src/threads/thread-target.ts:1204`, `routes/threads.ts:149, 211, 570`), bot settings (`routes/bots.ts:510, 541`), computers (`routes/computer.ts:312, 332`), billing (`apps/api/src/billing/billing.ts:345-657`), runs (`packages/db/src/threads/events.ts:693, 1123, 1134`), connections (`apps/api/src/integrations/tool-connect-analytics.ts:16`), credits (`packages/adapters/src/models/credits/model-credit-observer.ts:105`), model sign-in (`model-connect-analytics.ts`).
- Where the eligible billing row is read depends on BIL-8; take its function when it is in main, else the query of `packages/db/src/billing/onboarding-reward.ts`.
