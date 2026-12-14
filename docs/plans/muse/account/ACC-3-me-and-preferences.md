# ACC-3 · The signed-in account: `me`, its preferences, its time zone

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 |
| Grade | **B** (a zone change moves routines of every space in one transaction and wakes jobs) |
| Size | 3 procedures; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/db/src/account_preferences.rs`, `crates/db/src/account_timezone.rs`, `crates/core/src/routines/timezone_move.rs`, `bins/api/src/rpc_me_pg.rs`, `bins/api/src/account_settings.rs`, `bins/api/tests/pg_me_preferences_acceptance.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod account_preferences; pub mod account_timezone;` · `crates/core/src/routines/mod.rs`: `pub mod timezone_move;` · `bins/api/src/lib.rs`: `mod rpc_me_pg; mod account_settings;` · `rpc_account_pg.rs` `dispatch`: `"me"`, `"preferences/update"`, `"preferences/adoptTimezone"` · `pg_procedures.rs`: the same three |

## Scope

`/rpc/me`, `/rpc/preferences/update`, `/rpc/preferences/adoptTimezone`.

Not in it: which model the account uses. The fields `needsModel`, `defaultProvider`, `defaultModel`, `defaultCredentialId`, `hostCredentialProvider`, `hostCredentialSource` come through one trait (step 4) that the models plan implements. `bootstrap` (ACC-26) embeds `me` and calls `rpc_me_pg::me`. The bot tool that changes the same preferences is ACC-23 and uses `account_preferences` and `account_timezone`.

## Today in Rust

- `bins/api/src/rpc_account.rs:749` `me_dto`, 725 `resolve_labs`, 734 `toggle_stored_lab`, and the update handler answer from a seeded user map. Make the three helpers `pub(crate)` if they are private; do not copy them.
- Contract: `crates/contracts/src/account.rs` `Me` (732), `PreferencesUpdateInput` (1656), `is_valid_time_zone` (88).
- Time: `crates/core/src/primitives/time.rs` `wall_time`, `instant_of_wall_time`, `valid_timezone_or_utc`; `crates/core/src/routines/schedule.rs` `is_one_shot_routine_crons` (39), `next_cron_date` (1115), `next_cron_date_across` (1157), `uneven_interval` (1186); `crates/db/src/routines.rs` `zone_offset_ms` (174).
- Administrators: `bins/api/src/rpc_bots2.rs:1992` reads `RAKAZO_ADMIN_EMAILS`; the administrator lane (T2) has the shared check. Use that one when it is in main.
- Wake-up of a routine: use the job constructor that `crates/db/src/routines.rs` callers use after a create.

## Tables

- `"user"`: `name`, `email`, `emailVerified`, `timezone` null, `locale` null, `botAvatarSet` text default `organic`, `composerModelPicker` bool null, `streamReplies` bool null, `notificationSounds` bool, `labs` text[], `signupSurface` null, `billingTrialUsedAt` null, `updatedAt`.
- `signup_surveys.userId` (exists or not). `deployment_settings` row `default`: `computerHost`, `computerProvider`.
- `routines`: `id`, `userId`, `spaceId`, `crons` text[], `timezone`, `nextRunAt` null, `active`, `watch` jsonb null, `endsAt` null.
- `bots`: `id`, `spaceId`, `userId`, `avatarSet`, `avatarSetPinned`, `name`, `description`; `threads`: `id`, `spaceId`, `botId`, `memberBotId`.

## Behaviour

TS paths: **S** = `apps/api/src/routes/shared.ts`, **R** = `apps/api/src/routes/account.ts`, **T** = `packages/adapters/src/tools/schedule-tools.ts`.

**`me`**

| Id | Rule | TS |
|---|---|---|
| M1 | Person, space, e-mail, name, `timezone`, `locale` from the database; `avatarStyle` always `organic`; `isDeploymentOwner` always false. | S:39-129 |
| M2 | `labs` = the stored features that still exist plus the features the deployment switches on (`TICKET_BOARD_ENABLED` is exactly `true` → `board`). `labsAvailable` = all features without the deployment's. `ticketBoardEnabled` = `labs` contains `board`. | S:63-68; `packages/adapters/src/runs/labs-env.ts:7-13` |
| M3 | `maxUploadSizeBytes`: `MAX_UPLOAD_SIZE_MB` in MiB, blank = the attachment default of the contract; not digits, 0, or above the safe range stops the server start with `MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range`. `maxAttachmentsPerMessage`: `MAX_ATTACHMENTS_PER_MESSAGE`, blank = 10, else 1 to the contract's ceiling, else start error `MAX_ATTACHMENTS_PER_MESSAGE must be an integer from 1 to <ceiling>`. | `packages/core/src/messages/attachments.ts:45-72`; `packages/core/src/deployment/env-flag.ts:22-35` |
| M4 | `navLinks` from `RAKAZO_NAV_LINKS`: blank = empty; a JSON array of at most 10 links with unique ids; `id` matches `^[a-z0-9-]{1,32}$`, `label` trimmed 1 to 40, `path` at most 400 and on this origin, `trusted` default false, no other key. Not JSON: start error `RAKAZO_NAV_LINKS must be a JSON array`. Otherwise invalid: start error beginning `Invalid RAKAZO_NAV_LINKS: `. The path rule, with its reserved prefixes and its percent-decoding, is at the cited lines; port it whole. | `packages/contracts/src/clients/nav-links.ts:8-73` |
| M5 | `isAdmin`: the account's e-mail is verified and, in lower case, in `RAKAZO_ADMIN_EMAILS`. `templateSharingEnabled`: that list is not empty. `mcpStdioEnabled`: administrator, `MCP_STDIO_ENABLED` is `true` and the allowed commands permit it. | `apps/api/src/auth/admins.ts:7-15`; S:101-107 |
| M6 | `computerSettingsEnabled`: `COMPUTER_SETTINGS_ENABLED` is `true`. `sandboxProvider`: the provider chosen in the stored settings, else the server's. `computerHost`: provider `desktop` → `this-mac`; a provider without a host computer → null; else the stored `this-mac` or `docker`, else null. `canChooseHostComputer`: the desktop choice is enabled and the provider offers one. | S:61-62, 93-99, 131-139 |
| M7 | `botAvatarSet`: the stored set when known, else the default set. `chatPreferences`: the two nullable choices and `notificationSounds`. | S:109-110 |
| M8 | `inboundOrigin`: the published inbound origin or absent. `phoneCallsEnabled`, `paymentWalletProvider`, `meetingsEnabled`: only true or set when the area that owns them says so; until then false, null, absent. | S:69-71, 125-127 |
| M9 | `billingEnabled`: billing is configured. `needsSignupSurvey`: billing and no survey row. `signupSurveyBeforePayment`: that, no trial used, `signupSurface` is `web` or `desktop`, and the experiment `signup-survey-order` gives `survey-first`. `onboardingWalkthrough`: billing and the experiment `onboarding-walkthrough` gives `walkthrough`. Without an experiment service both are false. | S:113-124 |

**`preferences/update`**

| Id | Rule | TS |
|---|---|---|
| P1 | Input fields, all optional, at least one given: `avatarStyle` (`robot`, `organic`; accepted and ignored), `botAvatarSet`, `chatPreferences` (`composerModelPicker`, `streamReplies`, `notificationSounds`; no other key; at least one), `timezone` (null, or 1 to 64 characters, known zone, not starting with `+` or `-`), `locale` (one of the 21 app languages), `labToggle` `{feature, enabled}`. Refused with the validation answer; the issue text for an empty patch is `Nothing to update`. | `packages/contracts/src/account/account-rpc.ts:81-108`; `packages/contracts/src/account/preferences.ts:10-73` |
| P2 | Everything that is given is saved in one transaction with the time zone, or not at all. | R:276-334 |
| P3 | `labToggle` reads `labs` under `FOR UPDATE` and writes the list without the feature, plus the feature at the end when enabled. A feature the deployment switches on is stored as disabled. Other stored names stay. | R:282-292, 299-314 |
| P4 | After the commit: the `preferences` signal of the account. | R:335 |
| P5 | `botAvatarSet`: then every bot the person owns, in all spaces, that is not pinned to a set and has another one gets the new set, each in its own transaction with a `bot.updated` event in all its threads. A bot without a thread is skipped. Before each bot the account's set is read again; when it is no longer the one of this call, the pass ends. A failed bot is logged (`bot style restyle`) and the next one is tried. | R:336-374; `packages/db/src/bots/bot-update.ts:115-198` |
| P6 | Answer: `me` as it is now. | R:375 |

**Time zone change**

| Id | Rule | TS |
|---|---|---|
| Z1 | Lock the user row. Nothing changes when zone, other fields and labs are all the same. | T:466-472 |
| Z2 | Routines move only when the old zone and the new zone are both set and differ. Those are all routines of the person, in every space, whose `timezone` equals the old account zone. A routine in another zone stays; so does everything when the zone is cleared or set for the first time. | T:477-498 |
| Z3 | The rows to move are locked with `FOR UPDATE` and read again by id. | T:483-498 |
| Z4 | `endsAt` moves to the same wall-clock time in the new zone and keeps its milliseconds. | `packages/adapters/src/routines/routine-end.ts` `routineEndInZone` 49-53 |
| Z5 | `nextRunAt` stays the same instant when the routine is inactive, has ended (`endsAt` set, active, `nextRunAt` null, repeating), watches something, is a one-shot, or has no cron. | T:566-574; `routine-end.ts:21-27` |
| Z6 | One cron, due in the future: `local` = the due wall-clock time read in the new zone. An uneven interval of minutes or hours (`uneven_interval`, unit not days) keeps the instant. An uneven interval of days, or `local` ≤ due: `local` when it is in the future. Otherwise the next match at or after the due time (search from due − 1 ms). When the first two rules give a time in the past, or nothing was due in the future: the next match from now. | T:576-593, 1087-1101, 231-262 |
| Z7 | Several crons, due in the future: `local` ≤ due → `local` when in the future, else the next match of any cron from now; `local` > due → next match from due − 1 ms. Not due in the future: next match from now. | T:594-609 |
| Z8 | A cron that gives no next time keeps the old `nextRunAt`. | T:592, 601, 605, 609 |
| Z9 | Rows whose instants do not change get only the new zone, in one statement. The others are updated one by one, only while `timezone` and `nextRunAt` are still the values read. | T:503-532 |
| Z10 | After the commit: the signal `routines` for each space with a moved routine; a wake-up job for each active routine that got a new `nextRunAt`. A failed enqueue is logged and the call succeeds. | T:536-546 |

**`preferences/adoptTimezone`**

| Id | Rule | TS |
|---|---|---|
| A1 | Required `timezone`, same rule as P1 without null. One statement: set it only where it is null. Signal `preferences` only when a row changed. No routine moves. Answer `me`. | R:377-387 |

## Access

Any signed-in account, for itself. The space of the session only fills `spaceId` and the model fields. A routine or bot of another person is never touched, also not in a space the caller owns.

## Transactions and order

- Update without a zone and without labs: one `UPDATE`. With labs: `SELECT … FOR UPDATE`, then `UPDATE`.
- Zone: one system-context transaction (`rakazo_db::system_tx`, foundation): user row → routines by id order → writes. The same order as every routine write, so no cycle.
- Restyle of one bot: user row `FOR SHARE` (the set must still be the one of this call, else skip) → all threads with `botId` or `memberBotId` = the bot, in id order, `FOR UPDATE` → bot row, only while `avatarSetPinned` is false → one `bot.updated` event for each thread, payload `{botId, name, description}`. After the commit notify each thread. (`bot-update.ts:120-210`)

## Build steps

1. `crates/core/src/routines/timezone_move.rs`, pure, with the zone offset as a function argument like its neighbours: `pub struct MovedRoutine<'a> {…}`, `pub fn next_run_after_zone_move(routine, to_zone, now_ms, offset) -> Option<i64>`, `pub fn end_in_zone(ends_at_ms, from, to, offset) -> i64`. Unit tests for Z4 to Z8.
2. `account_timezone.rs`: `pub async fn change_timezone(pool, user_id, timezone: Option<&str>, other: &PreferencePatch, labs: LabsChange, now_ms) -> Result<ZoneMove, _>`; `ZoneMove { space_ids, wake: Vec<(String, i64)> }`.
3. `account_preferences.rs`: `load_account(pool, user)`, `save_patch`, `adopt_timezone`, `bots_to_restyle`, `restyle_bot`.
4. `account_settings.rs`: the environment values of M2 to M6, read once at start, errors stop the start. In `rpc_me_pg.rs`: `pub(crate) trait ModelSummary { async fn of(&self, actor) -> ModelFields }` with the fields listed under Scope. The default implementation answers `needsModel` true unless `AGENT_RUNTIME` is `scripted` or the deployment has a configured model, and the deployment's provider and model. The models plan replaces it.
5. `rpc_me_pg.rs`: `pub(crate) async fn me(pg, context) -> Result<Me, RpcError>` and the two writers.

## Acceptance tests

`bins/api/tests/pg_me_preferences_acceptance.rs`:

1. `me` for a new account: literal comparison of every field. Again after a restart of the router on the same database. (M1-M9)
2. `TICKET_BOARD_ENABLED=true`: `board` is in `labs`, not in `labsAvailable`; a toggle on does not store it. (M2, P3)
3. Two toggles of different features at the same time: both are stored; an unknown stored name survives. (P3)
4. Empty input, `{chatPreferences:{}}`, zone `+02:00`, zone of 65 characters, language `xx`: validation answer, nothing stored. `avatarStyle` alone: 200 and nothing changed. (P1)
5. Language, set and chat choices with a zone in one call; a failure injected into the routine update leaves all of them as before. (P2)
6. A routine `0 9 * * *` in Europe/Berlin due tomorrow, changed to America/New_York: due at 9:00 New York time. To Asia/Tokyo: the first 9:00 Tokyo at or after the old due time. `*/7` minutes: same instant. `45 * * * *` and `0 9 * * 1` together. A one-shot, a watch, an inactive one, an ended one: same instant, new zone. An `endsAt` of 23:59:59.999 keeps its wall clock and its milliseconds. A day with a clock change. (Z4-Z8)
7. Routines in two spaces move, a routine with another zone and one of another person do not; both spaces get the signal `routines`, changed ones a job. (Z2, Z9, Z10)
8. Zone to null and zone set from null: no routine changes. (Z2)
9. Restyle: own unpinned bots in two spaces change and each thread has one `bot.updated`; a pinned bot and another member's bot do not. A second save with the other set while the first runs: at the end all carry the second one. (P5)
10. `adoptTimezone` twice with different zones: the first stays; one signal. (A1)
11. Signed out: 401 for all three.
12. Bad `MAX_UPLOAD_SIZE_MB`, bad `RAKAZO_NAV_LINKS`, a link whose decoded path is a reserved one: the start is refused with the texts of M3, M4.

## Traps

- `chatPreferences` may be given with only one key; the others stay. An absent key is not null.
- The order of `labs` is the order of the feature list, not of the stored array.
- `nextRunAt` columns have no time zone in the deployed database; compare instants, never texts.
- `uneven_interval` counts `*/7` minutes as uneven and `*/15` as even: do not decide by "has a step".
- The answer of `preferences/update` must be read after the commit on a new connection state, not built from the input.

## Open points

- The model fields and the experiments have no Rust source yet; the trait and the two false values are placeholders that the coordinator must track. Report them in the close-out.
- `sandboxKindCapabilities` (host computer offered or not) has no shared Rust table; TOOL-20 makes it (`crates/computers/src/kinds.rs`). Take it from there or, before that, add a two-column `match` in `account_settings.rs`.
