# OPS-2 · The program that brings a database up to date, and the login the server uses

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-1 (real base schema in foundation). Before every deployment on PostgreSQL |
| Grade | **C**: schema, roles, the key of the server's own access. Ari or Opus writes tests 1–14 before the run; deep review |
| Size | 1 program; about 1,100 new lines |
| Files you may create or edit | new `crates/db/src/{adopt,runtime_role,own_migrations}.rs`, new `crates/db/migrations/0010_rust_tables.sql`, `0011_queue_triggers.sql`, new `bins/api/src/bin/rakazo_migrate.rs`, new `crates/db/tests/pg_adopt.rs`, `crates/db/tests/pg_runtime_role.rs`; edit `crates/db/src/migrate.rs` (list of shipped migrations, lock time), `bins/api/src/main.rs` and `bins/worker/src/main.rs` (one call each, M6) |
| Shared lines | `crates/db/src/lib.rs`: module lines |

The two SQL files are part of the order; they are named here, so `00-common.md`'s ban on migrations does not apply to them.

## Scope

`rakazo_migrate`: adopt a database that TS made, apply Rust's own steps, create the runtime login with its rights, register its key. Refusing to start on a database that is not current.

Not here: moving jobs from the old queue (OPS-21), warnings at start (OPS-10).

## Today in Rust

- `crates/db/src/migrate.rs`: `migrate_with` (184), `plan_migrations` (116), tables `rakazo_schema_migrations` and `_deferred_migrations`, the session lock, refusal when a recorded step changed. Right, and called by no program.
- `pool.rs` `DatabaseUrls::from_env` (112), `login_of` (41), `migration_pool` (132). `row_security.rs` `rls_bypass_key` (324). `queue.rs` `CREATE_JOBS_TABLE_SQL`, `GRANT_JOB_QUEUE_SQL`.
- Tables that Rust code creates at run time under the app login, which has no right to create tables once the roles are separate: `rakazo_jobs` (`queue.rs:217`), `rakazo_runs` (`public_tasks.rs:13`), `tool_effect_receipts` (`crates/db/src/effect_receipts.rs:22`), the memory tables (`crates/memory/src/postgres.rs:44-89`).

## Tables

`_prisma_migrations` (read only), `_deferred_migrations`, `rakazo_schema_migrations`, `rakazo_private.rls_bypass_keys`, and the four groups above.

## Behaviour

**A** = `packages/db/src/database/database-access.ts`, **D** = `packages/db/src/database/deferred-migrations.ts`, **C** = `apps/api/src/cli/migrate-database.ts`.

### The program

| Id | Rule | TS |
|---|---|---|
| M1 | `rakazo_migrate` without arguments does everything; `rakazo_migrate --check` changes nothing. Any other argument: `Usage: rakazo_migrate [--check]` on stderr, exit 2. | C:1-44 |
| M2 | Order: settings (wrapped ones opened first, OPS-13) → adopt or create → own steps → runtime login and rights → its key. Everything as the role of `DATABASE_MIGRATION_URL`, else of `DATABASE_URL`. | C:18-44 |
| M3 | Both URLs name the same login: warning `DATABASE_URL is used for both migrations and the app, so row-level security is not enforced. Set DATABASE_MIGRATION_URL to the owner role and DATABASE_URL to a runtime login (docs/self-host-configuration.md#database-roles).`, no login is created, exit 0. | A:32-33; C:38-39 |
| M4 | Success: one line per applied step, then `Runtime login is ready (member of rakazo_app).` A warning goes to stderr as `WARNING: <text>`. | C:42-43 |
| M5 | A step waits at most 5 s for a lock (`lock_timeout`), except when a pending step contains `CONCURRENTLY` outside comments. It is tried again after 2 s and after 10 s when the error is 40P01 or 55P03 **and** the step runs as one transaction. | D:81-152, 190-222 |
| M6 | API (with `RAKAZO_STORE=postgres`) and worker read `rakazo_schema_migrations` before anything else. A shipped step, deferred ones excepted, is missing → error `The database is not up to date: run rakazo_migrate first (missing: <names>).`, exit 1. A recorded step that the program does not know → warning only, so that the previous release keeps running beside the next one. | new |
| M7 | `--check`: prints `<n> steps to apply: <names>` or `up to date`; exit 0 in both cases, 1 when adoption would be refused. | new |

### Adopting

| Id | Rule | TS |
|---|---|---|
| T1 | No table `_prisma_migrations` and no `rakazo_schema_migrations`, and schema `public` has no table: create from the base. `public` has tables but neither list: `This database was not made by Rakazo; nothing was changed.`, exit 1. | new |
| T2 | `_prisma_migrations` exists and `0001_base` is not recorded: compare its rows that are finished and not rolled back with `BASE_TS_MIGRATIONS`. All names present with equal checksums, no other name, no row unfinished → record `0001_base` with its current checksum **without running it**, in one transaction under the same lock. | new |
| T3 | Names missing: `This database is older than this release expects: run the TypeScript release <last name> once (pnpm db:migrate), then this again. Missing: <first five names>[ and <n> more].` Exit 1, nothing changed. Deferred TS migrations count as missing: a second TS run applies them. | D:23-30 |
| T4 | Unknown names: `This database is newer than this release: use a release that knows <names>.` A different checksum: `Migration <name> differs from the one this release knows.` An unfinished row: `Migration <name> did not finish: repair it with the TypeScript release first.` Exit 1. | new |
| T5 | Before recording, `schema_compare::diff` (OPS-1) between the database and the base: differences are printed as warnings, at most 50 lines, and do not stop. An operator's extra index is legal. | new |
| T6 | `_prisma_migrations` is never written. | new |

### Own steps

| Id | Rule | TS |
|---|---|---|
| S1 | From now on Rust owns the schema. Steps are files `crates/db/migrations/NNNN_name.sql`, listed in `shipped_migrations()`. Until the owner declares the way back closed (OPS-21), a step only adds: no drop, no rename, no new NOT NULL without default, no changed meaning. Write this rule at the head of `own_migrations.rs`. | D:23-30 (same idea) |
| S2 | `0010_rust_tables.sql`: the DDL of the four groups, copied from the constants, each `IF NOT EXISTS`. The functions that create them at run time stay for tests and memory mode, but the PostgreSQL start no longer calls them. | — |
| S3 | `0011_queue_triggers.sql`: two trigger functions of TS write into the old queue, which Rust does not read. Replace their bodies (`CREATE OR REPLACE FUNCTION`), the triggers stay. `schedule_run_reply_delivery` → insert into `rakazo_jobs`: task `messaging.reply`, payload `{"runId": NEW.id}`, key `messaging.reply:<id>`, due now when cancelled, else in 90 s. `schedule_departed_calendar_disconnect` → the same UPDATE, then task `meeting.calendar-sync`, payload `{"connectionId"}`, queue `meeting-calendar:<id>`, key `meeting-calendar:disconnect:<id>`, due in 65 s. On a key conflict: replace the row when `locked_by IS NULL`, as `ENQUEUE_JOB_SQL` does. | `packages/db/prisma/migrations/20261214120000_run_reply_delivery_job/migration.sql:5-27`; `20261230130100_queue_departed_calendar_disconnect/migration.sql:3-28` |
| S4 | S3's functions first look at the one-row table `rakazo_queue_owner(owner text)` that `0010` creates with `rust`. `typescript` → the old body. OPS-21 changes the row. | new |
| S5 | RLS on S2's tables: `rakazo_jobs` as in `GRANT_JOB_QUEUE_SQL`; the others get the policy of `runs` for `space_id`/`user_id` where they have these columns, else a policy for the server's own access only. Check each reader: without a context it now sees nothing. | `database-access.ts:215-266` (idea) |

### Runtime login

| Id | Rule | TS |
|---|---|---|
| R1 | Login and password come from `DATABASE_URL`, percent-decoded. No login: `DATABASE_URL must name the runtime login`. | A:70-74 |
| R2 | Group `rakazo_app` is created if missing: `NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE`. | A:78-88 |
| R3 | That fails: `Could not create role rakazo_app; the migration role needs CREATEROLE, or create it NOLOGIN NOBYPASSRLS yourself`. | A:83-85 |
| R4 | Grants to the group, each run: USAGE on `public`; SELECT, INSERT, UPDATE, DELETE on all tables; USAGE, SELECT on all sequences; the same as default privileges; nothing on `_prisma_migrations` and `rakazo_schema_migrations` except SELECT on the latter (M6); no UPDATE on `security_events` and `audit_events`; EXECUTE on the four functions of the cited lines when they exist; CONNECT on the database; the queue's policy. | A:89-119 |
| R5 | The login exists and is a superuser or bypasses RLS: leave it and the key alone; warning `DATABASE_URL logs in as <login>, which is a superuser; row-level security is not enforced.` (or `bypasses row-level security`). | A:120-129 |
| R6 | The migration role may not create roles: the login is already a member of the group → fine; else `The migration role cannot create or change <login>. Create it (LOGIN NOBYPASSRLS) and GRANT rakazo_app TO it, then deploy again.` The same when the change is refused with 42501. | A:130-154, 167-172 |
| R7 | Else create or alter the login with `LOGIN` and the password as a SCRAM verifier, never as plain text in the statement; a superuser also sets the five `NO…` limits. Then GRANT the group. | A:155-166 |
| R8 | Verifier: the mappings of the cited lines, NFKC, 4,096 rounds, 16 random bytes salt, text `SCRAM-SHA-256$4096:<salt>$<stored key>:<server key>`. | A:195-213 |
| R9 | Then try to log in with `DATABASE_URL`. Fails: warning `Could not log in with DATABASE_URL, so its row-level security bypass key was not registered.`, the key stays. | A:50-57, 176-177 |
| R10 | No password in the URL: delete the stored key and warn `DATABASE_URL has no password, so SQL run for one tenant could turn on the cross-tenant bypass. Give the runtime login a password.` | A:58-62, 179-180 |
| R11 | Else store the SHA-256 of `rls_bypass_key(url)` and delete every other digest, **in one statement**. | A:182-193 |

## Access

Who can start programs on the server and knows the owner URL. Neither URL nor password nor key is printed or logged; errors of the driver are reduced to SQLSTATE and kind (see `postgres_startup_error` in `bins/api/src/app.rs`).

## Transactions and order

One session lock around everything (`MIGRATION_LOCK_KEY`). Each step is one transaction unless it says `CONCURRENTLY` or `COMMIT`. Rights come after the steps, so that new tables are covered. The old release keeps running during all this: M5's lock time protects it.

## Build steps

1. `own_migrations.rs` with `shipped_migrations()` (extending `base_migrations()`). 2. The two SQL files. 3. `adopt.rs`. 4. `runtime_role.rs`. 5. The program. 6. `ensure_current(pool)` for M6 and the two calls; remove the run-time DDL calls from the PostgreSQL start of API and worker. 7. Tests.

## Acceptance tests

1. Empty database: base, own steps, login; second run: `up to date`, same key digest. (M2, M4, T1)
2. Two programs at once: each step recorded once. (M2)
3. A database with the rows of `BASE_TS_MIGRATIONS` in `_prisma_migrations` and the base applied by hand: adopted, data untouched, `_prisma_migrations` unchanged. (T2, T6)
4. One name missing, one extra, one other checksum, one unfinished: four texts, exit 1, no table added. (T3, T4)
5. A database with foreign tables and no list: refused. (T1)
6. A step that loses a lock: another session holds the table 3 s → succeeds at the second try; a step that is no single transaction is not repeated. (M5)
7. API on a database without the last step: the text of M6, port never opened; with an unknown later step: starts. (M6)
8. The new login reads `bots` only with a context; cannot create a table; cannot update `audit_events`; cannot read `_prisma_migrations`. (R4)
9. Password changed in the URL: next run changes it; login works; old digest gone. (R7, R11)
10. Login is superuser; migration role without CREATEROLE, login prepared and not prepared. (R5, R6)
11. The statement log of the server (`log_statement=ddl` in the test database) contains no password. (R7)
12. URL without password; wrong host for the runtime URL. (R9, R10)
13. A run with trigger `messaging` becomes `completed`: one `rakazo_jobs` row with the key, due in 90 s; cancelled: due now; twice: one row. Owner `typescript` and no old schema: nothing, no error. (S3, S4)
14. A member is removed while a calendar connection exists: one job, `disconnecting` true. (S3)
15. Verifier against a vector: create the role by plain password in the test, log in with both. Password with a soft hyphen and a full-width letter. (R8)

## Traps

- `pg_advisory_lock` sits on one connection: do all steps on it.
- R11 as two statements would leave a moment in which the table is empty, and an empty table means "no key needed".
- `REVOKE` after `GRANT … ON ALL TABLES`, not before.
- S3: the trigger runs under the login that changed the row; it needs INSERT on `rakazo_jobs` and USAGE on its sequence. Do not make the function `SECURITY DEFINER`.
- The worker's `messaging.reply` handler must exist before S3 is used, otherwise the rows wait. They are kept, not lost.

## Open points

- None (OPS-1 uses the real TS base dump).
