# 05 — Sister Migration Reuse Map

Surveyed 2026-12-11. All three sisters are Michel Abboud Rust migrations of
TypeScript agent products, so reuse carries low friction — but code still must
be adapted into Rakazo's own traits (`crates/adapters` from Wave 2), never
pasted blind. Licenses: hermes-agent-rs MIT-or-Apache-2.0, paperclip-rs MIT,
nod-agents-rs Apache-2.0 — all compatible with this repo's Apache-2.0.

| Sister | Path | Scale | License |
|--------|------|-------|---------|
| hermes-agent-rs | `~/projects/hermes-agent-rs` | 382 .rs files, 38 crates | MIT OR Apache-2.0 |
| paperclip-rs | `~/projects/paperclip-rs` | 143 .rs files, 5 crates (@ checkpoint/0.1.32) | MIT |
| nod-agents-rs | `~/projects/nod-agents-rs` | 135 .rs files, 6 crates (@ 1.36.3) | Apache-2.0 |

## Best reuse candidates (by Rakazo wave)

### Wave 6 — Pi runtime and model providers (highest value)

- **paperclip-adapters `vendor/pi.rs` (943 lines)** — a Pi vendor adapter
  already exists in Rust. First read for the Rakazo Pi runtime port; adapt
  its request/stream/error shapes into Rakazo's `AgentRuntime` trait.
- **hermes-llm** (`client.rs` 723, `sse.rs` 849, `anthropic.rs`, `codex.rs`,
  `fake.rs`) — streaming LLM client + SSE parser + fake/scripted twin.
  Direct template for reqwest streaming and the emulator-first rule.
- **nod-providers `llm.rs` (4,563 lines) + `model_error.rs` + `model_oauth.rs`**
  — deep provider/error/OAuth implementation. Mine for error taxonomy and
  OAuth begin flows (Rakazo models domain has the same union).
- **hermes-providers** (`pool.rs`, `oauth_pkce.rs`, `pricing.rs`,
  `metadata_cache.rs`) — provider pooling, PKCE OAuth, pricing/catalog cache
  for the models domain.

### Wave 6 — Messaging channels

- **nod-providers `telegram.rs` (2,237) and `whatsapp.rs` (1,649)** — both
  are Rakazo channels. Webhook verification and send shapes transfer after
  adapting to Rakazo's `MessagingSurface` trait and env-gating.
- **hermes-telegram / hermes-slack / hermes-discord / hermes-matrix /
  hermes-platforms** — more channel implementations (Slack is a Rakazo
  channel) and a platforms registry pattern.
- **nod-providers `speech.rs`` + hermes-voice** — voice/STT/TTS providers
  for Rakazo's voice domain (ElevenLabs/OpenAI shapes).

### Wave 5/6 — Worker, routines, tools, skills

- **hermes-cron** (`store.rs` 1,495 + `scheduler.rs`, tests `store_claim`,
  `tick_delivery`, `agent_tick`, `manual_run`) — claimed-tick store semantics
  map onto Rakazo routines (cron/watch/webhook triggers). Rakazo's pure
  schedule logic already landed in Wave 2; this fills the store/delivery half.
- **hermes-tools** (`executor.rs`, `registry.rs`, `catalog.rs`, `terminal.rs`,
  `file_read/write.rs`, `search.rs`, `spill.rs`) — tool executor + registry +
  output spilling patterns for the tool loop and builtin tools (118 in
  contracts).
- **hermes-skills** (`discovery.rs`, `manifest.rs`, `audit.rs`, `watch.rs`) —
  skill discovery/manifest/audit for Rakazo's skills library.
- **paperclip-server** (84 files: approvals, routines, budgets, heartbeats,
  atomic single-assignee task checkout) — server patterns for Rakazo's tasks
  board and approval cards; mine patterns, not structures (different API).

### Wave 4/6 — Secrets, browser, web, telemetry

- **nod-providers `key_stores.rs` (627)** — OS-keychain master-key handling
  (`dev.nod.vault`); reference for Rakazo master-key providers (local/KMS).
- **hermes-secrets** (`credentials.rs`, `sources.rs`) — credential source
  resolution patterns for the secret-store factory.
- **nod-providers `browser/` + `workspace/`** — browser control and artifact
  workspace clients; adjacent to Rakazo computer providers and artifact store.
- **nod-providers `composio*.rs`, `public_web.rs`, `posthog.rs`, `otlp.rs`** —
  Rakazo also integrates Composio, web search/fetch, PostHog, and OTel.
- **paperclip-adapters vendor/** (`acp_engine.rs`, `codex.rs`, `claude.rs`,
  `cursor_cloud.rs`, `gemini.rs`, `grok.rs`) — CLI/cloud-agent vendor shapes
  for Rakazo's cloud-agent providers (Cursor/T3).

## What not to reuse

- **hermes-agent-rs `hermes-store` / nod-server / paperclip-db store layers** —
  different schemas and tenancy; Rakazo keeps its own SQLx stores over the
  exported 182-model schema.
- **Client shells** (hermes TUI/desktop bridge, nod-desktop) — Rakazo web and
  mobile stay as-is against the Rust API (Wave 7 decision stands).
- **Anything** without re-checking it against Rakazo's TypeScript source —
  sister code is a starting template, the TS original remains the spec.

## Suggested order of mining

1. Wave 4 close-out: skim `key_stores.rs` + `hermes-secrets` only if KMS/local
   key-provider work stalls. The `rkz1:` parity already landed in Wave 2.
2. Wave 5 (server bins): `hermes-cron` store-claim semantics for the worker.
3. Wave 6 (adapters): start from paperclip `pi.rs` + hermes-llm SSE/fake,
   then nod telegram/whatsapp, then hermes-slack/voice/browser pieces.
