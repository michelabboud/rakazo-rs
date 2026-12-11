# 03 — Rust-Optimized Target Design and Stack

Toolchain on this machine: **Rust 1.98.1 stable** (2026-09-01). All versions
below verified as latest stable in December 2026 (crates.io / release pages).

## 1. Design moves (TypeScript → Rust)

| # | Current (TS) | Rust target | Why |
|---|--------------|-------------|-----|
| 1 | Prisma client + 423 migrations | **SQLx 0.9.1** with checked queries + plain SQL migration files | Same Postgres, compile-time query checks, no Node runtime; migrations stay SQL so existing DBs upgrade in place |
| 2 | Graphile Worker (Postgres queue) | Own lease queue on SQLx: `jobs` table, `FOR UPDATE SKIP LOCKED`, visibility timeout | 1:1 with Graphile semantics (also `WAKEUP_DRIVER=memory` twin for tests); ready-made crates (`apalis-postgres` 1.1.1, `pgmq` 0.34 alpha) stay out of the core path — alpha deps do not carry production |
| 3 | Postgres LISTEN fanout | `sqlx` PgListener + in-process broadcast (`tokio::sync::broadcast`) | Same wire behavior: snapshot → replay → live by `seq` |
| 4 | Hono + oRPC (`/rpc/*`) | **Axum 0.8.9** + Tower; RPC as typed Axum handlers generated from the ported contract | One typed contract still drives server + clients; SSE via Axum `Sse` for thread streams |
| 5 | Zod schemas (contracts) | `serde` + `validator` structs; state tables as Rust enums + transition fns | Contract stays the single source: 16 domains, ~52 event types, 19 run triggers, 9 error kinds |
| 6 | Better Auth | `auth` crate port: `jsonwebtoken`, `argon2`, `webauthn-rs` (passkey), own session/SCIM/API-key tables | Same tables (`user/session/account/verification/oauth*/api_key`); `rkz_` hash-only keys, 60/min limit kept |
| 7 | Pi agent runtime | `runtime` crate: `reqwest` streaming (SSE) to OpenAI-compatible endpoints + scripted runtime twin | Same event surface (`AgentRuntimeEvent`), approval checks stay in `core` |
| 8 | Encryption (AES-GCM sealed box) | `aes-gcm` + `chacha20poly1305` (RustCrypto), `secrecy` for key material | Byte-compatible ciphertext format is a phase-1 gate — old rows must decrypt |
| 9 | Docker sandbox supervisor | `supervisor` bin: `bollard` (Docker API) + Axum on 7091, same token auth | Same computer image, same limits (2 g / 2 cpu / 2048 pids) |
| 10 | Cron (croner) | `cron` crate + own change-watch poller | Routine triggers 1:1 (cron, watch 5 m–1 d, webhook, git, email, slack) |
| 11 | Lingui i18n (21 locales) | `fluent` (Project Fluent) message catalogs; locale files converted once | 21 locales preserved; compile-time key checks |
| 12 | Page-kit sandbox (sucrase, no eval) | Keep JS sandbox boundary: pages stay data + vetted kit components; compiler port deferred | No `eval` equivalent ships; risk contained, recorded as known gap |
| 13 | React/Expo/Electron clients | Clients unchanged against Rust API first; optional Tauri 2.13 shell later | Server parity unblocks everything; UI rewrite is not on the critical path |

## 2. Crate choices (verified latest stable, Dec 2026)

| Concern | Crate | Version | Notes |
|---------|-------|---------|-------|
| Async runtime | `tokio` | 1.54.1 | Full features; 1.54.1 clears all advisories |
| HTTP server | `axum` | 0.8.9 | Tower ecosystem; MSRV 1.80 |
| Middleware | `tower` / `tower-http` | 0.5 / 0.7 | CORS, tracing, limits |
| Database | `sqlx` | 0.9.1 | Postgres, compile-time checked, own pool |
| Migrations | SQL files + `sqlx migrate` | — | Reuse exported Prisma SQL as base |
| HTTP client | `reqwest` | 0.13 | rustls, streaming SSE for models/messaging |
| TLS | `rustls` | 0.23 | No OpenSSL dependency |
| Serde | `serde` / `serde_json` | 1.0 | Contract types |
| Errors | `thiserror` / `anyhow` | 2 / 1 | Typed RPC errors mirror `rpc-errors.ts` |
| Logging | `tracing` + `tracing-subscriber` | 0.1 / 0.3 | JSON stdout; redaction layer ports `logging/redaction.ts` |
| Telemetry | `opentelemetry` + `tracing-opentelemetry` | 0.3x | Worker-only spans `rakazo.agent.run`, off by default |
| Auth crypto | `argon2`, `jsonwebtoken`, `webauthn-rs` | current | Passwords, JWT/MCP OAuth, passkeys |
| Encryption | `aes-gcm`, `chacha20poly1305`, `secrecy` | current | Sealed-box parity |
| Object storage | `aws-sdk-s3` (or `object_store`) | current | S3/Azure via config, same env names |
| Docker | `bollard` | current | Supervisor → Docker socket |
| CLI | `clap` | 4 | `rakazo` bin + SSE wait (`reqwest` eventsource) |
| Config | `figment` + dotenvy | current | Same env var names (370) — operators keep `.env` |
| Validation | `validator` | current | Mirrors Zod refinements (e.g. bot name ≤ 80) |
| Dates/cron | `chrono`, `cron` | current | IsoDate offset format kept |
| Desktop (optional) | `tauri` | 2.13.0 | Phase 6 option only |

## 3. Target workspace (in this repo)

```
rakazo-rs/
  Cargo.toml            # workspace
  crates/
    contracts/          # 16 RPC domains, events, enums (port first)
    core/               # run-state, approvals, threads, routines, skills, tasks
    db/                 # SQLx pools (app/migrate/realtime), lease queue, migrations/
    auth/               # sessions, passkey, SCIM, API keys, MCP OAuth
    adapters/           # runtime (pi+scripted), computers(17), messaging(9), voice, memory, storage
    memory/             # Markdown memory store
    logging/            # tracing + redaction + sinks (axiom/sentry)
    page-kit/           # page model + validation (compiler deferred)
  bins/
    api/                # Axum server :3100
    worker/             # job host, run executor, reconcilers
    supervisor/         # computer supervisor :7091
    updater/            # host updater :7092
    cli/                # rakazo bin
  clients/              # later: web (unchanged React), desktop-tauri (option)
  docs/                 # this pack
```

Env compatibility rule: every name in `.env.example` keeps its meaning.
`WAKEUP_DRIVER=graphile` maps to the SQLx lease queue; `memory` maps to the
in-memory twin. Operators migrate by pointing the Rust bins at the same `.env`.

## 4. Hard parts (ranked)

1. **Pi runtime parity** — streaming, fallback chains, thinking signatures, image context, checkpoints. Largest single port; scripted twin first.
2. **Ciphertext compatibility** — versioned secret format + content encryption must read TS-written rows, or migration needs a re-encrypt job.
3. **Approval engine** — ~500 lines of regex/classifier logic; port with its tests character-for-character in intent.
4. **Realtime seq semantics** — snapshot/replay/live, heartbeat, `markRead` cap; small code, high correctness bar.
5. **Prisma → SQL** — 182 models; generate SQLx types from the live schema, keep migrations as SQL.
6. **Page-kit compiler** — deferred; pages render from data + kit until a safe compiler exists.
7. **Exact DSL** — cut from v1 (recorded in workflows doc, section G).
