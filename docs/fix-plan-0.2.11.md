# Rakazo 0.2.11 implementation plan for the 0.2.10 review

**Dev mode: sensitive** for cutover, following [the QA plan](qa-plan.md). **Keep cutover blocked.** Land the ID fix first, make the ordinary send receipt durable next, then make startup enforce that choice. Start with the [batch table](#landing-order) and use the [cutover decisions](#review-corrections-and-cutover-decisions) to settle migration and provider choices.

### Threat sketch

- Protect members' messages, attachments, identities, provider data, work in progress and delivery receipts.
- Web, mobile, CLI and integration callers enter through the API. Workers, PostgreSQL, the supervisor and providers cross process and trust boundaries.
- A different member must never inherit another person's run, history, files or authority. Recheck the actor, membership, space and target on the durable path.
- Replicas, delayed retries and failed workers can corrupt history or repeat external effects. Use unique identities, atomic reservations, fenced writes and reconciled delivery.
- Use parameterized queries, transaction-local tenant context, the configured content key service and the existing confirmation flows. Keep secrets, private content and provider bodies out of logs, errors and test evidence.

**Scope and evidence.** This is an implementation map for the integrator, dated 2026-12-12. [The review](code-review-0.2.10.md) targets Rust `e08e380b8ad14d581ca3b95770f9573866cb2765`. This worktree at `9eca0823` differs only in the changelog, version, review and QA plan. Source references below are to that snapshot. TypeScript (TS) paths are relative to `/home/michel/projects/rakazo` at `f02f7ece7a5ea5f44546e211c105ae230e1c9985`. Its behavior and Prisma schema govern interoperability. No fix, migration or runtime outcome is asserted here. Reconcile the concurrent main-tree changes against the invariants and tests below before applying any overlapping change.

**Path key.** API and worker filenames refer to `bins/api/src/` and `bins/worker/src/`. DB means `crates/db/src/`, adapters means `crates/adapters/src/`, and base SQL means `crates/db/migrations/0001_base.sql`. TS API, DB and adapters mean `apps/api/src/`, `packages/db/src/` and `packages/adapters/src/`. Named test paths are targets to add or extend. New service and function names are proposals.

**Served contracts.** Exercise `app.rs::build_router`, including the middleware at 509 and 590–636. Supply `SignedInGuard`, the current actor and session and the selected repositories to each migrated signed-in router. Replace fresh seeded constructors at 429–506 as each feature lands. Keep fixtures in isolated tests. A handler's `{code,message,status}` becomes `{"json":{"code":…,"message":…,"status":…}}` on `/rpc/`, including validation normalization and the default `Retry-After: 5` on 503. Verify HTTP status, headers and body. Keep public task, OpenAI, auth and updater-sidecar errors in their own formats.

## Landing order

Each row is independently testable on its listed prerequisites. The finding IDs link to the proposed changes and regression tests. Within a large row, land the indicated slices in order, each with its own green gate. Keep unconnected features unavailable until their end-to-end check passes. Coordinate edits to `app.rs`, the worker registry, shared stores, migration inventory and lockfile through the integrator. Work in disjoint modules can proceed in parallel after its prerequisites. The integrator owns acceptance and hands off a pinned diff, migration delta and test receipts through the task board or a written handoff if there is no board. This planning lane has no live input channel.

| Batch | Owner and scope | Needs | Exit demonstration |
|---|---|---|---|
| 01 | API + DB, [C1](#c1) | Base | Two first requests and a restart preserve three histories |
| 02 | Chat + worker, [C2](#c2) | 01 | Ordinary send, worker reply and replay from PostgreSQL |
| 03 | Runtime, [H3](#h3) | 01–02 schema | Both executables refuse partial storage |
| 04 | Queue + worker, [H4](#h4) | 02–03 | Expired owner cannot write or settle |
| 05 | Data + chat, [H1](#h1) then [H2](#h2) | 02–03 | TS round trip, search, files and quotes |
| 06 | Realtime + chat, [H8](#h8) | 02, 05 | Cross-process catch-up and pins |
| 07 | Model runtime, [H5](#h5) | 03–04 | A real second model request consumes the tool result |
| 08 | Account, [H9](#h9) and [H10](#h10) as separate changes | 03 | Imported identity works and confirmation gates reveal |
| 09 | Public API, [H6](#h6) | 02, 04–06, 08 | Restart-safe tasks and one logical callback |
| 10 | Scheduler, [H7](#h7) | 02–05 | Scheduled and manual runs progress across restarts |
| 11 | Delivery, [H11](#h11) | 02–04 | Unknown work retained and provider retry reconciled |
| 12 | Computer services, [H13](#h13) | 03–04 | Factory reaches the supervisor through the served path |
| 13 | Skills, [H12](#h12) | 02, 04–05, 07, 12 | Actual recording through worker-completed test |
| 14 | Chat, [M1](#m1) | 02, 04–06 | Concurrent retries return the identical winning receipt |
| 15 | Mail, [M2](#m2) | 11 for worker integration | SMTP delivery, retries and drain |
| 16 | Operations, [M3](#m3) | Base | Managed apply detects image drift and refuses unverified recovery |
| 17 | Billing, [M4](#m4) | 03, 10 for zone resolver | Local calendar boundaries match TS |
| 18 | Integrations, [M5](#m5) | 03, 05 + 07 for meetings, 08 for pairing, 16 for updater | All eight configured procedures produce results |
| 19 | API lifecycle, [M6](#m6) | 03, 06, 15 | Bounded drain and resume under both signals |
| 20 | Worker + QA, [L1](#l1) | Final worker wiring | Unique harnesses and explicit integration results |

**Gate for every checkpoint.** First demonstrate the regression on the old path, then run the named cases on the change. Freeze the integrated revision and run both commands below on a runner with loopback available. Keep separate receipts for selected, executed, skipped and unavailable cases. The review's four Pi listener bind failures leave the workspace baseline unproven. A filtered run cannot clear this gate.

```sh
export CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR="$PWD/target" CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo test --workspace --locked
cargo clippy --workspace --locked --all-targets -- -D warnings
```

Run the required PostgreSQL 18 (PG18) and binary cases explicitly per [QA §§4–7](qa-plan.md), including ignored targets by name. Use disposable, isolated full-schema databases, also a TS-created copy where specified. Require actual PG18, affected rows, child process identities and expected execution counts. Run two independent API binaries A/B and, where indicated, workers W1/W2 with separate pools, shared database, controlled barriers and bounded waits. Use synthetic accounts and loopback doubles. Stop and reap only test-owned children. A missing prerequisite blocks that result. Keep no secrets in receipts. On ENOSPC clean only this worktree's proven idle Cargo output with `cargo clean --target-dir "$PWD/target"` and retry once.

Review each shared contract before dependent changes, and split large changes at the service, integration and acceptance boundaries below. Give identity, encryption, payments and data-loss changes individual deep review. Recheck the exact binaries and TS return path at the end. A green checkpoint alone permits no cutover.

## Critical path

<a id="c1"></a>

### C1 · Insert-only public tasks and runs

**Cause.** API `public_api.rs:800–815,1115–1118,1270–1355` starts each counter at zero. The PID repeats across containers. The task ID doubles as the run primary key and the conflict update resets an old run while retaining its bot and thread. The pool insert and enqueue are separate commits. `start_turn:1201–1216` even falls through to scripted success on a failed dispatch. Worker `run_store.rs:186–193,306–343` also replaces existing records. API `store_pg.rs:145–152` uses PID, fractional time and a counter for other IDs.

**Change.** Introduce one injectable ID source for tasks, runs, messages, events, attempts and public send nonces. Generate independently per object. Preserve opaque text IDs and existing IDs on read. Prefer a direct workspace `uuid` dependency with v4 enabled (already transitive via SQLx, feature still needs declaring), or use the existing `getrandom` family with a tested text encoder. TS Prisma `schema.prisma:1643–1656,1686–1694` uses client-side `cuid()` defaults. Verify consumers accept the chosen opaque spelling before rollout. TS DB `database/row-id.ts::createRowId` preallocates a 25-character CUID-shaped ID for sealed rows. Use that format wherever a consumer enforces it. No numeric sequence, PID or server-side default is required.

1. Replace `next_task_id` and pass a distinct run ID through dispatch, `spawn_pg_poller`, `poll_pg_run` and job payloads. For a standalone 01 keep a single executable row in `rakazo_runs`. The old worker updates only this row. Writing a second canonical queued row now would leave a stale task after completion. Resolve the real thread and actor first. Never fabricate `thread_<bot>` in PG. Keep the ID association in memory under one lock. Replace map overwrites with vacant-entry insertion.
2. Use plain inserts on both create paths. Replace the split create/enqueue in worker `dispatch.rs::enqueue_run:222–239` with the same atomic operation. Add DB `PgJobQueue::enqueue_in(&mut PgConnection, ...)` using the caller's transaction. Queue `run.continue` with `{"runId":…}` and key `run:<runId>`. A duplicate wake must leave a claimed job intact. Use `ON CONFLICT (key) DO NOTHING` for this wake. The replacement at DB `queue.rs:72–79` clears the lock. On a conflict verify the existing job refers to the identical committed work, or abort. Roll back all new rows on failure. Publish a cell only after commit. On a generated run or task ID collision roll back, regenerate and retry at most three times. Never translate a different unique constraint into success.
3. Give each public send its own `api:<randomUUID>` nonce, fixed across internal transaction retries. For standalone 01 add nullable text `task_id`, `space_id`, `user_id` and `submission_nonce` to the private table at worker `run_store.rs:33–46` via a versioned migration covering fresh and existing installations. Add unique partial indexes on `task_id` and `(thread_id,submission_nonce)` for non-null values. Require all four for new public writes. A nonce conflict can return only the matching committed actor, target and IDs. Leave legacy rows untouched. If 01 and 02 ship together, skip this temporary schema and use the TS message nonce and derived run nonce below immediately. TS API `bot-access/bot-access.ts:255–264` creates a fresh nonce per call. Two independent POSTs with identical text have no implicit client retry guarantee. Do not introduce a required wire field.
4. Return a sanitized `PublicFailure` on failure, preserving the task `{error:{message,status}}` and OpenAI envelopes (`public_api.rs:468–530`). Retryable storage outage → 503 and retry hint, exhausted internal ID allocation → 500. No cell, poller, scripted turn or unowned receipt on rollback. Disable the legacy plaintext path wherever sealing is required.

**Proof.** Add `bins/api/tests/pg_public_ids.rs`. Use two fresh states in one process (same PID), then separate A/B and a restarted A against PG18. Use distinct bots and settle a previous turn before reusing its thread so legitimate steering cannot collapse the test. Assert three distinct task/run pairs, correct user, bot, thread, prompt and queued payload, unchanged first history, events and fence. Inject a repeated ID deterministically including an exhausted retry, and an enqueue failure. Assert no partial work. Cover memory and PG duplicate creates in `bins/worker/src/run_store.rs`. Update `bins/cli/tests/live_api.rs:490–527` to provision a real PG identity, membership, bot and thread. The key seed also creates a local `bot_chief` (`app.rs:259–288`). Use a matching test identity until 08 replaces the seed entirely.

**Depends on** base only. In 02 retire writes to the temporary columns, preserving the mappings for reconciliation.

<a id="c2"></a>

### C2 · One send service from request through worker reply

**Cause.** API `rpc_bts.rs:521–577` publishes a synthetic local event after `send_message_detailed`. `store_pg.rs:1745–1880` commits only a message, read advance and bot touch. `store.rs:1331–1400` also aliases the IDs. Neither creates executable work. `rpc_rrsm.rs:243–313,1269–1274` reads a separate run map. Worker `dispatch.rs:302–411` writes runtime records, with no chat reply writer. Fixing only the INSERT still leaves the UI waiting.

**Storage decision.** Make the TS tables the authoritative graph. Base SQL 896–1058 already provides `threads`, `thread_reads`, `messages`, `events`, `tasks`, `runs`, `steering_messages`, `attempts` and `task_callbacks`. Bind quoted camelCase columns, required timestamps and string statuses explicitly. Replace the PG implementation behind worker `RunStore` with joins on `runs."taskId" = tasks.id` and canonical history. Move shared SQL into DB, with typed domain operations above it. Preserve any required internal diagnostics separately from product events. **Alternative** keep `rakazo_runs` as a rebuildable projection keyed by `runs.id` in the same transaction. This adds write and reconciliation costs and cannot be a second authority. Do not duplicate cleartext prompts or raw events there with encryption enabled.

Before switching, stop old writers, inventory outstanding `rakazo_runs` and `rakazo_jobs`, finish old work or import verified mappings once, and reconcile counts and terminal outcomes. Retain unmappable legacy rows for explicit reconciliation. Public rows predating 01 have no reliable task owner column. Never invent ownership, replay historical phantom receipts as new work, or assume Graphile and `rakazo_jobs` interoperate. Drain or explicitly translate pending Graphile work and reverse the procedure before returning writers to TS. Use additive, checksummed migrations registered in DB `migrate.rs::base_migrations` for Rust-only extensions. Preserve the base export and validate both fresh and already-migrated databases. Rehearse rollback on a copy, retaining new data and disabling incompatible writers.

Land 02a as a repository change with transaction tests. Switch the served writers only with the compatible 02b reader and worker, after draining the old queue. Run the full gate at both steps.

**02a · Transaction and receipt.** Introduce `SendService::send_as_user` with PG and memory implementations. Call it from `threads_send`, public `create_task`, `send_to_task` and chat completions. Replace the private PG dispatch and inline live follow-up (`public_api.rs:1382–1425`). Carry actor, selected target, optional native session and validated input. Resolve deployment or per-bot model, teaching state, membership and expected thread as TS API `threads/thread-send.ts:34–96` does. A bare stop can proceed without a model when stopping active work. Resolve the public head cursor before sending and use `ownSentTask` semantics. Another member's holding run grants no access. Return the TS 409 busy message for that case, which can follow a committed user message.

1. Start one transaction with transaction-local actor context (DB `row_security.rs`). Lock space admission, then group membership and ordered routine IDs when relevant, then the thread `FOR UPDATE`. Revalidate access and target. Recheck the nonce here (M1). Resolve content inside this transaction through the H1/H2 interfaces. Until a mode is supported, refuse it before any write. Never silently write plaintext to an encryption-enabled deployment.
2. Allocate the user message sequence with `UPDATE threads SET "nextMessageSeq"="nextMessageSeq"+1 WHERE id=$1 RETURNING "nextMessageSeq"-1`. Insert the user message with author, content, quote fields, nonce and applicable native-calendar metadata. Mark other members unread and advance the author's existing read state. Match TS DB `threads/messages.ts:396–449`. Touch bot/group as appropriate. Keep independent event and message counters, including in memory. Repair existing lagging counters under lock with the greater of their current value and the highest persisted sequence plus one. Preserve higher counters after pruning. An empty new thread starts at **0**, with cursor **−1** before it. Replace the one-based `MAX(seq)` calculation at `store_pg.rs:588,613–614` and fix callers that interpret zero as absence.
3. Route according to the table below. For new work insert `tasks` with actor, space, bot, thread, resolved prompt, `queued` and dates. Insert `runs` with that task ID, same scope, `queued`, trigger `user`, `sourceMessageId`, model selection and optional group flag. When a message nonce exists, use `send:<messageId>` or `send:<messageId>:<botId>` in the separate space-wide run nonce column (TS API `thread-target.ts:163–168` under `threads/`). Link `messages."runId"` only to an owned run. Apply TS superseded-queued cancellation in the same transaction.
4. Allocate `"nextEventSeq"` independently by increment and return minus one (TS DB `threads/events.ts:1034–1068`). Insert `events` with its own ID, resolved bot, scope, event sequence, applicable run and `thread.message.created`. Payload uses the stored message ID, **message** seq, role, blocks, author, call and reply data and branch-specific run IDs. Preserve TS omissions. Persist a durable wake for each run requiring continuation (`queued` or `waiting_takeover`) and any started routine. Commit once. Send notifications and release takeovers after commit. Lost notifications are recoverable from the log and queue. TS itself wakes **after** commit (`thread-target.ts:1209–1238`). TS adapters `runs/wakeups/wakeup.ts:115–134` explicitly disallows transactional `run.continue`. The Rust job row is a local durable handoff, never an in-transaction model call or Graphile write.
5. Return `{"json":{"taskId":…,"runId":…,"seq":…,"runIds":[…]}}` using the first ordered run and all IDs even for one (TS `sendResult:248–257`). Preserve the served RPC error envelope above for 400 `BAD_REQUEST`, 404 `NOT_FOUND`, 409 `CHAT_MOVED` or `CONFLICT`, 503 `SERVICE_UNAVAILABLE` for retryable outages and generic 500 for unexpected failures. No broadcast on rollback. In memory make the same decisions in one locked state and use an explicit local test executor.

| Branch in TS API `threads/thread-target.ts` | Required effect |
|---|---|
| New direct turn, 851–904 | Create one pair, link, append event and queue |
| Waiting question, 739–798 | Answer only the sender's applicable question, requeue the same run, add steering when needed or retire stale questions |
| Holding turn or stop, 799–850 | Persist steering, respecting sender and takeover rules. Cancel eligible runs on stop, finish stop notifications after commit and return the held run |
| Group, 907–1190 | Re-read locked members, resolve mentions/replied bot, fan out in TS order, mark optional replies, handle answered/steered/new runs per bot and group stop. Link the first owned run and preserve ordered receipt IDs |

**02b · Worker and reads.** Adapt `handle_run_continue` to load canonical model, prompt and decoded history by run ID. Consume steering and resume data once. Store product events as they become visible. Accumulate text deltas and use final text once, never concatenate a full final answer onto its deltas. Finalize the bot message (wire role `bot`), unread state, terminal event, run, task and attempt together under the thread lock and ownership predicate. Persist ask/takeover as waiting states. Only acknowledge after commit. Re-entry after commit sees the terminal row and never writes another answer. Use a basic guarded claim immediately, then 04 for heartbeat and takeover. Route `runs.get/list/cancel`, task reads and thread pages through this repository with the actor guard. Provide ordered PG catch-up from `events` in 02, with polling sufficient until 06 adds fanout. No provider call inside a database transaction.

**Proof.** Extend `bins/api/tests/pg_cutover.rs:142–169,210–222` and add `bins/api/tests/pg_send_worker.rs`. Launch actual API and worker with deterministic local Pi responses as in `bins/worker/tests/live_runtime.rs`. Send via authenticated `threads.send`, verify the entire receipt, joins and queued job with the worker held, then one model invocation, one answer, ordered distinct events, queryable run/task and identical history after reconnect and restart. Exercise a zero first seq, counters diverging, moved chat, no model, targeted answer, other-member steering, stop, group mention and fanout. Inject failures after message, run, event and enqueue, then process loss after commit before signal and before ack. Assert all-or-nothing and eventual completion. Replace the old `seq >= 1` assumption and adjust memory paging/read tests.

**Depends on** C1. Retest with H1, H2, H4, H5, H8 and M1.

<a id="h3"></a>

### H3 · One storage mode per deployment

**Cause.** Worker `config.rs:54–107` can select a memory queue even with a URL. `main.rs:78–126,154–170,228–245` builds each backend independently and downgrades each failure. `dispatch.rs:258–271` already propagates a failed read, but acknowledges an absent run. DB `queue.rs:82` then deletes the job. API `app.rs:35–100,146–163` discards lazy-pool errors and can serve memory. **Qualification** — `health.rs:48–62` already returns 503 without a pool. The API serving fallback and worker ready announcement are distinct failures.

**Change.** Resolve a typed storage mode once from `RAKAZO_STORE`, `WAKEUP_DRIVER` and `DATABASE_URL`. Require PG in deployment, explicitly opt into memory for local tests, reject contradictory/unknown settings and keep `TEST_DATABASE_URL` test-only. Preserve the existing graphile setting as a selector for the Rust PG queue with an explicit compatibility warning. TS worker `index.ts:88–112` requires the DB even with its memory driver. A Rust-only all-memory harness must never claim cross-process parity.

Replace `build_queue` and `build_run_store` with fallible `build_storage`. Share one connected, validated pool per process for the repositories and queue, with a separate listener connection where needed. Install versioned schema via the migration owner before traffic. Validate required tables, columns, grants, key readiness and queue access as the runtime role. Start neither scheduler, health-success signal nor dispatch until all checks pass. Make API startup fallible before bind, retain liveness separately, and keep readiness 503 while degraded. Retry transient connection failures with bounded backoff and cancellation, exit nonzero on invalid configuration/schema. Use sanitized stage names. Missing/malformed jobs go to retained diagnostics or bounded retry pending reconciliation. A confirmed terminal duplicate may ack. Failed reads retry and never become missing. Check affected counts on ack/nack. Include the H11 claim filter in this release of the worker. Drain older claimers before enabling any new job producer, including H6 callbacks. Otherwise an older worker can delete a new job.

**Proof.** Add `bins/worker/tests/pg_startup.rs` and `bins/api/tests/pg_startup.rs`. Exercise explicit memory, conflicting settings, missing URL, unreachable database, invalid queue schema, missing run column and denied access independently on disposable PG18. Prequeue one turn. Verify no ready signal, claim or deletion before recovery. Restart with corrected configuration and require one committed answer. Exercise missing row versus query error separately. Update `config.rs` fallback tests and explicit settings in binary smokes.

**Depends on** the C1/C2 schema inventory. No new datastore.

## Remaining high findings

<a id="h4"></a>

### H4 · Fence the queue claim and the run attempt together

**Cause.** DB `queue.rs:57–91` reclaims after 300 seconds, replaces a keyed job by clearing its lock and attempts, and checks only owner on ack/nack. Worker `config.rs:106` and `dispatch.rs:437–443` independently generate PID-based owners. `handle_run_continue:277–318` accepts any running row. `run_store.rs:382–444` increments the fence on transitions and rewrites whole JSON arrays after unlocked reads. `run_dispatch_loop:473–519` awaits the handler with no renewal and ignores `Ok(false)`.

**Change.** Target TS adapters `runs/lifecycle/run-attempt.ts:262–285,357–380` and DB `threads/messages.ts:405–409`. Preserve the legal transitions in `crates/core/src/runs/run_state.rs`.

- Allocate one unique worker incarnation per boot and one unique claim token per acquisition. Prefer putting that token in existing `locked_by` and carrying it in `ClaimedJob`. Alternative — additive monotonic `claim_generation bigint` on `rakazo_jobs`, required in every predicate alongside owner. Do not use retry count as generation. Update DB `queue_pg.rs` and `memory_queue.rs` too. Never clear a live claim on replacement. Coalesce identical wakes. For genuinely newer work retain a successor keyed by occurrence or a pending flag checked atomically at ack. Sweeps must repair a missing wake without stealing one.
- Implement `claim_attempt` with a short transaction. Verify the job token and unexpired lock, then conditionally claim the eligible queued/resumable or expired run. Increment `runs."leaseFence"` **once per acquisition**, set `"leaseOwner"` and `"leaseExpiresAt"` using database time, return the new tuple, transition to running and create `attempts(id,"runId",fence,status,"startedAt")` when execution starts. Retire an expired attempt. Zero affected rows means terminal duplicate, waiting/ineligible or held elsewhere, never permission to execute. Return typed outcomes. Do not ack another attempt's work.
- Use one lock order everywhere a transaction spans these resources (space/group, routine IDs in order when applicable, thread, run/attempt, job last). Observe the token before claim and recheck it under lock at commit. Queue claim alone uses `SKIP LOCKED`. While the model or tool is pending, run an independent heartbeat at less than half the shortest lease. Renew both job and run, plus any computer lease, with exact token/owner/fence, expected state and unexpired deadline. Abort on lost ownership or before the last safe deadline on outage.
- Make `transition`, `record_event`, `record_error`, progress, pause, cancellation, retry and settlement conditional. Lock the thread, verify the attempt, allocate event seq, write canonical effects and check row counts in one transaction. If retaining a per-run log use an atomic per-run counter and unique `(run_id,seq)`, or serialize append under that row's lock. Thread cursors and run-local indices differ. A stale write rolls back as `LeaseLost`, stops the stream and never acks or nacks the replacement. Atomically finish attempt, clear lease, and ack or reschedule with the same token. Separate external calls from locks and use durable effect IDs where supported. A fence guarantees one committed result. After a crash an external execution may still repeat.

**Proof.** Extend `crates/db/tests/queue_pg_postgres.rs` and add `bins/worker/tests/pg_attempt_fencing.rs`. Use the short-lease SQL, two worker processes with deliberately identical display names and a model barrier. Healthy renewal past expiry and a duplicate keyed wake must leave W1 alone. Suspend renewal, let W2 reclaim and finish, then release W1. Require increasing fence, stale event/status/ack/nack rejection, intact successor, one terminal row and contiguous fresh-thread event sequences under competing appends. Also cover drain, lost renewal and commit-before-ack recovery.

**Depends on** C2, H3. The existing TS run columns suffice.

<a id="h1"></a>

### H1 · Content codec, search and resumable conversion

**Cause.** API `store_pg.rs:555–567,619–624,791–831,1618–1660,1802–1837` parses JSON into wire types directly, writes plaintext and an empty token array. `rpc_misc2.rs::search_query:1751–1824` supplies hard-coded message hits. Correct vector tests in `crates/auth/src/content_crypto.rs` do not connect either path.

**Contract correction.** TS DB `encryption/content-encryption.ts:27–44,67–84,163–168,231–235,482–521,581–593,643` supports both modes. Plain writes deliberately clear the index. With encryption on, seal `messages.blocks`, hidden `toolHistory`, **plural** `replyQuotes`, `events.payload` and `tasks.prompt` according to their field specs. The singular `replyQuote` is outside that registry. Do not unilaterally encrypt it or require tokens for an unsearchable value. Its exact treatment is a cross-runtime privacy decision if the owner wants to change the TS format too.

**Change.** Build a shared row codec using the existing auth primitives, usable from DB by API and worker without depending on either binary. Resolve current and historical space keys from `space_keys` (base SQL 642–651) through the configured key provider. Validate key availability at startup. For the five chat fields above use the actual table, column, preallocated row ID and owner **threadId** (TS DB `encryption/content-keys.ts:197–211`), validating space through the owning row. Preserve the TS queryable scalar sets beside `$sealed`, including block kind/artifact ID and event message ID. Open before typed deserialization, never substitute empty content on a bad key. Allow legacy plaintext alongside ciphertext. No extra key or plaintext shadow table.

1. Extend both latest-message lateral queries (`store_pg.rs:259–266,516–523`) to project the message ID alongside blocks. Pass it with thread ID to the decoder in place of the silent parse at 714–719 and 2217–2223. Use `seal_json/open_json`, `seal_text/open_text` on writes and reads, including bot previews, quote resolution, pins, stream replay, public task views, model history and worker output. Keep hidden tool history out of ordinary projections. Return sanitized internal errors on invalid envelopes and service unavailable on key-service outage, rolling back writes.
2. In the same write transaction compute `messages."searchTokens"` with Rust `search_tokens` from TS `historySearchText` and recursive string values of indexed plaintext fields, Han pairs enabled. Recompute from the full result on edits. Replace fixture search with the scoped repository. Match TS API `content/search.ts:45–70` prefix and Han-pair candidates, short-query fallback and final decoded filtering. History word search follows TS DB `history/history-retrieval.ts:228–251`. OR per-key token sets using array containment and include unindexed plaintext matches. Check actual query plans before adding a GIN index. The base export's ordinary index at 2635 is not a substitute for correctness tests.
3. Port the TS content-migration scan as an offline-capable, resumable command. Page by stable ID per table and space, re-read under row lock, transform only mismatches and commit a small batch with its progress. Prefer a small additive migration-progress table keyed by job, space, table and target key version, or accept a caller-supplied cursor plus a final full verification scan. Handle rows added behind the cursor. Recheck concurrent edits, avoid double sealing and never advance past an unreadable row without recording a blocking error. No destructive rewrite of originals in this planning lane.

**Proof.** Replace the raw-text predicate in `bins/api/tests/pg_cutover.rs:210–222`. Add `bins/api/tests/pg_content_interop.rs` and `crates/db/tests/content_backfill.rs`. On PG18 compare actual TS→Rust, Rust→TS and TS→TS for text, Han pairs, accents, files, quoted comments, preview, events, prompt and search ID order. Check raw envelopes and permitted plaintext keys separately from displayed content. Exercise encryption off, mixed historical keys, wrong location, missing key, interrupted backfill, concurrent edit and zero-change second pass.

**Depends on** C2, H3. Enable encrypted traffic only after this batch.

<a id="h2"></a>

### H2 · Preserve attachments and verified passages

**Cause.** `crates/contracts/src/threads.rs:324–365` allows file-only and multi-quote sends. API `rpc_bts.rs:272–276` deserializes without invoking the schema validator. `store.rs:1134–1165,1367–1387` and `store_pg.rs:1802–1837,1853–1869` reduce content to one text block. The PG insert omits `replyQuotes` altogether. The served `artifacts.create` writes a separate seeded store (`app.rs:499`, `rpc_artifacts2.rs:1050–1078,2245–2251`).

**Change.** First connect artifact creation, upload and retrieval to the configured object store and PG `artifacts` (base SQL 1606–1628). Stage bytes outside the SQL transaction. Match the configured TS artifact format, including file ID binding for sealed content (`crates/auth/src/content_crypto.rs:500–547`). Commit metadata with the actual `storageKey`, hash, size, visibility and creation nonce. On rollback or nonce replay compensate only the unreferenced staged object, following TS API `content/artifacts.ts:330–367,510`. Require durable storage before returning the artifact ID.

Run the contract validator and a common `resolve_send_content` within C2 admission. Match TS API `content/artifacts.ts:919–998`, `threads/reply-quotes.ts:13–60` and `threads/thread-target.ts:574–650,670–729,907–925`. Normalize IDs and limits, select the actual `artifacts` rows in request order, enforce space, bot/private member or locked group member visibility, validate image admission and apply `confirm` versus `file`. Resolve typed mention targets and owned connector names. Build optional trimmed caption then typed blocks. Derive the task prompt from the sender's words, artifact descriptors and connectors.

Load quoted messages in the same thread and derive verified text with TS plain-text/Markdown rules. Save ordered `{messageId,quote,comment?}`, first target/quote, comments in displayed text and derived preview. Drop unverifiable passages but keep their comments. If nothing remains return 400 `BAD_REQUEST` with the TS missing-passages message. A missing single parent clears its ID, stores the server-owned empty quote and yields null preview. Reject incompatible quote fields, unsupported content and invalid files before mutation. Persist `blocks`, `replyToMessageId`, `replyQuote`, `replyQuotes` and H1 tokens together. Construct the event and memory copy from the same resolved message. Rebuild previews on page reads. No DDL.

**Proof.** Add `bins/api/tests/thread_send_content.rs` covering both stores, plus PG18 restart in `bins/api/tests/pg_send_worker.rs`. Create on A, send its returned ID on B and read back the same bytes after restart. Compare send, page, event and worker prompt for attachment only, two quotes, mixed text/image, file mode, group and private visibility, stale passage with comment, missing parent and all-invalid content. Verify no message, counter change, event, task or job on rejection.

**Depends on** C2 and H1. Repeat live stream checks with H8.

<a id="h8"></a>

### H8 · Shared thread state and replay

**Cause.** API `app.rs:146–199,452–486` always constructs `InMemoryEventSource` and a different `Threads2Store`. `threads_stream.rs:134–192,438–501` subscribes and replays locally. The broadcast channel is bounded, the retained vector is not. `rpc_threads2.rs:384–400,1052–1091` checks pins against a seeded store and increments its own event counter.

**Change.** Inject the authenticated thread repository into both routers and `ThreadsStreamState`. Move head/get, paging, pins, reactions, image changes, stop, retry, follow-up, answers, clear, snooze, calls, native calendar and send-with-routines off the fixture map. For each mutation lock and update the real scoped rows, append only the events TS emits and notify after commit. Reuse C2 for turn changes and H7 for routine starts. Bind this last action to the common transactional interface now and complete its combined acceptance in 10. Keep a single shared store in memory tests.

- Follow TS API `threads/thread-pins.ts:40–93`. Lock the thread `FOR NO KEY UPDATE`, load the scoped visible non-peer message and decoded preview, update `messages."pinnedAt"`, order by pinned time then seq descending, enforce the visible limit and clear invisible slots at capacity. Idempotent unpin and repeated pin return `{ok:true}`. Missing or unpinnable → 404, full → 409 `CONFLICT`. TS does not create a chat event for a pin.
- Follow TS DB `threads/event-stream.ts:13–94` and adapters `notifications/realtime.ts:70–85,120–149`. Register the subscriber before querying `events WHERE "threadId"=$1 AND seq>$2 ORDER BY seq LIMIT 200`. Use `PgListener` on `rakazo_events`, with JSON `{topic:"thread:<id>",payload:"{…}"}` where the payload string serializes `{cursor}`. Notifications only wake readers. Requery until caught up after connect, lag, listener restart and periodic timeout. Track the scanned high-water mark, suppress duplicates, retain TS peer/background filtering, authorization rechecks, heartbeat and server-sent event framing. Never advance a product cursor on heartbeat. Bound local queues and evict inactive subscriptions. A read outage must reconnect from the last good cursor or fail explicitly, never masquerade as missing history.

**Proof.** Extend `bins/api/tests/realtime_fanout_seam.rs` for bounds. Add `bins/api/tests/pg_thread_resume.rs` with PG18 A/B, worker output, B subscribed during A's commit, duplicate/missing notify, forced listener reconnect and a backlog over 200. Pin on B, read on A, restart both and resume from the last delivered cursor. Require exactly the missing visible events in order and the persisted pin. Race two last-slot pins, test idempotent unpin and membership loss.

**Depends on** C2, H1, H2. No extra event table.

<a id="h5"></a>

### H5 · Require a real runtime and finish tool work

**Cause.** Worker `runtime.rs:112–157` substitutes a scripted runtime on probe failure. Adapters `scripted_runtime.rs:239–247` can finish normally. `pi_runtime.rs:779–806,871–888` collects calls then emits tool events and done. Worker `dispatch.rs:302–359,374–411` supplies default hooks, records telemetry and even completes a stream ending without a terminal event. The available `ToolsExecutor` is never invoked here.

**Change.** Only `AGENT_RUNTIME=scripted` selects the test runtime. Reject unknown values. Use Pi otherwise (TS worker `index.ts:125–129`). A required invalid deployment configuration fails startup. A missing per-run provider after bot and deployment resolution produces a typed configuration failure and sanitized failed run. A missing default probe alone must not disable valid bot-specific models. Remove inline scripted fallback from all PG callers.

Wire `AgentRunRequest.tools`, `execute_tool` and `on_tool_completed` (adapters `agent_runtime.rs:992–1055`) to authorized handlers in `tools_executor.rs::ToolsExecutor`. Refactor `run_pi` into a bounded response loop. Assemble deltas by index, preserve provider call IDs, validate complete arguments against the declared tool, apply approval and loop guards, then execute and append assistant calls and correlated tool results in provider order. Include sanitized recoverable errors in the next request. Reuse the TS validation/result semantics in `runtime/pi/pi-runtime.ts:1185–1234` (that excerpt handles restored calls). Persist resume checkpoints and effect receipts keyed by run, response and call ID under H4 before advancing. Prefer existing run checkpoint storage if TS-compatible, otherwise a private unique effect table, with ambiguous external outcomes reconciled before repetition. Never hold a SQL lock across the call.

Emit usage per response, handle ask/takeover as pauses and emit done only on a real final answer or explicit allowed terminal outcome. Abort on lease loss or drain. Invalid protocol, exhausted budget, unhandled tool failure or premature EOF must fail or retry explicitly. A storage error propagates to dispatch. No warning-only completion.

**Proof.** Update fallback tests in `bins/worker/src/runtime.rs` and `crates/adapters/src/pi_runtime.rs`. Extend `bins/worker/tests/live_runtime.rs` with missing provider, explicit scripted, valid bot-only model and a two-response model that refuses to answer without the exact tool result. Check one actual invocation, answer, ordered calls, malformed arguments, denial, recoverable tool error, repeated call, EOF and cancellation. Reclaim a PG18 attempt after result persistence and assert no repeated recorded effect.

**Depends on** H3 and H4.

<a id="h9"></a>

### H9 · One account store for issued keys and mobile handoffs

**Cause.** API `public_api.rs:949–977` verifies against `Core.keys`. `app.rs:259–288` seeds it before the PG branch. Account issuance in `rpc_account.rs:1254–1286,2039–2057` writes a different vector. `auth_routes.rs:3697–3714,3816–3836` uses process-local `PasskeyStore.mobile_codes` (`crates/auth/src/passkey.rs:282–287,398–410`) even though the shared verification API already exists.

**08a · Keys.** Inject a single actor-aware account repository into account routes and `PublicApiState::authenticate`. Stop PG seeding in the served path. Use `crates/auth/src/api_keys.rs::{create_api_key,verify_against_stored}` for the compatible portions, and compare the stored format with the actual TS writer. Bind `api_keys` (base SQL 326–350) with TS config ID, hash, prefix/start, `referenceId` owner, timestamps, enabled/expiry and limiter fields. Keep the raw result only in the creation response. Serialize cap check and insert per owner, require recent confirmation, list newest first and revoke with an owner predicate. Match TS API `bot-access/api-key-routes.ts` and `packages/auth/src/api-keys.ts:30–94`, including deployed limit sync. Verify and update usage counters atomically against the persisted row across replicas. Preserve compatibility reads for supported legacy rows. Recheck account and membership on use. Return 401 invalid, 429 with `Retry-After`, 409 cap, 503 on unavailable storage. Never use seeds on a lookup failure.

**08b · Handoff.** Replace both local calls with `AuthStore::create_verification/consume_verification` using the TS logical prefix `mobile-passkey-`, five-minute lifetime and exact JSON `{challenge,token}` with the token encrypted as specified in `packages/auth/src/mobile-passkey.ts:194–218,272–292`. PG `auth_store_pg.rs:439–459,1592–1627,1657–1693` already maps the identifier and consumes via `DELETE … RETURNING` (line 298). Handle legacy and current aliases in one atomic operation if both can coexist. Check expiry explicitly. Publish `x-mobile-passkey-code` only after durable creation. Consume once before validation, matching TS even for a failed verification. Preserve 400 `INVALID_SIGN_IN_CODE` and the `{token}` success DTO. Use the Better Auth-compatible symmetric envelope in both directions. `crates/auth/src/oauth_tokens.rs:152–199` has a TS reader. A Rust-specific OAuth write format is insufficient. Prefer extracting the compatible codec using existing crypto dependencies, subject to independent fixture verification. No new verification table.

**Proof.** Add `bins/api/tests/pg_api_keys.rs` and `bins/api/tests/pg_mobile_handoff.rs`. Follow QA §6 with synthetic TS-created records, no seed variables, served A/B and an A restart. Verify ordinary client success in both writer directions, account list/revoke, disabled/expired and shared limit behavior. Exercise the normal mobile flow across instances, concurrent consumption with exactly one success, expiration and invalid input. Retain decisions and redacted counts only.

**Depends on** H3 and the existing session-confirmation service, shared with H10. Physical passkey qualification remains a separate QA gate.

<a id="h10"></a>

### H10 · Session confirmation and completion for webhook reveal

**Cause.** API `rpc_bots2.rs:767–795,3519–3523` checks actor and creator but omits confirmation on both backends. PG `webhook_secret_of_pg:2628–2640` returns the storage column directly. `store_webhook_secret:2655–2678` binds the local value there directly. The confirmation service itself exists in `auth_routes.rs:1635–1652` and `ActorContext.session_id` in `auth_guard.rs:56–69`.

**Change.** Pass the actual auth service, secret service and event recorder into both router constructors in `app.rs:429–440`. Match TS API `auth/identity-confirmation.ts:10–26` and `routes/bots.ts:677–711`. After creator authorization require recent confirmation for the current user and session. Missing or stale proof → 403 `IDENTITY_CONFIRMATION_REQUIRED`, “Confirm it's you”. Load only the matching owner, space, kind and current reference through the shared service. Recheck the same reference under a short transaction after loading, record `credential.revealed` with TS metadata and only then complete the normal response with optional URL. Missing → 404 “Webhook key not found”, concurrent replacement → 409 “The webhook key just changed”. Preserve 401/403 for earlier checks. Fail closed on dependency error. Keep service I/O outside row locks. Route ensure/rotate through compatible storage too. Inventory legacy values separately before any conversion. No new schema required for the existing bot reference, secrets and security events.

**Proof.** Extend `bins/api/tests/pg_bots2_auth.rs` and `bins/api/src/rpc_bots2.rs` with synthetic, served confirmation flows on both stores. Require creator confirmation, expiration, session isolation, noncreator refusal, missing record, concurrent rotation and one completion event on success. Keep only decision and event type in evidence.

**Depends on** H3 and the shared session plumbing in 08a. Keep reveal unavailable until the check and completion path work together.

<a id="h6"></a>

### H6 · Durable public reads, follow-ups and callbacks

**Cause.** API `public_api.rs:1061–1080,1120–1127,1342–1425,1475–1519` caches all authority and progress in a task cell, derives a stand-in callback value, starts some follow-ups inline and can mark a task failed after read outages. Worker `dispatch.rs:116–157` registers no callback consumer.

**Change.** Use C2 for every send. Replace `own_task` and the PG poller projection with a scoped `read_public_task` used by GET, wait, follow and callback. Revalidate owner, current membership and pause state on every fresh read. In one read snapshot load the task, runs ordered by `createdAt,id` and decoded bot messages by seq across those runs. Match TS adapters `tasks/public-task.ts` for latest status, pending question, earlier output before a follow-up, safe failure text and timestamps. Map absence to 404, pause to 403, outage to 503 without changing the task. On reconnect read head then refresh to close the race. Follow H8 changes and emit only changed task views plus keepalives.

1. Validate callback eligibility and destination before sending. Require a configured delivery service and root material. Reject unsupported requests with 503 and invalid ones with 400 before work starts. TS API `bot-access/bot-access.ts:270–311,318–335` commits watch and job together **after** send. Prefer attaching the watch inside C2's transaction once the owned task is known to remove the crash gap. If using TS's separate transaction, make pending registration durably recoverable. Upsert `task_callbacks` by unique `taskId` (base SQL 981–993), retaining issuer and owner, resetting delivery markers on retarget. Preserve inherited watches unless the joined task already has one.
2. Register `task.callback` with payload `{taskId}`, immediate check and separate delayed recheck keys from TS `packages/adapter-kit/src/background-jobs.ts:485–497`. Prompt again on settlement. Serialize per task. DB `queue.rs:63` with worker `queue.rs:100–104` currently excludes named queues when the selector is null. Implement eligible named-queue claims and per-name exclusion, or use the task-specific lock and unscoped Rust jobs consistently. Never hold a row lock during HTTP.
3. Match TS adapters `tasks/task-callbacks.ts` for permission recheck, safe delivery policy, public callback value, signature, exact body, truncation, deadlines, five-minute checks and seven-day cutoff. Deduplicate by task, latest run and state, including the TS question fingerprint. Keep the delivery ID stable on retries. Record `deliveredRunId/deliveredStatus/deliveredAt` only after 2xx, conditional on the same watch `id`, `url` and `issuerKeyId` (TS `task-callbacks.ts:138–144`) and a live job claim. If a concurrent retarget wins, re-read the new watch and schedule it without marking it delivered. Retry transient errors, retain exhaustion visibly. HTTP delivery is at least once. One logical notification requires receiver deduplication.

**Proof.** Add `bins/api/tests/pg_public_callbacks.rs` and extend `bins/cli/tests/live_api.rs`. Create on A, follow and answer on B, restart both, compare GET, CLI and web history. Inject a test transport to a local receiver without changing production address policy. Cover immediate settlement, new question, repeated wake, retry then 2xx, process loss after acceptance, retarget, revoked grant and delivery disabled. Require a single logical receiver result for each TS delivery ID.

**Depends on** C2, H4, H1, H8, H9. Roll out capable workers before enabling callback admission.

<a id="h7"></a>

### H7 · Persist routines and scheduled occurrences

**Cause.** API `rpc_rrsm.rs:442–477,629–646,757–836,1269–1274` creates unscheduled fixture records and stores manual receipts by routine and nonce. Worker `main.rs:154–167,205–219` builds another `RoutineStore`. `routines.rs:158–180,260–280,315–389` advances the in-memory schedule before a separate enqueue. A failure can consume the occurrence.

**Change.** Implement one PG `RoutineRepository` behind the API and scheduler, with a shared memory twin for local tests. Persist actor, private member scope, target, model, flags, crons, timezone, end and next run in `routines` (base SQL 1210–1246). Use `crates/core/src/routines/schedule.rs::next_routine_run_date_across_with_offset` with a real zone resolver (M4). Recompute on create, edit and resume, clear on pause, handle event-only and ended schedules per TS API `routes/routines.ts:256–297,656–710`. Save schedule and replace/cancel its wake transactionally. Read list, active state, history and stop from the same records.

- Make tick and scheduled handler select the same due candidates ordered by due time and ID. Acquire space/group first, then claim the candidate by ID with `FOR UPDATE SKIP LOCKED` before locking the thread. Include any routine IDs in this order in C2 combined sends too. Recheck active, due, end and target. Use TS `routine-timer:<routineId>:<scheduledFor>` with the exact TS date serialization. Apply `routines/routine-coalescing.ts::findPendingRoutineTick` only to equivalent unstarted timer work. Create the task and run, update last/next, enqueue continuation and successor atomically. Use an occurrence-specific successor so current ack cannot erase the next wake. Keep a due scan for recovery.
- For manual runs resolve the current target, expand skill references, check chat availability and model pin, then create the task and run with `trigger="routine"`, `routineId` and optional `routine-run:<userId>:<clientNonce>`. TS API `routines/routines.ts:394–465` scopes lookup by space/user/routine/nonce, independent of current thread. Re-read that winner after a unique race and return the original `{runId,groupId}`, including null. Wrong scope → conflict, missing → 404, invalid schedule → 400, restricted trigger → 403. No extra nonce table. For `threads.sendWithRoutines` use C2's transaction and a consistent lock order with tick, retrying bounded serialization failures.

**Proof.** Add `bins/worker/tests/pg_routine_scheduler.rs` with served API A/B, two schedulers, controlled time and model. Create an active routine, execute a due occurrence and a separate manual run, race the same manual nonce, retry after target movement and inspect history. Fail enqueue and verify no schedule advance. Pause, restart, reject stale wake, resume across a zone transition, check one-shot end, combined chat send and no duplicate completion.

**Depends on** C2, H3, H4, H1. Land the common timezone resolver here. M4 reuses it.

<a id="h11"></a>

### H11 · Keep unsupported jobs and deliver outbound messages

**Cause.** Worker `dispatch.rs:116–157,490–496` acknowledges unregistered work. DB `queue.rs:82` deletes it. Adapters `messaging_rest.rs:2613–2844,2855–2904` has request builders and `FakeMessagingApi`. API `rpc_messaging2.rs:240–255` polls an emulator notification. Neither executes durable delivery.

**Change.** Land the claim filter with H3 and qualify it here. Filter eligible tasks in PG claim SQL before ordering/limit using the registry's supported names, and mirror in memory. Expose unknown and exhausted counts, age and recoverable IDs to operators. On a registry mismatch release or park the row without deletion. Alternative — a private quarantine table containing original job, reason and replay state, moved atomically. Prefer retaining unsupported jobs in place so a new capable worker can claim them. Keep unrelated supported work progressing.

Implement `MessagingDelivery::deliver_run/send_job` for `messaging.reply {runId}` and `messaging.send {outboundId}`, matching TS adapters `runs/wakeups/background-job-handlers.ts:235–277`. Connect both worker settlement and API-originated notifications. Register `email.lifecycle` only with a functioning mailer (M2). Missing providers return explicit unavailability at admission and retain already queued work.

- Materialize each ordered part once in `messaging_outbound` by unique `idempotencyKey` alongside its backup job, and mark the run mirrored transactionally. Use base SQL 2000–2031. Serialize by conversation/identity and respect paused spaces. Match TS `messaging/messaging-outbound-queue.ts:269–287,467–515,552–575,615–637`. Claim the waiting head with status, handle and timestamp predicates. TS uses `sent` with null handle and a claim timestamp for in-flight work.
- Execute the appropriate configured `RequestSpec` over the existing HTTP client with bounded timeouts, parse the provider's actual receipt and application-level errors. Commit only if the claim still matches. Merge early `messaging_delivery_receipts` by provider/handle, persist handle, status and transport, then settle the job. Clean transient failure → `retry` and backoff honoring retry-after. Permanent failure → durable `failed`. Recover stale claims and missing jobs. For uncertain acceptance use provider idempotency or reconcile before replay. Report ambiguity when a provider cannot confirm. Never fabricate success.

**Proof.** Extend `crates/db/tests/queue_pg_postgres.rs` and add `bins/worker/tests/pg_messaging_delivery.rs`. Show unknown work survives a worker restart, known work passes it and later registration can recover it. Run two workers against a loopback provider returning transient failure then success. Require stable logical ID, correct conversation and order, one visible send, persisted handle, early receipt merge, no resend after restart and visible permanent refusal. Cover acceptance-before-crash separately.

**Depends on** H3 and H4, C2 for replies. No Graphile claim compatibility is implied.

<a id="h13"></a>

### H13 · Connect the factory and served computer lifecycle

**Cause.** Adapters `computer_providers.rs:33–52,1641–1677,2085–2103` lists 18 kinds. Fake and none have concrete paths, Docker advertises capabilities but fails operations, 15 others return `NotYetPorted`. API `rpc_computer2.rs:665–681,902–934,1978–1984` calls a seeded supervisor and records control against a fixture user.

**Change.** Replace `DockerSupervisorStub` behind `create/create_from_env` and `CreatedProvider` with an async HTTP implementation using the workspace client. Match TS adapters `providers/computer/docker/docker-sandbox.ts:190–209,313–429,481–717` and Rust `bins/supervisor/src/routes.rs:67–125,185–258,1161–1191`. Apply configured bearer and scoped identity headers, deadlines, cancellation and bounded decoding. POST `/computers` with `botId,homePath,spaceId,timezone?,language?`, consume `id,image,resumed,started?`. Implement status, exec, browser, files, actions, observe, terminal, input, screen mode, screen release, stop and destroy using the actual routes. Stream workspace export/import through files. TS Docker snapshot at 661–663 returns metadata. There is no supervisor snapshot route. Do not claim a recoverable disk image from that response.

Inject the same factory into API status/boot/control and worker computer use. Reserve scoped `computers` state and lease under lock, call provider outside the transaction, finalize only the current lease/reference and record `computer_runs`. Reconcile interrupted provisioning by identity. Release only the claimed screen/control. Keep `machine_error:144–157` mappings for busy (409), gone (404) and unavailable (sanitized 500). Add a distinct provision-limit error for the supervisor 429 and recognized limit detail (`routes.rs:223–226`, TS `docker-sandbox.ts:205–212`). Compare the served response with TS before exposing any new RPC status. Advertise only implemented, configured capabilities. Match TS production unavailability in `docker-computer.ts:15–25`. No implicit fake fallback.

**Provider decision.** Ship a truthful availability matrix. Qualify Docker through the fake supervisor first. For each other descriptor (`boat`, `wuying`, `e2b`, `novita`, `daytona`, `createos`, `boxd`, `instabox`, `railway`, `digitalocean`, `kubernetes`, `incus`, `exe`, `local-vm`, `desktop`) port the corresponding TS factory and provider-specific lifecycle as a separate green slice before advertising it. Prefer existing transport support, review new vendor clients individually. TS `computers/computer-providers.ts:25–44` is the inventory. A successful supervisor test qualifies only that path. Keep any unqualified deployments blocked for that kind.

**Proof.** Add `bins/supervisor/tests/factory_client.rs` against its fake router and extend `http_lifecycle.rs`, `http_control.rs` there. Exercise factory provision, action, observation, file round trip, screen lease, release, stop and destroy, including timeout and limit errors. Add `bins/api/tests/pg_computer_control.rs` for served A/B status, contention, restart and stale release. Parameterize descriptor conformance in `crates/adapters/tests/computer_factory.rs`, requiring backend-specific evidence before enabling each.

**Depends on** H3, H4 for worker execution leases. No Docker daemon needed for these regressions.

<a id="h12"></a>

### H12 · One teaching session through test execution

**Cause.** API `rpc_skills2.rs:806–870,919–949,1926–1928` makes recording, lease label and queued object locally. `app.rs:441–450,493` creates a separate fill store. `rpc_registry_fill.rs:875–885,2650–2706` appends to that map and copies a summary as a snapshot. The review correctly distinguishes local effects from execution.

**Change.** Inject one `TeachingService` over `taught_skills` (base SQL 1327–1344) into skills, fill, RRSM reads and the C2 teaching guard. Replace generated labels with H13 control. Follow TS API `bots/taught-skills.ts:308–340,376–477,503–580`.

1. Resolve shared/private scope, recorder, free graphical computer and active-run cancellation. Acquire control outside SQL. Lock bot then computer, recheck the granted lease and competing recording, insert recording with deadline, lease ID and `skill.teaching-expire` job. On failure release only the acquired lease. Capture the initial observation and publish the teaching event where applicable.
2. Lock the owned recording for each append. Enforce expiry/status, validate and append typed events without losing competing writes. Snapshot via actual observation outside locks and conditionally attach only to the same live recording. Preserve raw recording visibility for the recorder. Stop and expiry share idempotent finalization, last snapshot, drafting, draft message, job cancellation and lease release. Save edits, update the chat card and emit `skill.saved`. Reconcile interrupted releases.
3. For draft/saved only, resolve the real member thread, expand the playbook or explicit prompt and commit task, run with trigger `skill` and continuation via C2. Return `{runId}` after commit. Preserve 404 scope, 409 competing recording/control, 400 invalid lifecycle and 503 unavailable computer/executor. Never accept an operation with only a local placeholder.

**Proof.** Add `bins/api/tests/pg_teaching_lifecycle.rs`. On one served router use only returned IDs through start, append, snapshot, stop, update, save and test. Repeat across A/B and a restart, using fake supervisor and deterministic real worker. Require actual observations, draft content, released lease, saved state, test prompt and completed bot reply. Race append/stop, competing starts and expiry. Verify failure compensation and restricted recording visibility. Replace the seeded-only assumption in `bins/api/tests/rpc_registry_fill.rs`.

**Depends on** C2, H3, H4, H1, H5, H13.

## Medium findings

<a id="m1"></a>

### M1 · Concurrent nonce replay must return the winner

**Cause.** API `store_pg.rs:604–614,1781–1816` reads outside the transaction before locking, then returns the stored run ID as both IDs or an empty string. The unique constraint `messages_threadId_clientNonce_key` (base SQL 946) prevents a second insert but cannot supply the original response. The memory check at `store.rs:1347–1366` is already under the lock.

**Change.** C2 must include the in-lock recheck from day one. This checkpoint finishes winner recovery and cross-version behavior. Implement `load_send_receipt(thread_id,nonce)` using the caller's connection after target authorization and thread lock. Match TS API `threads/thread-target.ts:180–257,1193–1203`. Read the message and latest creation event by thread, type and payload message ID. Decode the event before reading ordered `runIds`. Fall back to source runs by `createdAt,id`, then the linked run. Join the first run's real task ID. Preserve ordered multi-run receipts, even for resumed or stopped work. If TS lacks sufficient links for a branch, persist an additive Rust receipt keyed by message ID **only if needed** for exact retries, in the creation transaction and with the same visibility/retention. Alternative — use the complete canonical event where the contract permits. Do not return empty IDs or infer another member's task.

Keep the two TS receipt contracts separate. TS DB `threads/events.ts:470–495` can return a pruned marker with null task and run IDs. TS API `threads/thread-target.ts:180–195,248–257` requires a run for a successful chat receipt. Do not manufacture a chat success from a pruning marker. Check retention behavior against the matching TS entry point.

On SQLSTATE 23505 for that named nonce constraint, roll back the failed transaction before querying the winner on a fresh snapshot. Retry serialization failures with a bounded whole-transaction retry and the same nonce. A missing winner propagates the original sanitized failure. A legacy row with unrecoverable links needs reconciliation, never a second turn. Replay creates no message, event or attempt. It may re-signal the latest cursor and repair a genuinely missing eligible wake without resetting a live lease. No new uniqueness constraint on message nonce.

**Proof.** Add `bins/api/tests/pg_send_nonce.rs`. Use independent PG18 pools and A/B requests synchronized before locking. Hold the worker until both responses arrive. Compare complete JSON receipts and assert one user message, one logical turn, one creation event, one executable wake and eventually one answer. Race a TS-format writer to exercise the constraint path. Replay after restart, after settlement, with a group and with steering. Cover missing links, unrelated unique failure and same nonce on different threads.

**Depends on** C2, H4, H1, H8.

<a id="m2"></a>

### M2 · SMTP transport, retry classification and drain

**Cause.** Adapters `mailer.rs:206–222,949–998` selects SMTP and parses settings, then returns `EmailError::Transport` for every accepted send. Drain flips a flag. API `auth_routes.rs:2795–2812,2887–2893` can substitute a console provider on configuration failure and deliberately hides delivery errors from generic auth responses.

**Change.** Add an injectable async SMTP transport to `SmtpEmailProvider`, constructed by both `configured_email_provider` and `configured_bot_email_provider`. Prefer a vetted `lettre` Tokio/rustls transport if its error reporting supports the TS distinctions. Alternative — another maintained SMTP client exposing reply command and delivery phase. Validate this with a fixture before choosing. Keep a typed configuration error when transport support is absent. In deployed mode propagate explicit provider configuration failure instead of selecting the development console. Preserve generic auth answers while recording sanitized delivery outcomes. Inject the same configured service into H11's lifecycle handler and M6 drain.

Match TS adapters `providers/email/smtp/smtp-email.ts:9–26,50–140,146–195`. Enforce TLS and certificate checks, honor configured deadlines (defaults 10/10/30 seconds for connect/greeting/socket), sender/reply-to overrides, recipients, CC, headers and both bodies. Await server acceptance. Retry only explicit 4xx or proven pre-handoff setup failures after 250 and 1,000 ms. Map permanent RCPT refusal to `RecipientRejected`, other transport failures to sanitized typed errors. A lost response after DATA is ambiguous and must not trigger a blind resend, including at the outer job layer. Register in-flight sends atomically with admission. Drain rejects new calls with `ShuttingDown`, shares one completion, waits up to ten seconds, cancels remaining retries and closes once. No database lock across delivery. Use existing lifecycle delivery records for job deduplication.

**Proof.** Add `crates/adapters/tests/smtp_delivery.rs` with a TLS-capable local sink and scripted clock. Check accepted multipart delivery, setup timeout then success, temporary refusal, permanent recipient refusal, ambiguous post-DATA disconnect, disabled transport, concurrent drain and shutdown deadline. Extend `bins/api/src/auth_routes.rs` mailer tests and `bins/worker/tests/pg_messaging_delivery.rs` for real provider selection and lifecycle receipt.

**Depends on** H11 for queue wiring only.

<a id="m3"></a>

### M3 · Verify the updater's source and target images

**Cause.** `bins/updater/src/engine.rs:448–496,564–576,585–594,637–646,718–750` compares tags, hardcodes manual computer currency and recovery eligibility, refuses scheduled work and unconditionally enables rollback recovery. `config.rs` already exposes the managed service set and computer pins.

**Change.** Add a read-only `runtime_state.rs` behind the existing command runner, matching TS `infra/updater/src/runtime-state.ts:49–174,364–462` and `index.ts:490–544,590–610`. Use typed unmanaged, verified uniform, mixed and unverified results. Acquire the existing single-flight guard, resolve target, inspect again at apply time, then mutate pins only after successful preflight. Keep the build/fork branch independent.

- For managed pulls require supervisor management. Identify this Compose project's supervisor instances and read their selected computer image references. Validate repository and tags and verify the local source image ID. Only a nonempty uniform, available set on the target is current. Record actual source, restore pin, previous and target in `ExecuteInput` and the recovery path. Unmanaged deployments retain the app-only check. Missing or malformed inspection must never yield “up to date”.
- For manual main and stable pulls require matching app tag **and** computer current. If stale, reconcile even on an app match. With a mixed or unavailable source, surface the reason and disable automatic recovery. Inspection failure → `UpdaterError::refused` (HTTP 400 `{error}`) before side effects. Require an available previous computer pin for rollback. On failed recreation only restore a verified baseline, otherwise report manual intervention. Keep app and computer pin changes/recovery consistent with the existing serialized release switch.
- Replace blanket scheduled refusal only with verified official stable operation. Resolve running app service commits and image IDs against published releases, select and verify/cache the baseline, compare all runtime services and computers, and repair drifted pins on a verified no-op. Recovery requires uniform app state, a distinct source tag and a uniform managed computer baseline. Keep existing disabled/mirror restrictions. No database schema change.

**TS nuance.** `infra/updater/src/index.ts:148–185` checks computer currency for the main-channel plan, but its stable plan compares the app tag alone. Manual apply checks both pull channels. Preserve that stable plan contract by default and document that it is an app-only preview. A stricter stable preview needs a coordinated TS behavior change. The review's manual-apply finding stands.

**Proof.** Extend `bins/updater/src/http.rs` and add unit cases in `bins/updater/src/runtime_state.rs` with `runner.rs::FakeRunner`. Test matching app plus stale computer, unmanaged, mixed, empty, uncached and uniform sets, unavailable runtime, unknown release, changed state between plan and apply, scheduled pin repair and rollback with missing previous image. Assert exact decisions, recorded calls, pin preservation on refusal, recovery on a verified baseline and no attempted recovery on an unverified one. Use only disposable fixture files and fake commands.

**Depends on** base only. Required before M5 updater acceptance.

<a id="m4"></a>

### M4 · Spending windows in the account timezone

**Cause.** API `rpc_billing2.rs:799–802,2745–2805,3121–3159` has an unused timezone map and computes UTC day keys before summing stored payments. The helper cannot receive the account zone. Even the comment's `users.timezone` spelling differs from the exported table `"user"` (base SQL 24–45).

**Change.** Pass an injected instant and resolved account zone through `spending_get/set`, `spending_status_of` and `spending_period_start_ms`. Use the same computation for any enforcement read. Read `"user"."timezone"`, `spending_limits` and `payments` for the authenticated user in one consistent snapshot, including the limit write when applicable. Aggregate by matching currency, `"releasedAt" IS NULL` and `"createdAt" >= $since`. Keep integer minor units. Preserve the start when changing a non-resetting limit and apply TS restart semantics when entering it. No new column or wire change.

Match TS `packages/core/src/billing/spending.ts:75–91` and DB `billing/spending.ts:72–86`. For `none`, return `startsAt` unchanged. Otherwise find today's wall date, Monday or first of month in the zone and convert that local midnight back to an instant. Use UTC fallback, including unusable zone data per TS fixtures. Prefer a shared `chrono-tz` resolver feeding `crates/core/src/primitives/time.rs::instant_of_wall_time` and the H7 offset callback. Alternative — a vetted IANA resolver such as `jiff` with matched ambiguity rules. The existing name-shape check alone cannot supply offsets. Preserve 400 invalid limit and explicit storage errors. Do not silently treat a failed user query as UTC.

**Proof.** Extend `bins/api/src/rpc_billing2.rs` and add `bins/api/tests/pg_spending_windows.rs`. Compare TS fixtures for UTC, Asia/Jerusalem, America/New_York and a positive-offset month change, local Sunday/Monday, spring/fall changes, missing zone and `none`. Put same-currency payments one millisecond before and exactly at each boundary, plus released and other-currency controls. Read again after changing the persisted account zone and restarting.

**Depends on** H3 for PG and the resolver shared with H7.

<a id="m5"></a>

### M5 · Replace eight unconditional unavailable responses

**Cause.** API `rpc_registry_fill.rs:143–155,273–279,348–355` has two fixture stores and a synchronous `run_rpc` closure. The handlers below terminate after validation. `app.rs:441–450` supplies a fresh fill store. The inventory test `bins/api/tests/registry_completeness.rs:542–569` only detects 404 on an empty envelope.

**Change.** Add an async handler adapter and inject typed clients and actor-scoped repositories via `FillState`. Share the actual meeting, identity, admin and updater services with adjacent routes. Never hold the fixture mutex or a SQL transaction while awaiting a provider. Preserve `{json:…}` success and the served RPC error envelope above. Replace the separate seeded meetings reader (`rpc_meetings2.rs:1170,1765–1767`) with the same transcript repository used by ask. Use these as separate green slices, with one success case and one absent/failing dependency case **per procedure** in `bins/api/tests/rpc_registry_fill.rs`, plus the integration files named below.

| Rust procedure and lines | TS authority and implementation | Required observations |
|---|---|---|
| `releaseFreshness` 998–1012 | TS API `routes/account.ts:116–119`, adapters `server/release-freshness.ts`. Require admin. Compare the official stable release date to the running full revision's commit date. Cache the shared lookup for six hours, including failures. | At 14 whole days return `{latestRelease,daysBehind}`. At 13, unknown revision or offline return JSON null. Non-admin → 403. Test cache expiry. |
| `capabilities/pluginPreview` 1661–1680 | TS API `routes/capabilities.ts:412–454`. Fetch preview-only manifests, resolve revision/subdirectory, validate remote endpoints, enrich supported OAuth metadata, update unreadable-source cache and return the DTO with `pinnedSource` and `installedSource`. Never install or run content. | Deterministic repository and partial preview, invalid/unsupported source → 400. Exercise unavailable fetch and cancellation against TS error mapping. Assert no install rows. |
| `marketplace/catalog` 1817–1837 | TS API `routes/capabilities.ts:184–204`, adapters `integrations/plugin-marketplace.ts:355–375`. Load approved rows and cached registry entries, merge reviewed, curated and remote in that precedence by installed source, apply query/unreadable filters and TS sort. | Duplicate sources, skipped entries and failed registry. Return `{entries,unavailableRegistries,skippedEntries}` with partial local results even when remote sources fail. |
| `marketplace/skillDirectorySearch` 1839–1861 | TS API `integrations/skill-directory.ts`. Trim and validate the query, bounded cancellable JSON lookup, no redirects, five-second timeout, 512,000-byte cap. Normalize valid entries and retain highest installs per case-insensitive repository, up to 12. | Valid duplicates → `{results}`. Invalid RPC query → 400. Timeout, malformed or missing remote response → 503. |
| `credentialProviders/createPairing` 2072–2089 | TS API `routes/credential-providers.ts:168–199`, adapters `credential-providers/credential-provider-store.ts:176–229`. Require availability, recent identity confirmation and owned active allowed connection. Use the shared secret service and TS pairing serializer. Conditionally persist the updated existing connection and record `credential.changed` before returning `{pairing}`. | Synthetic confirmed flow works with subsequent sync and survives restart. Unavailable or absent connection → 404, unconfirmed → 403, disallowed/revoked → 400. No sensitive output in evidence. |
| `updater/check` 2479–2490 | TS API `updater/updater-routes.ts` and `updater-client.ts`. Require admin. Read `/state` and require `mainChannel` and `asyncApply`. POST the fixed official main request to `/plan`. Replace constant `updater_status:2455–2476` with the same client. | Verify `upToDate,currentTag,targetTag,targetCommit,reason`. Status unavailable when disabled. Check disabled/unsupported → 400, unreachable/unreadable → 503, non-admin → 403. |
| `updater/apply` 2492–2500 | Same admin and capability checks. POST the fixed official main request to `/apply?async=1`. Respect TS state/plan/apply deadlines of 5/30/10 seconds and 512 KiB response limit. Never retry an uncertain apply automatically. | Return `{started:true}` on acceptance. Observe completion via status. Disabled, unsupported or sidecar 4xx → 400, outage/5xx → 503. Check exactly one sidecar action and refusal while busy. |
| `meetings/ask` 2563–2587 | TS API `meetings/meeting-routes.ts:9–16,36–49`. Resolve authorized transcript and bot through the actual meetings service, open stored `meeting_sessions.transcript` using the matching codec, pass turns, question, actor and cancellation to the answer provider. | Deterministic answer must depend on the transcript. Return `{answer}`. Missing service → 404, missing answer provider after transcript lookup → 503. Preserve transcript access errors. |

**Proof and dependencies.** Add `bins/api/tests/registry_providers.rs` for served HTTP doubles, exact payloads, timeouts, status and cancellation, and `bins/api/tests/pg_registry_services.rs` for approved catalog rows, pairing and transcript access through A/B. No new tables by default. Reuse the HTTP stack. For plugin parsing prefer a compatible existing reader, otherwise select a bounded manifest/archive reader after dependency review.

**Depends on** H3 for persisted state, H9/H10 for identity, H1 and H5 for meetings and M3 for updater. Read-only integrations can land first.

<a id="m6"></a>

### M6 · Bound API shutdown and deployment handoff

**Cause.** API `main.rs:29–36` awaits only `ctrl_c()` despite the header. Worker `main.rs:65–75` has a separate Unix termination listener. An indefinite stream can keep an unbounded graceful drain open.

**Change.** Install one idempotent shutdown coordinator before serving. On Unix listen for SIGINT and SIGTERM and support the TS deployment signal SIGUSR2 (`apps/api/src/http/drain.ts`, `index.ts:58–79`). Keep portable Ctrl-C elsewhere. Keep listeners alive through drain and allow normal termination to shorten deploy drain. Mark unready, stop accepting, cancel thread/public streams and upgraded connections immediately, and give ordinary requests a bounded 20-second grace. On timeout explicitly close remaining connections and terminate supervised tasks. Drain shared mailer and listener resources, flush telemetry within a bound and release pools. Bound the whole shutdown, including failures. Match the TS two-second log flush allowance.

Never cancel a separate worker's committed runs when replacing the API. Hand back locally owned work on normal termination and let only deploy-mode local work finish within its configured run budget. Commit or roll back in-flight writes with C2 nonce recovery. Advertise the deploy signal only on builds supporting it. Preserve readiness 503 during shutdown. No SQL schema change.

**Proof.** Add `bins/api/tests/shutdown_signals.rs` under Unix configuration. Start an owned API child with a slow ordinary request, an open event stream and a queued PG18 turn. Deliver each signal to that child separately, plus repeated signals and deploy followed by TERM. Verify listener closure, immediate stream end, allowed request completion or bounded timeout, clean exit and replacement resume without duplicate work. Include a portable unit test for coordinator idempotence in `bins/api/src/main.rs`.

**Depends on** H3, H8, M2 drain integration.

## Low finding

<a id="l1"></a>

### L1 · Count behavior once and expose unrun gates

**Cause.** Worker `main.rs:34–45` and `lib.rs:10–21` each declare the same ten modules and suppress dead-code warnings. DB `crates/db/tests/realtime_postgres.rs:22–30` returns successfully without a database. Worker `bins/worker/tests/live_runtime.rs:370–378` does likewise. The review measured 44 repeated names. Recount them on the integrated tree.

**Change.** Import the modules from `rakazo_worker` in the binary, leave their declarations and tests in the library, expose only required composition functions and remove both blanket allowances. Narrow any intentional exception to the item with its reason. Keep executable-specific startup tests. Change optional PG, provider and binary harnesses from early success to explicitly ignored tests with a reason or explicitly selected test targets. A selected gate must fail clearly if fixtures, binaries or URLs are unavailable. Apply the same rule to API PG tests, DB queue/topology/migration tests, memory PG tests and CLI live cases. Keep the separate destructive restore drill isolated. No product, SQL or wire change.

**Proof.** Capture `cargo test -p rakazo-worker --lib -- --list` and `cargo test -p rakazo-worker --bin rakazo-worker -- --list` before and after. Compare sorted test names, preserve the union of unique checks, require no duplicated module suite, and account for renamed or added tests explicitly. Exercise `bins/worker/tests/live_runtime.rs` once with the selected gate missing its fixture (must fail), then with PG18 and the real binaries (must execute). Report ignored and executed counts independently and run the workspace gate with warnings denied.

**Depends on** final worker composition for the definitive count.

## Review corrections and cutover decisions

Both critical findings stand. I found no numbered finding to reject in full. The following qualifications narrow the fixes and test expectations. They include contract details the review left open.

| Finding and boundary | Evidence and consequence |
|---|---|
| H1 · Encryption mode | TS `content-encryption.ts:231–235,581–593` explicitly accommodates unindexed plaintext. The counter in `content-migration.ts:500–503` measures backfill candidates. Gate token assertions by mode. The real defects are missing codec integration, mixed-row search and fixture results. |
| C1/C2 · New work versus steering | TS `thread-target.ts:739–850,1006–1034` reuses runs for answers, steering and stop. Test new work on distinct targets or settled turns. A durable Rust job in the write transaction is an implementation choice. TS wakes afterwards. |
| C2 · First cursor | TS DB `threads/messages.ts:402–433` and `threads/events.ts:1037–1068` return incremented counts minus one. Base SQL starts both counters at zero. Rust `pg_cutover.rs:155` requires `seq >= 1`, which excludes a valid first message. |
| H2 · Partial quote recovery | TS `reply-quotes.ts:13–52` drops invalid passages while preserving comments. Only an empty remaining send is rejected for that reason. |
| H3 · Readiness and serving | API readiness already reports missing PG and worker reads propagate SQL errors. Separate fallback, missing record, readiness and query failure in tests. |
| M3 · Image scope | TS `runtime-state.ts:388–425` scopes computer inspection to managed deployments. Stable plan and manual apply differ as described above. |
| M5 · Procedure-specific availability | TS release freshness can be null, the catalog supports partial results, and disabled updater actions return 400. The configured success-path gap remains. |

**Owner decisions in priority order**

1. **Storage and rollback.** Prefer canonical TS rows with the Rust transactional job queue, an explicit legacy-work reconciliation and a single active writer family. A temporary projection needs a removal checkpoint. Identify deployments requiring uninterrupted Graphile coexistence before choosing a bridge. Neither an orphan mapping nor an unverified reverse migration is acceptable cutover evidence.
2. **Content policy and external effects.** Preserve the deployed TS encryption mode, key versions and plaintext exceptions. Coordinate any format change on both sides. Decide which providers support deduplication and which require reconciliation of uncertain outcomes. Require proof on each supported backend, including computer providers.
3. **Dependencies and schema extensions.** Prefer UUID v4, an IANA timezone source and an async SMTP transport with phase-aware failures. Check licenses, toolchain compatibility, lockfile delta and offline availability. Use existing columns first. Record any added claim generation, effect log, migration cursor, supplemental receipt or quarantine schema and its downgrade behavior before deploying it.

**Final acceptance.** Re-run the [QA execution order](qa-plan.md#prioritized-execution-order) on the pinned integrated candidate. Require the ordinary chat and restart drill, per-batch workspace and Clippy receipts, PG18 and actual TS writer/reader results in both directions, provider-specific evidence and an independently reviewed recovery rehearsal. Report blocked cases by name. Do not infer production readiness from this plan, an emulator or a test count.
