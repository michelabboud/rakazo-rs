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

## H. Wave 8 status addendum (hardening + cutover)

State at `checkpoint/0.1.4` (759 tests) plus the Wave 8 docs/hardening
pass; the Wave 8 gate (full suite incl. gated Postgres tests,
topology drill, backup drill) is pending. Operator steps live in
[RUNBOOK.md](../RUNBOOK.md); per-procedure gaps live in
[wave7-contract-gaps.md](wave7-contract-gaps.md). "Landed" means the
Rust twin exists and is tested offline; live-provider and
live-database proof still needs the gated drills named in RUNBOOK.

| Group | Landed by checkpoint 0.1.4 + Wave 8 docs | Remaining known gaps |
|---|---|---|
| A — User workflows | Contracts for all 17 domains (Wave 2); bots/threads/spaces + runs/routines/skills/messaging RPC routers, auth routes, public bot API (Wave 7, in-memory stores); CLI hand-off `rakazo-cli` (Wave 5) | 362 of 388 client-called procedures still typed 404 at the Wave 7 snapshot (see gaps doc); account/billing/admin surfaces mostly unimplemented as RPC handlers |
| B — Agent execution | Run-state table exact, approvals, routine schedules (Wave 2); Pi runtime + context/compaction + fallback (Wave 6); scripted runtime twin (Wave 2); worker dispatch, drain, background ticks (Waves 5/7) | No reconciler/leadership loop or realtime `runs:ready` handoff; worker run/routine stores in-memory; steering/group routing beyond core state machines not yet wired end to end |
| C — Realtime/messaging | Thread subscription state machine (Wave 2); SSE `threads.subscribe` route (Wave 5); messaging provider registries REST/TWA (Wave 6); channel webhook/egress adapters (Wave 6) | Envelope findings F1–F3 unfixed at snapshot (error `json` wrap, subscribe request/frame envelopes) — mobile drops frames until fixed; Postgres LISTEN fanout handoff to worker pending; `markRead` cap enforced in core, RPC surface partial |
| D — Platform/data | Schema export 182 tables, three pools, PG lease queue + memory twin, RLS context (Wave 3); sessions/OTP/passkey slices, SCIM, `rkz_` keys, MCP OAuth, `rkz1:` crypto parity (Wave 4); memory store in-memory + Postgres (Waves 2/6); billing/voice/meeting **adapters** (Wave 6) | In-memory stores in api/auth/worker are the Wave 8 Postgres swaps; billing/Stripe and secrets-store HTTP surfaces are adapter-level only; self-host variants (k8s sandbox, credential proxy) not ported |
| E — Developer | Offline `cargo test` suite (759 at 0.1.4); gated `TEST_DATABASE_URL` Postgres tests skip-pass when unset; scripted runtime + fake sandbox emulator mode | TS Vitest partitions, Playwright web e2e, and evals (§E5, formal cut below) have no Rust equivalents; branch-database naming/prune planning ported as pure dry-run functions (`crates/db/src/branch_db.rs`, execution stays in TS dev.mjs, §E2); Rust ratchet runner ported (`bins/devops`, §E8); perf gates remain seam-only (§E7) |
| F — Release/ops | Updater sidecar plan/apply/rollback on 7092 (Wave 5); supervisor on 7091 (Waves 5/7); RUNBOOK cutover/backup/rollback procedure (Wave 8) | Server image publishing stays in the TS GitHub workflow (Rust derives the tag→image build plan only, `bins/updater/src/build_plan.rs`, §F1); desktop (§F3), mobile (§F4), and PR-preview (§F5) pipelines are formal cuts needing certs/store/Fly accounts (note below); scheduled updater applies refuse until runtime-state verification lands; backup drill proven live 2026-12-11 (§F6 seam) |

Ops-rows resolution (2026-12-11; per-row evidence in
[qa-comparison.md](qa-comparison.md)): E2, E8, and F1 now have tested
Rust seams without external services — branch-database naming and
prune planning as pure functions in `crates/db` (CREATE/DROP, TEMPLATE
and reflink copies stay in TS `dev.mjs`), a `rakazo-devops` ratchet
runner porting the TS baseline engine (`max-file-lines`,
`no-hedge-comments`, cargo-fmt hunks), and tag→image build-plan
derivation in the updater (Docker build/scan/attest/publish stays in
the TS GitHub workflow). E5, F3, F4, and F5 are formal cuts, recorded
2026-12-11: E5 needs a funded provider key (subject + LLM judge,
`--spend-cap-usd` default 5) and the TS Pi runtime; F3 needs a macOS
Developer ID certificate and notarization API key, Azure Trusted
Signing via GitHub OIDC, and snap/winget accounts for the Electron
shell; F4 needs `EXPO_TOKEN` (EAS) and App Store Connect / Play
credentials for the Expo app; F5 needs a Fly preview token and org for
the two-stage `workflow_run` preview deploy. No stub release/eval code
stands in for any of them.

Carried-forward findings from `wave7-contract-gaps.md` (owner: API
integrator unless noted): F1 error envelope not `json`-wrapped, F2
`threads.subscribe` request envelope not unwrapped, F3 subscribe
frames bare instead of `{"json": ...}`, F4 error `data` field absent
(minor), F5 validation message wording differs (minor), F6 production
`ActorResolver` not wired into the binary mount. Rust-only extras
with no TS contract counterpart (`bots/delete`, `spaces/get`,
`runs/get|history|cancel`, `routines/pause|resume`) need a
keep-or-drop decision before cutover. The cut list in §G (Exact
DSL, page-kit JS compiler, marketing site) is re-confirmed for
Wave 8.
