# Rakazo — Rust Migration

![A cobalt robot hands stacked blue documents and puzzle pieces to an ivory-and-copper robot holding a glowing gear blueprint, in a sunlit workshop.](docs/assets/rakazo-migration-hero.jpg)

*A mountain of TypeScript, handed over piece by piece. One blueprint, kept
exact.*

> **Warning: alpha software.** This port is still under active development
> and is not fully tested. Expect rough edges, missing pieces, and breaking
> changes. Do not rely on it for production use yet.

**Same product. Same behavior. New engine.** This repository is a full Rust
rewrite of [Rakazo](https://github.com/elie222/rakazo) — the personal-AI-agent
platform with chat bots, persistent memory, routines, approvals, computer use,
messaging channels, voice calls, and multi-client apps — rebuilt as close to
one-to-one as Rust allows.

The original TypeScript system lives at
[github.com/elie222/rakazo](https://github.com/elie222/rakazo) (Apache-2.0).
This Rust port follows it behavior for behavior: every piece of logic gets a
Rust twin, or an explicitly recorded cut. Nothing is dropped in silence.

## Why migrate

- **One native binary instead of a Node runtime.** The API, worker, sandbox
  supervisor, updater, and CLI become small Rust binaries with no `node_modules`.
- **Postgres stays the only datastore.** The original already runs its queue
  and realtime bus on Postgres with no Redis. The Rust port keeps that shape,
  so existing databases, `.env` files, and operators carry over unchanged.
- **Contracts first.** The 17-domain RPC contract ports before any server
  work, so clients and server bind to the same types from day one.
- **Tests travel.** Each ported module keeps the intent of its TypeScript
  tests, and the emulator-only test mode (scripted agent runtime, fake
  sandbox) is rebuilt before any live provider.

## Status

| Wave | Scope | State |
|------|-------|-------|
| 0 | Research close-out: infrastructure map, full workflow catalog | Done |
| 1 | Workspace skeleton: 13 crates and binaries | Done — `checkpoint/0.1.0` |
| 2 | Contracts + core domain ports (run state, approvals, routines, threads) | Done — 266 tests green |
| 3 | Data layer: schema export, live Postgres queue, row-level security | Done — 340 tests green |
| 4 | Auth: sessions, passkeys, SCIM, API keys, MCP OAuth, crypto parity | Done — Node-verified `rkz1:` parity |
| 5 | Server binaries: API, worker, supervisor, updater | Done — 500 tests green |
| 6 | Adapters: Pi runtime, 18 computer providers, 9 messaging channels, voice | Done — 687 tests green |
| 7 | API completion: RPC domains, public bot API, auth routes, supervisor routes | Done — 759 tests green |
| 8 | Hardening and cutover: migrations, Postgres stores, signed cookies, observability | Done — 850 tests green |

All eight planned waves were executed by `checkpoint/0.2.0`. That is **not** a complete migration, and this server is not ready to replace the TypeScript one:

- All but one of the 388 client-called procedures answer fully; `threads/subscribe` is partial (see [docs/wave7-contract-gaps.md](docs/wave7-contract-gaps.md)). About 275 of them still answer from sample data in process memory, also when the API runs on PostgreSQL.
- Accounts and sign-in, conversations, bots, routines, files and the public API work on PostgreSQL.
- The worker runs conversations but registers no bot tools yet, and handles 6 of the 39 TypeScript job types.

The plan for the rest is [docs/plans/2026-12-13-areas-on-postgresql.md](docs/plans/2026-12-13-areas-on-postgresql.md).

Waves 1–2 at [checkpoint/0.1.0](https://github.com/michelabboud/rakazo-rs/releases/tag/checkpoint%2F0.1.0):
the full contract domains, the exact run-state transition table, the approval
engine core, thread subscription and retry state machines, routine schedules,
the three Postgres pools with the lease job queue, log redaction, the
in-memory memory store, the sealed-box crypto format, and the scripted
runtime with a fake sandbox. The workspace builds clean and passes 266 tests.

## How the migration works

1. **Behavior first, language second.** The TypeScript code is the
   specification. Each Rust file names its TypeScript source in its header,
   and surprising behavior (the 46 event types, the 5-minute run lease, the
   `markRead` sequence cap) is copied exactly.
2. **One phase, one gate.** A wave lands only when its acceptance checks pass:
   build, tests, and clippy at deny-warnings. Unresolved items are carried
   forward in writing, never silently dropped.
3. **Recorded cuts.** Three pieces stay out of the Rust server in v1, on
   purpose: the Exact `.contract` DSL experiment, the page-kit JavaScript
   compiler (pages keep their data model and validation), and the marketing
   site. Each cut is listed in the workflow catalog with its reason.

## From TypeScript to Rust

| Original (TypeScript) | Here (Rust) |
|---|---|
| `packages/contracts` — Zod + oRPC schemas, 17 domains | `crates/contracts` — serde structs, same JSON wire names |
| `packages/core` — pure domain logic, state machines | `crates/core` — run state, approvals, threads, routines |
| `packages/db` — Prisma 7, 182 models, 422 migrations | `crates/db` — SQLx 0.9, three pools, Postgres lease queue |
| `packages/auth` — Better Auth (passkey, SCIM, MCP OAuth) | `crates/auth` — argon2, webauthn-rs, same `rkz_` API keys |
| `packages/adapters` + `adapter-kit` — 18 computer, 9 messaging providers | `crates/adapters` — same provider interfaces, scripted runtime first |
| `apps/api` — Hono + oRPC on port 3100 | `bins/api` — Axum 0.8 on port 3100 |
| `apps/worker` — Graphile Worker jobs on Postgres | `bins/worker` — SQLx lease queue, same job names |
| `infra/sandboxes/supervisor` — port 7091 | `bins/supervisor` — Docker API via bollard |
| `apps/cli` — `rakazo` npm bin | `bins/cli` — clap, same SSE wait flow |

## Stack (latest stable, verified December 2026)

Rust 1.98.1 · Tokio 1.54 · Axum 0.8.9 · SQLx 0.9.1 · serde · tracing ·
reqwest with rustls · aes-gcm for the original `rkz1:` ciphertext format ·
clap for the CLI. Full rationale and alternatives considered live in
[docs/03-rust-stack.md](docs/03-rust-stack.md).

## Repository layout

```
rakazo-rs/
  crates/   contracts, core, db, auth, adapters, memory, logging, page-kit
  bins/     api, worker, supervisor, updater, cli
  docs/     01 infrastructure · 02 workflows · 03 Rust stack · 04 build plan
  assets    hero image under docs/assets/
```

## Build

Prerequisite: Rust 1.98.1 (pinned in `rust-toolchain.toml`).

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

Runtime configuration keeps the original environment variable names, so an
existing Rakazo `.env` points the Rust binaries at the same services.

## Documentation

| File | Contents |
|------|----------|
| [docs/01-infrastructure.md](docs/01-infrastructure.md) | Current system map: every app, package, service, port, and data store |
| [docs/02-workflows.md](docs/02-workflows.md) | Every workflow end to end: user, agent, messaging, dev, release, ops |
| [docs/03-rust-stack.md](docs/03-rust-stack.md) | Rust target design and verified crate choices |
| [docs/04-ember-execution-plan.md](docs/04-ember-execution-plan.md) | Wave-by-wave build plan with gates and fan-out rules |

## Credits and references

This is a rewrite of **Rakazo**, created and maintained upstream at
[github.com/elie222/rakazo](https://github.com/elie222/rakazo) under the
Apache License 2.0. All product design, workflows, and behavior being ported
here originate with the upstream project and its contributors. The upstream
checkout used as the specification for this port is
`~/projects/rakazo` at commit `f02f7ece7`.

Upstream third-party notices (see the original `NOTICE` file): the Grok bot
importer adapts OpenMausBot's `shared/grok-import.ts` by Milind Soni and
OpenMausBot contributors (Apache-2.0), which in turn adapts Nous Research's
agent-importers plugin from `hermes-official-plugins` (MIT). Those credits
carry into any future Rust port of that importer.

The Rust rewrite in this repository is by
[Michel Abboud](https://github.com/michelabboud). The hero illustration at
the top was generated for this migration. Licensed under Apache-2.0, same as
upstream — see the upstream
[LICENSE](https://github.com/elie222/rakazo/blob/main/LICENSE).
