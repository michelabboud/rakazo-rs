# Rakazo — Rust Migration (1:1)

Source of truth (TypeScript, do not edit): `~/projects/rakazo`
Target (this repo): full Rust rewrite, as close to one-to-one as Rust allows.

## Read in this order

| # | File | What it gives you |
|---|------|-------------------|
| 1 | [docs/01-infrastructure.md](docs/01-infrastructure.md) | Current system map: every app, package, service, port, data store |
| 2 | [docs/02-workflows.md](docs/02-workflows.md) | Every workflow end to end: user, agent, messaging, dev, release, ops |
| 3 | [docs/03-rust-stack.md](docs/03-rust-stack.md) | Rust-optimized target design + verified latest-stable crates |
| 4 | [docs/04-ember-execution-plan.md](docs/04-ember-execution-plan.md) | Build plan for `muse-ember-1.1`: phases, waves, max fan-out, gates |

## Ground rules for the migration

1. **Behavior first, language second.** Every TypeScript behavior gets a Rust twin or an explicit, recorded cut. No silent drops.
2. **Postgres stays the only datastore.** No Redis. Queue and realtime stay on Postgres (LISTEN/NOTIFY + lease tables), exactly as today.
3. **Contracts are the API.** The 16-domain RPC contract (`packages/contracts`) is ported first; clients and server both bind to it.
4. **Tests travel.** Each ported module keeps its test intent; the emulator-only test mode (`AGENT_RUNTIME=scripted`, `SANDBOX_PROVIDER=fake`) is replicated before any live provider.
5. **One phase, one gate.** A phase lands only when its acceptance checks pass. See the execution plan.

## Status

Research complete. Awaiting build start under `muse-ember-1.1` (see execution plan).
