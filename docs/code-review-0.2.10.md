# Rakazo Rust migration review · checkpoint/0.2.10

**Do not cut over.** Normal chat can acknowledge a run that no worker can execute. A public task can overwrite an earlier run if two API processes generate the same ID. Neither defect needs a live provider to verify with a regression test.

Reviewed 2026-12-12. Rust paths are relative to `e08e380b8ad14d581ca3b95770f9573866cb2765` (HEAD and tag agree). TS paths are relative to the read-only `/home/michel/projects/rakazo` checkout at `f02f7ece7a5ea5f44546e211c105ae230e1c9985`. TypeScript defines the expected behavior. This is a single, risk-based review across the workspace, with targeted reads of handler bodies, storage, runtime and tests. It is not a line-by-line certification of every module or an independent release gate.

**CONFIRMED** below means the implementation or observed test result supports the claim. Consequences that require particular timing or deployment conditions are stated conditionally. **REFUTED** and **UNVERIFIED** claims are listed after the findings. The review covers functional behavior, storage compatibility, the reported implementation gaps and operational failure handling. Vulnerability discovery, including an injection or exploitability assessment, was outside this pass. No security clearance is implied. No fixes or commits were made.

## Critical

### C1 · A repeated public task ID resets durable work

**Rust** — `bins/api/src/public_api.rs:800-810,1115-1118,1292-1319,1330-1355`. Each state starts its counter at zero and constructs `task_<counter>_<pid>`. The PostgreSQL path uses this ID as the run primary key. On conflict it replaces the prompt and model, resets status and history to queued, clears events and sets fence to zero. It leaves the existing bot and thread columns unchanged. Two replicas with the same container PID and counter, or a restarted process reusing a PID, can therefore overwrite prior work. The database uniqueness constraint does not reject the second creation.

**TS** — `apps/api/src/bot-access/bot-access.ts:255-264,298-305` sends through chat with a fresh nonce. `apps/api/src/threads/thread-target.ts:851-878` creates distinct task and run records using IDs defaulted by `packages/db/prisma/schema.prisma:1643-1656,1686-1694`.

**Fix and prove** — Generate globally unique IDs for each new task and run. Use insert-only creation and a separate transactional idempotency key. Never use the retry path to reset an unrelated run. Start two fresh API states sharing PostgreSQL, submit their first tasks, restart one and repeat. Verify three distinct task histories, stable original events and correct bot/thread associations.

### C2 · Normal chat returns a run receipt without creating the run

**Rust** — `bins/api/src/rpc_bts.rs:521-577` calls the store, broadcasts a user message locally and returns the receipt. `bins/api/src/store_pg.rs:1802-1851,1872-1880` generates a run ID and commits a message, author read advance and bot touch. There is no task, run or wakeup write. `bins/api/src/store.rs:1367-1399` also returns the same generated ID as both task and run. The separate public API path actually enqueues work at `bins/api/src/public_api.rs:1292-1320`. Its CLI smoke cannot establish that ordinary web or mobile chat works. `bins/api/tests/pg_cutover.rs:142-169,210-222` checks a sequence, stream and message row, without requiring a worker reply.

**TS** — `apps/api/src/routes/threads.ts:303-305` → `apps/api/src/threads/thread-send.ts:59-82` → `apps/api/src/threads/thread-target.ts:851-904,1213-1238`. A normal new turn creates the task and run, links the message, appends an event, then notifies and wakes the run.

**Fix and prove** — Use one send service for app and public callers. Commit the message, task, run, event and durable handoff together, then signal the worker. Preserve TS steering, stop and group behavior. Submit through `threads.send` against a real worker and a deterministic model. Require a queryable task and run, one assistant answer, an ordered stream and the same result after reconnect.

## High

### H1 · Message history bypasses the TypeScript storage format and index

**Rust** — `bins/api/src/store_pg.rs:619-624,791-814,1802-1808,1823-1837` reads stored JSON directly into message types, serializes the text block directly on write and hardcodes an empty integer array for `searchTokens`. The PG test at `bins/api/tests/pg_cutover.rs:210-222` actually searches the stored JSON for the original text. A passing crypto-vector test does not exercise this repository. Old encoded text cannot be assumed to display as the original, and newly written rows have no search tokens even before considering the backlog of old rows.

**TS** — `packages/db/src/encryption/content-encryption.ts:67-78,500-522` maps message blocks and reply quotes, transforms their values and derives tokens including Han pairs. `packages/db/src/encryption/content-migration.ts:500-501` explicitly counts null or empty indexes on nonempty messages.

**Fix and prove** — Use the shared content codec and location metadata on every read and write, including previews and quoted content. Populate indexes on write and provide a resumable, idempotent backfill. Compare TS-created multilingual history, Rust reads, search result IDs and reverse reads on a disposable database. Replace the raw text assertion with a storage-format check and a user-visible round trip.

### H2 · Accepted attachments and multi-quotes disappear

**Rust** — `crates/contracts/src/threads.rs:324-340` accepts an artifact list or multiple quotes as sufficient content. `bins/api/src/store_pg.rs:1802-1808,1823-1837,1864-1867` builds only a text block, defaulting to an empty string, and keeps only the single-quote fields. The memory implementation does the same at `bins/api/src/store.rs:1148-1162,1367-1387`. An attachment-only message can succeed as an empty bubble.

**TS** — `apps/api/src/threads/thread-target.ts:574-587,672-678,714-729,884-902` resolves the selected quotes and artifacts and includes them in the committed message and event.

**Fix and prove** — Resolve artifacts and quote ranges before acceptance, persist all supported blocks and quote metadata, and derive the event from the committed message. Test artifact-only, two quotes and mixed text plus image through send, page, stream and restart. Reject unsupported input before writing.

### H3 · Worker startup can split durable jobs from their run records

**Rust** — `bins/worker/src/main.rs:78-126,154-170,228-245` independently falls back to memory on connection or schema errors for the queue and run store, then reports ready. If the queue connects but the second setup fails, `bins/worker/src/dispatch.rs:268-271,503-508` acknowledges a job whose run is missing from the new empty store. `crates/db/src/queue.rs:81-82` deletes the acknowledged job. The inverse pairing leaves PG jobs unconsumed. The API can also serve memory on an explicit PG request without a pool at `bins/api/src/app.rs:146-163`.

**TS** — `apps/worker/src/index.ts:88-112,275-285,368-385` requires the database, uses a common foundation, and retries startup outages with backoff or propagates the failure.

**Fix and prove** — Select one explicit deployment mode, use the same validated pool and schema for both stores and withhold readiness until both are usable. Distinguish absent records from storage failures. Simulate failure of each setup step independently, then recovery. A previously queued job must still run exactly once.

### H4 · Expired work can have two writers despite a fence counter

**Rust** — `crates/db/src/queue.rs:19-21,57-68` allows lease reclamation. `bins/worker/src/dispatch.rs:277-300,318-327,473-504` accepts an already running record and awaits the handler without renewing its claim. `bins/worker/src/run_store.rs:382-409,426-444` reads the record, increments a fence or appends an event in memory and replaces the stored value with only `run_id` in the update predicate. A turn outliving its lease can run twice. Concurrent read-modify-write operations can discard events or overwrite status.

**TS** — `packages/adapters/src/runs/lifecycle/run-attempt.ts:262-274,357-375` checks owner, status and fence, examines the affected count, renews leases and stops stale work.

**Fix and prove** — Acquire an attempt atomically, renew while running and require that attempt's owner and fence on every transition, event append and settlement. Use transactional sequence allocation. In the short-lease PG harness, let a second worker reclaim a stalled attempt. Reject late writes from the old one and verify contiguous events and one terminal result.

### H5 · Model calls can complete without doing requested work

**Rust** — `bins/worker/src/runtime.rs:112-157` substitutes the scripted runtime with a warning when the model probe fails, even for an explicit Pi request. `crates/adapters/src/scripted_runtime.rs:239-243` can emit usage and completion. Separately, on the Pi path, `crates/adapters/src/pi_runtime.rs:779-806,871-888` accumulates tool calls and emits tool events followed by done. `bins/worker/src/dispatch.rs:321-359,374-391` records events and tool telemetry, then treats ordinary done as completed. No tool result is fed back in that path.

**TS** — `apps/worker/src/index.ts:125-129` selects scripted only by explicit configuration. `packages/adapters/src/runtime/pi/pi-runtime.ts:1208-1234` validates arguments, executes the tool and records its result or error for the agent.

**Fix and prove** — Require explicit scripted mode, surface model configuration errors and implement the tool-result continuation before reporting success. Test an absent provider, a two-turn fake model that needs a specific tool result and a tool failure. Check actual execution count and the final answer.

### H6 · Task lookup and callbacks stop at process memory

**Rust** — `bins/api/src/public_api.rs:800-815,1061-1080,1342-1377,1399-1406` keeps task cells in a map, looks up only that map and accepts a callback URL, carrying it forward and returning a callback value. The PG mirror at `bins/api/src/public_api.rs:1475-1515` updates a cell. Neither creation nor the worker registry at `bins/worker/src/dispatch.rs:116-157` schedules callback delivery. A fresh API cannot look up an old task even while its worker row survives. A caller waiting for a callback has no delivery job.

**TS** — `apps/api/src/bot-access/bot-access.ts:221-240,270-287,298-305` reads through Prisma and commits the callback watch and job together.

**Fix and prove** — Persist tasks and callback watches with their lifecycle, load them on cache misses and enqueue idempotent delivery transactionally. Refuse callback requests until delivery is available. Create on A, follow on B, restart A and verify an unchanged result and one logical notification at a local receiver.

### H7 · Routine creation and test runs never reach the scheduler

**Rust** — `bins/api/src/rpc_rrsm.rs:464-477,809-836,1268-1272` pushes a routine with no next run into a seeded store and records queued test runs and nonces there. `bins/worker/src/main.rs:154-167,201-219` constructs another store. `bins/worker/src/routines.rs:158-175,372-383` claims from its own map. There is no shared creation path between those processes.

**TS** — `apps/api/src/routes/routines.ts:284-297,693-710` persists the routine, creates the test run transactionally, handles duplicate submissions and wakes it.

**Fix and prove** — Persist the schedule and nonce receipt in the same backend the worker claims from. Verify a due occurrence and a manual run through the real API, retry a nonce, then pause, restart and inspect history. A queued label alone is insufficient.

### H8 · Reconnect and pinning see different chat state

**Rust** — `bins/api/src/app.rs:146-172,452-460,480-486` creates an in-process event source even for PG and a separate `Threads2Store`. `bins/api/src/threads_stream.rs:130-170,176-192` replays only a process-local vector, growing it on every publish. `bins/api/src/rpc_threads2.rs:384-399,1052-1069` seeds fixture bots and looks up pins against its own messages. A send committed via the PG store is absent from that map. A reconnect routed to another process loses the first process's replay history.

**TS** — `apps/api/src/routes/threads.ts:235-258,267-274` resolves pins and pages against the same database and follows the thread cursor. `apps/api/src/threads/thread-target.ts:884-904,1213-1215` commits the event and signals the change. `packages/adapters/src/notifications/realtime.ts:70-75,120-137` implements PostgreSQL publish, listen and catch-up.

**Fix and prove** — Read pins and thread actions from the canonical repository, store sequenced events in the send transaction and use notifications as wakeups. Bound any local buffer. Send on A, pin on B, restart both, resume at the previous cursor and verify exactly the missing events and a persistent pin.

### H9 · Account data compatibility stops before two live consumers

**Rust** — `bins/api/src/public_api.rs:800-807,949-968` verifies API keys against its vector. `bins/api/src/app.rs:259-281` seeds it from configuration even in PostgreSQL mode. The format test in `crates/auth/src/api_keys.rs:689-722` does not connect the server to imported `api_keys`. Separately, `bins/api/src/auth_routes.rs:3697-3714,3816-3836` uses the passkey service for mobile handoff. `crates/auth/src/passkey.rs:286,398-410` inserts and removes the code in a local map. An existing API key row alone cannot power the served client, and a valid in-flight mobile exchange cannot follow a restart or move to another process.

**TS** — `packages/auth/src/api-keys.ts:30-43,79-94` uses persisted key records and plugin methods. `packages/auth/src/mobile-passkey.ts:206-218,279-290` creates and consumes a shared verification record.

**Fix and prove** — Connect key issuance and verification to the same persistent repository. Store mobile handoffs in the shared verification service with matching lifetime and atomic consumption. Run the TS-writer and cross-instance client cases in the [QA plan](qa-plan.md) without the Rust seed shortcut.

### H10 · Webhook reveal lacks the reported confirmation step

**Rust** — `bins/api/src/rpc_bots2.rs:767-795` checks the actor and creator, then calls the store without the TS identity-confirmation step. This is the common handler for the two store choices mounted at `bins/api/src/app.rs:429-440`. The integrator's specific no-op report is confirmed. The whole procedure is not a no-op.

**TS** — `apps/api/src/routes/bots.ts:677-683,695-709` requires identity confirmation and records the reveal after a current-version check.

**Fix and prove** — Restore the TS confirmation and completion contract through the shared service before enabling this operation. Require the normal confirmation flow to complete on both backends. Use synthetic fixtures and retain only the decision and event type in QA evidence.

### H11 · Unknown jobs are deleted and outbound messaging has no live consumer

**Rust** — `bins/worker/src/dispatch.rs:116-157,490-496` registers run continuation and four maintenance or routine handlers. For an unregistered job it warns and acknowledges. The PG acknowledgment deletes the row (`crates/db/src/queue.rs:81-82`). `crates/adapters/src/messaging_rest.rs:2852-2900` records requests and manufactures local provider responses. No live messaging send handler connects that builder layer to the worker. A claimed unsupported job in the Rust queue is lost. This does **not** imply the Rust worker directly consumes TS Graphile tables.

**TS** — `packages/adapters/src/runs/wakeups/background-job-handlers.ts:245-276,503-504` connects sends and replies to the delivery service and handles lifecycle mail.

**Fix and prove** — Claim supported types only or retain unsupported work in a visible quarantine queue. Register the actual outbound delivery implementation with durable retry and deduplication. Check an unknown task remains recoverable and a fake endpoint returning failure then success produces one logical send.

### H12 · Teaching, recording and testing a skill are disconnected

**Rust** — `bins/api/src/rpc_skills2.rs:806-846,919-949,1926-1927` validates input and stores a recording with a generated lease label. Test run builds a prompt and pushes a local queued record. The merged router constructs a separate fill store (`bins/api/src/app.rs:441-450,493`). Its append endpoint searches that store's taught map (`bins/api/src/rpc_registry_fill.rs:875-885,2650-2673`), which the start operation never populated. A seeded append test masks this split.

**TS** — `apps/api/src/bots/taught-skills.ts:376-405,446-461,555-580` obtains computer control, appends to the actual recording and creates and wakes a real run.

**Fix and prove** — Use one persistent skill repository and the actual computer lease and run services. Start, append, snapshot, stop, save and test through one served router, using only IDs returned by prior calls. Require the worker to complete the test. Until then, report the unavailable operations explicitly.

### H13 · The computer factory cannot provision through the supervisor

**Rust** — `crates/adapters/src/computer_providers.rs:33-52,1641-1677,2085-2103` has 18 descriptors. Fake and none have concrete paths. Docker returns a stub advertising graphical, terminal and snapshot capabilities, but provision calls the failure helper. The other 15 known kinds return `NotYetPorted`. A separate supervisor can implement HTTP routes while this caller still cannot use them. `bins/api/src/rpc_computer2.rs:1977-1986` mounts a seeded store.

**TS** — `packages/adapters/src/computers/computer-providers.ts:25-44` registers the providers. For example, `packages/adapters/src/providers/computer/docker/docker-computer.ts:20-25` and `packages/adapters/src/providers/computer/e2b/e2b-computer.ts:22-25` instantiate the corresponding clients.

**Fix and prove** — Implement the supervisor client and connect the served status/control path to it. Advertise availability per operational backend. Require provision, action, observation and release through the factory against the fake supervisor before qualifying an actual backend. Accounts alone cannot close a missing implementation.

## Medium

### M1 · Concurrent nonce retries can report failure after a successful send

**Rust** — `bins/api/src/store_pg.rs:1781-1801,1812-1837` checks the nonce before acquiring the thread lock. Two requests can both miss, then the second insert hits `crates/db/migrations/0001_base.sql:944-946`. The insert propagates the error directly. The constraint protects uniqueness but the second caller can lose its receipt.

**TS** — `apps/api/src/threads/thread-target.ts:180-195,1193-1203` retrieves the winning submission after a failed transaction.

**Fix and prove** — Recheck the nonce under the same transaction lock or retrieve the winner on that specific conflict. Submit the same nonce concurrently and require identical receipts, one message, one logical turn and one creation event.

### M2 · SMTP configuration succeeds but sending cannot

**Rust** — `crates/adapters/src/mailer.rs:204-224,974-998` can select SMTP and describe it. Every accepting send returns `EmailError::Transport` and a drained provider returns `ShuttingDown`. This is a typed failure, not a silent success. It affects deployments relying on SMTP.

**TS** — `packages/adapters/src/providers/email/smtp/smtp-email.ts:50-65,77-85,115-140` creates a transport, waits for delivery and distinguishes recipient refusal from retryable setup errors.

**Fix and prove** — Refuse selection as operational until a transport exists. Port the send, retry and drain semantics. Verify one accepted delivery, setup retry, permanent refusal and shutdown against a local mail sink.

### M3 · A manual upgrade can claim the deployment is current without checking computer images

**Rust** — `bins/updater/src/engine.rs:564-576,586-594,637-646` always refuses scheduled apply, while manual apply hardcodes both computer currency and recovery eligibility. A matching app tag can return up-to-date despite a stale computer image.

**TS** — `infra/updater/src/index.ts:490-517,535-544` derives the flags from runtime and computer state and uses them in the up-to-date decision.

**Fix and prove** — Inspect the running image set before the decision, report unknown state explicitly and refuse unverified recovery. Exercise matching app with stale computer, mixed baselines, uniform baseline and an unavailable runtime through a fake runner.

### M4 · Spending periods reset on the wrong day for some users

**Rust** — `bins/api/src/rpc_billing2.rs:3121-3139,3143-3159` computes the day, Monday or month boundary in UTC and filters payments from it. The helper takes no user timezone. Near local midnight the displayed spend can include a payment from the previous local period or exclude one from the current period.

**TS** — `packages/core/src/billing/spending.ts:75-91` derives the wall date and resolves midnight in the user's zone, with UTC as the fallback.

**Fix and prove** — Pass the stored timezone into the period calculation. Compare daily, weekly and monthly windows at UTC and non-UTC boundaries, including a daylight-saving change, and leave the non-resetting period anchored to its start.

### M5 · Eight registered procedures deliberately end in service unavailable

`bins/api/src/rpc_registry_fill.rs:273-279` constructs the error. Each handler below returns it after checking prerequisites. For example, the admin check or transcript lookup can return a different response first.

| Procedure | Rust file and lines | TS file and lines | Missing behavior to connect |
|---|---|---|---|
| `releaseFreshness` | `bins/api/src/rpc_registry_fill.rs:998-1012` | `apps/api/src/routes/account.ts:116-119` | Release lookup |
| `capabilities/pluginPreview` | `bins/api/src/rpc_registry_fill.rs:1661-1680` | `apps/api/src/routes/capabilities.ts:412-422` | Repository preview |
| `marketplace/catalog` | `bins/api/src/rpc_registry_fill.rs:1817-1837` | `apps/api/src/routes/capabilities.ts:196-204` | Reviewed, curated and remote entries |
| `marketplace/skillDirectorySearch` | `bins/api/src/rpc_registry_fill.rs:1839-1861` | `apps/api/src/routes/capabilities.ts:205-213` | Directory search |
| `credentialProviders/createPairing` | `bins/api/src/rpc_registry_fill.rs:2072-2089` | `apps/api/src/routes/credential-providers.ts:168-181` | Pairing lifecycle |
| `updater/check` | `bins/api/src/rpc_registry_fill.rs:2479-2490` | `apps/api/src/updater/updater-routes.ts:17-20` | Sidecar plan |
| `updater/apply` | `bins/api/src/rpc_registry_fill.rs:2492-2500` | `apps/api/src/updater/updater-routes.ts:21-24` | Sidecar apply |
| `meetings/ask` | `bins/api/src/rpc_registry_fill.rs:2563-2587` | `apps/api/src/meetings/meeting-routes.ts:36-49` | Transcript-based answer when configured |

**Fix and prove** — Connect each dependency independently and align client availability with configuration. Exercise valid input with a deterministic provider plus the absent-provider case. A 503 is appropriate for some unconfigured TS services. A permanent 503 for a configured feature blocks that feature's release. `bins/api/tests/registry_completeness.rs:542-569` only rejects 404 for its inventory requests.

### M6 · The API shutdown hook misses Unix termination

**Rust** — `bins/api/src/main.rs:29-36` wires Axum graceful shutdown only to `tokio::signal::ctrl_c()`. The header at lines 4-5 also claims SIGTERM coverage. A service manager sending SIGTERM on Unix does not activate this drain path. The worker has its own termination listener at `bins/worker/src/main.rs:65-75`.

**TS** — `packages/core/src/node/shutdown-signals.ts:7-11` registers both SIGTERM and SIGINT. `apps/api/src/index.ts:58-79` coordinates bounded connection drain, shutdown and a separate deploy signal.

**Fix and prove** — Handle both Unix signals through one idempotent shutdown path, bound connection drain and define the deploy handoff. With a request and stream open, terminate only the test API child under each signal and verify listener closure, bounded exit and clean resumption on the replacement.

## Low

### L1 · Duplicate worker targets inflate test counts and hide unused code

**Rust** — `bins/worker/src/main.rs:34-45` and `bins/worker/src/lib.rs:10-21` both suppress dead-code warnings and declare the same modules. The two compiled test harnesses have identical 44-name listings. This is 44 repeated entries in the headline count. A clean Clippy invocation cannot establish reachability under those allowances. Separately, PG tests such as `crates/db/tests/realtime_postgres.rs:23-30` can return successfully without executing their body.

**TS** — `apps/worker/src/index.ts:225-234,275-282` composes the runtime from imported services. `vitest.config.ts:42-58` excludes unavailable database and provider suites before selection.

**Fix and prove** — Have the binary consume the library, narrow allowances to documented intentional cases and report disabled integration gates explicitly. Compare both test listings after the change and retain each unique behavioral check once.

## Integrator sweep

| Claim | Disposition and evidence |
|---|---|
| (a) No `todo!` or `unimplemented!` | **Confirmed** by a multiline scan of Rust source in both roots. **Refuted** for the broader zero-`unreachable!` statement in `CHANGELOG.md:7`. Two guarded match arms exist. Login returns earlier in `bins/cli/src/main.rs:192-218,226-227`, as in TS `apps/cli/src/main.ts:71-84`. The non-resetting period returns earlier in `bins/api/src/rpc_billing2.rs:3121-3136`, as in TS `packages/core/src/billing/spending.ts:75-82`. Neither is evidence of a reachable panic. Correct the inventory and retain the invariant or simplify the matches. |
| (b) Webhook confirmation no-op | **Confirmed** for that step, H10. |
| (c) Live messaging send absent | **Confirmed** for the reviewed worker and REST path, H11. Builders and a recording fake exist. |
| (d) SMTP typed failure | **Confirmed**, M2. |
| (e) Skill start and test run no-ops | **Refuted literally, confirmed for external effects**, H12. Recording and queued objects are created locally. |

## Verification receipt

The clean source candidate was the tag itself. The isolated worktree had no pre-existing target directory. Cargo 1.98.1 used four jobs, the lockfile, cached dependencies, no incremental builds and no debug information. The working filesystem had 44 GiB available at workspace test admission. The worktree-local target used 2,971,336,704 allocated bytes (`du -s -B1`). There was no ENOSPC or Docker startup. Shared-host load delayed the focused tests. After verification, a scoped `cargo clean --offline --target-dir` on this run's idle target reported `Removed 5576 files, 2.9GiB total`. This is Cargo's file total, not a measurement of physical space reclaimed.

```bash
export CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR="$PWD/target" CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
unset TEST_DATABASE_URL RAKAZO_BACKUP_DRILL_URL RAKAZO_LIVE_BINARIES DATABASE_URL
cargo test --workspace --locked --offline -- --show-output
cargo clippy --workspace --locked --offline --all-targets -- -D warnings
cargo test --locked --offline --workspace --test contract_shapes \
  --test registry_completeness --test rpc_registry_fill --test realtime_fanout_seam \
  --test perf_budgets --test content_crypto_vector
rg -n -U 'todo\s*!|unimplemented\s*!|unreachable\s*!' -g '*.rs' crates bins
```

* **Workspace test failed, exit 101.** Build finished in 3m 06s. First harness reported `230 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out`. The four `pi_runtime::tests` failures were `accumulates_tool_calls_across_deltas`, `http_failure_is_classified_and_sanitized`, `length_finish_without_text_fails_with_output_limit` and `streams_text_reasoning_usage_and_done`. All panicked at `crates/adapters/src/pi_runtime.rs:996:63` on the one-shot stub's `TcpListener::bind("127.0.0.1:0").await.unwrap()`. The filtered output did not retain the OS error. The bind failure is established, its precise cause and the model assertions are unverified. No alternate listener or containment change was attempted.
* **Clippy passed, exit 0.** `Finished dev profile [unoptimized] target(s) in 2m 14s`. All workspace targets, warnings denied.
* **Focused Cargo run passed, exit 0.** Contract shapes 18, registry completeness 3, registry fill 13, in-memory fanout 2, performance budgets 2, content vectors 6. All 44 passed with zero failures or ignored tests. The registry posts an empty envelope to the database-free router. The TS source of truth is `packages/contracts/src/rpc/app-contract.ts:24-42`. The Rust list is pinned, not regenerated here.
* **Independent reverse fixture passed.** Re-ran the vector emitter with `RAKAZO_VECTOR_EMIT=1` and opened its fresh synthetic ciphertext with Node v24.20.0 using the [QA plan](qa-plan.md) recipe. Output was `Node opened Rust fixture`. This repeat is excluded from totals. It covers one content vector only.
* **Additional compiled tests passed, exit 0.** Invoked the test executables from the workspace build directly as `target/debug/deps/<test-harness> --quiet`, setting `TMPDIR=$PWD/target/tmp` for fixture-writing harnesses. The table counts harness entries. No ignored or failed cases in these focused runs.

| Harnesses | Passed | Filtered out |
|---|---:|---|
| Auth 118, contracts 63, core 97, logging 39, page-kit 1, memory 22 | 340 | 0 |
| API library | 337 | 10 (3 PG, 3 fake social-provider, 3 HTTP stream, 1 live router) |
| Database 49, devops 9, CLI 27, updater 68 | 153 | 0 |
| Worker library and binary | 43 + 43 | One local collector per target |
| Supervisor library | 36 | 4 in `docker::` |
| `api_test`, `dev_boot_seam`, `backup_drill_seam` | 7 + 1 + 2 | Boot listener and destructive PG restore drill |

**Totals across disjoint entries** — 1,236 passed, 4 failed, 45 unrun out of 1,285 listed in compiled unit and integration harnesses. This includes the repeated worker target, excludes doctests and does not establish the claimed green workspace run. The 45 comprise 18 filtered above and 27 unstarted integration entries (6 API PG, 4 database PG, 1 PG memory, 9 supervisor HTTP, 3 CLI, 4 worker). The listings were obtained with `--list` using Cargo's test fingerprints, including both worker targets.

**UNVERIFIED** — PG18, actual TS-generated records, full reverse compatibility, browser or physical passkey ceremonies, real binary and multi-process lifecycles, live providers, actual upgrades and recovery. The reference checkout had no installed `node_modules`. No external service or account was used. See [the execution order](qa-plan.md#prioritized-execution-order) for the release gates.
