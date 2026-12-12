# Changelog

All notable changes to the Rakazo Rust migration. Versions are
checkpoint tags (`checkpoint/<VERSION>`); the `VERSION` file at the
repository root carries the current version. Test counts are the
counts recorded in each wave commit message.

## 0.2.0 — 2026-12-12 — Wave 8: hardening and cutover

Tag: `checkpoint/0.2.0` · 850 tests, 3 ignored. Final planned wave:
SQLx migration runner with deferred-migration holds, Postgres-backed
stores (env-gated `RAKAZO_STORE=postgres`), HMAC-signed session cookies
and passkey ceremonies (real verification behind `passkey-real`, enabled
in the API binary), mailer wiring for OTP/reset, Axiom/Sentry builders
and monitoring routes, worker telemetry constants, backup/restore
scripts, topology and perf-budget tests, [RUNBOOK.md](RUNBOOK.md), and
the Wave 8 status addendum in [docs/02-workflows.md](docs/02-workflows.md).
Scope honesty: this completes the original eight-wave plan, not the migration itself — 362 of 388 client-called procedures remain unimplemented (see docs/wave7-contract-gaps.md), and later breadth waves continue from there.
Gate verified live: disposable Postgres 18 ran the gated migrate,
queue, topology, and Postgres-store tests, plus a 182-table
dump/restore round-trip.

## 0.1.4 — 2026-12-12 — Wave 7: API completion

Tag: `checkpoint/0.1.4` ·
[ba96d51](https://github.com/michelabboud/rakazo-rs/commit/ba96d51e04bed3282b4eeaedb68d94359e470d51) ·
759 tests, 3 ignored.

- RPC domain routers for bots/threads/spaces (`rpc_bts`) and
  runs/routines/skills/messaging (`rpc_rrsm`) over in-memory stores,
  merged behind the generic `/rpc/{domain}/{procedure}` dispatch.
- Public bot API (`/api/v1/*`) and raw auth routes (`/api/auth/*`).
- Supervisor routes and Docker/fake backends completed; Pi worker
  wiring (runtime selection, background handlers for routine wakeups,
  secret cleanup, approval expiry, dead-job pruning).
- Contract shape tests pinning wire envelopes; gap inventory in
  [docs/wave7-contract-gaps.md](docs/wave7-contract-gaps.md)
  (388 client-called procedures: 25 implemented, 1 partial, 362
  missing at snapshot; envelope findings F1–F6).

## 0.1.3 — 2026-12-12 — Wave 6: adapters

Tag: `checkpoint/0.1.3` ·
[06d691b](https://github.com/michelabboud/rakazo-rs/commit/06d691b6f7f2a2df572481c9e8791f2ddbf11997) ·
687 tests.

- Pi runtime with context/compaction, provider registries for
  computers (18), memory providers, messaging channels (REST and
  TWA), voice/telephony, connectors, and the tools executor.
- Postgres-backed memory provider (`crates/memory/src/postgres.rs`)
  beside the in-memory Markdown store.

## 0.1.2 — 2026-12-11 — Wave 5: server binaries

Tag: `checkpoint/0.1.2` ·
[7564212](https://github.com/michelabboud/rakazo-rs/commit/75642120e2c7b44e9f959d50f5748f50bba8840c) ·
500 tests.

- `rakazo-api` (Axum on 3100: `/health`, `/ready`, generic RPC
  dispatch, SSE thread stream, signed-in guard).
- `rakazo-worker` (Postgres lease queue with in-memory fallback,
  run drain, heartbeat health file, scripted/Pi runtime selection).
- `rakazo-supervisor` (port 7091, bearer-token auth, Docker via
  bollard or fake backend) and `rakazo-updater` (port 7092,
  plan/apply/rollback over Compose).
- `rakazo-cli` (clap: `login`, `bots`, `chat`, `task create|get|wait|send`
  with SSE wait).

## 0.1.1 — 2026-12-11 — Waves 3–4: data layer, crypto parity, auth

Tag: `checkpoint/0.1.1` ·
[a54c3eb](https://github.com/michelabboud/rakazo-rs/commit/a54c3eb1a51bc9af5625ffe0d0c8f4e00ccf470e) ·
340 tests.

- Schema export: `scripts/export-schema.py` turns the TS Prisma
  schema into `crates/db/migrations/0001_base.sql` (182 tables).
- Live Postgres lease job queue with its in-memory twin, three
  database pools (app/migration/realtime), deferred-migration
  handling, and row-level-security context.
- Auth slices: api keys (`rkz_`, hash-only), sessions, password,
  email OTP, SCIM, MCP OAuth; sealed-box content crypto with
  Node-verified `rkz1:` byte parity (TS-written rows decrypt in Rust).
- README migration story, upstream credits, and hero image
  ([326f568](https://github.com/michelabboud/rakazo-rs/commit/326f5684ddf2984c7935ad546f0df1fd00ae31a1)).

## 0.1.0 — 2026-12-11 — Waves 1–2: skeleton, contracts, core ports

Tag: `checkpoint/0.1.0` ·
[60b542d](https://github.com/michelabboud/rakazo-rs/commit/60b542d8ada4c2249c83057125bb4cae2b2cd419) ·
266 tests green.

- Workspace skeleton: 8 crates (`contracts`, `core`, `db`, `auth`,
  `adapters`, `memory`, `logging`, `page-kit`) and 5 binaries
  (`api`, `worker`, `supervisor`, `updater`, `cli`), Rust 1.98.1
  pinned.
- Contracts: the 17 TS RPC domains as serde structs with the same
  JSON wire names, event types, ids, and enums.
- Core ports: run-state transition table copied exactly, approval
  engine, routine schedules, thread subscription and retry state
  machines, follow-stream, scripted runtime with fake sandbox,
  in-memory memory store, log redaction.
