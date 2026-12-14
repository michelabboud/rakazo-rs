# ORG-1 · Change signals, security log, audit rule, cross-space transactions

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T6, TOOL-1 (`crates/db/src/audit_events.rs`, the one writer of `audit_events`), MEM-1 (`crates/db/src/space_changes.rs`, the one owner of the signal `space-changes`). ACC-1 runs right after this package |
| Grade | **B**. Every later ORG package uses it; A7 to A10 decide who can read an audit row and need a deep read |
| Size | no procedure; 3 new modules, 2 extended; about 650 new lines |
| Files you may create or edit | create `crates/db/src/change_signals.rs`, `crates/db/src/security_events.rs`, `crates/db/tests/pg_org_foundation.rs`, `bins/api/src/rpc_effects.rs`; extend `crates/db/src/audit_events.rs` (A6 to A10), `crates/db/src/space_changes.rs` (scope names) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod change_signals;` `pub mod security_events;` · `bins/api/src/lib.rs`: `mod rpc_effects;` |

## Scope

1. Publishing the roster and the organization signal.
2. Writing `security_events`, and the audit event that follows from one.
3. Which organizations get an audit row, and the rule for vault items.
4. The tables that say which procedure sends which signal and which security event, and the one function that reads them.
5. A transaction that may read across spaces, with retry.

Not in it: the call of that function from the procedures and the rest of the 49 security entries (ACC-1: its middleware is the **only** caller; a handler never calls it); the signal `space-changes` itself (MEM-1); the insert into `audit_events` (TOOL-1); reading or pruning the audit log (ACC-2); the stream `notifications/subscribe` (MSG-24, it uses the topic names of this package); named leases (MTG-1).

## Today in Rust

- TOOL-1: `AuditEvent`, `record(pool, event)`, `record_in(tx, event)`. Organization and space name are read from `spaces` in the statement. Keep these names and every existing call.
- MEM-1: `space_changes::publish(pool, scope, kind)`, `pages_scope`. If a name differs in main, use the one in main.
- `bins/api/src/rpc_bots2.rs` `record_webhook_reveal` writes both event tables by hand. Leave it; ACC-1 looks at it.
- `crates/logging/src/redaction.rs` `redact_bindings` is the port of the TS redaction. Reuse it.
- `bins/api/src/auth_session_space_pg.rs` `set_workspace_lookup_context` shows how a cross-space read sets its context and checks that the database granted it. `rakazo_db::system_tx` from the foundation step (`00-common.md`) generalises it; do not edit that file or create a second `system_tx.rs`.

## Tables

`security_events`: `id` text, `type` text, `userId`, `spaceId`, `ip`, `userAgent` text null, `metadata` jsonb, `createdAt`. `audit_events`: columns as TOOL-1 lists them. Neither has a foreign key, so a row outlives what it names; the database refuses updates and deletes. Read: `member.role`, `spaces.organizationId`, `spaces.name`, `spaces.deletingAt`, `"user".email`. Nothing sealed.

## Behaviour

**Signals.** One signal is `SELECT pg_notify('rakazo_events', $1)` with the JSON text `{"topic":…,"payload":…}`.

| Id | Rule | TS file:line |
|---|---|---|
| S1 | Roster change for spaces: topic `roster-space:<spaceId>`, payload `""`, one per space. For people: topic `roster-user:<userId>`, payload `""`, one per person. | `packages/db/src/bots/roster-changes.ts:19-20, 35-39` |
| S2 | Organization change: topic `organization-changes:<userId>`, payload `""`, one for every member whose `role` is not `guest`, plus the extra people the caller names; each person once. The member list is read after the commit, in a system transaction. | `packages/db/src/spaces/organization-changes.ts:12, 28-39` |
| S3 | Scopes of MEM-1's signal besides a space id and `pages:<userId>`: `deployment:model`, `preferences:<userId>`, `vault:<userId>`. | `packages/db/src/spaces/space-changes.ts:9-14` |
| S4 | Roster and organization signals go out after the commit and never change the answer of a call. While the database is unavailable the publish is repeated in the background for up to 15 seconds, then given up with one warning that names the source, not the ids. | `roster-changes.ts:22, 39-44`; `organization-changes.ts:10, 40-45` |
| S5 | After a procedure **succeeds**, the roster signal of this table is sent. Actor's space only: `bots.create`, `botAvatars.createDesigner`, `bots.importCreate`, `bots.importMany`, `bots.importGroups`, `bots.createFromTemplate`, `bots.duplicate`, `bots.reorder`, `bots.update`, `bots.restoreInstructions`, `bots.setComputer`, `bots.archive`, `bots.restore`, `bots.remove`, `bots.rotateWebhookSecret`, `bots.ensureWebhookSecret`, `onboarding.firstBot`, `groups.create`, `groups.duplicate`, `groups.update`, `groups.archive`, `groups.restore`, `groups.remove`, `botSections.create`, `botSections.update`, `botSections.remove`, `externalConversations.updatePolicy`. Actor as a person only: `organizations.create`, `organizations.remove`, `threads.markRead`, `threads.markUnread`, `threads.snooze`, `spaces.create`, `organizations.invitations.accept`. | `apps/api/src/bots/roster-procedures.ts:25-58, 69` |
| S6 | `spaces.rename`, `spaces.remove`, `spaces.members.leave`: the space named in the input, and the actor. `spaces.members.add`, `spaces.members.remove`: that space, the actor and `input.userId`. `organizations.members.remove`: the actor and `input.userId`. `spaces.invites.accept`: the space id of the **answer**, and the actor. | 59-77, and `namedSpace` above line 25 |
| S7 | Space signals to the actor's space after success: `artifacts.create/markUp/remove` → `artifacts`; `routines.create/update/remove` → `routines`; `routines.testRun`, `threads.sendWithRoutines`, `threads.react`, `threads.endCall`, `threads.followUp`, `skills.testRun` → `runs`; `threads.setPin`, `threads.clear` → `messagePins`; `bots.restore`, `bots.remove` → `runs` and `routines`. | `apps/api/src/spaces/space-change-procedures.ts:8-27` |
| S8 | Order after a success: security event (awaited), roster signal, space signals (not awaited). A failed call sends nothing. | `apps/api/src/routes/context.ts:706-715` |

**Security log and audit rows.**

| Id | Rule | TS file:line |
|---|---|---|
| A1 | A security event writes one `security_events` row and one structured log line `security.event`, then, if it has a user and is not of type `auth.sign_in.failed`, `auth.sign_up.failed`, `egress.refused`, `rate_limit.hit` or `deployment.settings.changed`, the audit event of A5. | `packages/db/src/account/security-events.ts:38-45, 70-134` |
| A2 | Lengths: `userId`, `spaceId` 128; `ip` 64; `userAgent` 512; longer is cut, empty becomes null. | 73-80, 152-154 |
| A3 | Metadata keeps at most 16 keys, in the given order. A key longer than 64 characters, or one that contains (any case) `content`, `message`, `prompt`, `body`, `text`, `answer`, `instruction`, `password`, `passwd`, `secret`, `token`, `cookie`, `authorization`, `credential`, `apikey`, `api_key`, `code` or `email`, is dropped. Values: text cut to 200, boolean, null, finite number; anything else is dropped. Then `redact_bindings`. | 52-56, 136-150 |
| A4 | A failed write is logged (`security.event.write_failed`) and the call goes on. The audit event still gets its own attempt. | 90-99 |
| A5 | The audit event of a security event: action = type, actor = the user, target type = `metadata.kind` if it is text, space = the event's, metadata the same. `auth.account.delete_requested`, `auth.account.deactivated` and `auth.account.reactivated` have actor type `system` with label `metadata.by` (else `system`) and target `user`/id. `metadata.by = "operator"` makes the actor `system`/`operator`. For `kind = vault_credential` the event carries the user as vault owner (A8). | 100-133 |
| A6 | For rows without a space: `actorLabel` = the user's email at that moment (user), or the given label; `targetLabel` = the given label, or for a non-user actor with a `user` target that person's email; `spaceName` = given, else the current name, else null. Same lengths and metadata rule as for rows with a space. | `packages/db/src/account/audit-events.ts:199-217, 235-237` |
| A7 | **Which organization gets the row.** An explicit organization id: only that one. Else a space: its organization. Else, for a person without a space: one row in every organization where they are not `guest`. No organization found: nothing is written. | 145-151, 184-198 |
| A8 | Target type `vault_credential` or `bot_secret` without explicit organization: the vault owner is the given `userId`, else the person the event is about. They are an *outsider* if they have no membership in the space's organization or role `guest`. For an outsider the row in the space's organization is *withheld*: `targetLabel` null, metadata only the keys `procedure`, `kind`, `scope`, `tool`. | 66-67, 154-172, 218-226 |
| A9 | With `metadata.scope = "account"` the item is the owner's own. A **user's** own action is written only to the oldest organization they own (or, if they own none, withheld in the space's). A **bot's** use is written to the space's organization, and for an outsider also to the oldest organization they own, there with `spaceName` null. Both rows get the same `createdAt`. | 158-183, 187-197, 216, 228-231 |
| A10 | "Oldest organization they own": live (default space not being deleted), role contains the part `owner`, smallest `member.createdAt`. | `packages/db/src/billing/billing.ts:424-447` |
| A11 | `record_in(tx, …)` writes in the caller's transaction and returns the error: the change and its record succeed or fail together. | `audit-events.ts:113-122` |
| A12 | The events of the procedures in scope of ORG packages: `organizations.vault.signIn` → `credential.changed`, kind `organization_login_session`, field `loginId`; `organizations.vault.revokeSession` and `organizations.vault.remove` → `credential.deleted`, same kind, `loginId`; `vault.put` → `credential.changed`, kind `vault_credential`, fields `scope`, `destination.name` (key `name`); `vault.remove` → `credential.deleted`, kind `vault_credential`, `scope`, `name`; `botSecrets.put` → `credential.changed`, kind `bot_secret`, `botId`, `destination.name`; `botSecrets.remove` → `credential.deleted`, kind `bot_secret`, `botId`, `name`; `agentSecrets.put` → `credential.changed`, kind `agent_secret`; `agentSecrets.remove` → `credential.deleted`, kind `agent_secret`, `id`; `spaceSettings.setOverride` → `approval.policy.changed`, `setting`, `enabled`. Metadata starts with `procedure` (dotted name), then `kind`, then the fields that are text, boolean or null. The other entries of the table are added by ACC-1. | `apps/api/src/auth/security-audit.ts:19-136, 173-202` |
| A13 | An answer with `removed: false` records nothing. | 182 |

**Cross-space transactions.**

| Id | Rule | TS file:line |
|---|---|---|
| X1 | A conflict (SQLSTATE `40001` or `40P01`, also at commit) runs the whole operation again, three attempts in all; then the error goes up. | `packages/db/src/database/transaction-retry.ts:11-12, 31-57` |
| X2 | A transaction lock on a name is `pg_advisory_xact_lock(hashtextextended(<name>, 0))`, held to the end of the transaction. Same form as TS, so both servers exclude each other. | `packages/db/src/spaces/organization-members.ts:418-422` |

## Access

No procedure. `system_tx::begin` gives a transaction that row security does not narrow, so **every query on it names the user, space or organization itself**. Its doc comment says so.

## Transactions and order

`system_tx::begin`: `BEGIN ISOLATION LEVEL …` → context `DbContext::system(reason)` through `LOCAL_SETTINGS_SQL` with the bypass key of the pool's connection (`rls_bypass_key(Some(&pool.connect_options().to_url_lossy()))`) → `SET LOCAL TIME ZONE 'UTC'` → `SELECT app_rls_bypass()`; not true for a caller that row security narrows: a configuration error. Signals and the log writes outside a transaction run on the pool after the commit.

## Build steps

1. Verify `rakazo_db::system_tx` from the foundation step (`00-common.md`): `pub enum Isolation { ReadCommitted, Serializable }`; `pub async fn begin(pool, reason: &str, isolation) -> Result<Transaction<'_, Postgres>, sqlx::Error>`; `pub fn is_conflict(&sqlx::Error) -> bool`; `pub const MAX_ATTEMPTS: usize = 3`; `pub async fn lock_name(tx: &mut PgConnection, name: &str) -> Result<(), sqlx::Error>`. Do not create a second `system_tx.rs`; if any of these helpers is missing from the foundation module, extend it without breaking existing callers.
2. `audit_events.rs`: add to `AuditEvent` the optional fields `organization_id`, `vault_owner_id`, `space_name`, with a default that leaves every existing call as it is. The choice of A7 to A9 is one pure function `fn destinations(facts: &Facts, event: &AuditEvent) -> Vec<Destination>` over values that one statement reads; `record` and `record_in` insert what it returns. The reads of other organizations run in the system context.
3. `security_events.rs`: `pub struct Caller { pub ip: Option<String>, pub user_agent: Option<String> }`; `pub struct SecurityEvent<'a> { kind: &'a str, user_id, space_id, caller, metadata }`; `pub async fn record(pool, event)` (never fails, A4) and `pub async fn record_in(tx, event) -> Result<(), sqlx::Error>` (the row only); `pub fn event_metadata(Map) -> Map` (A3). If `audit_events.rs` has its own metadata filter, make both use this one. Unit tests for A3 with every banned word and the 17th key.
4. `space_changes.rs`: add, if missing, `vault_scope(user_id)`, `preferences_scope(user_id)`, `DEPLOYMENT_MODEL_SCOPE`.
5. `change_signals.rs`: `pub fn roster(pool: &PgPool, spaces: &[&str], users: &[&str])` and `pub fn organization(pool: &PgPool, organization_id: &str, also: &[&str])` spawn the publish and return at once; `pub async fn organization_now(…)` waits (for callers outside a request and for tests). One private `publish_with_retry(pool, source, Vec<(String, String)>)`: repeats on connection errors with 250 ms doubling to 2 s until 15 s have passed on a monotonic clock.
6. `bins/api/src/rpc_effects.rs`: `pub(crate) async fn after_success(pool, caller: &Caller, actor: &Actor, procedure: &str, input: &Value, output: &Value)` with the static tables of S5 to S7 and A12, and `pub(crate) fn caller(headers, client_ip) -> Caller`. Until ACC-1 is in, only the tests call it: `#[allow(dead_code)]` with the words "called by call_events.rs (ACC-1)". Unit tests: 41 roster and 16 space entries, every name exists in the procedure registry, S6 takes ids from the right place.

## Acceptance tests

`crates/db/tests/pg_org_foundation.rs`, `#[ignore = "requires TEST_DATABASE_URL"]`; the listener is a second connection with `LISTEN rakazo_events`.

1. `roster` for two spaces and one person: three envelopes with the exact topics and payload `""`. (S1)
2. `organization_now` for an organization with owner, admin, member, guest, and an extra person who is also a member: owner, admin and member get one signal each, the guest none, the extra person exactly one. (S2)
3. `space_changes::publish` with `vault_scope("u1")`: topic `space-changes:vault:u1`. (S3)
4. `after_success` for `spaces.members.add`, `organizations.members.remove`, `spaces.invites.accept` sends the topics of S6; for an unknown procedure none. (S5 to S8)
   A security event of a full member in a space: one `security_events` row, one `audit_events` row in the space's organization with e-mail, space name and outcome. A failed sign-in: no audit row. (A1, A5, A6)
5. An event without space of a person who is owner in one organization, member in the second and guest in the third: two audit rows. With an explicit organization id: one. (A6, A7)
6. Item of a Space vault by a guest: one row in the space's organization, no label, metadata only the four keys. (A8)
7. Account vault item: the owner's own action → one row in their oldest organization only, none in the space's; a bot's use for a guest → two rows with equal `createdAt`, the second without a space name. (A9, A10)
8. `record_in` of both modules, with two destinations, followed by a rollback leaves no row. `vault.remove` with the answer `{"removed": false}`: no event. (A11, A13)
9. The tests of TOOL-1 that read `audit_events` pass unchanged. (step 2)
10. Two `Serializable` transactions that conflict: the second gets an error for which `is_conflict` is true; a repeat succeeds. (X1)
11. `lock_name` blocks a second transaction that uses the TS statement text with the same name. (X2)

## Traps

- `role` can hold several values separated by commas. Use `space_owner_role_sql!` for the owner part; TS itself compares `guest` as the whole value (`role <> 'guest'`), so do that for guests.
- The payload of a signal is `""`, not `null` and not a missing key. The listener treats an empty payload of a space topic as "anything may have changed".
- `metadata.name` of `vault.put` comes from `destination.name`; the key in the metadata is the **last** part of the path.
- The client address comes from the existing client-ip layer (`client_ip::resolve_client_ip`), not from a header read by hand.
- Procedure names are spelled with dots (`organizations.vault.signIn`), the Rust path with slashes.

## Open points

- The retry delays inside the 15 seconds are my choice; TS takes them from a shared helper I did not port one to one.
