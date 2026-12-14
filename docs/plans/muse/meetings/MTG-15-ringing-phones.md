# MTG-15 · Ringing the person's phones

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MTG-14 (`CallRinger`), decision on HTTP/2 (see Open points) |
| Grade | **C** (stored device tokens, outside keys). Cases 1-7 are written by Ari or Opus before the run |
| Size | 1 procedure, 2 outside services; about 900 new lines |
| Files you may create or edit | create `crates/db/src/call_push_devices.rs`, `crates/adapters/src/calls/{mod.rs,apns.rs,expo_call_push.rs}`, `bins/api/src/rpc_call_push_pg.rs`, `bins/api/tests/pg_call_push.rs`, `crates/adapters/tests/call_push.rs` |
| Shared lines | `lib.rs` of db, adapters, api: one module line each · `pg_procedures.rs`: `notifications/registerCallPush` · API and worker `main.rs`: build the ringer and give it to MTG-14 |
| Mount | The path is in `bins/api/src/rpc_mail2.rs`. In PostgreSQL mode the new handler answers **at the existing route line** (guide, section 4: one line there chooses by mode). A second router with the same path stops the server at start. The memory handler stays. |

**V** = `packages/adapters/src/notifications/push-token-store.ts`, **E** = `packages/adapters/src/notifications/expo-push.ts`, **X** = `packages/adapters/src/calls/apns-voip.ts`, **K** = `packages/contracts/src/threads/threads-rpc.ts`.

## Scope

`notifications/registerCallPush`; the store of call devices; ringing over Apple's call push and over Expo; what happens to a device at sign-out.

Not in it: the general notifications (`registerPush`, `unregisterPush`, alerts, receipts) and the table `push_registrations`. They belong to the account and notifications area.

## Today in Rust

`bins/api/src/rpc_mail2.rs` `notifications_register_call_push` keeps tokens in memory. Nothing sends. Reuse `rakazo_auth::secret_seal::{seal_secret, open_secret}`, the contract check `validate_register_call_push_schema`, `crates/adapters/src/safe_http.rs`.

## Tables

`call_push_devices`: `id` (SHA-256 hex of the device id), `expoTokenDigest` unique null, `voipTokenDigest` unique null, `userId, sessionId, ciphertext, updatedAt`. `ciphertext` = secret seal of the JSON registration, record id `call-push:<id>`. The row goes by cascade with the person; `sessionId` has **no** foreign key, so V8 must delete it. `session`: read and locked.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| V1 | Input: device UUID, `ios` or `android`, Expo token 8 to 512 without spaces, VoIP token 64 to 200 hex; an Expo token, or on iOS a VoIP token, must be there. | K:295-310 |
| V2 | No session id: 401. The session ended meanwhile: 401 "Unauthorized". | `apps/api/src/routes/account.ts:652-664` |
| V3 | One transaction, retried on conflict. Advisory locks (joined form) in this order: `push-device:<id>`, `push-expo:<digest>`, `push-user:<user>`, `push-voip:<digest>`. | V:69-79 |
| V4 | The session must belong to the person and be unexpired; its row is locked `FOR UPDATE`. | V:80-83 |
| V5 | The new registration is laid over the previous one of the **same person**; another person's previous values are dropped. | V:84-91 |
| V6 | A token has one owner: other rows with the same Expo or VoIP digest are deleted. Then insert or replace by `id`. This order matters: both digests are unique. | V:103-119 |
| V7 | Removing a bad token: under the device lock; only the token that failed, and only if it is still the stored one; no token left → the row goes. | V:141-199 |
| V8 | Session end deletes its devices. A password change moves them to the new session, if that is alive, else deletes them. | V:316-340 |
| V9 | Ring: for each device of the person, at the same time, one failure never stops another: not past the expiry, session alive, and the device row read **again** unchanged just before sending. | E:222-241 |
| V10 | iOS: VoIP push first; sent → done. Otherwise, and on Android, the Expo push. Android gets a data-only push. | E:242-257 |
| V11 | Stop ringing goes to Android only. | E:227-228 |
| V12 | Apple: host by environment, path `/3/device/<token>`, topic `<bundle>.voip`, type `voip`, priority 10, expiration, body of X:169-175 (name cut at 100). 10 s limits, answer at most 4 KiB. | X:20-62, 101-128, 154-179 |
| V13 | Apple's sign-in token: ES256, key id and team id, kept 50 minutes. | X:81-99 |
| V14 | 410 or `Unregistered` → token invalid. `BadDeviceToken`, `DeviceTokenNotForTopic` → invalid only when this client delivered a push within 24 h; otherwise only logged. | X:64-67, 129-150 |
| V15 | Expo: payload of E:68-94, `ttl` = rest of the ring; nothing is sent when it is 0. Retries after 1 s and 2 s on 429, 5xx and `MessageRateExceeded`, never past the end of the ring. Answer at most 64 KiB. `DeviceNotRegistered` → token invalid. | E:20-34, 287-316 |
| V16 | Both tokens' failures are stored once, against the revision that was read. | E:258-267 |
| V17 | No call device at all and not a stop: the general registrations of the person are rung without buttons (data as V15). The read of `push_registrations` comes from its owner; until then nothing. | E:270-284 |
| V18 | Settings `APNS_VOIP_KEY_ID`, `_TEAM_ID`, `_PRIVATE_KEY` all or none ("… must be configured together."), `_ENVIRONMENT` `sandbox` or `production` (default), `_BUNDLE_ID`. Wrong: the server does not start. | `packages/adapters/src/calls/apns-voip-config.ts:6-27` |

## Access

A person registers only their own session's device. Tokens leave the store only towards the two services; no procedure returns them. Log lines carry status and reason, never a token.

## Transactions and order

V3 to V6 one transaction. Sealing costs time (scrypt): do it on a blocking thread; the locks stay held meanwhile, as in TS. Sending happens outside any transaction and never delays the caller of MTG-14.

## Build steps

1. `call_push_devices.rs`: `save`, `devices`, `remove_token`, `end_session(user, session, next)`.
2. `apns.rs` with an injected transport; JWT with `ring` or `jsonwebtoken`, whichever the crate already has.
3. `expo_call_push.rs` with an injected base address. 4. The ringer that joins them (V9-V11, V16). 5. Handler.

## Acceptance tests

1. Register, register again with the other token only: both stay. (V5) 2. Another person registers the same device or the same token: one row, only their data. (V5, V6)
3. Two registrations with crossed tokens at once, 50 rounds: no deadlock, each token once. (V3)
4. Session ends before and during the registration: 401, no row. (V4) 5. Sign-out and password change. (V8)
6. Remove a token while a new one is registered: the new one stays. (V7)
7. Tokens unreadable in the raw row; a damaged row is an error, not "no device"; nothing in logs.
8. Ring: every path of V9-V11 and V16 with two fake services; a slow service delays nothing.
9. Apple answers of V14 with and without an earlier delivery. 10. Expo retries end with the ring. (V15)
11. Settings of V18. 12. Signed out: 401; input limits of V1.

## Traps

- V14: one wrong setting makes Apple refuse **every** token; without the 24-hour rule all devices would be lost.
- The digest columns are compared in the database; never log them either.
- The sealed JSON uses the TS field names; TS and Rust read the same rows.

## Open points

- Apple accepts only HTTP/2. `h2` is not in `Cargo.lock` and `reqwest` is built without `http2`. The coordinator must allow the feature before the run; otherwise build all but the Apple transport and report it.
- `end_session` must be called by the sign-in area at sign-out, at revocation and at password change (`apps/api/src/auth/session-hooks.ts:65-85`).
