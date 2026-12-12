# Changelog

## checkpoint/0.2.3 — QA vs original

- Registry completeness: the full contract has 494 procedures (388 client-called + 106 other; earlier counts missed the 7 nested `credentialProviders/*`). Every procedure now resolves non-404; the 49 previously missing other-class procedures return typed responses (401 unauthenticated, 400 invalid input, fixture-shaped success when authenticated; two intentionally typed 503s where minting a pairing secret or claiming an update started would be fabrication). A registry test pins the 494 inventory and posts all of them.
- Error envelopes match the TS oRPC wire exactly: errors are `{json:{code,message,status[,data]}}`, validation failures return the generic message instead of leaking serde text, unmatched procedures return a typed 404 envelope, wrong methods a typed 405, and 503s carry `Retry-After: 5`.
- The api binary now mounts ONE session-backed store graph (`live_router`): a real sign-up/session cookie authorizes bots/threads in the same process (previously the binary mounted unguarded separate stores and returned 401 to valid sessions).
- Crypto parity vs Node vectors: signed cookies use standard base64 exactly like TS with dual-spelling verification; the encrypted-search blind index now does NFKC folding, Unicode category tokenization, the 21 Han ranges, and JS UTF-16 prefix lengths; the missing connector actor id derivation (`rkz_` + HMAC-SHA256 hex) was added; fresh `rkz1:` AES-GCM vectors round-trip both directions.
- Binary smokes against real processes: api (:3100 defaults), supervisor (fake-Docker), worker (memory queue + health file + clean SIGTERM), updater (fake deploy dir, rollback fail-closed), CLI against a stub `/api/v1` server.
- Gated Postgres QA on a real PostgreSQL 18: schema apply (182 tables), lease queue topology, dual-path memory store; one test-isolation bug fixed (stub assumption vs real bots table).
- `docs/qa-comparison.md`: all 55 documented workflows mapped to Rust modules with tested-live / tested-seam / untested state (7 / 35 / 13).
- Tests: 1096 passed, 0 failed, 1 ignored (`threads/subscribe` framing strict test — SSE frames still carry bare events instead of TS `{json:event}` frames; the envelope unwrap for requests is fixed, frame shape remains).

## checkpoint/0.2.2 — Wave 9 batch 2: procedures 216 → 387 of 388

- All 172 remaining client-called procedures implemented across billing, bots, runs, routines, threads, pages/page-docs, voice, notifications, mail, search, workspaces, credentials, computer control, MCP, agent skills, artifacts, scheduler, updater, memory, activity, access grants, capabilities. No client-called procedure returns 404.
- One partial: `threads/subscribe` streams over SSE but frames bare events where TS wraps `{json:event}`.
- Tests: 1070 passed, 0 failed, clippy clean.

## checkpoint/0.2.1 — Wave 9 batch 1: procedures 25 → 216 of 388

- Account/auth, organizations, spaces, models, settings, connections, integrations, vault, connectors, bots-crud implemented; `passkey-real` now compiles against the latest webauthn crates with green tests (no live authenticator ceremony run yet).
- Tests: 945 passed, 0 failed, clippy clean.

## checkpoint/0.2.0 — Waves 1–8: skeleton to first RPC surface

- Research pack (`docs/01..05`), 13-crate workspace skeleton, contracts/domain ports, Postgres schema/topology/queue, auth (Argon2, sessions, API keys, content crypto), adapters (LLM, messaging REST, GitHub, MCP, voice, mailer), memory with Postgres twins, worker/supervisor/updater/CLI binaries, page-kit data model, first 25 RPC procedures, smoke bins.
- Tests: 850 passed, 0 failed, clippy clean.
