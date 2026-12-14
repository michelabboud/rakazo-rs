# TOOL-60 · The server's own update, and the desktop app's choice of computer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 (administrator check, if it moved) |
| Grade | B |
| Size | 3 procedures, 2 routes · about 300 new lines without tests |
| Files you may create or edit | new: `bins/api/src/rpc_updater_pg.rs`, `bins/api/src/local_computer_host.rs`, `bins/api/tests/pg_updater.rs`, `bins/api/tests/pg_local_computer_host.rs` |
| Shared lines | allow list `updater/{status,check,apply}`; two route lines in `app.rs`; module lines |

## Scope

`updater.status`, `updater.check`, `updater.apply` in PostgreSQL mode; the route with which the desktop app chooses where its computers run; the refusal of old `/api/desktop-settings/rpc/*` calls.

## Today in Rust

`bins/api/src/updater_client.rs` and `bins/updater` are complete. Only the dispatch in PostgreSQL mode with the right administrator check is missing, and the two routes.

## Tables

`deployment_settings` (`id` = `default`, `computerHost`), `user` (administrator).

## Behaviour

`N` = `apps/api/src/updater/updater-client.ts`, `L` = `apps/api/src/computers/local-settings.ts`.

| Id | Rule | TS |
|---|---|---|
| T60-1 | All three: administrators only, checked before the sidecar is called. | `apps/api/src/updater/updater-routes.ts:12-25` |
| T60-2 | Compare `updater_client.rs` with N line by line; correct differences only there where a test of N fails. | N:61-206 |
| T60-3 | Path constant `LOCAL_COMPUTER_HOST_PATH` and header `LOCAL_SETTINGS_TOKEN_HEADER`: take them from the import lines of L. Token missing or not equal (64 hex characters, constant time): 401 `Local settings are unavailable`. Environment provider that offers no host computer: 403 `Unavailable`. Body over 1,024 bytes: 413 `Request too large`. Value other than `docker`, `this-mac`: 400 `Invalid computer host`. | L:12-23, 57-84 |
| T60-4 | Saved with insert-or-update; `{ok: true}`; never stored in a cache. | L:59, 75-84 |
| T60-5 | At start, when the provider offers no host computer, a saved `this-mac` is emptied; a failure is logged. | L:44-56 |
| T60-6 | `/api/desktop-settings/rpc/*`: 403 `Unavailable`. | L:85-86 |

## Access

The route has no session; the token of the desktop app's own process is the only key. `localSignupAdmitter` (L:26-34) belongs to sign-in: check that the sign-in code has it, report if not.

## Transactions and order

One statement each.

## Build steps

1. Dispatch. 2. Routes.

## Acceptance tests

Port `updater-client.test.ts`, `local-settings.test.ts`, `local-settings.postgres.test.ts`. Also: a member who is no administrator for each of the three; no token configured.

## Traps

- Without a configured token the route answers 401, never 200.

## Open points

None.
