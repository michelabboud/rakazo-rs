# 04 — Execution Plan for `muse-ember-1.1` (Workflow, Max Fan-Out)

Executor: **muse-ember-1.1** at max effort, running a Muse **Workflow** with
parallel child agents. Each wave below is one workflow run (or one parallel
batch inside a run). Never run two waves that edit the same crate in parallel;
dependent work stays sequential. Each child gets: this plan, the docs pack,
and only its wave brief. Children return `complete / evidence / unresolved`
with file paths and test output — summaries without evidence do not count.

Global gates for every wave: `cargo build --workspace`, `cargo test -p <crate>`,
`cargo clippy -p <crate> -- -D warnings` green; no `unwrap()` on request paths;
every ported module names its TS source file in its header comment.

## Known remaining gaps (from completeness critic — handle inside waves)

Contracts per-domain schemas (Wave 2), core domain beyond runs (Wave 2),
auth internals (Wave 4), testkit/eval grading port (Wave 6 gate), live-data
cutover + dual-run strategy (Wave 3/8), provider wire details per messaging/
billing/connector (Wave 6, read each provider's TS body first), performance
budgets (Wave 8). oRPC event-iterator wire trace is still open — Wave 5 API
child must trace it before choosing the SSE shape.

## Wave 0 — Research close-out (fan-out: 8, parallel, read-only)

Re-run the eight scopes lost to quota in run 1: api, db, adapters, web-www,
mobile-desktop, cli-worker-exact, agent-runtime, realtime-messaging.
One child per scope, read-only, against `~/projects/rakazo`.
**Gate:** each returns inspected evidence (paths + symbols); merge findings
into docs 01–02 as an addendum commit before Wave 1. Unresolved items carry
forward in writing — they never silently vanish.

## Wave 1 — Skeleton (sequential, single child)

Workspace `Cargo.toml`, crates/bins layout from doc 03 §3, `rust-toolchain`
(1.98.1), CI (build/test/clippy), empty modules with TS-source header comments.
**Gate:** `cargo build --workspace` green on empty skeleton.

## Wave 2 — Contracts + core pure logic (fan-out: 6, parallel by domain group)

Children: (a) ids/time/enums, (b) bots+threads+events, (c) runs+approvals,
(d) routines+skills+tasks, (e) spaces+accounts+billing schemas,
(f) subscription/replay state machines.
Port Zod → serde/validator; copy the run-state transition table exactly;
port approval classifiers with their TS tests as Rust tests.
**Gate:** `cargo test -p contracts -p core` green; transition-table test
covers every legal + illegal move; event enum count = TS count (~52).

## Wave 3 — Data layer (fan-out: 3, parallel; then sequential merge)

Children: (a) schema export 182 models → SQL + SQLx types,
(b) three pools (app/migrate/realtime) + LISTEN fanout, (c) lease job queue
(+ in-memory twin). Merge sequentially; migration files stay SQL.
**Gate:** Rust bins connect to a disposable Postgres 18 (Testcontainers-style),
migrations apply cleanly, queue claim/ack/timeout tests pass, old TS app still
runs against the same DB (compatibility proof).

## Wave 4 — Crypto + auth (fan-out: 3, parallel)

Children: (a) sealed-box/secret store byte-parity (decrypt TS-written rows —
hard gate), (b) sessions/password/OTP/passkey, (c) SCIM + API keys + MCP OAuth.
**Gate:** parity fixtures from the TS repo decrypt in Rust; auth integration
tests (login, reset-revokes-sessions, `rkz_` rate limit 60/min) pass.

## Wave 5 — Server bins (fan-out: 4, parallel by bin)

Children: api (Axum RPC mount, auth/webhook/health routes), worker (job host,
run starter/reconciler, drain), supervisor (Docker via bollard, :7091),
updater (:7092 plan/apply/rollback). Shared `db`/`core` frozen during wave.
**Gate:** topology drill in Rust — queued run survives worker restart;
`/health` + `/ready` (incl. degraded 503) match TS behavior.

## Wave 6 — Adapters (fan-out: max, one child per provider kind)

Order inside wave: scripted runtime + fake computer **first** (they unlock
tests), then Pi runtime, then computers (17), messaging (9), voice/telephony,
memory providers, storage/secrets, MCP/connectors. One child per provider,
interface from `adapter-kit` port; no provider without its fake/emulator twin.
**Gate:** emulator-mode test suite green with zero network; canary tests stay
opt-in (`VERIFY_PROVIDERS` equivalent) and report not-run when keys absent.

## Wave 7 — Clients (fan-out: 3, parallel)

Web stays React against Rust RPC (contract diff = zero); mobile/desktop keep
shells; optional Tauri 2.13 desktop child only if owner asks. CLI (`clap`, SSE
wait) in parallel.
**Gate:** web e2e (Playwright) against Rust API passes; CLI submit→wait round
trip against scripted runtime passes.

## Wave 8 — Hardening + cutover (sequential)

Perf budgets from doc 02 §E7 as Rust benchmarks; observability parity (JSON
logs, redaction tests, OTel off by default); backup/restore drill; docs +
RUNBOOK; version bump, tag `checkpoint/<VERSION>`, push per playbook rule 6.1.
**Gate:** full suite + topology + backup drill green; cut list (Exact,
page-kit compiler, www) re-confirmed in writing with owner.

## Fan-out rules (bind every wave)

- Max parallel children per wave: **6–10** (crate-sized, never file-sized).
- Writers get isolated worktrees; read-only researchers share the checkout.
- One synthesis child per wave merges evidence and lists unresolved items;
  the next wave brief must name how each unresolved item is handled.
- A failed child is retried once with the failure text; a second failure
  stops the wave and is reported — never routed around.
- Quota guard: waves are sized to finish inside one usage window; if a 429
  hits, completed children replay from the journal on resume — do not restart
  the wave from zero.

## Definition of done (whole migration)

1:1 behavior against the workflow catalog (doc 02), proven by: contract tests,
emulator suite, topology drill, auth/crypto parity fixtures, and the recorded
cut list. Anything less is reported as partial, with the gap named.
