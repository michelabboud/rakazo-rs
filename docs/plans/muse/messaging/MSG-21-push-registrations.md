# MSG-21 · Phones that want notifications

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T3 (the PostgreSQL allow list). MTG-15 for the table functions of `call_push_devices`, if it landed first |
| Grade | **C** (device tokens are secrets, rules follow the session). Tests E1–E14 are written before the run by Ari or Opus |
| Size | 2 procedures; about 450 new lines without tests |
| Files you may create or edit | create `crates/db/src/push_registrations.rs`, `bins/api/src/rpc_push_pg.rs`, `bins/api/tests/pg_push_registrations.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod push_registrations;` · `bins/api/src/lib.rs`: `mod rpc_push_pg;` · `bins/api/src/pg_procedures.rs`: `notifications/registerPush`, `notifications/unregisterPush` · `bins/api/src/rpc_mail2.rs`: the two match arms at 1059–1064 call the new file in PostgreSQL mode |

**P** = `packages/adapters/src/notifications/push-token-store.ts`. **A** = `apps/api/src/routes/account.ts`.

## Scope

`notifications/registerPush`, `notifications/unregisterPush`, and the functions every other area uses for a person's registered devices: list, remove one token, remove all, end or move a session.

Not in it: sending (MSG-22); phones that ring (`registerCallPush`, MTG-15); the live status card (MSG-23); importing the old token file of the TypeScript server (`importLegacy`, P:225-226). That file is read by the TypeScript server at its start; by the time Rust runs alone, every live registration is in the table. Do not build it.

## Today in Rust

- `bins/api/src/rpc_mail2.rs:2091-2147` answers both from the process-wide demo store and already checks the input and the session. Memory mode keeps it.
- No Rust code reads or writes `push_registrations`.
- Reuse `rakazo_auth::secret_seal::{seal_secret, open_secret}`, the key every sealed field uses.

## Tables

- `push_registrations`: key (`userId`, `tokenDigest`); `tokenDigest` is unique on its own; `sessionId`, `ciphertext`, `presentation` (null or `android_sender`), `updatedAt` (written by the code on insert and update).
- `call_push_devices`: only `sessionId` and deleting rows of a session, here.
- `session`: read and locked.

## What the database does itself
- `push_registrations` refers to the person with cascade, but not to the session: nothing removes a registration when its session row goes. No trigger copies or cleans registrations; the code here does.
- Row security gives `push_registrations` and `call_push_devices` only a system policy: open a system context (`crates/db/src/row_security.rs`) with a reason, else the rows are simply not visible.
- `updatedAt` has no default in either table.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| E1 | `registerPush` input: `token` 8 to 512 characters without white space (`^\S+$`), `presentation` optional, only the value `android_sender`. | `packages/contracts/src/threads/threads-rpc.ts:312-321` |
| E2 | A caller without a session (API credential) gets `UNAUTHORIZED`. | A:665-667 |
| E3 | The token is trimmed; the digest is lower-case hex SHA-256 of the trimmed token. The token is sealed with record id `push-token:<userId>`. The value is never logged; logs name the digest. | P:236-249 |
| E4 | In the transaction the session row must exist for this person with `expiresAt` later than the database's now, locked `FOR UPDATE`. If not: `UNAUTHORIZED` with message `Unauthorized` and nothing is stored. The lock makes a sign-out that runs at the same moment wait, then remove what was stored. | P:267-272; A:675-679 |
| E5 | One device token belongs to one account: rows with this digest of any other person are deleted. | P:281-290 |
| E6 | One session is one device: this person's rows of the same session with another digest are deleted. | P:281-290 |
| E7 | Then insert or update by (`userId`, `tokenDigest`): `ciphertext`, `sessionId`, `presentation` (absent → null, so registering again without it clears it). Answer `{"ok":true}`. | P:273-277, 291-295; A:680 |
| E8 | `unregisterPush` with a session: end this session's registration (E10 without a next session) and this session's live status card (MSG-23; until it exists, nothing). The person's other devices keep theirs. | A:682-691 |
| E9 | `unregisterPush` without a session: all registrations of the person are removed. Both answer `{"ok":true}`, also when there was nothing. | A:692-693 |
| E10 | End a session, no next session: delete this person's and session's rows from `call_push_devices` and `push_registrations`. | P:321-323, 336 |
| E11 | End a session with a next one (password change, replaced session): the next session alive for this person → both tables' rows move to it; not alive → both are deleted. | P:324-335 |
| E12 | Remove: all of a person, or one digest of a person. | P:303-314 |
| E13 | List: token (opened), session id, presentation. A row that does not open is an error of that call in TS; here: skip the row, warn with the digest, so one damaged row does not silence the person's other phones. State this difference in the report. | P:201-214 |
| E14 | The session hooks: after a session was deleted → E10; after it was replaced → E11; before an account is deleted → E12 for all. A failure is logged and never fails the sign-out or the deletion. | `apps/api/src/auth/session-hooks.ts:39, 69-71, 77-81` |

## Access

Both procedures act only on the caller's own account; no space or role is involved. `userId` and `sessionId` come from the authenticated request, never from the input. The functions E10–E13 are system functions for other server code and are not reachable over RPC with a chosen person.

## Transactions and order

Every writer takes advisory locks in this order, with the joined form `pg_advisory_xact_lock(hashtextextended('<namespace>:<key>', 0))`: `push-token:<digest>` (registration only), then `push-user:<userId>`. TypeScript uses the same keys on the same database. Registration order: seal → begin → both locks → session row `FOR UPDATE` → deletes of E5 and E6 → upsert → commit. Serialization failures and deadlocks (`40001`, `40P01`) repeat the whole transaction: reuse the retry helper in `crates/db` if there is one, at most 3 tries in all; a handover of a phone between two accounts can meet a row lock of the other account.

## Build steps

1. `push_registrations.rs`: `pub struct PushDevice { token: SecretString-like, digest: String, session_id: String, android_sender: bool }` whose `Debug` shows only the digest. Functions `register(pool, key, user, session, token, android_sender) -> Result<(), RegisterError>` with `RegisterError::{SessionEnded, Database}`, `list`, `remove(user, Option<digest>)`, `end_session(user, session, next: Option<&str>)`.
   If `call_push_devices.rs` of MTG-15 exists, its `end_session` covers that table: then give both an inner function that takes `&mut PgTransaction` and call both in one transaction. If it does not exist, put the two statements here and say so.
2. `rpc_push_pg.rs`: parse with the existing input types, call, map.
3. `rpc_mail2.rs`: in PostgreSQL mode the two arms call step 2. No path may reach the demo store.
4. Hooks (E14): find the sign-out, revoke, password change and account deletion code in `bins/api/src/auth*.rs`. These files belong to the sign-in area: do not edit them. List in the report, with file and line, where `end_session` and `remove` must be called.

## Acceptance tests

`bins/api/tests/pg_push_registrations.rs`, all against PostgreSQL:

1. Register: row with the right digest, sealed value opens to the token, the plain token appears in no column. (E3, E7)
2. Input limits: 7, 8, 512, 513 characters, inner space, unknown presentation. (E1)
3. A caller without a session; an expired session; a session of another person: `UNAUTHORIZED`, no row. (E2, E4)
4. Registering again with `presentation`, then without: null. (E7)
5. The same phone signs in with another account: one row, the new person's. (E5)
6. A rotated token in the same session: one row; a second session keeps its own. (E6)
7. Unregister with a session: only that session's row goes, in both tables. (E8, E10)
8. Unregister without a session: all go. (E9)
9. Move to a live session, to an expired one, to one of another person. (E11)
10. Registration and sign-out at the same time, both orders, 20 rounds: no row survives whose session is gone. (E4)
11. Two people register the same token at the same time, 20 rounds: one row, no error reaches the caller. (E5)
12. A row with a damaged ciphertext: list returns the others. (E13)
13. `format!("{:?}")` of a device holds no token. (E3)
14. Memory mode answers as before.

## Traps

- The digest is taken after trimming, the input rule forbids white space anyway: keep both, TypeScript rows were written that way.
- `expiresAt` is compared with the database clock, not the server's.
- E5 deletes rows of another person: that is meant, the phone has changed hands.

## Open points

- Who calls the hooks of E14 in the sign-in code: one small change there after this package. Until then MSG-22 drops registrations of ended sessions when it sends (T11 there).
