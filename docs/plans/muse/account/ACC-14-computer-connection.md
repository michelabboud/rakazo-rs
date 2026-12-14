# ACC-14 · The live connection of a paired computer, and forwarding between processes

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-13; **a WebSocket crate** (README, decision 2): the coordinator vets it and changes `Cargo.lock` before the run |
| Grade | **C** (device credentials; commands reach a person's own computer): acceptance tests 1 to 10 exist before the run |
| Size | 1 WebSocket route, 2 internal routes, 1 client for API and worker; about 1,300 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/paired_computer/{mod,protocol,hub,forward,client}.rs`, `crates/db/src/device_connections.rs`, `bins/api/src/device_connect.rs`, `bins/api/tests/pg_device_connection_acceptance.rs`; edit `bins/api/src/paired_devices.rs` (the real `LiveDevices`) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod paired_computer;` · `crates/db/src/lib.rs`: `pub mod device_connections;` · `bins/api/src/lib.rs`: `mod device_connect;` · `app.rs`: the route and the two internal routes · `bins/api/src/main.rs`: create the hub, close it at shutdown · `bins/worker/src/main.rs`: create the client · `auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: the two internal paths |

## Scope

`GET /api/devices/connect` with an upgrade; `POST /internal/user-devices/request`; `POST /internal/user-devices/disconnect`; the client `PairedComputers` with which API and worker send a request to a person's computer.

Not in it: pairing (ACC-13), the relay for browser traffic (ACC-15), the bot tools (ACC-24), the desktop app (it exists and is not changed: the messages below are its wire format).

## Today in Rust

Nothing. axum is built without `ws`. Reuse `crates/db/src/paired_devices.rs` (ACC-13), `bins/api/src/http_body.rs` (ACC-13), `crates/contracts/src/devices.rs`.

## Tables

`user_device_connections` (`deviceId` key, `connectionId` unique, `address`, `connectedAt`, `heartbeatAt`), `user_devices` (`lastSeenAt`, `revokedAt`, `revokedBy`, `sessionId`).

## Behaviour

TS: **G** = `packages/adapters/src/computers/host/user-device-gateway.ts`, **F** = `packages/adapters/src/devices/transport/desktop-forwarding.ts`, **H** = `packages/adapters/src/computers/host/host-computer-protocol.ts`, **W** = `packages/adapters/src/computers/host/user-device-protocol.ts`, **S** = `packages/adapters/src/devices/registry/paired-device-socket-records.ts`.

**Connecting**

| Id | Rule | TS |
|---|---|---|
| C1 | Upgrade on any other path, or while the server stops: 404, empty body, `Connection: close`. | G:169-183 |
| C2 | Credential as ACC-13 D5. Refused: 401, empty; with the header `x-rakazo-device-revoked: session-ended` when that was the reason. Error while looking up: 500, empty. | G:184-198; W:8 |
| C3 | Largest message 12 MiB + 64 KiB; larger or malformed: this connection ends, the process goes on. | G:112, 212-216; F:21 |
| C4 | A new connection of the same computer replaces the old one: the old one is closed with 4000 `Replaced` and its open requests fail. | G:201-207 |
| C5 | Then the row is written: `connectionId` (new random UUID), this process's address, both times now, `lastSeenAt` now, in one transaction. Writes of one computer run one after the other, and only while this connection is still the current one. | G:221-233; S:13-37 |
| C6 | After the write the device is read again: revoked meanwhile, or its sign-in ended → closed as in C8. | G:234-239 |
| C7 | Every 25 s: a connection that did not answer the last ping ends; the others get a ping. Then `heartbeatAt` and `lastSeenAt` of all live ones are set and their devices are read: row gone, revoked, or sign-in ended → closed. An error is logged (`user device heartbeat failed`) and the connections stay. | G:50, 371-411; S:48-69 |
| C8 | Closing on purpose: message `{"type":"revoked","reason"?}`, then close 4001 `Revoked`. At server stop: close 1001 `Server restarting`, rows deleted before the process ends. | G:292-318 |
| C9 | When a connection ends its row is deleted **by `connectionId`**, after its own write of C5 finished. | G:344-353; S:71-75 |

**Requests**

| Id | Rule | TS |
|---|---|---|
| Q1 | Server → computer: `{"type":"request","id","request"}`, `{"type":"cancel","id"}`, `{"type":"revoked","reason"?}`. Computer → server: `{"type":"frame","id","frame"}`, id 1 to 64. Anything else from the computer is ignored. | W:11-25; G:320-331 |
| Q2 | `request` is one of the methods with the exact fields and limits of the cited lines (12 MiB of content, 8 MiB for a file read, 1,024 arguments, paths of 4,096). Port it as a serde enum tagged `method`; unknown fields are dropped. | H:10-88 |
| Q3 | A frame is `{value}`, `{done:true}`, `{error:"text"}` or `{heartbeat:true}`. `error`, `done` and an unreadable frame end the request. | H:104-108; G:574-587 |
| Q4 | Unread frames of one request may hold 2 × the largest message; more: `Response from your computer is too large`. | G:590-617 |
| Q5 | A request that ends early (caller gone, time over) sends `cancel`, unless the connection is gone. | G:272-283 |
| Q6 | The connection goes while a request runs: the request fails with `Your computer disconnected. Check the result before retrying.`; after a revocation with `This computer was disconnected from Rakazo.` It is never repeated. | F:20; G:48, 292-303, 333-337 |

**Finding the computer** `PairedComputers`

| Id | Rule | TS |
|---|---|---|
| N1 | `route(user, device?)`: a connection with a heartbeat younger than 75 s of a not revoked computer of this person, the first paired one, then by id. A given id never falls back to another computer. | G:533-554 |
| N2 | `connected`, `list` (ACC-13 L1), `paired_since` (oldest not revoked computer). | G:434-491 |
| N3 | `request(user, request, cancel, device?)`: JSON over 12 MiB → `Request to your computer is too large`. No route → `Your computer is not connected. Open the Rakazo desktop app.` Time limit: `execute` its own command limit + 30 s, screen methods 2 min, the others 10 min, `browserEgress` none. | G:493-513; H:123-128 |
| N4 | This process holds the connection with the same id and person → directly; else forwarded to `address`. | G:509-511, 243-248 |
| N5 | Values: `heartbeat` is skipped, `done` ends, `error` is the error, anything unreadable is `Your computer sent an invalid response`, an end without `done` is Q6's first text. | G:557-572 |

**Between processes**

| Id | Rule | TS |
|---|---|---|
| I1 | Secret: hex HMAC-SHA256(encryption key, `rakazo:user-device-forward:v1`), sent as `Authorization: Bearer`. Compared in constant time after the length. Wrong: 401 `{"error":"Unauthorized"}`. | F:32-43 |
| I2 | `/request`: body at most 13 MiB, else 413 `Request too large`; `{deviceId ≤64, userId ≤128, connectionId ≤64, request}` else 400 `Invalid request`. Not held here: 409, empty. Else `application/x-ndjson`, `no-store`, one frame a line; a failure becomes a last line `{"error": text}`. The reader leaves: the request is cancelled. | `apps/api/src/devices/desktop-forwarding.ts:19-28`; G:287-290; F:182-210 |
| I3 | `/disconnect`: at most 1,024 bytes, `{deviceId, reason?}`; closed 204, not held 409. | `desktop-forwarding.ts:30-38` |
| I4 | Sender: `POST`, no redirect, no repeat. Not reachable or a bad status: log, then `Rakazo could not reach your computer. Check the result before retrying.`; 409: the text of N3. A line over the largest message: Q4's text. | F:117-144, 212-242 |
| I5 | `close(device, reason, background)`: the own connection at once; when the row names another connection, forwarded with a limit of 5 s; failures are only logged; `background` does not wait. | G:515-531; F:146-163 |
| I6 | This process's address: `USER_DEVICE_FORWARD_ORIGIN` (an http(s) origin without user or password, else the start fails with `USER_DEVICE_FORWARD_ORIGIN must be an HTTP(S) origin without credentials`); else the bind address; for a wildcard address the local address from which the database is reached, then the first IPv4 address, then an IPv6 address that is not link-local, then `127.0.0.1`; `http://<address>:<port>`, IPv6 in brackets. | F:64-95; `apps/api/src/env.ts:241, 374` |

## Access

A connection belongs to the person of the device row, never to an id in a message. `route` always has the person in the statement. The internal routes accept only I1; they are not under `/api`, so that the public proxy does not pass them on, and they never look at a session.

## Transactions and order

Only C5 and C7 are transactions. No transaction is open while a frame is read or written. The map of live connections is guarded by one lock that is never held across an `await`.

## Build steps

1. `protocol.rs` with fixtures from TS for every method.
2. `device_connections.rs`.
3. `hub.rs`: `DeviceHub { attach(device, socket), holds, frames, close, shutdown }` over a trait `DeviceSocket`, so that tests need no network. `device_connect.rs` is the thin layer over the crate's WebSocket.
4. `forward.rs` (both sides), `client.rs` (`PairedComputers`, built with or without a hub; the worker has none).
5. Replace the empty `LiveDevices` of ACC-13.

## Acceptance tests

1. A real WebSocket client: connect, row present, `GET /api/devices` says `connected` and `bound`; close: row gone. (C5, C9, L1 of ACC-13)
2. Wrong credential, revoked, sign-in ended: 401, header only in the last case. Other path: 404. (C1, C2)
3. Two connections of one computer: the first gets 4000; its late end does not remove the row of the second. (C4, C9)
4. Revoked through ACC-13: message, 4001, running request fails with the text. Sign-out during C5: closed by C6. (C6, C8, Q6)
5. Two API processes on one database: a request at the second reaches the computer at the first and streams two values; unplugging the computer gives the text of Q6 and no second request. (N4, I2, I4)
6. Worker-style client without a hub: the same. Row with an old heartbeat: not connected. (N1, N3)
7. Cancel by the caller: the computer sees `cancel`; also through forwarding. (Q5, I2)
8. Person B never reaches A's computer, with and without its id. (N1, Access)
9. Internal routes: no secret 401, device secret 401, 13 MiB + 1: 413, unknown method 400, not held 409. (I1-I3)
10. Two computers: the first paired one is used; disconnecting it and naming its id gives the offline text, not the other computer. (N1)
11. Message over the limit and binary garbage: connection ends, server lives. 24 MiB + of unread frames: Q4. (C3, Q4)
12. Missed ping: ended at the second beat (short interval injected). (C7)
13. Server stop: 1001 and no row left. (C8)
14. Address rules of I6 with injected interfaces. (I6)

## Traps

- The ping interval, the stale limit of 75 s and the order "pairing time, not connection time" belong together: a reconnect must not move a bot to another computer.
- Deleting by `deviceId` in C9 would remove the row of the newer connection.
- The time of C5 and the check of N1 come from different processes in TS; in Rust use the database clock for both.

## Open points

- Which crate (README, decision 2). The package also needs the WebSocket client side in its tests.
- `hostScreenMethods` (arguments of the two screen methods) are in `packages/adapters/src/computers/screens/host-screen.ts`; TOOL-18 may already have these types.
