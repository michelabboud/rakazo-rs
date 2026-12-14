# ACC-15 · Letting a bot's browser use the network of the owner's computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-13, ACC-14 and its WebSocket crate (README, decision 2). Build steps 1 to 3 need only ACC-13 |
| Grade | **C** (device credentials and a consent given on the device): acceptance tests 1 to 11 exist before the run; deep review |
| Size | 2 procedures, 3 HTTP routes, 3 WebSocket routes; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/contracts/src/browser_egress.rs`, `crates/db/src/browser_egress.rs`, `crates/adapters/src/paired_computer/{egress_ticket,egress_relay}.rs`, `bins/api/src/browser_egress_routes.rs`, `bins/api/tests/pg_browser_egress_acceptance.rs` |
| Shared lines | `crates/contracts/src/lib.rs`, `crates/db/src/lib.rs`, `crates/adapters/src/paired_computer/mod.rs`, `bins/api/src/lib.rs`: module lines · `app.rs`: the routes · `auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: the six paths · `rpc_account_pg.rs` `dispatch`: `bots/browserEgress`, `bots/clearBrowserEgress` · `pg_procedures.rs`: the same two |

## Scope

`GET`, `POST`, `DELETE /api/devices/browser-egress/bots/:botId`; the WebSocket paths `/api/devices/browser-egress`, `/api/devices/browser-egress/join`, `/internal/user-devices/browser-egress`; `/rpc/bots/browserEgress`, `/rpc/bots/clearBrowserEgress`; the function that gives a run its route (`route_for_run`).

Not in it: starting a browser with the route and the choice of the route in a run (TOOL-43: `packages/adapters/src/runs/assembly/run-runtime.ts:35` calls it), the desktop app.

## Today in Rust

Nothing, except the column `bots.browserEgress` and the path constants in `crates/contracts/src/devices.rs:15-17`. Reuse `paired_devices::authenticate` and `http_body` (ACC-13), `PairedComputers` (ACC-14), `change_signals`/`space_changes` listeners that `threads_stream` uses. For host checks look in `crates/adapters/src/safe_http.rs` first.

## Tables

`bots.browserEgress` jsonb null: `{deviceId, hosts, revision, consent: {expectedRevision, nonce}, activationRevision?}`, or only `{revision}`, or null. `bot_computers` through the bot (`userId`, `scope`), `space_members`, `user_devices`, `runs` (`trigger`, `status`, `leaseFence`, `leaseExpiresAt`, `browserEgressRoute`, `browserEgressDeviceId`, `sourceMessageId`).

## Behaviour

TS: **U** = `apps/api/src/auth/user-devices.ts`, **E** = `packages/contracts/src/computers/browser-egress.ts`, **X** = `packages/adapters/src/computers/browser-egress-access.ts`, **T** = `packages/adapters/src/devices/transport/browser-egress-ticket.ts`, **L** = `packages/adapters/src/devices/transport/browser-egress-relay.ts`, **A** = `apps/api/src/devices/app-user-devices.ts`.

**Who and what**

| Id | Rule | TS |
|---|---|---|
| W1 | A bot can have a route only when: it belongs to the person, is not archived, its computer belongs to the same person with scope `dedicated`, and the space has no member besides this person. Checked in every statement below. | X:6-14 |
| W2 | Available only when paired computers are on (ACC-13 D1) and the web origin is https. | `apps/api/src/app.ts:466-467` |
| W3 | A host: trimmed, lower case, at most 253 characters, a public DNS name with at least one dot, labels of 1 to 63, no IP address in any spelling that an address parser accepts, not `localhost`, `.localhost`, `.local`, `.internal`, no cloud metadata name, and unchanged by the address parser. Text: `Enter a website hostname, such as www.example.com`. At most 20 hosts; an empty list means all public https sites. | E:5-25; `packages/contracts/src/clients/network-host.ts:213-227` |
| W4 | Consent revision of a stored value: `activationRevision` when it is there, else `revision`, only when it is a UUID; else null. | U:55-61 |

**Consent on the device** (device credential **and** sign-in; one missing 401, different persons 403 `Forbidden`)

| Id | Rule | TS |
|---|---|---|
| C1 | `GET`: 404 `Not Found` when W1 fails; `{name, revision (W4), setting}`; `setting` only when the stored route is complete and names this computer, else null. | U:279-298 |
| C2 | `POST {expectedRevision: uuid or null, nonce: uuid, hosts}`: not W2 → 400 `Browser routing requires HTTPS`; over 8,192 bytes → 413 `Request too large`; not valid → 400 `Invalid browser routing approval`. | U:300-311 |
| C3 | Already saved = same computer, same nonce, same expected revision, same hosts in the same order → nothing is asked again, and the answer is the success. | U:319-332 |
| C4 | Revision (W4) is not `expectedRevision` → 409 `Browser routing changed. Try again.` | U:333, 354, 370 |
| C5 | Outside a transaction, at most 3 s: the computer is asked over its live connection (`browserEgressStatus` with the hosts and the consent). It must answer with a list that covers: an empty list only covers an empty list; a list covers hosts that are all in it. No, no answer, an error: 403 `Confirm browser routing on the paired computer.` | U:334-346, 371-372; X:53-86 |
| C6 | Then one transaction: device row `FOR SHARE` (own, computer, not revoked) else C5's 403; W1 again else 404; C3 again; C4 again; the write replaces the value only while it is still the value just read, with a new `revision`. Zero rows: read once more; C3 → success, else C4's 409. The client gone before the write: nothing is written. | U:348-367 |
| C7 | Success: signal `browserRouting` of the space, 204. | U:373-374 |
| C8 | `DELETE {expectedRevision, nonce}`: bot row `FOR UPDATE` (own bot; W1 is not asked). The stored consent is exactly this one → `{revision: new}`. Not this one, and the revision is not `expectedRevision` → nothing. Else: no complete route → `{revision: new}`; another complete route → it stays and gets a new `activationRevision`. A written change sends the signal. Always 204 after the checks of C2 for size and form. | U:377-420 |

**Procedures**

| Id | Rule | TS |
|---|---|---|
| P1 | `bots/browserEgress {botId}`: `{available, setting}`. A bot of another owner: `false`, null. `available` = W2 and W1. `setting {deviceId, hosts}` only while that computer is paired. | `apps/api/src/routes/bot-details.ts:14-34` |
| P2 | `bots/clearBrowserEgress {botId}`: not the owner 403 `Only the bot owner can set browser routing.`; gone 404 `Bot not found.`; else `{revision: new}` is stored also when nothing was saved, the signal is sent, answer null. | `bot-details.ts:35-48` |

**Route of a run and its ticket**

| Id | Rule | TS |
|---|---|---|
| T1 | `route_for_run(run, fence, setting)`: only triggers `user`, `routine`, `follow_up`; a follow-up only when its source message is this person's own; W1; the named computer connected and C5 with the run's id; all within 2 s. Else no route, one warning `browser_routing.preflight_failed`. Gives `{relay: wss address of /api/devices/browser-egress, hosts, ticket}`. | `packages/adapters/src/computers/browser-egress-run.ts:17-98` |
| T2 | Ticket: `<base64url JSON>.<base64url HMAC-SHA256>`; key = raw HMAC-SHA256(forward secret of ACC-14 I1, `rakazo:paired-browser-egress:v1`); the signature is over the encoded text. Sent as `Authorization: Bearer`. Compared in constant time. Two kinds: `browser` with the setting, person, space, bot, run, fence; `desktop` with `id` (UUID), `address`, `expiresAt`, refused once expired. | T:5-52 |

**Relay**

| Id | Rule | TS |
|---|---|---|
| L1 | No valid ticket, or the server stops: 401. Wrong kind for the path: 403. Both without body. Other paths go on to ACC-14. | L:281-309; A:84-88 |
| L2 | Browser path: header `x-rakazo-egress-host` must be a host by W3 and in the ticket's hosts (empty list: any), else 403; more than 32 tunnels of one run in this process: 429. | L:141-150 |
| L3 | Permission for the tunnel, read in the system context: the run by id, bot, person, space, trigger as T1, `running`, the same fence, a lease in the future, `browserEgressRoute = 'desktop'`, the same computer, W1; the computer still paired; the stored route has the same `revision` and computer and covers the host. The answer is the end of the lease. None: 403. | A:35-65; X:40-51 |
| L4 | The permission holds until the lease ends, at most 60 s after the check began. 10 s before that (at least 1 s from now) it is checked again, and at once on each signal `runs` or `browserRouting` of the space and each roster signal of the space or person. One check at a time; a signal during one starts another after it. No permission, or an error: the tunnel ends. | L:163-206, 215; A:66-81 |
| L5 | Setup in 12 s: the relay creates an invitation (UUID, its own address, expiry 12 s), sends `browserEgress` with it to the computer, and waits for the computer on `/join`. An invitation works once. Then the browser's upgrade is accepted and bytes flow both ways. | L:207-264 |
| L6 | `/join` at another API process: it opens the internal path at `address` with a newly signed ticket and passes bytes on. The internal path with an address that is not this process: 404. Unknown or used invitation: 410. | L:111-139 |
| L7 | Frames at most 128 KiB, no compression. One side ends: the other ends, the rest of the data is read. The content is never read, stored or logged; the log has only the stage. | L:21, 47-67, 104-108, 163-167 |
| L8 | Ending a tunnel ends the request to the computer, its timers and its invitation, and lowers the count of L2. | L:268-277 |

## Access

W1 is the whole rule: one person, their bot, their dedicated computer, a space of their own. Consent needs the device credential, the sign-in of the same person and the confirmation that the app on the device gives itself. Losing any of them ends open tunnels within L4.

## Transactions and order

C6: device row (`FOR SHARE`) before the bot row; unpairing updates the device row, so the two exclude each other. C8 locks only the bot row. No request to a computer inside a transaction.

## Build steps

1. `crates/contracts/src/browser_egress.rs`: W3, W4, types, the coverage rules of C5 and L3, with table tests from `packages/contracts/src/computers/*.test.ts`.
2. `crates/db/src/browser_egress.rs`: `consent_view`, `save_consent`, `withdraw_consent`, `clear`, `run_permission`.
3. The three HTTP routes and two procedures. C5 uses `PairedComputers::request`; until ACC-14 is in main it answers "not confirmed".
4. `egress_ticket.rs`; fixtures made with Node for both kinds.
5. `egress_relay.rs` over traits for the socket, the permission and the clock; then the WebSocket routes.
6. `route_for_run`, public, with its caller named in the report.

## Acceptance tests

1. Consent from start to end with a fake computer: GET null, POST 204, GET shows it; after a restart too; one signal. (C1, C2, C6, C7)
2. Same POST again: 204, no question to the computer, same revision. (C3)
3. Wrong expected revision: 409, unchanged. Two different POSTs at once: one 204, one 409. (C4, C6)
4. Computer says no, a shorter list, nothing for 3 s, offline: 403, unchanged. (C5)
5. The space gets a second member; the bot's computer is shared; bot archived; bot of another person: 404 in C1 and C2, `available` false. (W1, P1)
6. Computer unpaired between question and write: 403, unchanged. (C6)
7. DELETE with the same consent, with an unknown one, and while another route is active. (C8)
8. Hosts: `1.2.3.4`, `0x7f.1`, `localhost`, `a.internal`, `münchen.de`, trailing dot, 21 hosts: refused; upper case and blanks around: accepted in lower case. (W3)
9. Ticket: changed byte, other kind, expired invitation, length limits. (T2, L1)
10. Tunnel with fake browser and computer: bytes both ways; unlisted host 403; 33rd tunnel 429; invitation used twice 410. (L2, L5, L6)
11. Open tunnel ends when: the run ends, the fence changes, the route is cleared, a member joins, the computer is unpaired, 60 s pass without a good check (clock injected). (L3, L4)
12. Two API processes: browser at one, computer at the other. (L6)
13. `clearBrowserEgress` by a member who is not the owner: 403 text. http web origin: `available` false, POST 400. (P2, W2)

## Traps

- C8 always answers 204, also when nothing was withdrawn.
- `hosts` empty is the widest permission, not "none". Every `all()` over an empty list gives true; write the cases out as in X:40-51 and 77-83.
- The key of T2 is made from the hex text of the forward secret, not from its bytes.

## Open points

- `bots/browserEgress` and `bots/clearBrowserEgress` are also in the bots area; they have their home here (README).
- Nobody sets `runs.browserEgressRoute` in Rust yet; TOOL-43 does it when it calls `route_for_run` at the start of the run's computer (its rule T43-14).
