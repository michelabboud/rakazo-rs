# OPS-1 · A Rust-made database gets the same rules as a TypeScript-made one

| | |
|---|---|
| Run with | not a Muse run. The coordinator makes the dump (docker and the TS repository are needed), Ari or Opus changes the code. `00-common.md` applies to the code part, except the ban on changing the base schema |
| Depends on | foundation decision settled (Option B, `00-common.md`). Before BIL-1 and before OPS-2 |
| Grade | **C**: every table of every area. Deep review of the dump and of the test helper |
| Size | one generated file, one script, about 350 new lines of Rust; about 20 test files get a changed helper call |
| Files you may create or edit | `crates/db/migrations/0001_base.sql` (replaced by the generated dump), `scripts/export-schema.py` (removed; `scripts/export-schema.sh` takes its place), `crates/db/src/{schema_export,migrate}.rs`, new `crates/db/src/schema_compare.rs`, new `crates/db/tests/pg_base_schema.rs`, `bins/api/src/pg_test_schema.rs` and the same helper in `crates/db/tests/`, `bins/worker/tests/`, `RUNBOOK.md` (the line about `export-schema.py`) |
| Shared lines | `crates/db/src/lib.rs`: module line |

## Scope

The file from which Rust makes an empty database. Not here: what happens to a database that exists (OPS-2).

## Today in Rust

`0001_base.sql` comes from the Prisma model file: 182 tables, 269 indexes. Prisma does not know the rest, so the file lacks it. The TS migrations (422 folders in `packages/db/prisma/migrations/`, the last is `20270130000000_plugin_submission_actions`) also create:

| Thing | Count in the migrations | What Rust does without it |
|---|---|---|
| foreign keys | 282 | rows that TS deletes by cascade stay unless a package deletes them by hand |
| row-level security | on 91 tables, 175 policies | no second wall behind the checks in the code |
| triggers and functions | 39 and 42 | credit journal, `space_keys` clean-up, wake of replies, default-space membership |
| check constraints | 15 | wrong values are stored |
| partial indexes and index kinds (GIN) | several | two rows where TS allows one; slow search |
| sequence `leases_fence_seq` | 1 | no leases (blocks MTG-1) |
| schema `rakazo_private`, roles | 1 and 2 | no key for the server's own access |

Times are `TIMESTAMPTZ` in the Rust file and `TIMESTAMP(3)` in TS databases. `crates/db/src/pg_timestamp.rs` reads both.

## Tables

All.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| B1 | The base schema is what the TS migrations leave behind when run, in order, on an empty PostgreSQL 18: every migration, deferred ones too. Nothing is written by hand. | `packages/db/src/database/deferred-migrations.ts:29-51` (an empty database holds nothing back) |
| B2 | In the dump: schemas `public` and `rakazo_private` with tables, defaults, indexes, constraints, sequences, types, functions, triggers, policies, RLS switches. Not in it: `_prisma_migrations`, `_deferred_migrations`, the schema `graphile_worker`, owners, grants, data. | `apps/api/src/cli/migrate-database.ts:18-44` |
| B3 | Policies name the role `rakazo_app`. The dump therefore starts with a block that creates it if missing: `NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE`. No right to create roles → the error text of OPS-2 R3. | `packages/db/src/database/database-access.ts:78-88` |
| B4 | The first lines name the last TS migration and the SHA-256 over the lines `<name> <checksum>` of `_prisma_migrations` ordered by name. `schema_export.rs` reads both into `BASE_TS_MIGRATION: &str` and `BASE_TS_FINGERPRINT: &str`, and one line with the counts of tables, policies, triggers, functions and foreign keys; a third constant `BASE_TS_MIGRATIONS: &[(&str, &str)]` lists all names with their checksums. OPS-2 and OPS-15 use them. | `apps/api/src/cli/space-transfer/transfer-selection.ts:123-131` |
| B5 | Applied twice, in two databases of one server, it works (B3 is the only thing outside the database). | — |
| B6 | Its settings (`SET …` at the head of a dump, `search_path = ''`) end with the transaction; the connection that applied it is usable afterwards. `\restrict` and other psql commands are removed by the script. | — |
| B7 | **Comparison.** `schema_compare::describe(conn) -> SchemaDescription`: sorted text lines for tables with columns (name, type, null, default), indexes (`pg_get_indexdef`), constraints (`pg_get_constraintdef`), triggers (`pg_get_triggerdef`), functions (`pg_get_functiondef`), policies (`pg_policies`), RLS switches, sequences. `diff(a, b) -> Vec<String>`. | — |

## Access

Only the migration role applies it. No person.

## Transactions and order

The base is one transaction, as today (`apply_one`). The dump contains no `CONCURRENTLY`.

## Build steps

1. Coordinator: start an empty `postgres:18` with a throwaway name, run the TS command `pnpm db:deploy` with both URLs, then the script: `pg_dump --schema-only --no-owner --no-privileges --schema=public --schema=rakazo_private --exclude-table=_prisma_migrations --exclude-table=_deferred_migrations`, head lines of B4, removal of psql commands. The script takes the URL from the environment and never prints it.
2. `schema_export.rs`: constants; keep the function names that exist.
3. `schema_compare.rs`.
4. **Test helper.** Functions and policies name `public.` and `rakazo_private.`, so a test can no longer live in its own *schema*. `pg_test_schema.rs` becomes: once per process `CREATE DATABASE rakazo_test_template_<checksum>` with the base (advisory lock; kept when it exists), per test `CREATE DATABASE rakazo_test_<uuid> TEMPLATE …`, dropped at the end by the guard that exists today. Same function names and return types, so that the ~20 callers change one line or none. A template must have no open connection while it is copied: close its pool first.
5. Run every PostgreSQL test. Each failure is one of: a test that inserted rows without their parent row (fix the test), or code that relied on a missing rule (report it, with file and line, to the package that owns it).

## Acceptance tests

`crates/db/tests/pg_base_schema.rs`

1. Base on an empty database: the numbers of tables, policies, triggers, functions and foreign keys equal those that the script wrote into the head; `leases_fence_seq` exists. (B1, B2)
2. Two databases on one server, second one applied while the role exists. (B3, B5)
3. Same connection afterwards: `SELECT count(*) FROM spaces` without a schema name works. (B6)
4. With `TEST_TS_DATABASE_URL` set (a database migrated by TS): `diff` is empty apart from `_prisma_migrations`, `_deferred_migrations`. Not set → the test prints that it was skipped. (B1, B7)
5. `diff` finds a dropped index, a changed default, a missing policy, a changed function body. (B7)
6. Deleting a space's only bot deletes its `threads` by cascade; inserting a `messages` row without a thread fails. (B1)
7. The constants of B4 match the list in the TS folder when the folder is present. (B4)

## Traps

- `pg_dump` must be version 18 or newer.
- `TIMESTAMP(3)`: Rust code that compares a column with `now()` now compares with a time without zone. The session's time zone must be UTC (OPS-10 checks it); `pg_timestamp.rs` covers reading. Look for `::timestamptz` in `crates/db/src`: each place needs a test.
- Triggers that call `graphile_worker.add_job` do nothing without that schema. OPS-2 S3 replaces them.
- Other packages say "the base schema has no foreign keys; delete the rows yourself". That code stays right: deleting first and cascading later give the same result. Tests that assert "no foreign key" do not exist; tests that insert orphans do.
- The default-space trigger adds a `space_members` row when a member is added; ORG-3 I24 and ORG-4 already say what Rust does then.

## Open points

**Decision settled:** Option B (the migrated TS dump replaces `0001_base.sql`) is chosen and runs in the foundation step before any Muse package starts (`00-common.md`).
- BIL-1 shrinks to PostgreSQL verification tests against the base schema; `leases_fence_seq`, the GIN index, triggers, and policies are present from the start.
- `checksum drift` (`migrate.rs`) stops databases that Rust made from the old base; only test and development databases have that and are recreated.
