# QA comparison — docs/02-workflows.md groups A–F vs Rust port

Scope: every row A1–A15, B1–B10, C1–C9, D1–D6, E1–E8, F1–F7 (55 rows)
audited line by line against the Rust tree at checkpoint/0.2.2
(387/388 client procedures, `docs/wave7-contract-gaps.md:38`).
TS spec lives in `~/projects/rakazo`; Rust in this repo.

Status: `live` = real implementation · `in-memory seeded` = seeded
in-memory store behind the real handler · `seam-stub` = fake/builder/
pure-policy seam, live path absent · `missing` = no Rust twin.
State: `tested-live` = tested against the real implementation offline ·
`tested-seam` = tested only through a fake/emulator/in-memory seam ·
`untested` = no Rust test path for the headline behaviour.

Counts: tested-live 7 · tested-seam 44 · untested 4 (= 55).
Untested-13 wave moved A12, B6, C3, E1, E6, F6 to tested-seam (seam
tests listed per row). Ops-rows wave moved E2, E8, F1 to tested-seam
(pure planning/runner seams, tests listed per row) and recorded
formal cuts for E5, F3, F4, F5 (external services/certs/accounts;
those rows stay untested and TS-side — see rows).

## A — User workflows

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| A1 | rpc_account.rs:1541 ensure_first_bot; auth_routes.rs:1 | in-memory seeded | tested-seam | TS spaces.ts:338 + onboarding.ts:74 ↔ Rust bootstrap/firstBot over seeded store |
| A2 | rpc_account.rs:1900 dispatch | in-memory seeded | tested-seam | TS account.ts:108,120,277,404 ↔ Rust account dispatch; identity = store flag (rpc_account.rs:31) |
| A3 | rpc_bts.rs:1; store.rs:10 tenant wall | in-memory seeded | tested-seam | TS spaces-rpc ↔ Rust space-keyed store; groups minimal (store.rs header) |
| A4 | rpc_bts.rs:1; app.rs:146 rpc_threads2 | in-memory seeded | tested-seam | Split stores: rpc_bts store vs Threads2Store (app.rs:146-148) — cross-surface invisibility risk |
| A5 | rpc_vault2.rs groups (wave7:384) | in-memory seeded | tested-seam | TS spaces-rpc.ts:122-130 ↔ CRUD handlers; @routing beyond CRUD is seam (B6) |
| A6 | rpc_mail2.rs:20 tickets; :439 wake prompt | in-memory seeded | tested-seam | TS board ↔ Rust tickets store (:504); job publish is a seam (:30) |
| A7 | schedule.rs:1; worker/routines.rs:1; rpc_rrsm | seam-stub | tested-seam | TS routines ↔ cron math live; watch/webhook/git/email/Slack triggers not wired end-to-end |
| A8 | approvals.rs:1,24 expiry 30m | seam-stub | tested-seam | TS action-approval.ts:281 ↔ classifiers live; saved-rule resolution not ported (approvals.rs header) |
| A9 | rpc_meetings2.rs; contracts/meetings.rs:1 | seam-stub | tested-seam | TS meetings.ts:87-96 ↔ RPC CRUD in-memory; join/record/provider path is adapter seam |
| A10 | voice_providers.rs:1; telephony.rs:1 | seam-stub | tested-seam | Voice = request builders, tests offline only (voice_providers.rs header); telephony = emulator twin |
| A11 | memory/lib.rs:1; rpc_memory2.rs | in-memory seeded | tested-seam | TS Markdown store ↔ Rust PG store exists (memory/postgres.rs) but RPC serves in-memory |
| A12 | page-kit/src/lib.rs:1 skeleton; rpc_pages2.rs:1 | seam-stub | tested-seam | TS page-kit compile ↔ Rust skeleton only; abilities by word scan (rpc_pages2.rs header), no sandboxed compile. Seam tests: rpc_pages2.rs:publish_derives_abilities_from_draft_source, rpc_pages2.rs:derive_abilities_matches_whole_identifiers_only, rpc_pages2.rs:live_binding_pragma_edges (publish lifecycle + `pageLiveBindings` pragma edges; Sucrase viewer compile remains the live-only remainder) |
| A13 | rpc_rrsm.rs skills; rpc_skills2.rs | in-memory seeded | tested-seam | TS skills-rpc ↔ catalog + taught skills in-memory; GitHub import scripts-never-run not exercised live |
| A14 | supervisor/main.rs:1; adapters/computers.rs:1 | seam-stub | tested-seam | TS supervisor:7091 ↔ Rust Axum supervisor (config.rs:122); fake backend tested, Docker path offline-untested |
| A15 | bins/cli/src/main.rs:1; public_api.rs:1 | live | tested-seam | TS apps/cli ↔ Rust clap+SSE client real; turns run on ScriptedAgentRuntime (public_api.rs header) |

## B — Agent execution

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| B1 | run_state.rs:94 ALLOWED_TRANSITIONS | live | tested-live | TS run-state.ts legal table ↔ Rust copied table (run_state.rs:1-6) |
| B2 | contracts/runs.rs:36 RUN_TRIGGERS[19] | live | tested-live | TS runs.ts:33 ↔ Rust 19 triggers, len asserted runs.rs:318 |
| B3 | pi_runtime.rs:1 header; :492 PiAgentRuntime | seam-stub | tested-seam | TS Pi tool loop ↔ Rust streams+accumulates; tool execution stays caller-side later wave (header) |
| B4 | run_state.rs:359 message_steers_run | seam-stub | tested-seam | TS messageSteersRun ↔ decision function live; worker claim wiring partial (dispatch.rs header) |
| B5 | supervisor/src/lib.rs; fake_sandbox.rs:1 | seam-stub | tested-seam | TS supervisor+container ↔ Docker or fake backend; screen lease/proxy secret via supervisor routes |
| B6 | contracts/events.rs:13 ThreadSubagent | seam-stub | tested-seam | TS subagent/group flow ↔ event variants + scripted spawn decision; executor spawn/route end-to-end still not wired (02-workflows.md:111). Seam tests: scripted_runtime.rs:infer_subagent_branches_match_ts, scripted_runtime.rs:infer_background_mentions_do_not_spawn_subagent, scripted_runtime.rs:infer_group_handoff_names_target, scripted_runtime.rs:subagent_request_emits_run_subagent_tool_event, agent_runtime.rs:subagent_event_serializes_with_status, events.rs:thread_subagent_and_group_handoff_events_round_trip |
| B7 | adapters/context.rs:37 strategies; :779 selectContext | live | tested-live | TS runtime-context ↔ pure policy (current/retrieval/snapshots/cache-aware), no I/O by design |
| B8 | pi_runtime.rs:289 classify_failure; :147 resolve | seam-stub | tested-seam | TS model-errors taxonomy ↔ Rust classifier live; fallback-chain execution via config resolve only |
| B9 | scripted_runtime.rs:1 | live | tested-live | TS scripted-runtime.ts ↔ Rust twin, same event surface (scripted_runtime.rs header) |
| B10 | worker/drain.rs:1,19 RUN_DRAIN_MS; main.rs:1 | in-memory seeded | tested-seam | TS drainRuns ↔ Rust drain contract live; run store in-memory (worker/main.rs header) |

## C — Realtime and messaging

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| C1 | thread_subscription.rs:15 idle 45s; threads_stream.rs:57 | seam-stub | tested-seam | TS thread-subscription ↔ pure machine live; transport source in-memory (app.rs:130-134), F2/F3 open |
| C2 | contracts/events.rs:13 enum, 46 variants | live | tested-live | TS events.ts:4-52 = 46 incl. heartbeat ↔ Rust ALL=46 asserted events.rs:305. Doc "~52" (02:47) is stale |
| C3 | db/pool.rs:141 realtime pool only | missing | tested-seam | TS PostgresRealtimeFanout LISTEN ↔ still no fanout module in crates/db; seam tests drive the in-memory fanout the binary serves plus the gated PG leg: realtime_fanout_seam.rs:publish_before_subscribe_replays_after_cursor_in_seq_order, realtime_fanout_seam.rs:live_publish_reaches_subscriber_and_stays_on_its_thread, realtime_postgres.rs:realtime_pool_listen_receives_pg_notify_envelope (gated TEST_DATABASE_URL; ran live vs disposable PG18 2026-12-11). Multi-instance fanout module remains missing |
| C4 | messaging_rest.rs:1 registry; rpc_messaging2.rs | seam-stub | tested-seam | TS webhook mounts ↔ 9-platform descriptors+builders; mount gating mirrored, live ingress absent |
| C5 | messaging_rest.rs:13 "No live send" | seam-stub | tested-seam | TS egress ↔ FakeMessagingApi executes builders offline (:2856); no live send exists |
| C6 | store.rs:95 markRead cap; rpc_bts.rs:405 | live | tested-live | TS read-advance cap ↔ Rust min(displayed,latest), tested rpc_bts.rs:804 |
| C7 | mailer.rs:1; rpc_mail2.rs notifications | seam-stub | tested-seam | TS push/email ↔ Resend builder + Console sink; SMTP send fails typed (mailer.rs:18) |
| C8 | rpc_mail2.rs mail; mailer.rs:1 | seam-stub | tested-seam | TS /email/inbound ↔ mail RPC in-memory; inbound webhook→routine path seam |
| C9 | telephony.rs:1 emulator; rpc_voice2.rs | seam-stub | tested-seam | TS Twilio+approval ↔ emulator twin, production ban on emulator (telephony.rs header) |

## D — Platform and data

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| D1 | auth_routes.rs:1; auth/lib.rs:1 | seam-stub | tested-seam | TS Better Auth ↔ subset live (password/OTP/reset); passkey verifier feature-gated (passkey.rs header), SCIM shapes-only (scim.rs header), MCP OAuth pure decisions (mcp_oauth.rs header) |
| D2 | auth/content_crypto.rs; rpc_vault2.rs | seam-stub | tested-seam | TS encrypted store+Infisical CLIs ↔ rzk1 crypto live-tested; no Infisical migrate CLI in Rust tree |
| D3 | rpc_billing2.rs:1 | in-memory seeded | tested-seam | TS billing ↔ 28 procedures over seeded store; Stripe mount is adapter-level only (02:113) |
| D4 | db/queue.rs:143 enqueue; worker/dispatch.rs:1 | live | tested-seam | TS Graphile ↔ PG lease queue real (queue.rs:158 claim); unregistered jobs acked+warned (dispatch.rs header) |
| D5 | rpc_artifacts2.rs; store_pg.rs:1 | in-memory seeded | tested-seam | TS artifact/home stores ↔ RPC in-memory; PgStore hot-paths only and not wired (app.rs:53-59) |
| D6 | memory/in_memory.rs; memory_providers.rs:18 | seam-stub | tested-seam | TS substring search/web ↔ substring in store; semantic providers fail-closed (:2048), emulator tested |

## E — Developer workflows

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| E1 | bins/api/main.rs:1 (env ports only) | missing | tested-seam | TS pnpm dev port-block ↔ no Rust dev-boot script or port-block chooser; manual cargo run, supervisor port env (config.rs:122). Seam tests boot the real router on the env-resolved address: dev_boot_seam.rs:booted_api_answers_health_and_ready_on_env_port, dev_boot_seam.rs:dev_boot_defaults_match_ts_port_block_heads (free-block search + tailnet HTTPS + web port remain TS-side) |
| E2 | crates/db/src/branch_db.rs:1 `branch_database_name`, `plan_prune` | seam-stub | tested-seam | TS scripts/dev-branch-databases.ts + dev.mjs ↔ Rust pure planning: branch DB naming (sha256[0:8] of branch, or JSON pair when the shared name needs escaping), owner-comment parse that refuses mismatches, prune dry-run plan, branch-only migration diff. Seam tests: branch_db.rs:name_matches_ts_vectors, branch_db.rs:name_truncates_to_63_chars_keeping_hash_suffix, branch_db.rs:comment_matches_ts_json_stringify, branch_db.rs:owner_round_trips_and_refuses_mismatches, branch_db.rs:prune_plan_drops_only_unneeded_owned_databases, branch_db.rs:branch_only_migrations_is_sorted_set_difference. Execution (CREATE/DROP DATABASE, TEMPLATE copy, reflink data copy, advisory lock) remains in TS dev.mjs |
| E3 | cargo test (workspace) | live | tested-live | TS Vitest partitions ↔ offline cargo suite; this wave re-ran rakazo-api (see fix note) |
| E4 | crates/db/tests/*_postgres.rs | seam-stub | tested-seam | TS Testcontainers+Playwright ↔ gated PG tests skip-pass when TEST_DATABASE_URL unset; no web e2e |
| E5 | — | missing | untested | TS 20 eval suites (packages/testkit/src/evals) ↔ no Rust equivalents (02:114); offline = not-run preserved by absence. FORMAL CUT (2026-12-11): `--live` LLM-judge suites need a funded provider API key for subject and judge models (`--api-key-env`, judge connection settings hashed into reports, `--spend-cap-usd` default `"5"` enforced by `SpendBudget` in measurement.ts), and the suites drive the TS Pi runtime services. A Rust seam test would fake-pass what TS refuses to fake. Revisit when the Rust runtime serves the eval harness behind a funded key |
| E6 | fake_sandbox.rs:1 | seam-stub | tested-seam | TS computer replay ↔ fake sandbox replay seam test: backend.rs:fake_backend_replays_recorded_session_deterministically (navigate/snapshot/act/CSV/actions replay identically on two fresh FakeBackends). Live Docker + OpenRouter `--record` replay remains operator-gated |
| E7 | bins/api/tests/perf_budgets.rs:1 | seam-stub | tested-seam | TS 200ms chat budget ↔ 2 handlers timed in-process at 10× bound (perf_budgets.rs header) |
| E8 | bins/devops/src/lib.rs:1; bins/devops/src/main.rs:1 | seam-stub | tested-seam | TS scripts/checks/ratchets.mjs + pnpm checks ↔ Rust `rakazo-devops` ratchet runner: baseline freeze/tighten/check engine ported from ratchets.mjs, `max-file-lines` + `no-hedge-comments` rules over .rs files (baselines frozen in bins/devops/ratchets/), `cargo fmt --check` hunk-count baseline producer. Seam tests: lib.rs:glob_semantics_match_ts, lib.rs:violations_tighten_and_slack_follow_baseline_rules, lib.rs:report_and_baseline_format_match_ts_shape, lib.rs:fmt_output_parses_to_per_file_hunks, lib.rs:scan_applies_includes_excludes_and_skips_missing_files. Live proof this wave: `ratchet check` and `fmt check` pass on this tree; a probe TODO comment made check exit 1 naming file:line, then tighten restored green. Clippy/test outcomes remain the plain cargo gates (E3/E4) |

## F — Release and ops

| # | Rust module:line | Status | State | Evidence (TS ↔ Rust) |
|---|---|---|---|---|
| F1 | bins/updater/src/build_plan.rs:1 `build_plan` | seam-stub | tested-seam | TS publish-server-image.yml + actions/publish-image ↔ Rust tag→image build-plan derivation extending updater releases: app/updater/computer matrix (Dockerfile + context), native amd64/arm64 legs, app-only GIT_SHA arg / zstd OCI / credential scan, semver + `vMAJOR.MINOR` + `sha-<40>` + `edge`/`latest` tags, legacy mirror only for canonical-repo main and `v*` tags. Seam tests: build_plan.rs:stable_tag_plan_matches_publish_workflow, build_plan.rs:prerelease_tag_gets_no_minor_or_latest_tag, build_plan.rs:main_push_gets_edge_and_sha_tags, build_plan.rs:fork_and_other_refs_never_mirror, build_plan.rs:pull_request_plan_validates_only, build_plan.rs:malformed_sha_is_refused. Docker build/Trivy scan/attest/publish execution stays in the TS-side GitHub workflow (updater releases.rs remains deploy-side, F2) |
| F2 | updater/main.rs:1; engine.rs header | seam-stub | tested-seam | TS deploy+updater:7092 ↔ Rust sidecar real (config.rs:27); scheduled applies refuse until runtime-state verification (main.rs header) |
| F3 | — | missing | untested | TS release-desktop.yml + scripts/release/desktop-release.mjs ↔ no Rust twin. FORMAL CUT (2026-12-11): macOS universal build needs a Developer ID certificate (`DESKTOP_MAC_CSC_LINK`/`DESKTOP_MAC_CSC_KEY_PASSWORD`) plus App Store Connect API-key notarization (`APPLE_API_KEY_ID`/`APPLE_API_ISSUER`/`APPLE_API_KEY_P8`); Windows Authenticode signing trusts GitHub OIDC only from the `desktop-release` environment (Azure Trusted Signing); Linux needs AppImage/snap and a winget PR. The Electron shell (apps/desktop) has no Rust twin (02 §G). Stays TS-side; no fake signing seam |
| F4 | — | missing | untested | TS release-mobile.yml ↔ no Rust twin. FORMAL CUT (2026-12-11): EAS production builds need `EXPO_TOKEN`; App Store upload/review needs `ASC_APP_ID`/`ASC_KEY_ID`/`ASC_ISSUER_ID`/`ASC_PRIVATE_KEY`; Android needs Google Play credentials (release-android-apk.yml, release-google-play.yml). The Expo/React Native app (apps/mobile) stays TS-side. Revisit only with a Rust mobile shell and store accounts |
| F5 | — | missing | untested | TS preview-build.yml + preview-deploy.yml + preview-cleanup.yml (infra/preview) ↔ no Rust twin. FORMAL CUT (2026-12-11): the two-stage `workflow_run` trust boundary (build PR code with a read-only token, deploy the image with secrets from the default branch) needs `FLY_PREVIEW_TOKEN` plus Fly org/region/app-prefix variables and flyctl machine deploys with eviction at 90. Rust has no GitHub Actions or Fly deploy path. Stays TS-side |
| F6 | RUNBOOK.md procedure | seam-stub | tested-seam | TS nightly+PITR drills ↔ scripts/backup.sh + scripts/restore.sh. Seam tests: backup_drill_seam.rs:backup_refuses_malformed_stamp, backup_drill_seam.rs:restore_refuses_unverified_snapshot, backup_drill_seam.rs:backup_restore_drill_round_trips_database_and_data (gated RAKAZO_BACKUP_DRILL_URL; ran live vs disposable PG18 2026-12-11 — DB row and data tree restored, post-backup file gone). Nightly timer, age offsite copies, and PITR remain operator-only |
| F7 | updater/compose.rs; envfile.rs | seam-stub | tested-seam | TS self-host Compose ↔ updater compose/env handling tested; k8s-sandbox/credential-proxy variants not ported (02:113) |

## Mismatches found and fixed this wave

- **F1 in rpc_account (fixed).** Rust `rpc_account.rs:2302` answered
  bare `{code,message,status}`; TS answers `{"json":{...}}`
  (`apps/api/src/router.test.ts:631`, mobile `api.ts:807` reads
  `parsed.json`). Fixed to the json-wrapped shape + HTTP test
  `http_error_envelope_is_json_wrapped`. Sibling responders in
  `rpc.rs:117`, `auth_guard.rs`, `threads_stream.rs` remain bare —
  owned by the envelope integrator, still picked up by the ignored
  `error_envelope_*` tests in `bins/api/tests/contract_shapes.rs:333`.
- **B6 `AgentRuntimeEvent` field casing (fixed).** Rust serialized
  snake_case (`agent_id`, `execution_id`, `from_run_user`); TS wire
  is camelCase (`agentId`, `executionId`, `fromRunUser` —
  adapter-kit/agent-runtime.ts:410-467), which the Rust module doc
  already promised ("same field names"). Fixed with
  `rename_all_fields = "camelCase"` in agent_runtime.rs; pinned by
  `subagent_event_serializes_with_status`. Worker-recorded event
  payloads now carry the TS keys.
- **C2 count (doc wrong, code right).** 02-workflows.md:47 says ~52
  ProductEventTypes; TS enum is 46 (events.ts:4-52) and Rust is 46
  (events.rs:305). No code change.
- **E3/§H stale counts.** 02-workflows.md:100-111 describes the
  0.1.4/759-test/362-missing snapshot; current wave7 doc says
  387/388 implemented (`wave7-contract-gaps.md:38`). §H needs a
  refresh at cutover, not a code fix.

Not fixed (seam, documented in module headers): rpc_account
apiKeys.create mint deterministic seeded key material
(`rpc_account.rs:1222`) vs TS `createApiKey` entropy+hash store
(`api-key-routes.ts` create handler) — coherent fix needs the
hash-verify store wiring owned by the integrator, not this file.

## Top 5 riskiest seams

1. **Envelope + subscribe frames (F1–F3).** `rpc.rs:117` bare errors;
   `threads_stream.rs:368` bare SSE frames; subscribe body not
   json-unwrapped. Mobile drops every frame/error today
   (contract_shapes.rs:333,386 ignored). rpc_account fixed above.
2. **Binary mount serves seeded memory + fixture actor.**
   `main.rs:19` → `app::router` passes guard `None` (app.rs:98-104);
   `app.rs:142` mounts rpc_account unguarded; PgStore unwired
   (app.rs:53-59). The shipped binary is not the tested-live surface.
3. **Worker has no reconciler or realtime handoff.** In-memory run
   store (worker/main.rs header); no `runs:ready` (dispatch.rs
   header). Runs do not survive restart or cross processes.
4. **No Postgres LISTEN fanout module (C3 missing, seam-tested).**
   Only the realtime pool exists (db/pool.rs:141); `threads_stream`
   runs on InMemoryEventSource (app.rs:130-134). The pool LISTEN
   leg and the in-memory fanout now have seam tests (C3 row), but
   multi-instance live updates cannot work until a fanout module
   wires them.
5. **Page compile headline missing (A12, seam-tested abilities).**
   `page-kit/src/lib.rs:1` is a Wave-1 skeleton while rpc_pages2
   CRUD looks complete; abilities come from a word scan
   (rpc_pages2.rs header) now covered by publish-lifecycle tests
   (A12 row), but the sandboxed Sucrase viewer compile is absent.
   Runner-up:
   live-provider builders tested offline only — messaging
   (messaging_rest.rs:13), semantic memory (memory_providers.rs:18),
   SMTP (mailer.rs:18), Pi tool execution (pi_runtime.rs header).
