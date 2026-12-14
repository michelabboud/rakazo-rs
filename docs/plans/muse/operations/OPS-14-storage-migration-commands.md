# OPS-14 · Moving agent homes, artifacts, and push registrations between storage backends

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-13 (`wrapped_env::unwrap_from_key_manager`), TOOL-40 (`LocalAgentHomeStore`), TOOL-41 (`ObjectAgentHomeStore`, `migrate_local`, `hydrate`), TOOL-42 (check for `homeDiskId`), TOOL-47 / PAG-4 (`migrate_local_artifacts`), MSG-21 (`migrate_local_push_tokens`) |
| Grade | **C** (moves and verifies customer homes, artifacts, and push registrations). Tests 1–10 exist before the run; deep review |
| Size | 2 standalone programs (`rakazo_home_storage`, `rakazo_shared_storage`) · about 550 new lines without tests |
| Files you may create or edit | new `bins/api/src/bin/rakazo_home_storage.rs`, `bins/api/src/bin/rakazo_shared_storage.rs`, `bins/api/src/storage_cli.rs`, `bins/api/tests/pg_storage_cli.rs` |
| Shared lines | `bins/api/src/lib.rs`: `pub mod storage_cli;` |

## Scope

Standalone operator programs `rakazo_home_storage` (`home-storage`) and `rakazo_shared_storage` (`shared-storage`) for migrating agent homes, artifacts, and push registrations between local disk and object storage.

Not here: the storage stores and migration functions themselves (TOOL-40, TOOL-41, TOOL-47, PAG-4, MSG-21); content key rotation (OPS-12); wrapping env secrets (OPS-13).

## Today in Rust

None of the CLI binaries exist. `crates/db/src/system_tx.rs` comes from the foundation step (`00-common.md`). Argument parsing uses `std::env::args` without adding dependencies, matching OPS-3.

## Tables

- `computers` (`homeKey`, `homeStorageId`, `homeDiskId`) read in `rakazo_db::system_tx` for `localize`.
- `artifacts` and `push_registrations` via PAG-4 / TOOL-47 and MSG-21 migration helpers.

## Behaviour

**H** = `apps/api/src/cli/home-storage.ts`, **HT** = `apps/api/src/cli/home-storage.test.ts`, **S** = `apps/api/src/cli/shared-storage.ts`.

### `rakazo_home_storage` (`migrate | localize [--dry-run]`)

| Id | Rule | TS file:line |
|---|---|---|
| H1 | Startup: load env, unwrap KMS-wrapped env values (OPS-13). Parse args: exactly 1 positional (`migrate` or `localize`) and optional `--dry-run`. Anything else → print the exact usage block on stderr and exit 2 before opening the database. | H:12-41 |
| H2 | Require `DATABASE_URL`, else exit 1 with `DATABASE_URL is required` on stderr. | H:42 |
| H3 | Check `home_storage_mode()`. For `localize`, if mode is `local`, fail before building the store: `Run localize before setting HOME_STORAGE=local`. Build the object-backed home store (`DATA_DIR` default `./data`, `HOME_STORAGE=object`, `REMOTE_DISK_PROVIDER=none`); if object storage is unconfigured, fail with `Set OBJECT_STORAGE_BUCKET and its credentials first`. | H:108-117 |
| H4 | `migrate`: list `home.local_homes()`, then iterate in order calling `migrate_local(home_key, dry_run, replace_stored = (mode == "local"))`. Statuses: `uploaded`, `would-upload`, `stored`, `no-computer`, `failed`. Print `home <key>: <status>` for every status **except** `stored`; on error print `home <key>: failed (<msg>)` and set exit code 1, continuing to remaining homes. Summary: `homes: <n> uploaded and verified, <n> to upload, <n> already stored, <n> without a computer (left alone), <n> failed`. | H:57-77, 121-131 |
| H5 | `localize`: read `computers` in `rakazo_db::system_tx` where `homeStorageId IS NOT NULL OR homeDiskId IS NOT NULL`. If any row has `homeDiskId` set, fail with `Cannot localize from object storage while <count> computer(s) use remote disks; export remote-disk homes before switching storage modes`. Otherwise call `home.hydrate(home_key)` (unless `--dry-run`, status `would-localize`). Print `home <key>: <status>`, summary `homes: <n> localized, <n> to check for localization, <n> failed`. | H:79-105 |
| H6 | Handle `SIGINT` / `SIGTERM`: stop starting further homes, mark exit code 1, and after the loop print `stopped early; run it again to continue` on stdout. Always close DB pool/resources in `finally`-equivalent cleanup even on error or signal; a cleanup failure is ignored if exit code is already set or logged without breaking the remaining cleanup steps. | H:50-55, 63-64, 133-141 |

### `rakazo_shared_storage` (`<artifacts | push-tokens> [--dry-run]`)

| Id | Rule | TS file:line |
|---|---|---|
| S1 | Unwrap KMS-wrapped env values (OPS-13). Require 1 positional (`artifacts` or `push-tokens`) and optional `--dry-run`; else fail with `Usage: shared-storage <artifacts|push-tokens> [--dry-run] (see docs/self-host-storage.md#shared-storage-migration)`. | S:15-24 |
| S2 | Require `DATABASE_URL`. Default `DATA_DIR` to `./data`. | S:25-30 |
| S3 | For `artifacts`, call PAG-4/TOOL-47 `migrate_local_artifacts(pool, local_store, target_store, dry_run)`. For `push-tokens`, call MSG-21 `migrate_local_push_tokens(data_dir, push_store, dry_run)`. | S:32-44 |
| S4 | Print only JSON counts (`{"...": ...}\n`) to stdout. Never print registrations, object paths, keys, or account identifiers. Always close pool. | S:45-49 |

## Access

Operator-only CLI; runs in `rakazo_db::system_tx` with no HTTP listener. Never prints secrets, keys, connection strings, push tokens, or account identifiers.

## Transactions and order

No long-running transaction across all homes; each home or batch commits on its own so `SIGINT`/`SIGTERM` leaves completed homes safe and re-runnable.

## Build steps

1. `bins/api/src/storage_cli.rs` with testable runner functions accepting traits/closures for home store, artifact/push-token migrators, and shutdown signal.
2. `bins/api/src/bin/rakazo_home_storage.rs` and `bins/api/src/bin/rakazo_shared_storage.rs`.
3. `bins/api/tests/pg_storage_cli.rs` porting `home-storage.test.ts` (all 10 scenarios) plus `shared-storage` counts-only tests.

## Acceptance tests

`bins/api/tests/pg_storage_cli.rs` (porting `apps/api/src/cli/home-storage.test.ts`):
1. `migrate` completes all homes, skips `stored` per-home lines, prints summary, cleans up pool, exits 0. (H4, H6)
2. `SIGINT` and `SIGTERM` after first home stop the loop, print `stopped early; run it again to continue`, run cleanup, exit nonzero. (H6)
3. Per-home migration error prints `failed (<msg>)`, continues to second home, runs cleanup, exits 1. (H4)
4. Listing error prints error on stderr, runs cleanup, exits 1. (H4, H6)
5. Invalid args exit 2 with `Usage: home-storage` on stderr. (H1)
6. `localize` reads `computers` under `system_tx`, refuses when `homeDiskId` is set, refuses when `HOME_STORAGE=local`, supports `--dry-run`, hydrates otherwise. (H3, H5)
7. `migrate` in `HOME_STORAGE=local` passes `replace_stored = true`. (H3, H4)
8. `shared-storage` invalid args exit nonzero with usage; `artifacts` and `push-tokens` (including `--dry-run`) output counts JSON only and redact/omit identifiers and paths. (S1–S4)

## Traps

- `localize` must not reuse a stale live cache (`hydrate` refreshes local copies).
- A signal during cleanup must still exit nonzero (HT:117-121).
- Never print `DATABASE_URL` or object storage credentials in error output.

## Open points

- None.
