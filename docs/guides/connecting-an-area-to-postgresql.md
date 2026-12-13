# Connecting an API area to PostgreSQL

## 1. Trace the TypeScript behavior

Start in a checkout of the TypeScript repository (`rakazo`) and keep it read-only.
Paths in this section are relative to it.

1. Find the procedure in `apps/api/src/routes/`. Read its middleware in
   `apps/api/src/routes/context.ts`, including any feature gate.
2. Follow the route's imports into `packages/db/src/` and
   `packages/adapters/src/`. Check query predicates, ordering, transactions, and
   what gets published or queued after a change.
3. Read the input and output schemas under `packages/contracts/src/`. Check
   defaults, omission versus null, normalization, and exact error messages.
4. Find colocated `*.test.ts` and `*.postgres.test.ts` files. Look in
   `apps/api/src/content/` for tests that drive the router. Look for the
   destination tables in `crates/db/migrations/0001_base.sql`.

| Example | TypeScript route | Contract and behavior tests |
| --- | --- | --- |
| Trusted link sites | `apps/api/src/routes/account.ts` | `packages/contracts/src/integrations/integrations-rpc.ts`, `apps/api/src/content/trusted-link-sites.test.ts`, and `packages/core/src/primitives/egress.test.ts` |
| Scratchpad | `apps/api/src/routes/memory.ts` | `packages/contracts/src/bots/{bots-rpc,scratchpad}.ts`, `packages/adapters/src/tasks/scratchpad-tools{,.test}.ts`, and `packages/db/src/bots/member-threads{,.postgres.test}.ts` |

The scratchpad read and mapping rules are in
`packages/adapters/src/tasks/scratchpad-tools.ts`. Its locked-bot rule is in
`packages/db/src/bots/member-threads.ts`. The trusted site query is in the route
itself and site normalization comes from `packages/core/src/primitives/egress.ts`.

## 2. Write the router acceptance tests first

Use [the PostgreSQL fixture](../../bins/api/tests/support/mod.rs) and
[the two worked suites](../../bins/api/tests/pg_notes_acceptance.rs). The fixture
creates two spaces and real sessions for an owner, member, former member, and
outsider. Calls go through `try_live_router` and the served `/rpc/…` envelope.
Build a fresh router against the same database to check persistence.

Every area needs these cases.

- Drive every procedure through the served router. Check successful writes,
  returned values, reads, and the same reads after restart.
- Check an outsider, a former member with a still-valid session, and a
  signed-out caller. Use `assert_refused` with a snapshot of all affected rows.
- Check scope and role rules for a caller who has a valid session. Include
  foreign IDs, missing IDs, and a real member without the required role.
- Assert the wire status, code and message on validation and business errors.
  Check that refusals leave the relevant data unchanged.
- Cover any filters, ordering, idempotency, concurrency, and notifications or
  jobs that the reference specifies. Set stored times explicitly for ordering
  and timestamp comparisons. Coordinate races with a lock or barrier.

Mark database tests `#[ignore = "requires TEST_DATABASE_URL"]`. The fixture
fails if that URL is absent and drops its test schema on success or panic.
With the dedicated test database configured, run the example tests with
`cargo test --locked -p rakazo-api --test pg_notes_acceptance -- --ignored`.

## 3. Put SQL in the repository

Create one repository type in `crates/db/src/`, following
[trusted_link_sites.rs](../../crates/db/src/trusted_link_sites.rs) or
[scratchpad.rs](../../crates/db/src/scratchpad.rs).

- Build the [tenant](../../crates/db/src/tenant.rs) from the authenticated actor.
  `Tenant::begin` applies transaction-local row security and locks current
  membership and space state until commit. It returns the current owner flag.
- Bind actor IDs in every scope-sensitive query. Trusted sites use the actor's
  `userId` across spaces. Scratchpad list and create scope the bot to the space
  and require it to be unarchived. Private items carry the caller's
  `memberUserId`. Shared items carry SQL `NULL`. Reuse the existing member-thread
  helper when entering a private bot's scratchpad, as the reference bot lookup does.
- Scratchpad edits query by item ID, space and member scope. For a shared item,
  lock the bot and read its current mode. If the bot is now private, require its
  creator or a space owner. Repeat the item's scope in the write predicate.
- Keep dependent reads, authorization and writes in one transaction. Take
  locks in a consistent order. Scratchpad locks membership before the bot and
  the bot before a dependent item write. Compare the drafted mode to the locked
  bot mode. Use database constraints to make concurrent duplicates safe.
- Generate row IDs with `pg_row::new_row_id`. Use `pg_timestamp::utc_timestamp`
  to decode PostgreSQL times and `pg_timestamp::iso_millis` for the wire
  representation. Return UTC ISO 8601 with exactly three fractional digits.

## 4. Mount a thin PostgreSQL handler

Follow [rpc_trusted_link_sites_pg.rs](../../bins/api/src/rpc_trusted_link_sites_pg.rs)
and [rpc_scratchpad_pg.rs](../../bins/api/src/rpc_scratchpad_pg.rs). Parse and
validate the contract, call the repository with the actor, and serialize the DTO.

Use [rpc_pg.rs](../../bins/api/src/rpc_pg.rs) for generic validation and
database errors. Map resources outside the actor's scope to the reference's
missing-resource response. Keep expected business errors explicit. Log only the
procedure and safe failure classification. Surface storage failures without
database messages or request values.

Select the PostgreSQL repository at the existing mount in
[app.rs](../../bins/api/src/app.rs). The example uses
[rpc_misc2.rs](../../bins/api/src/rpc_misc2.rs) to dispatch both backends at the
same paths. Do not mount a second router for a path that exists: the server stops at
start. Keep the memory mount working. When `pg_procedures.rs` exists, add
only the PostgreSQL procedures wired and covered by this change.

## Checklist

- [ ] Route, middleware, contract, SQL and reference tests agree.
- [ ] Queries bind the correct account, space and member scope.
- [ ] Locks cover dependent writes, and failures leave stored data consistent.
- [ ] Errors and timestamp precision match the wire contract.
- [ ] Served-router tests cover success, refusal, unchanged rows and restart.
- [ ] Affected crates pass locked tests and Clippy. Record the results of
      separately running the ignored PostgreSQL tests.
