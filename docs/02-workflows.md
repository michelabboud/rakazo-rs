# 02 — Complete Workflow Catalog

Every workflow in the product, grouped by actor. File references point into
`~/projects/rakazo`. "Rust twin" names the target module in `rakazo-rs`
(workspace layout in [03-rust-stack.md](03-rust-stack.md)).

## A. User workflows (web / mobile / desktop — same bots and state)

| # | Workflow | How it runs today | Rust twin |
|---|----------|-------------------|-----------|
| A1 | Sign up / onboarding | Sign in at app or self-host; first bot "Chief" auto-created; user states job in plain words (`docs/getting-started.md`) | `api` auth + `core` bootstrap hook |
| A2 | Account settings | Avatar → General/Appearance/Language/Timezone; Security (password + passkey); Vault; Orgs (invite/roles); Usage; Export/Import/Delete; Billing credits/plans (`docs/account.md`) | `api` account domain |
| A3 | Spaces | Create → +New private space; chats/files/memory/computer/apps/credentials isolated per space; invite by email or 7-day 1-use link; per-member private chats (`docs/spaces.md`) | `core` space boundary (auth wall) |
| A4 | Chat with a bot | +New bot (templates); composer: Enter, attach, @mention, `/skill`, mic; Stop; pin/react/reply; cards never block chat; one bot = one continuous thread (`docs/bots-and-chats.md`, `PRODUCT.md:17-19`) | `core` threads + `web`/`mobile` clients |
| A5 | Group chats | 2–10 bots; `@Name` / `@everyone` routing; bot-to-bot shown view-only; subagent cards Running/Completed/Failed (`docs/groups.md`) | `core` group routing |
| A6 | Tasks board | Labs flag or `TICKET_BOARD_ENABLED`; Kanban/Table; statuses To do → In progress → In review → Blocked → Done / Won't do; assigning a task starts bot work (`docs/board.md`) | `core` tasks + run starter |
| A7 | Routines | Ask in chat or Routines → New; triggers: cron, change-watch (5 m–1 d poll), webhook, Git, email, Slack; Only-when filters; Test run / pause / history / Stop (`docs/routines.md`) | `worker` routine engine |
| A8 | Approvals | Ask / Auto / Never ask; cards Allow once / Always allow / Deny (non-blocking); 30 min unattended expiry (`UNATTENDED_APPROVAL_EXPIRE_AFTER_MS`); allow/block lists; spend limit (`docs/approvals.md`) | `core` action-approval (~500 lines) |
| A9 | Meetings | Bot chat → Meetings → link → Join (Zoom/Meet/Teams); admit + record consent; speaker transcript to Artifacts; Calendar auto-join series (`docs/meetings.md`) | `adapters` meetings |
| A10 | Voice and calls | Voice providers (ElevenLabs/OpenAI/…); hold-mic dictation; Speak reply; Call/Mute/Transcript/Hang up; bot calls user; bot phones US/CA businesses with approval (`docs/voice-and-calls.md`) | `adapters` voice/telephony |
| A11 | Memory | Bot `MEMORY.md` ≤ 4 KB (`RAKAZO_BOT_MEMORY_MAX_KB`), edit/download/delete; shared memory per Space; external providers isolated or shared (`docs/memory.md`) | `memory` crate (Markdown store first) |
| A12 | Pages | Ask bot in chat; page card full-screen with chat below; bot edits same page; live read-only data ≤ 8 sources, 15 s–24 h refresh; share links; comments; PDF (`docs/pages.md`) | `page-kit` port (sandboxed compile) |
| A13 | Skills | `/` invokes; library Browse / From GitHub (instructions only, scripts never run); bots save space-scoped skills; Teach-a-task: record on computer → draft → save/test → routine (`docs/skills.md`) | `core` skills |
| A14 | Computers | Team or Private computer per space; bot works in sandbox; user watches via screen proxy; teach recording (`docs/computer.md`, `PRODUCT.md:54-92`) | `supervisor` + `adapters` computers |
| A15 | CLI hand-off | `rakazo` bin: submit work, SSE wait for result (`apps/cli`) | `cli` crate (clap + SSE) |

## B. Agent execution workflows (the core loop)

| # | Workflow | Mechanics | Rust twin |
|---|----------|-----------|-----------|
| B1 | Run lifecycle | `RunStatus`: queued → leased → running → waiting_input / waiting_takeover → completed / failed / cancelled; legal moves table in `packages/core/src/runs/run-state.ts`; fences stop stale workers (`nextFence`) | `core` run-state (copy table exactly) |
| B2 | Run triggers (19) | Chat message, routine (cron/webhook/git/email/slack/watch), task assign, group mention, meeting, call, steering… (`RUN_TRIGGERS` in contracts) | `contracts` enums |
| B3 | Tool loop | Pi runtime streams model turns; tool calls checked by approval engine (read-only vs mutating regex, connector rules, webhook explicit); results can *taint* a run; usage recorded per operation kind (answer/setup/retrieval/subagent/compaction) | `adapters` runtime-pi port |
| B4 | Steering | User message during a run steers it (`messageSteersRun`); `run.steering.claimed` event; conversational vs background runs differ | `core` + `worker` |
| B5 | Computer use | Supervisor (port 7091, token) spawns per-user container (Chrome, fluxbox, screen capture); agent acts; screen lease + proxy secret; replay harness exists for tests | `supervisor` bin + computer providers |
| B6 | Subagents/groups | Bot spawns subagents (cards in chat); group bot-to-bot messages; team learning and recall eval suites cover this | `core` subagent flow |
| B7 | Context | Strategies: current / retrieval / snapshots / cache-aware (`AgentContextStrategy`); compaction turns; checkpoint files (`pi-runtime-checkpoint.ts`) | `adapters` runtime context |
| B8 | Model fallback | Provider error taxonomy (`model-errors.ts`), fallback chains, model recovery, thinking signatures, image context | `adapters` runtime |
| B9 | Scripted runtime | Deterministic fake model for tests (`AGENT_RUNTIME=scripted`); same event surface as Pi | `adapters` runtime-scripted (build first) |
| B10 | Run drain/shutdown | `RUN_DRAIN_ENABLED`, `drainRuns`, `RUN_DRAIN_MS`; worker health endpoint; shutdown signals stop loops cleanly | `worker` bin |

## C. Realtime and messaging workflows

| # | Workflow | Mechanics | Rust twin |
|---|----------|-----------|-----------|
| C1 | Thread subscription | Snapshot → replay → live; cursor on event `seq`; heartbeats (seq 0, never stored); idle timeout 45 s; reconnect backoff 1 s → 30 s (`core/src/threads/thread-subscription.ts`, `follow-stream.ts`) | `core` subscription state machine |
| C2 | Event stream | ~52 `ProductEventType`s (thread.*, run.*, computer.*, routine.*, skill.*, effect.*, agent.tool.*, usage.recorded) on `ProductEvent{id, spaceId, threadId, botId, seq, type, runId?, payload}` | `contracts` events |
| C3 | Postgres fanout | `PostgresRealtimeFanout`: LISTEN on `REALTIME_DATABASE_URL`; API and worker both publish/consume | `db` realtime module |
| C4 | Channel ingress | Webhook per provider `/api/v1/messaging/webhook/<provider>` mounts only when env set complete (Telegram, WhatsApp, Slack, Teams, Lark, Sendblue, Photon, Linq) | `api` messaging routes |
| C5 | Channel egress | Bot replies route back out the same channel; messaging bots share state with web/mobile (one bot, every surface) | `adapters` messaging |
| C6 | Read state | `markRead` capped at displayed sequence — cached chats must not over-read (commit `255c211ba`) | `core` threads (keep cap) |
| C7 | Notifications | Push (APNS VoIP config in worker), email lifecycle sender, reply notifications open at their message (commit `f198dd669`) | `worker` notifications |
| C8 | Inbound email | `/api/v1/email/inbound` (`INBOUND_EMAIL_*`); bot email policy CLI; email triggers routines | `api` email + `worker` |
| C9 | Phone calls | Outbound US/CA business calls need approval; call cards with transcript (`PHONE_CALLS_ENABLED`) | `adapters` telephony |

## D. Platform and data workflows

| # | Workflow | Mechanics |
|---|----------|-----------|
| D1 | Auth | Better Auth: email+password (reset revokes sessions), 6-digit email OTP (10 min), passkeys (web + mobile), Google/Apple OIDC, SCIM directory, API keys `rkz_` (hash-only, 60/min), MCP OAuth (JWT, DPoP replay check, 300 s access). Session-create hook bootstraps first space + security event. |
| D2 | Secrets | Encrypted DB store (default) or Infisical; `secrets:infisical` migrate/reverse CLIs with dry-run; orphan cleanup job (5.5 min guard); unavailable store → `/ready` 503 degraded, never silent plaintext. |
| D3 | Billing | Credits/plans; model credit cap + computer allowance admin CLIs; Stripe mounts only when configured. |
| D4 | Jobs | Graphile Worker (Postgres): run jobs, `RunStarter`, `RunReconciler`, dead-job pruner, routine retry reconciler, ticket change notifier, home-storage sweeper; `InMemoryJobQueue` twin for tests. |
| D5 | Files/artifacts | Artifact store (local/S3), home store (local/remote-disk FUSE), shared-storage CLI, space transfer CLI (export/import whole space). |
| D6 | Search | Substring memory search (score 1) in Markdown store; web providers (`WEB_PROVIDER=parallel,keyless-http`). |

## E. Developer workflows

| # | Workflow | Mechanics |
|---|----------|-----------|
| E1 | Dev boot | `pnpm dev`: first free port block (web 5173 / api 3100 / supervisor 7091, step 10 ×50); `RAKAZO_DEV_TAILNET=1` serves HTTPS via tailscale. |
| E2 | Branch databases | Migration changed vs `origin/main` → per-branch DB `sanitized_branch_sha256[0:8]`, created from shared TEMPLATE, reflink copy (`COPYFILE_FICLONE`), advisory lock; pruned when branch dies (`scripts/dev-branch-databases.ts`). |
| E3 | Unit tests | Vitest 3-way partition (processes / isolated / shared); emulator-only env pinned (`pin-test-env.ts`); unscoped DB access throws after each file. |
| E4 | Integration/e2e | Testcontainers Postgres 18 (or `CI_POSTGRES_URL`); per-file template DB copies; e2e boots real API + Playwright web; drained-access check. |
| E5 | Evals | 20 suites (product, memory, group-routing, approval, …); `--live` required, LLM judge, $5 default spend cap; offline = not-run, never fake-pass. |
| E6 | Computer replay | Recorded computer sessions replay offline in `rakazo/computer:local`; `--live --record` needs OpenRouter key. |
| E7 | Perf gates | Web chat budgets (200 ms open), desktop cold/warm launch, mobile stack delay-proxy; nightly verification. |
| E8 | Checks/ratchets | `pnpm checks`: offline rule ratchets with baselines (`--freeze/--tighten`), bundle-size, import-boundaries. |

## F. Release and ops workflows

| # | Workflow | Mechanics |
|---|----------|-----------|
| F1 | Server image | `v*` tag → build app/computer/updater images (Depot or GHCR), Trivy scan, provenance attestation, legacy GHCR mirror. |
| F2 | Production deploy | CI SSH `deploy-main $SHA` over Tailscale OIDC (gated by `PRODUCTION_DEPLOY_ENABLED`); updater service can plan/apply/rollback on the host (port 7092). |
| F3 | Desktop release | Tag checks (ancestor of main, monotonic) → mac universal signed+notarized, Windows Authenticode, Linux AppImage+snap → GitHub release feeds, winget PR, Snap stable. |
| F4 | Mobile release | EAS production build → App Store submit; Google Play AAB; rolling Android APK tag; OTA updates when safe. |
| F5 | PR previews | Two-stage (build without secrets → deploy with Fly token); one machine per PR; eviction at 90. |
| F6 | Backup/restore | Nightly dump+files, age encryption, offsite rclone; PITR enable/restore/drill; topology drill proves a queued run survives worker restart. |
| F7 | Self-host upgrade | `.env` beside Compose; restart applies; migration container runs first; restricted-network, k8s-sandbox and credential-proxy variants documented under `docs/self-host-*.md`. |

## G. Explicit non-goals / watch items

- **Exact app** (`apps/exact`, `.contract` DSL, external toolchain via `exact.mjs`): no Rust twin in v1. Recorded cut; revisit after core parity.
- **Marketing site** (`apps/www`): keep as static site; not part of the Rust server.
- **React Native / Expo and Electron shells**: clients stay thin over the same RPC; Rust value is server + core. A Tauri shell is an option in phase 6, not a promise.
