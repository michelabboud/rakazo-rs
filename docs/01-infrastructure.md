# 01 — Current Infrastructure (TypeScript source system)

Source: `~/projects/rakazo` at `f02f7ece7` (pnpm 12 monorepo, Node 24, TypeScript 7).
Scale: ~8,050 files; 5,040 `.ts` + 1,196 `.tsx`; 423 Prisma migrations; 182 Prisma models.

## 1. Monorepo layout

| Area | Path | Files | Role |
|------|------|------:|------|
| API server | `apps/api` | 591 | Hono 4.13 HTTP + oRPC server; all product logic entry |
| Web app | `apps/web` | 1,127 | React 19 + Vite SPA (vite preview in prod) |
| Mobile app | `apps/mobile` | 1,288 | Expo 58 / React Native (iOS + Android) |
| Desktop app | `apps/desktop` | 246 | Electron 45 (main/preload/renderer) |
| Exact app | `apps/exact` | 399 | `.contract` DSL experiment (229 `.contract` files) |
| CLI | `apps/cli` | 12 | `rakazo` npm bin: hand work to bots from terminal |
| Worker | `apps/worker` | 7 | Background jobs, run execution, reconcilers |
| Marketing site | `apps/www` | 199 | Public site |
| Domain core | `packages/core` | 440 | Pure domain logic, state machines (~185 modules) |
| RPC contracts | `packages/contracts` | 203 | Zod + oRPC schemas, 16 domains, ~120 modules |
| Adapters | `packages/adapters` | 1,572 | Every external provider implementation |
| Adapter interfaces | `packages/adapter-kit` | 46 | Provider traits/registry (TS interfaces) |
| Database | `packages/db` | 661 | Prisma 7, Postgres, 182 models, 423 migrations |
| Auth | `packages/auth` | 67 | Better Auth 1.7 (passkey, SCIM, MCP OAuth, API keys) |
| UI kit | `packages/ui-web` | 90 | Base UI + Tailwind components (~35) |
| Chat UI | `packages/chat-ui` | 55 | Markdown (unified/remark), mentions, mermaid |
| i18n | `packages/i18n` | 71 | Lingui 6, 21 locales |
| Logging | `packages/logging` | 42 | Structured logs, Axiom/Sentry, redaction |
| Memory | `packages/memory` | 5 | Markdown memory store on Prisma |
| Page kit | `packages/page-kit` | 82 | Sandboxed live pages (sucrase compile, no eval) |
| Test kit | `packages/testkit` | 322 | Integration/e2e/evals/perf harnesses |
| Design tokens | `packages/ui-tokens` | 25 | Dark/light tokens, layout constants |

Build: Turborepo (`turbo build/check/test`), Biome lint, `tsrs` typecheck.
Dev entry: `pnpm dev` → `scripts/dev.mjs` (api + worker + web + sandbox-supervisor).

## 2. Runtime topology (self-host production)

From `infra/compose/docker-compose.prod.yml`:

| Service | Image/source | Port | Notes |
|---------|--------------|------|-------|
| postgres | postgres:18 (pinned sha) | internal | Sole datastore, queue and realtime bus |
| migrate | app image | — | `pnpm db:deploy` (Prisma migrate) then exits |
| api | `ghcr.io/elie222/rakazo/app` | 3100 | Hono + oRPC; `API_HOST=127.0.0.1` behind proxy |
| worker | app image | health only | Graphile Worker (Postgres), concurrency 4 |
| web | app image | 5173 | Vite preview serving built SPA |
| caddy | caddy | 80/443 | TLS, JSON access logs |
| updater | `ghcr.io/elie222/rakazo/updater` | 7092 (control net) | Hono: `/health /state /plan /apply /rollback`, bearer token |
| supervisor | sandbox image | 7091 | Spawns per-user computer containers (Docker socket) |
| pitr (profile) | `Dockerfile.pitr` | — | `pg_receivewal` to S3, age-encrypted |

Networks: `edge / app / control / data (internal) / backup`.
Volumes: `postgres, pgdata, appdata, caddydata, webassets, pitrspool`.

Other topologies:

- **Dev compose** (`docker-compose.yml`): supervisor on Docker socket, `rakazo/computer:local`, `SANDBOX_PROVIDER=docker`.
- **Railway** (`infra/railway/`): one service (api+worker+web) + PG16, loopback API, no public PG endpoint.
- **Render** (`render.yaml`): web service 1c/2g + PG16, 10 GB disk at `/data`, remote computers only.
- **Fly preview** (`infra/preview/`): one PR = one Fly machine (`rakazo-pr-<n>`), fake models/computers, evicted at 90 machines.
- **Cloud-init** (`infra/cloud-init/`): single Ubuntu VM at `/srv/rakazo`, deployed by SSH over Tailscale OIDC.

There are **no Kubernetes deployment manifests**. Kubernetes is only one sandbox backend among many.

## 3. Data layer

- **Prisma 7.10** (`@prisma/adapter-pg` + `pg` 8.23) over Postgres 18 (dev/prod), PG16 on Railway/Render.
- **182 models**, **423 migrations**. Two roles: owner (`DATABASE_MIGRATION_URL`, runs migrations) and app (`DATABASE_URL`, user `rakazo_app`, RLS-enforced, non-superuser).
- **Realtime**: `REALTIME_DATABASE_URL` (defaults to `DATABASE_URL`) holds long-lived `LISTEN` connections, bypassing poolers.
- **Queue**: Graphile Worker on Postgres (`WAKEUP_DRIVER=graphile`; `memory` in tests). Jobs: runs, secret cleanup, reconcilers, dead-job pruner.
- **No Redis/Valkey anywhere** (verified by search). Postgres is datastore + queue + realtime.
- **Storage**: local `DATA_DIR` (default `./data`) or S3-compatible object storage (`OBJECT_STORAGE_*`, s3 or azure-blob); optional remote disk (`archil`) FUSE homes.
- **Secrets**: Postgres ciphertext columns by default (`SECRET_STORE=encrypted`, versioned format, AES via master keys `ENCRYPTION_MASTER_KEYS`, optional AWS KMS). Optional Infisical store (`SECRET_STORE=infisical`) with 256-entry/30 s cache and degraded-start mode.
- **Content encryption**: `CONTENT_ENCRYPTION` on outside dev; `ENCRYPTION_KEY` (64-hex) always kept for legacy creds/OTP/OAuth.

## 4. API surface

- Framework: **Hono 4.13** on `@hono/node-server`; app factory in `apps/api/src/app.ts` (`createApp`), router in `src/router.ts`.
- **RPC**: oRPC 1.16 server mounted from `appContract` (16 domains: account, artifacts, billing, bots, computers, devices, integrations, meetings, models, routines, runs, skills, spaces, threads, …). Path shape `/rpc/<domain>/<procedure>`.
- **Auth routes**: `/api/auth/*` (Better Auth), SCIM directory route, MCP OAuth (`prepareMcpAuthorization`), bot-access public API + MCP server (`server.json`: `com.rakazo/rakazo` → `https://app.rakazo.com/api/mcp`).
- **Webhooks**: `/api/v1/messaging/webhook/<provider>`, `/api/v1/email/inbound`, meeting webhooks, marketing email routes.
- **Health**: `/health`, `/ready` (503 + `degraded:true` when secret store unavailable).
- Guards: one router context per route class — *tenant* (signed-in) vs *system* (auth/webhooks).

## 5. Provider matrix (adapters)

Interfaces in `packages/adapter-kit/src/*.ts` (agent-runtime, computers, messaging, telephony, voice, memory, billing, connectors, …); implementations in `packages/adapters/src/providers/<kind>/`:

| Kind | Providers |
|------|-----------|
| Computer/sandbox (17) | docker, e2b, daytona, boat, boxd, instabox, createos, exe, incus, kubernetes, railway, digitalocean, wuying, local-vm, desktop, none, **fake** (tests) |
| Messaging (9) | telegram, whatsapp, linq, linq-whatsapp, photon, sendblue, slack, teams, lark |
| Model runtime | Pi runtime (`AGENT_RUNTIME=pi`), scripted runtime (tests), OpenAI-compatible, OpenRouter/Anthropic/DeepSeek keys, local models (Ollama-style `:11434/v1`) |
| Voice/telephony | ElevenLabs, OpenAI + telephony providers; phone calls US/CA (`PHONE_CALLS_ENABLED`) |
| Memory (5+) | Supermemory, Serenity, Honcho, Hindsight, Mnemoverse + built-in Markdown store |
| Storage/secrets | S3/Azure, archil remote disk, encrypted DB store, Infisical, credential proxy + vault providers |
| Other | MCP (stdio, max 250 tools), Composio, Pipedream, Stripe billing, PostHog/Axiom/Sentry |

Tests pin emulators: `AGENT_RUNTIME=scripted`, `SANDBOX_PROVIDER=fake`, `WAKEUP_DRIVER=memory`, analytics off.

## 6. Clients

- **Web**: React 19.3 + Vite, react-router 7, TanStack Query 5 + oRPC client, Lingui, Tailwind 4, Sentry browser via `/api/monitoring/config`. Budgets: openChat 200 ms, cached switch 100 ms, first paint 1500 ms.
- **Mobile**: Expo 58, expo-notifications/audio/calendar, passkey + SSO deep links, offline cache with sequence-capped `markRead`.
- **Desktop**: Electron 45, signed/notarized macOS universal, Windows Authenticode, Linux AppImage+snap; SSO compat shim.
- **CLI**: esbuild bundle, SSE wait (`apps/cli/src/sse.ts`, `wait.ts`), config in `config.ts`.

## 7. Config surface

`.env.example`: 809 lines, **370 unique vars** (288 live + 86 commented). Required core: `POSTGRES_PASSWORD`, `DATABASE_URL`, `DATABASE_MIGRATION_URL`, `BETTER_AUTH_SECRET` (32+), `ENCRYPTION_KEY` (64-hex), `SANDBOX_SUPERVISOR_TOKEN`, `SCREEN_PROXY_SECRET`. Everything else is opt-in per provider set; a provider mounts only when its full env set is present. Full catalog: section 2 of the workflows doc and `.env.example` itself.

## 7b. Verified refinements (second research pass)

- **Migrations**: 422 migration directories (each `migration.sql`); deferred migrations held one release via `_deferred_migrations` table — Rust migrator must replay this rule.
- **RLS**: 266 `CREATE POLICY` hits across 37 migration files; runtime role `rakazo_app` is `NOLOGIN NOBYPASSRLS`; bypass key = HMAC-SHA256(password). ~110 models under row security; no context = no rows.
- **Content encryption**: AES-256-GCM, format `rkz1:<spaceKeyId>:base64url(iv|ct|tag)`, AAD binds table/column/row/space; per-space keys wrapped in `space_keys`. 16 models carry encrypted columns. This format is the Wave-4 byte-parity target.
- **Realtime transport**: oRPC event-iterator over fetch (SSE-style streaming), heartbeats 20 s, session recheck 10 s; `pg_notify` channel `rakazo_events`, max payload 7,900 bytes with catch-up. **No WebSocket route** except phone-audio and desktop device-hub upgrades. **No presence system** and **no LiveKit** anywhere — voice is HTTP speak/transcribe plus Twilio telephony (`TELEPHONY_PROVIDER=twilio|emulator`).
- **Contract size**: 17 RPC groups in `appContract`; contracts package = 201 src files. Adapter registry has 18 slots; computer providers = 18 kinds, voice = 9, memory = 5, messaging = 9.
- **Run dispatch**: no queue on the hot path — `RunStarter` runs in-process or hands off via realtime `runs:ready`; lease = 5 min, fence = owner+generation; drain only with `RUN_DRAIN_ENABLED=true`.

## 8. CI, release, ops

- **CI** (`ci.yml`): changed-area gating → build, static checks (Biome, `tsrs`, Python safeguard tests), unit shards 1–4, process suites (42 files), Postgres journey shards 1–4 (postgres:18-alpine), PG upgrade test. Playwright web e2e; nightly perf 02:23 UTC.
- **Security**: CodeQL daily 03:41 + dependency review; Trivy image scans; Depot builders with GitHub fallback; provenance attestation.
- **Release**: desktop on `v*` tags (mac/win/linux + winget + Snap), mobile via EAS (App Store, Play internal/production, rolling Android APK), CLI to npm (trusted publisher), OTA via `eas update`.
- **Backup**: nightly 02:15 UTC systemd timer — `pg_dump` custom + `appdata.tgz`, age-encrypted, keep 3 local / 14 offsite (rclone); PITR drills; restore scripts.
- **Observability (all opt-in, off by default)**: stdout JSON logs (`LOG_LEVEL/LOG_FORMAT`), Axiom, Sentry (HMAC pseudonyms), worker-only OpenTelemetry (`rakazo.agent.run` spans), PostHog. `security_events` table, 90-day retention.
