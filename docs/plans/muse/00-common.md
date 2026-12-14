# Common rules for every Muse Ember work package

Every work package in this folder is run as a **Workflow** in the Muse command line, in its own git worktree. A package tells you what to build; this file tells you how. Read both fully before anything else. `/home/michel/projects/rakazo` is the read-only TypeScript reference (called TS) and defines the behaviour. If a package and TS disagree, TS wins; report the difference.

An earlier version of this server answered every call correctly in tests while it kept the data in memory. So an answer is not enough: the data is in PostgreSQL, survives a restart and is visible only to those who may see it.

## Workflow

1. **Map** (2 read-only children). One walks the package's behaviour table and opens every cited TS line; one walks the acceptance tests. Output: behaviours without a test (`uncovered`), and cited lines that do not say what the package claims (`disputed`). More than three disputed items: stop and report.
2. **Build** (1 writer). Repository in `crates/db/src/`, then the handlers, then the mount and the allow-list entries. Never two writers.
3. **Own tests** (1 child) for every `uncovered` behaviour, in a new file.
4. **Check** (3 read-only children, each told to prove the work wrong): access inside every query; transactions, locks and retries against TS; responses and errors field by field against TS. Every finding has file and line.
5. **Correct**, then repeat step 4 once for the changed parts.

## Code

- Follow `docs/guides/connecting-an-area-to-postgresql.md` and the example it names. One repository module per area in `crates/db/src/`, one thin handler module in `bins/api/src/`. New files stay under 1,000 lines.
- A path that exists keeps its mount: choose the PostgreSQL handler inside the existing route, as `router_pg` in `bins/api/src/rpc_misc2.rs` does. A second router with the same path stops the server at start.
- Use the shared helpers: `rakazo_db::tenant::Tenant::begin`, `pg_row::new_row_id`, `pg_timestamp::{utc_timestamp, iso_millis}`, and `rpc_pg::{input, output, tenant_error, storage_error, trim}` in `bins/api/src/`. Do not write your own version.
- The caller's space, membership and role are conditions inside the SQL or checked in the same transaction as the write. A row the caller may not see gets the answer for an unknown id.
- The PostgreSQL path never touches a seeded or process-wide store, not even for part of an answer. Memory mode keeps its behaviour.
- Ids come from the shared system-random helper. Times are stored and answered in milliseconds, UTC. TS and Rust share one database: column names, JSON shapes, enum strings and digests are exactly those of TS.
- Sealed fields are written and read only through the existing key ring. A value that cannot be opened is an error or an unavailable marker as in TS, never an empty string.
- The API's clock and the database's clock differ. Compare stored times with the database's `clock_timestamp()` or `statement_timestamp()`, never with `Utc::now()`. The first page of a list has no upper time bound; example: `list_space` in `bins/api/src/artifacts_pg.rs`.
- Finding no row can mean that row security hides it. Set the tenant or system context first, and never report success when an expected row is missing.
- A network call never happens inside an open database transaction. Calls to addresses that a user can influence go through `safe_http`.
- No placeholder, no `unwrap()`/`expect()` on request or job paths, no swallowed error, no raw database or provider error text in a response, no secret or message text in a log.
- No new dependency and no change to `Cargo.lock`, the base schema or an existing migration. Needed? Stop and report.

## Files

Edit only the files the package lists. Shared files (`app.rs`, `lib.rs`, `pg_procedures.rs`, the worker's `main.rs`) get only the lines the package names. Never touch `VERSION`, `CHANGELOG.md`, `PLAN.md`, `BACKLOG.md`, another package or an existing test. If an acceptance test looks wrong, leave it and report it with the TS line that contradicts it. Do not commit, tag or push.

This repository is public: describe the access rule, never an attack, in code, comments, test names and documents. Never print environment values, keys or connection strings.

## Build

Before each build read `cut -d' ' -f1 /proc/loadavg`; at 25 or more, wait. Build only into this worktree:

    export CARGO_TARGET_DIR="$PWD/target" CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_NET_OFFLINE=true

Finish with `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings` for each crate you touched. PostgreSQL tests are run by the coordinator: say that you have not run them. This host's clock can step back by two seconds; tests must not depend on smaller margins.

## Stop

After two real attempts at the same problem, stop and report `ESCALATE:` with what you tried. Guessing costs more than asking.

## Final report

For each behaviour id of the package: Rust file and line, and the test that covers it. Then files changed, exact test and Clippy results, what was not run, every difference from TS, every doubt. A missing item that is named is fine. A missing item that is not named is a failure.

## The database schema

The base schema becomes an export of the migrated TypeScript database before any package starts. Everything below is therefore true in tests, in a fresh installation and in a database that TypeScript created:

- Time columns are `timestamp` without a zone and hold UTC. Read them with the shared decoder in `pg_timestamp`, never straight into `DateTime<Utc>`. Connections run in UTC.
- Foreign keys, checks, partial unique indexes and triggers exist. Insert parents first, in tests too. Map the violations that a person can cause to the business error that TypeScript gives.
- Do not repeat in code what a trigger already does (for example clearing a routine's approval when its computer changes). Test that the trigger's effect is there.
- `ON CONFLICT` on a partial unique index needs the same `WHERE` clause as the index.
- Where a plan says that a constraint or a trigger is missing from the base schema, this section wins.
- The database refuses a new run in a paused space (trigger `refuse_runs_in_paused_space`, SQLSTATE `RKZ01`). Check the space first. If the trigger still refuses, a request answers `SPACE_PAUSED` / `This space is paused` with 403, and a job waits without using up an attempt. Use the shared check for this code; do not write your own. It is never a server error.
- `audit_events` and `security_events` refuse UPDATE; only the retention job deletes from them. `billing_audit_events` refuses UPDATE, DELETE and TRUNCATE. Tests do not clean these tables; they drop their whole schema.
- `updatedAt` has no default in many tables: set it on insert, from the database clock.
- `public.rakazo_runs` and `public.rakazo_jobs` are Rust's own tables and are not in the export. Foreign keys point at `runs`: create the row in `runs` first.
- Some tables have only a system policy (for example `push_registrations` and `messaging_delivery_receipts`). Without the system context their rows are invisible, not missing. The owner of a table bypasses row security, so such a package needs one test with the restricted login; use the shared fixture for it.

## Foundation: built before any package, never by a package

Ari builds these together with the real schema. Where a package says that it creates one of them, it uses the foundation's version instead and deletes nothing:

- `rakazo_db::system_tx`: a transaction with the system row-security context and a fixed reason, beside `Tenant::{begin, read}` from the worked example. This replaces `begin_system`, `enter_system` and every `system_tx.rs` in the plans.
- the shared check for SQLSTATE `RKZ01` (paused space), for the API and for jobs.
- a test fixture with a login that row security restricts.
- the empty library crate `crates/model-access`.
