# ACC-13 · Pairing a computer or phone with an account, and ending it

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 (`AccountPg`, security events). If they are in main: PAG-9 (page apps), MSG-21 (push registrations), MTG-15 (call devices), MSG-23 (live cards); see E6 |
| Grade | **C** (device credentials, sign-in): acceptance tests 1 to 12 and 14 exist before the run |
| Size | 6 HTTP routes, 2 sign-in hooks; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/db/src/paired_devices.rs`, `bins/api/src/paired_devices.rs`, `bins/api/src/http_body.rs`, `bins/api/src/session_end.rs`, `bins/api/tests/pg_paired_devices_acceptance.rs`; edit `bins/api/src/auth_store_pg.rs`, `bins/api/src/auth_store_pg_registration.rs` (only the calls of step 4) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod paired_devices;` · `bins/api/src/lib.rs`: `mod paired_devices; mod http_body; mod session_end;` · `bins/api/src/app.rs`: one `nest` of the routes in PostgreSQL mode · `bins/api/src/auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: the six paths with the reason "answers its own sign-in or device credential" · `pg_procedures.rs`: the paths, if it lists routes |

## Scope

`POST /api/devices/pair`, `GET /api/devices`, `GET /api/devices/connect` without an upgrade, `POST /api/devices/self/session`, `DELETE /api/devices/self`, `DELETE /api/devices/:deviceId`. What happens to paired devices, page apps and registered phones when a sign-in ends or is replaced (one place for all of them, E6). The repository that ACC-14, 15, 16 and 24 use.

Not in it: the live connection and forwarding (ACC-14), routing a browser through a computer (ACC-15), what a phone may do (ACC-16). Deleting an account calls `revoke_all` (ACC-25).

## Today in Rust

- Nothing. `crates/contracts/src/devices.rs` has the paths (12-19) and the types `UserDevicePairRequest` (123), `UserDevicePairResponse`, `UserDeviceList` (158), `UserDeviceSummary`, `UserPhoneSummary`. Reuse them.
- `bins/api/src/auth_guard.rs`: `ProductSessionGuard::resolver()`, `ActorContext.session_id`; `auth_guard/origins.rs` `TrustedOrigins`.
- `crates/db/src/security_events.rs` (ORG-1), `crates/db/src/space_changes.rs`, `rakazo_db::system_tx` (foundation).

## Tables

- `user_devices`: `id`, `userId`, `name`, `platform`, `kind` (`computer`, `mobile`), `tokenHash` unique, `sessionId` null, `createdAt`, `lastSeenAt` null, `revokedAt` null, `revokedBy` null (`owner`, `device`, `session`).
- `user_device_connections`: `deviceId` key, `connectionId`, `address`, `connectedAt`, `heartbeatAt`.
- Written through the functions of other packages (E6): `page_apps`, `push_registrations`, `call_push_devices`, `work_activity_tokens`, `work_activity_start_tokens`. **None of them, and not `user_devices`, has a foreign key from `sessionId` to `session`.** The database does nothing when a session goes.
- `routines.computerPromptHash`: cleared by the triggers of R4, never written here. `device_grants`: `deviceId`, `action`. `session`: `id`, `userId`, `expiresAt`. `bots.browserEgress` (read: which spaces route through a device).

## Behaviour

TS: **U** = `apps/api/src/auth/user-devices.ts`, **G** = `packages/adapters/src/computers/host/user-device-gateway.ts`, **V** = `packages/adapters/src/devices/registry/paired-device-session-revocation.ts`.

**General**

| Id | Rule | TS |
|---|---|---|
| D1 | The routes exist unless `USER_DEVICES_ENABLED` is off. Values: `true`, `false`, `1`, `0`, absent = on; anything else stops the start. Off: the paths answer like an unknown route. | `apps/api/src/env.ts:373`; `packages/core/src/deployment/env-flag.ts:6-16` |
| D2 | Every answer below `/api/devices` has `cache-control: no-store`. | U:180-183 |
| D3 | Errors are plain JSON `{"error": "<text>"}`, not the RPC envelope. | U:185-264 |
| D4 | A device credential is 64 lower-case hex characters in `Authorization: Bearer …`. The table holds only the SHA-256 in hex. After the look-up the hash is compared again in constant time. | G:54-65, 133-156 |
| D5 | `authenticate(header)`: only a device of kind `computer`, not revoked, whose sign-in still lives (E4). Otherwise none, with the reason `session-ended` when it ended by its sign-in. | G:133-167 |

**`POST /api/devices/pair`** in this order:

| Id | Rule | TS |
|---|---|---|
| P1 | `Origin` present and not trusted: 403 `Forbidden`. | U:186-189 |
| P2 | `Content-Type` does not begin with `application/json`: 415 `Expected JSON`. | U:190-191 |
| P3 | No session: 401 `Unauthorized`. | U:192-194 |
| P4 | Devices whose sign-in ended are released first (E4). | U:195 |
| P5 | Body over 4,096 bytes: 413 `Request too large`. Read with a limit; do not trust `Content-Length`. | U:196-197; `apps/api/src/http/http-body.ts:4-35` |
| P6 | `name` 1 to 128, `platform` `darwin`, `win32`, `linux`, `android`, optional `pairingKey` of 64 lower-case hex characters. Else 400 `Invalid device`. | U:198-199; `packages/contracts/src/devices/user-devices.ts:13-22` |
| P7 | Credential: with a pairing key hex HMAC-SHA256 over the JSON text `["user-device-pair:v1","<userId>","<pairingKey>"]` (no blanks) with the pairing secret; without one 32 random bytes in hex. Pairing secret = hex HMAC-SHA256(encryption key, `rakazo:user-device-pair:v1`), and that hex **text** is the key. | U:200-205; `apps/api/src/app.ts:859-861` |
| P8 | `android` is kind `mobile`, the others `computer`. | U:206-207 |
| P9 | In one transaction under the account's device lock: the session row must still live → else 401 `Unauthorized`. | U:208-217 |
| P10 | The credential exists already: revoked or of the other kind → P11's 409; of another person or another session → phone: 409 `{error:"Pair again", code:"PAIRING_KEY_TAKEN"}`, computer: 401 `Unauthorized`; else the same device is answered again, 201. | U:218-224, 240-256 |
| P11 | 10 not revoked devices of this kind: 409 `Remove a phone before adding another` or `Remove a computer before adding another`. | U:225-226, 240-249 |
| P12 | Insert with the session's id. Event `device.paired {deviceId, platform}` only for a new device. 201 `{deviceId, userId, token}`. | U:227-236, 257-263 |

**Reading and ending**

| Id | Rule | TS |
|---|---|---|
| L1 | `GET /api/devices`: 401 without session; P4; `{devices, phones}`. `devices`: computers, newest first: `deviceId`, `name`, `platform`, `connected` (a connection whose heartbeat is younger than 75 s), `bound` (the connected computer that was paired first, then by id; at most one). `phones`: oldest first, `deviceId`, `name`. | U:266-275; G:455-480, 533-545; `packages/adapters/src/devices/registry/paired-phones.ts:105-117` |
| L2 | `GET /api/devices/connect` without an upgrade: 426 `Upgrade required`. | U:277 |
| T1 | `POST /api/devices/self/session` with device credential and sign-in: one of them missing 401; of different people 403 `Forbidden`. Sets `sessionId` only where it is null, not revoked, kind `computer`. Nothing changed: 204. Changed: the session is read again; ended meanwhile → the device is revoked by `session`, 401; else event `device.tied {deviceId}` and 204. | U:422-459 |
| R1 | `DELETE /api/devices/self` with the device credential: revoked by `device`, 204. Only a computer. | U:461-467, 82-84 |
| R2 | `DELETE /api/devices/:deviceId` with a session: own, not revoked device, any kind: revoked by `owner`, 204. Else 404 `Not found`. | U:469-474 |
| R3 | `revoke_device`: one update with the conditions id, person, `revokedAt IS NULL`, and for `session` also the same `sessionId` that was read. No row: nothing else happens. One row: event `device.revoked {deviceId, by}`; the live connection is closed (hook of ACC-14, until then nothing); every space with a bot of this person that routes through the device gets the signal `browserRouting`. | U:63-110 |
| R4 | Pairing, moving or revoking a **computer** (never a phone) withdraws the owner's permission for routines to use it. **The database does this**: the triggers `user_devices_pair_clears_routine_computer`, `user_devices_revoke_clears_routine_computer` and `user_devices_delete_clears_routine_computer` set `routines.computerPromptHash` to null for this person, in the same transaction. Write no code for it. A change of `sessionId` alone does not fire them. | `packages/db/prisma/migrations/20270104140000_paired_device_kind/migration.sql:7-41` |

**A sign-in ends**

| Id | Rule | TS |
|---|---|---|
| E1 | Sign-out, password reset, "sign out everywhere", a removed session: every not revoked device with that `sessionId` is revoked by `session`. Devices without a session id only when the person has no living session left. | U:112-155 |
| E2 | A session replaced by another one (password change that keeps the caller signed in): the devices move to the new session id; none is revoked. | U:129-135 |
| E3 | Devices, push registrations and live cards run after the session change was committed; a failure is logged (`user device revocation failed`, `user device session update failed`, `push token removal failed`, `push token session update failed`, `live status card removal failed`, `live status card session update failed`) and never fails the sign-out. | `apps/api/src/auth/session-hooks.ts:59-92` |
| E4 | `revoke_signed_out(devices)`: those whose session is gone or expired, and those without one whose person has no living session, are revoked by `session` with the condition "same `sessionId` as read", each with its event. Answers the ids. | V:17-69 |
| E5 | `revoke_all(user)`: every device, one failure does not stop the others; at the end one error `Could not disconnect every computer`. | U:157-175 |
| E6 | Everything that hangs on a session without a foreign key, by event (table below). The order is: page apps in the transaction, then after the commit push and call devices, live cards, paired devices. | `packages/auth/src/index.ts:205-222, 940-975`; `session-hooks.ts:64-92` |

| Table | One session ends | Replaced by another | Password reset, "sign out everywhere", change of password with the others signed out |
|---|---|---|---|
| `page_apps` | PAG-9 `end_session(tx, id)` | PAG-9 `move_session(tx, old, new)` | PAG-9 `end_all(tx, user)`, also when no other session was left |
| `push_registrations`, `call_push_devices` | MSG-21 `end_session(user, id, None)`, which covers both (MTG-15 V8) | the same with `Some(new)` | for each ended session as in column 1, for the kept one as in column 2 |
| `work_activity_tokens`, `work_activity_start_tokens` | MSG-23 `session_ended` (W19) | MSG-23 `session_replaced` | the same |
| `user_devices` | E1 | E2 | the same |

Needing no call: `oauthAccessToken`, `oauthRefreshToken` (foreign key, set to null), `native_calendar_requests` (valid 90 s, every use checks the session), `meeting_calendar_authorizations` (short-lived, every use checks the session), `meeting_calendar_bookings` and `artifacts.meetingSessionId` (a meeting, not a sign-in).

## Access

Pairing, listing and R2: the session's person, for their own devices only; an id of another person is unknown. The device credential alone allows R1 and, with the sign-in of the same person, T1. No space is involved; the reads run in the system context with `userId` in every statement.

## Transactions and order

- Device lock: `pg_advisory_xact_lock(hashtextextended('user-devices:<userId>', 0))` (`packages/db/src/spaces/name-claims.ts:9-11`). Taken first in P9 and in E1/E2. The triggers of R4 then take the routine lock `pg_advisory_xact_lock(hashtext('routine_computer'), hashtext(<userId>))`. So it always comes after the device lock; never take it yourself before.
- Page apps belong into the transaction that deletes or replaces the session: after its commit no page app of an ended session exists, also when the process stops there. The rest follows the commit (E3); the devices' own checks (D5, E4) and the senders' check of the session cover a stop in between.
- E1 collects the ids under the lock, commits, then revokes one by one (each statement is its own condition).
- Times are compared with the database clock.

## Build steps

1. `http_body.rs`: `read_bounded(body, max) -> Result<Option<Bytes>, _>`, `parse_json(bytes) -> Option<Value>`; ACC-14, 15, 18, 20 use them.
2. `crates/db/src/paired_devices.rs`: `pair`, `list_computers`, `list_phones`, `authenticate`, `tie_session`, `revoke`, `sessions_ended`, `session_replaced`, `revoke_signed_out`, `revoke_all`, `bound_connection`.
3. `bins/api/src/paired_devices.rs`: the routes, and `pub(crate) trait LiveDevices { fn close(&self, device_id: &str, reason: Option<RevokeReason>, background: bool) -> BoxFuture<'_, ()>; }` with an empty implementation; ACC-14 supplies the real one.
4. Hooks: find in `auth_store_pg.rs` every place that deletes `session` rows or replaces one session by another (sign-out, revoke one, revoke others, password change, password reset, address change). Each place calls `session_end.rs`: `in_tx(tx, change)` before its commit and `after_commit(state, change)` after it, with `pub(crate) enum SessionChange<'a> { Ended { user, ids: &'a [String] }, Replaced { user, old, new }, AllEnded { user } }`. Nothing else in the sign-in code names a table of E6. The password reset in `auth_store_pg_registration.rs` deletes page apps by itself today: keep the result, use the one function. For a package of E6 that is not in main leave a line `// Seam: <package> <function>` at its place in `session_end.rs`; the package that lands second adds the call there. List the places and the open seams in the report.

## Acceptance tests

`bins/api/tests/pg_paired_devices_acceptance.rs`, through the served router:

1. Pair a computer: 201, the row holds only the hash, one `device.paired`; after a restart `GET /api/devices` lists it with `connected` false. (P7, P12, L1)
2. Same pairing key again in the same sign-in: same id, same token, no second event. The token equals a fixture computed with Node. (P7, P10)
3. Same key in another sign-in of the same person: computer 401, phone 409 with the code. (P10)
4. Refusals in order: foreign origin, text body, signed out, 4,097 bytes, unknown platform, key of 63 characters; each with literal status and body. (P1-P6)
5. Ten computers, the eleventh 409; a phone is still possible. Two pairings at once at nine: one 409. (P11)
6. Sign out: the computers of this sign-in are revoked by `session`, the ones of another sign-in stay. Phone and computer alike. (E1)
7. Password change that keeps the session: devices still paired, tied to the new session. (E2)
8. Session expired without a sign-out: the next list does not show the device, and one event is written. (E4)
9. Device without a session id: stays while another session lives; goes with the last one. `self/session` ties it once; a second call changes nothing; another person's sign-in 403. (T1, E1)
10. A device moved to another session between read and revoke stays. (R3, E4)
11. Remove own device 204, again 404, another person's 404 and untouched. A phone with its credential on `DELETE /self`: 401. (R1, R2, D5)
12. `browserRouting` signal for the space of a bot that routes through the removed computer, none for others. (R3)
13. `USER_DEVICES_ENABLED=0`: the routes answer 404. `maybe`: no start. (D1)
14. A routine with an approved hash: pairing a computer clears it, revoking one clears it, pairing a phone and tying a session do not; another person's routine keeps its own. Read the routine before and after in the database: this proves that the triggers are there and that no statement of this package goes around them. (R4)
15. Every answer has `no-store`; the token is in no log line and only in the 201 of the pairing. (D2, D4)
16. Two sessions with one row each in every table of E6 (leave out tables whose package is not in main). Sign out of one: its rows are gone (live cards: marked as MSG-23 W19 says), those of the other stay. Password change that keeps the caller signed in: the caller's rows carry the new session id, the page apps of the person are gone when the others were signed out. Password reset: none left. Another person's rows never change. (E6)
17. A push registration cannot be removed (a trigger in the test refuses it): the sign-out answers 200, the page apps and devices of the session are gone, one log line. (E3, E6)
18. A test reads from `information_schema` every table with a column `sessionId` without a foreign key and compares it with a list in the test: a table added later must be named there. (E6)

## Traps

- `/api/devices/self` must be registered before `/:deviceId`.
- P10 with a revoked device answers 409, not 401: installed desktop apps depend on the two codes.
- A revoked device keeps its row. The count of P11 and all lists leave it out.
- Deleting a session without `session_end.rs` leaves rows behind that no key removes. Search for every statement on `"session"` that deletes or replaces, the operator commands included (OPS-4 resets a password in its own transaction and calls the same two functions).
- `connected` reads the table, not the process: another API process may hold the connection.

## Open points

- None for TS. In Rust the list of session-ending places (step 4) is to be confirmed by the sign-in area.
