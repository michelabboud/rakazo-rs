# Migration QA plan · Rakazo Rust 0.2.10

**Decision to support** — Can the Rust services take over a TypeScript deployment, preserve work across restarts and return it to TS if needed? **Current answer is no.** Start with the [review findings](code-review-0.2.10.md). This is a procedure for the candidate and its successors, not an execution receipt.

**Dev mode and risk** — Treat cutover as sensitive because the product handles personal content, identity records and provider credentials. Web, mobile, desktop, CLI and provider callbacks cross into the API, database, workers and external services. Preserve user and space boundaries, durable history, one-time operations and operator configuration. Use synthetic tenants, isolated fixtures, temporary test identities and redacted receipts. Never export live records, keys, codes, request headers or message bodies as QA evidence.

**Owners and handoff** — QA owns the matrix and evidence. The API and worker owners provide the exact binaries and regression cases, the data owner provides disposable PostgreSQL 18 databases and snapshots, and release engineering runs the upgrade and recovery drills. Run independent checks as capacity permits and move directly to the next eligible gate. Record commit, test name or workflow ID, backend, fixture version, client, expected and actual effects, elapsed time, exit status and redacted evidence together. Without a runner, execute the same cases manually and record observations. Missing evidence is **blocked**, never a pass.

## 1. Freeze inputs and protect shared disk

**Goal.** Make every comparison reproducible. Use Rust `e08e380b8ad14d581ca3b95770f9573866cb2765` and the read-only TS reference `f02f7ece7a5ea5f44546e211c105ae230e1c9985` for this checkpoint. For a later candidate record both new pins. TS behavior takes precedence over old status tables.

**Method.** Start each command group at the Rust workspace root under Bash. Use a dedicated runner with loopback, private temporary storage and no existing worker. Its heartbeat path is fixed at `/tmp/rakazo-worker-health.json`. Use a fresh worktree-local target owned only by this run. In the examples `TS` points to the reference for reads. Run dependency-backed TS commands in a separately provisioned, disposable copy at the same commit with the frozen pnpm lockfile, generated Prisma client and no live integrations.

```bash
set -euo pipefail
export TS=/home/michel/projects/rakazo
git rev-parse HEAD 'checkpoint/0.2.10^{}'
git -C "$TS" rev-parse HEAD
git status --short
rustc --version
cargo --version
node --version
export CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR="$PWD/target" CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
test ! -L "$CARGO_TARGET_DIR"
df -h . /dev/shm
df -i .
nproc
cat /proc/loadavg
free -m
if test -d "$CARGO_TARGET_DIR"; then du -sh "$CARGO_TARGET_DIR"; fi
```

**Pass.** Both Rust revisions agree, TS matches the intended reference, inputs are accounted for and the pinned Rust 1.98.1 toolchain is available. Check capacity again before each heavy stage. Here, admit below a one-minute load of 25 on 28 cores with at least 10% available memory. Keep at least 3% of the working filesystem free **after** projected growth. Allow for concurrent writers, inodes, release artifacts and database copies. This review's reduced-debug test/Clippy target alone reached 2.8 GiB. Measure the release build separately. Never use RAM-backed storage to bypass the guard.

**ENOSPC.** Stop the failed build, record the command and error, verify no remaining target users, and confirm the actual target resolves to the owned, regenerable `$PWD/target`. Only then run `cargo clean --target-dir "$PWD/target"` inside this worktree. Recheck space and retry the failed command once. If still short, block that gate. Leave shared caches, other worktrees, logs and databases alone.

## 2. Offline regression and build gates

**Goal.** Verify the executable candidate and find failures before provisioning a database. **Method.** Use the cached dependency set or provision it from the lockfile on the build runner. Remove inherited test gates, provider endpoints and real deployment configuration in the isolated test environment. Do not run the worker boot tests alongside another worker in the same temporary filesystem.

```bash
unset DATABASE_URL TEST_DATABASE_URL RAKAZO_STORE RAKAZO_LIVE_BINARIES RAKAZO_BACKUP_DRILL_URL
unset OTEL_EXPORTER_OTLP_ENDPOINT RAKAZO_ANALYTICS_ENDPOINT
cargo build --workspace --locked --offline
cargo test --workspace --locked --offline --no-fail-fast -- --show-output
cargo clippy --workspace --locked --offline --all-targets -- -D warnings
cargo run --locked --offline -p rakazo-devops -- ratchet check
cargo run --locked --offline -p rakazo-devops -- fmt check
```

Collect each exit independently in CI so a failed command stays visible while other independent checks can run. The following selectors localize failures. Use the full candidate gate once and rerun focused tests when new evidence warrants them.

| Layer and goal | Command or file | Required result |
|---|---|---|
| Pure domain and schema behavior | `cargo test --locked -p rakazo-core -p rakazo-contracts` | Legal and rejected run moves, schedule boundaries, read cursor, trigger and event sets, serialization and typed errors agree with TS. |
| Adapters, memory and pages | `cargo test --locked -p rakazo-adapters -p rakazo-memory -p rakazo-page-kit --lib` | Fake success and failure branches, document revisions, model chunks, provider selection and page data structures pass. No claim of a live computer or viewer compiler. |
| Identity and content | `cargo test --locked -p rakazo-auth --features passkey-real` | Real verifier fixture cases as well as pure helpers run. See §§5–6 for storage and cross-runtime evidence. |
| API contract and transport | `cargo test --locked -p rakazo-api --test api_test --test contract_shapes --test registry_completeness --test rpc_registry_fill --test realtime_fanout_seam --test perf_budgets` | All selected cases execute. Check method/status, payload types, stream frame and state changes per §3. |
| Worker, supervisor, updater and operations | `bins/worker/src/{dispatch,drain,routines,cleanup,telemetry}.rs`, `bins/supervisor/src/backend.rs`, `bins/updater/src/{engine,http,build_plan}.rs`, `bins/devops/src/lib.rs` | State transitions, recovery decisions, negative lifecycle cases and ratchet checks pass. Require separate binary evidence in §7. |
| Diagnostics | `cargo test --workspace --locked -- --list`, `rg -n -U -e 'todo\s*!' -e 'unimplemented\s*!' -e 'unreachable\s*!' -g '*.rs' crates bins` | Reconcile all listings and explain new macros. At this tag two guarded `unreachable!` arms exist. No `todo!` or `unimplemented!` was found. |

**Pass.** All required commands exit zero, no warnings, failing tests, unexplained skips, new ignored cases or baseline drift. Use the checked-in format ratchet and report any raw `cargo fmt --all -- --check` differences separately. Do not freeze or tighten baselines to turn a failure green. The checkpoint lists 1,285 harness entries, including 44 repeated worker tests. An early return with `skipping` in captured output still counts as passed to libtest. Track it separately. Offline success carries no PG, real-binary or provider credit.

## 3. Contract coverage versus working procedures

**Goal.** Measure the actual TS surface, transport compatibility and business outcomes separately. **Method.** [Wave 7](wave7-contract-gaps.md) is a historical client inventory of 388 calls. Its 487 total misses the seven nested credential-provider procedures. Use `bins/api/tests/registry_completeness.rs` for the 494-path pin (388 client, 106 other). Compare it to the live TS contract tree including nested vault and credential-provider branches. Set `TS_QA` to the prepared TS copy. Run from the Rust root.

```bash
: "${TS_QA:?prepared disposable TypeScript checkout required}"
test "$(git -C "$TS_QA" rev-parse HEAD)" = "$(git -C "$TS" rev-parse HEAD)"
rust_paths=$(sed -nE 's/^ +\("([^"]+)", "(CLIENT|OTHER)"\),$/\1/p' \
  bins/api/tests/registry_completeness.rs | LC_ALL=C sort)
ts_paths=$(cd "$TS_QA" && pnpm exec tsx -e '
  import { appContract } from "./packages/contracts/src/rpc/app-contract.ts"
  function visit(node, path) {
    if (node && node["~orpc"]) return console.log(path.join("/"))
    for (const [k, v] of Object.entries(node)) visit(v, [...path, k])
  }
  visit(appContract, [])
' | LC_ALL=C sort)
test "$(wc -l <<<"$rust_paths")" -eq 494
diff -u <(printf '%s\n' "$ts_paths") <(printf '%s\n' "$rust_paths")
cargo test --locked -p rakazo-api --test registry_completeness --test contract_shapes
```

**Method for each path.** The registry issues an empty JSON envelope to a database-free router and checks only non-404. For every path, record client class and normal caller, a valid sample from the relevant TS client or contract test, a malformed sample and required fixture state. Replay through the served Rust router and TS on equivalent fresh fixtures. Use `POST /rpc/<path>` with `{"json":<input>}`. Compare HTTP status, headers, TS output-schema acceptance, omitted versus null fields, sorted versus ordered lists, stream termination and durable mutations. Normalize only generated IDs and times while preserving references, relative order and deadlines. Include an unknown path and wrong method. Inspect `bins/api/tests/contract_shapes.rs` and `rpc_registry_fill.rs` for examples. For streams read bounded frames, cancel and reconnect.

**Pass.** No missing, extra or duplicate contract paths. Inventory any intentional Rust aliases apart from the TS set. Success wraps `json`. Errors wrap `json.code`, `message`, `status` and optional `data` with matching HTTP status. Validation uses the generic message, unknown path 404, wrong method 405. The subscription accepts an enveloped cursor and emits `data: {"json":<event>}`. Verify with the actual web and mobile decoders. A 400, 401, 403 or 503 establishes neither a valid success response nor a completed side effect.

**Deliberate 503 cases.** Drive these paths under `bins/api/src/rpc_registry_fill.rs` with the prerequisites below. Each should reach a typed `SERVICE_UNAVAILABLE`, HTTP 503 and `Retry-After: 5` with no fictitious result. A prerequisite rejection is a separate case. Mark the feature blocked until the configured case matches TS. Preserve the unconfigured case when wiring it.

| RPC path | Valid case to exercise | Eventual pass with dependency |
|---|---|---|
| `releaseFreshness` | Admin fixture, empty input | Actual release comparison |
| `capabilities/pluginPreview` | Valid source in a test repository | Parsed preview with no install |
| `marketplace/catalog` | Valid catalog filters | Curated and remote results merge once |
| `marketplace/skillDirectorySearch` | Query of 2–100 characters | Matching directory results |
| `credentialProviders/createPairing` | Available test connection and normal confirmation flow | One valid pairing transition |
| `updater/check` | Admin, isolated sidecar | Plan matches sidecar |
| `updater/apply` | Admin, simulated deployment and fake runner | One tracked operation and truthful status |
| `meetings/ask` | Existing transcript and nonempty question | Transcript-based response, missing transcript tested separately |

## 4. Prove persistence on PostgreSQL 18

**Goal.** Distinguish the exported schema, partial fixtures and actual deployment wiring. **Method.** Have the test runner supply disposable PG18 databases with no other writers. Do not point these suites at the reference database, a shared development schema or production. Use separate fresh databases for full schema, partial auth, partial bots, memory, queue and restore. The PG CLI must reference the same full-schema test database as its API and worker. The variables below are runner inputs, not new application settings. Provide local test-only URLs without passwords on the command line. Use the runner's normal private credential provisioning.

```bash
: "${QA_FULL_DB:?}" "${QA_AUTH_DB:?}" "${QA_BOTS_DB:?}" "${QA_MEMORY_DB:?}" "${QA_QUEUE_DB:?}"
unset DATABASE_URL RAKAZO_BACKUP_DRILL_URL RAKAZO_LIVE_BINARIES
qa_pg18() {
  local db="$1"
  test -n "$db"
  test "$(psql -XAtq -v ON_ERROR_STOP=1 --dbname="$db" \
    -c "SELECT current_setting('server_version_num')::int / 10000")" = 18
}
qa_pg_test() {
  local db="$1"
  shift
  qa_pg18 "$db"
  TEST_DATABASE_URL="$db" cargo test --locked --offline "$@" -- --test-threads=1 --show-output
}
qa_pg_test "$QA_FULL_DB" -p rakazo-db --test migrate_postgres
qa_pg_test "$QA_FULL_DB" -p rakazo-api --test pg_cutover --test pg_spaces_bots \
  --test pg_bots2_auth --test pg_set_computer --test pg_social_scim \
  --test pg_session_verification_ts
qa_pg_test "$QA_AUTH_DB" -p rakazo-api --lib pg_sign_up_sign_in_session_lifecycle
qa_pg_test "$QA_AUTH_DB" -p rakazo-api --lib pg_oauth_tokens_seal_at_rest_and_proofs_roundtrip
qa_pg_test "$QA_BOTS_DB" -p rakazo-api --lib pg_bots_threads_roundtrip
qa_pg_test "$QA_MEMORY_DB" -p rakazo-memory --test postgres_memory
qa_pg_test "$QA_QUEUE_DB" -p rakazo-db --test queue_pg_postgres \
  --test topology_postgres --test realtime_postgres
qa_pg_test "$QA_QUEUE_DB" -p rakazo-worker --test live_runtime \
  pg_run_store_lifecycle_persists_across_store_instances
```

**Pass.** Require all 15 selected test bodies (1 + 6 + 3 + 1 + 3 + 1), zero failure, zero early-return messages and a nonzero selected count in each invocation. Check the following evidence before recording a pass.

| Evidence | Required observations |
|---|---|
| `crates/db/tests/migrate_postgres.rs` | In its temporary schema `0001_base` applies once, records a single migration, creates 182 model tables, then does nothing on reapply. Compare columns, nullability, constraints and indexes with a TS-migrated copy separately. The Rust baseline is for a fresh schema. Never run it blindly over a populated TS database. |
| Six `bins/api/tests/pg_*.rs` targets | A session reaches bots, chat and subscription. Check actual database rows, not only HTTP success. Verify space membership and bot order and removal, bot archive/import/template/email state, both computer mode changes, identity persistence, fake social callback and directory sync. The social test composes a store plus fake provider. Also verify the served binary independently. |
| `bins/api/src/{auth_store_pg,store_pg}.rs` and `crates/memory/tests/postgres_memory.rs` | Partial DDL suites prove store methods. Check session renewal, account proofs and token storage, bot/thread history and memory lock/revision behavior. These tests create subset tables. They cannot certify the complete export. |
| `crates/db/tests/{queue_pg_postgres,topology_postgres,realtime_postgres}.rs` and `bins/worker/tests/live_runtime.rs` | Claim, acknowledgment, expired-lease reclaim, queued work across restart, one notify envelope and persisted run events from a new store instance. A listener receiving a notification does not prove a second API instance can replay it. |

**Deployment drill.** On a separate disposable full-schema database run the built API with `RAKAZO_STORE=postgres`, `DATABASE_URL`, loopback `API_HOST` and an allocated `API_PORT`. Point the worker's `DATABASE_URL` at the same database. Require PostgreSQL queue **and** run-store selection, a successful readiness probe and no fallback warning. Use the cases in §7 and the matrix. Repeat the read through a second API and after restart. With the database temporarily unavailable on this fixture, durable work must remain pending, readiness must indicate the outage and recovery must deliver the same work exactly once.

**Check each store independently.** Trace the served router in `bins/api/src/app.rs:146-172,429-500`. The PostgreSQL selection for auth, bots and core threads coexists with an in-memory event source, a separate thread-action store, a new registry fill store and routers with their own state. Use the following probes in addition to the database tests.

| State to reconcile | Write through API A | Verify on B and after restarting A |
|---|---|---|
| Thread actions and events | Send, react, pin and record the last sequence | Read the same pin and reaction and resume at that sequence. No gaps or fixture-only IDs. |
| Registry fill and secondary RPCs | Change a preference, append to a taught recording and edit a page, memory document and board ticket | Read through both the writer's endpoint family and its related list or detail endpoint. Compare each revision to persistent storage. |
| Work crossing processes | Create a public task with callback, one routine and a skill test run | Observe each worker claim, result and API history. Check callback receipt separately. |
| Identity and membership | Issue a test key, invitation and mobile handoff through their normal clients | Complete the matching §6 operation on B. Repeat with fresh fixtures across a restart. |

For every other stateful matrix row apply the same sequence. Record the actual backing store, persisted ID and observed outcome. A process-local value passes only where TS also promises a transient value. Missing writes or an operation that works exclusively on A block that workflow.

## 5. Crypto and format interoperability

**Goal.** Separate independent Node vectors, Rust self-round-trips and an actual TS reader. **Method.** Use the public synthetic fixture material in `crates/auth/tests/content_crypto_vector.rs` only. Run both directions. The following reverse check is self-contained and does not depend on the historical temporary Node script.

```bash
cargo test --locked -p rakazo-auth --features passkey-real --lib
cargo test --locked -p rakazo-auth --test content_crypto_vector
set -o pipefail
RAKAZO_VECTOR_EMIT=1 cargo test --workspace --locked --offline \
  --test content_crypto_vector emit_rust_ciphertext_for_node -- --exact --nocapture |
node -e '
const crypto = require("node:crypto")
const out = require("node:fs").readFileSync(0, "utf8")
const m = out.match(/^RUST_CIPHERTEXT=rkz1:key-1:([\w-]+)$/m)
if (!m) throw Error("fixture missing")
const b = Buffer.from(m[1], "base64url")
const key = Buffer.from(Array.from({length:32}, (_, i) => i))
const d = crypto.createDecipheriv("aes-256-gcm", key, b.subarray(0,12))
d.setAAD(Buffer.from("rakazo/content/v1\0Message\0content\0row-1\0thread-1\0space-1"))
d.setAuthTag(b.subarray(-16))
const text = Buffer.concat([d.update(b.subarray(12,-16)), d.final()]).toString()
if (text !== "rust to node round-trip ✓") throw Error("wrong plaintext")
console.log("Node opened Rust fixture")
'
```

**Pass.** Require `Node opened Rust fixture` and all six integration cases. The Rust emitter alone reopens its own value. Require independent Node-to-Rust ASCII, empty and Unicode known vectors, plus rejection of mismatched fixture metadata. Compare the signed-cookie spelling, connector actor derivation and blind index with TS fixtures. Exercise normalization, combining marks, case, Han pairs and non-BMP prefix lengths. Use `crates/auth/src/{signed_cookie,content_crypto,oauth_tokens,passkey,api_keys,otp,sessions}.rs`, TS `packages/db/src/encryption/{content-crypto,content-encryption}.test.ts` and `packages/auth/src/{api-keys,passkey,index}.test.ts`. Run the corresponding tests in the prepared TS copy.

```bash
(cd "$TS_QA" && pnpm exec vitest run packages/db/src/encryption/content-crypto.test.ts \
  packages/db/src/encryption/content-encryption.test.ts packages/auth/src/api-keys.test.ts \
  packages/auth/src/passkey.test.ts packages/auth/src/index.test.ts)
```

The content fixture says nothing about TS reading a Rust OAuth write, a newly registered passkey or a message saved by the PG repository. Those require §6.

## 6. Cross-runtime cutover and return to TS

**Goal.** Existing customers keep their own data and normal workflows when the serving runtime changes. **Method.** Provision a synthetic TS installation on PG18 from the pinned source with the locked Better Auth 1.7.30 plugins (`packages/auth/package.json`). Use its ordinary app flows to create fixtures. Keep equivalent test origins, relying-party settings, clock and configured test key material across the two runtimes. Use two distinct members, two spaces, an organization and an outstanding invitation. Capture a baseline of non-sensitive IDs, counts, expiry times and expected UI outcomes. Keep credentials inside the test clients. Stop writers, take a verified snapshot and restore separate forward, reverse and control copies. Preserve time-sensitive cases within their lifetimes or remake them immediately before each run.

**Three evidence levels.** First run the fixture tests in §§4–5. Next make the actual TS writer create the rows and have Rust read them without rewriting them first. Then make Rust create or update equivalent rows and let an unmodified TS reader use them. Compare both with TS→TS controls. Record **each direction** separately. `pg_session_verification_ts.rs` simulates TS storage, in places using Rust helpers. It is not a TS process. No Rust seed variables in this drill.

| Data and reference | Operation on disposable copies | Required observation and known limit |
|---|---|---|
| Web passkey, `passkey.publicKey`, `crates/auth/src/passkey.rs`, `bins/api/tests/pg_bots2_auth.rs` | Register synced and device-bound credentials with TS using a virtual authenticator. Sign in normally in Rust after restart. Include standard-base64 raw COSE CBOR, transport lists in comma and JSON forms, a nullable creation date and Rust's JSON record. Check registration and a later use with TS as reader. | Correct account, counter, backup flags and transports without re-registration. Check null date projection. The two `real_verifier_ts_cbor_*_round_trip` cases are fixture evidence. TS reading Rust registration is **unestablished**. Add actual device proof for supported platforms. |
| Mobile handoff, TS `packages/auth/src/mobile-passkey.ts`, Rust `auth_routes.rs` | Complete the browser step on one test instance and the normal mobile exchange on a second. Repeat across a restart and test expiry using the fixture clock. | A current handoff completes once within five minutes. Expired or spent handoffs cannot complete. **Known gap** — Rust mobile codes live in memory even with PG credentials. |
| OAuth, TS `packages/auth/src/token-storage.ts`, Rust `oauth_tokens.rs`, `pg_social_scim.rs` | Use a local identity provider to create accounts with access, refresh and ID token fields, scope and nullable combinations. Exercise TS bare hex and versioned `$ba$` forms, legacy rows and Rust `rkz1:` through normal profile/refresh operations. Run the test-copy migration twice. | Linked account, provider data and scopes remain consistent, second sweep changes nothing and refresh succeeds. Rust writes `rkz1:`. TS's Better Auth reader has **no established reverse compatibility**. Require an actual read after refresh. |
| Sessions, TS `apps/api/src/auth/session-cookie-renewal.postgres.test.ts`, Rust `pg_session_verification_ts.rs` | Use the same test browser through ordinary sign-in, cutover, session inspection, sliding renewal and sign-out. Cover TS raw storage, legacy Rust SHA-256 hex fixture, new Rust raw storage and both supported signature spellings. | Same synthetic member and space, renewal only when due, corresponding persisted expiry, expired and signed-out sessions stay closed across processes. Confirm TS accepts newly renewed Rust sessions. |
| Emailed one-time password and reset, TS `packages/auth/src/index.ts`, Rust `otp.rs` and `pg_session_verification_ts.rs` | Request sign-in mail in TS using an emulator, complete in Rust and reverse. Verify the plain sign-in identifier, deterministic row ID, base64url SHA-256 digest and used-attempt suffix against plugin output. Compare six-digit, ten-minute lifetime and all three attempts with a controlled clock. Exercise an outstanding one-hour reset in each direction. | Consumption is atomic, expiry matches, and reset invalidates existing sessions. Hash the whole prefixed reset identifier. Rust reports exhaustion on the third incorrect entry. The documented TS sequence reports invalid then exhaustion on the next attempt. Capture actual 1.7.30 results and resolve this discrepancy before declaring parity. |
| Identity, export and deletion verifications | Compare default plain IDs, transformed prefixes and deterministic reservations in `auth_store_pg.rs` with TS `packages/auth/src/index.ts:344-359`. Use only disposable accounts for account lifecycle cases. | A reservation has one winner and persisted state matches. Generic row access does not implement the outstanding account deletion and export consumers. Mark these blocked until the complete operation works. |
| API keys and invites, `crates/auth/src/api_keys.rs`, `bins/api/src/public_api.rs`, TS `packages/auth/src/api-keys.ts` | Create a test API key in TS settings, use its normal CLI client after cutover, then issue in Rust and read through TS. Check a legacy hex fixture and a base64url, unpadded SHA-256 fixture. Carry an outstanding email invitation through a restart and redeem through the intended client. | Existing clients work without `RAKAZO_SEED_API_KEY`, limits and lifecycle match, invitations preserve role, expiry and single use. Hash helper parity alone cannot pass. PG-backed key and invitation consumers remain open. |
| Passwords, IDs and schema | Sign in with a TS-created Argon2id PHC password. Compare text IDs, enum strings, JSONB versus text, nullable fields, UTC timestamps and relational counts. Update through Rust and re-read via TS. | No unplanned rewrite, duplicate bootstrap, field loss, timezone shift or orphaned references. |
| Chat and `searchTokens`, TS `packages/db/src/encryption/content-migration.ts`, Rust `store_pg.rs` | Create multilingual chat and quoted messages in TS. Read pages, previews and search in Rust. Send new messages, re-read in TS and compare search result IDs. Use both historical unindexed rows and fully indexed controls. | Exact displayed text, attachments and order. No encoded text in the UI. Compare stored format against the TS writer. The Rust send path currently supplies an empty index and the backfill is missing. |

**Backfill gate.** On the synthetic database measure before, midway and after the proposed backfill. The query is a diagnostic count, not proof of search correctness. Classify legitimate tokenless cases separately. Interrupt after a batch, resume, rerun and verify no duplicate work, changed message content or lost concurrent writes. Until an implementation exists, record a blocked migration and do not fabricate a command.

```sql
SELECT count(*) AS total,
       count(*) FILTER (WHERE "searchTokens" IS NULL
          OR (cardinality("searchTokens") = 0 AND blocks <> '[]'::jsonb)) AS candidates
FROM messages;
```

**Pass and rollback rule.** Require both readers to recover their expected records for a mixed-version deployment. For a one-way cutover, block mixed writers and demonstrate how to restore the pre-cutover snapshot **and** reconcile post-switch writes with measured loss and downtime against agreed limits. Repointing at a database containing unverified Rust-written keys or OAuth records is not a proven rollback. If reconciliation is unavailable, keep the cutover blocked.

## 7. Binary, provider and recovery drills

**Goal.** Verify real process wiring and visible user effects, including failure and recovery. **Method.** Use one isolated test runner with loopback enabled, an empty private temporary filesystem, no Docker daemon or socket and no unrelated worker. Bind short-lived local doubles only to `127.0.0.1` on allocated ports. Keep child handles, impose a deadline and stop and reap every owned process even on failure. Build API, worker and CLI together before the gated tests, since the CLI harness looks for sibling debug executables.

```bash
unset DATABASE_URL TEST_DATABASE_URL RAKAZO_LIVE_BINARIES RAKAZO_BACKUP_DRILL_URL
cargo build --locked --offline --workspace
cargo test --locked -p rakazo-api --test dev_boot_seam
cargo test --locked -p rakazo-worker --test live_runtime -- --skip pg_run_store_lifecycle
cargo test --locked -p rakazo-supervisor --test http_lifecycle --test http_control
cargo test --locked -p rakazo-updater --bin rakazo-updater
cargo test --locked -p rakazo-cli --test live_api cli_login_bots_task_wait_get_against_fake_api
RAKAZO_LIVE_BINARIES=1 cargo test --locked -p rakazo-cli --test live_api \
  real_binaries_memory_api_worker_cli_lifecycle -- --exact --show-output
qa_pg18 "$QA_FULL_DB"
TEST_DATABASE_URL="$QA_FULL_DB" RAKAZO_LIVE_BINARIES=1 \
  cargo test --locked -p rakazo-cli --test live_api \
  real_binaries_pg_api_worker_cli_fake_model_lifecycle -- --exact --show-output
```

**Pass by process.** Check nonzero selected test counts and no gated early returns. Use the exact release executables for the final manual repeat. The test harnesses use debug siblings, in-process routers or runners unless explicitly launching binaries.

| Surface | Action and required evidence |
|---|---|
| API and CLI | Verify `GET /health` 200, `GET /ready` 503 without a DB and 200 with a reachable DB. Repeat on the actual served binary. Drive login, list, task, events, wait and get. The memory case proves the inline path. The PG case must show a Pi worker response from the named local model and durable status. Repeat with a real test account, no seed, ordinary chat and a second API instance. |
| Worker | In `bins/worker/tests/live_runtime.rs` verify streamed text, usage and completion plus a 500 becoming failed. Confirm fresh heartbeat, no stale initial file and the expected PG stores. The boot test kills its child. Separately send SIGTERM during a controlled run with `RUN_DRAIN_ENABLED=true` and again disabled. Require no new claims after stop, completed or recoverable work, clean heartbeat removal and no orphan. Compare SIGINT and SIGTERM on the API too. |
| Supervisor | Check fake lifecycle, file round-trip, terminal, browser and screen lease transitions. Run the built supervisor on isolated loopback with a test-only token and no accessible Docker endpoint. Confirm the fake backend in startup output. The Docker error-path test assumes no daemon at loopback port 2375. Proving a daemon error is different from provisioning a computer. |
| Updater | In `bins/updater/src/http.rs` run `plan_apply_rollback_flip_pins_and_symlink`, failed recreation recovery and scheduled refusal. Boot the actual binary against a disposable deployment directory using `RAKAZO_DEPLOY_DIR`, `RAKAZO_UPDATER_HOST=127.0.0.1`, allocated port, test token and `RAKAZO_AUTO_UPDATE_INTERVAL_HOURS=0`. Verify health, state and refusal of rollback without a previous release. Use fake runners for apply and restore. Check stale computer and mixed baselines separately. |
| Local providers | Use `crates/adapters/src/{pi_runtime,pi_sse,scripted_runtime,fake_sandbox,messaging_rest,mailer,telephony,voice_providers}.rs`, API fake Google/OIDC cases in `auth_routes.rs` and `pg_social_scim.rs`. Inject chunk boundaries, empty or failed streams, one tool call followed by an answer, provider refusal and retry. Compare request count, final result and durable effect. A builder, recording fake, emulator or seeded response earns only local coverage. |
| Observability | Exercise `bins/worker/src/telemetry.rs` and `bins/api/src/{monitoring,rpc_account}.rs`. With endpoints unset expect no outgoing calls. With a loopback collector configured, check allowed attributes, usage/tool/run span counts, analytics consent and destination. Disconnect the collector and verify the product operation still settles. Compare sanitized metadata only. |

**Critical extension to existing smokes.** Use the same test clients as `pg_cutover.rs` and the local fake model from `live_runtime.rs`. Submit `threads.send` with a fresh nonce and a known text, then repeat with the same nonce concurrently. The TS equivalent is `apps/api/src/threads/thread-target.ts`. Require one message, one task with a linked run and one worker-backed reply. Pin on API B, read via A, reconnect from the last cursor and restart. Exercise two API instances with independent process counters, one delayed worker beyond the test lease and a replacement worker. Histories must remain distinct. Require one ordered event stream per run and no stale completion. Reject a warning-only memory substitution or a scripted answer in a Pi run.

**Backup and recovery.** The full test invokes restore with replacement semantics. Use a purpose-built, isolated empty database and disposable data tree solely for this drill, never a cutover snapshot or any shared database. Verify the target identity independently of the environment name. Use matching PG18 client tools. Run these commands in a dedicated shell with the §4 helper.

```bash
: "${QA_RESTORE_DB:?standalone disposable restore target required}"
qa_pg18 "$QA_RESTORE_DB"
pg_dump --version
pg_restore --version
RAKAZO_BACKUP_DRILL_URL="$QA_RESTORE_DB" \
  cargo test --locked -p rakazo-api --test backup_drill_seam -- --test-threads=1 --show-output
```

**Pass.** All three bodies run. Malformed stamps and unverified snapshots are refused. The database row and pre-backup file return, the post-backup file disappears from the disposable tree and the restored app completes a task. Measure actual restore duration and recovered write position. Separately verify offsite retrieval, decryption, point-in-time restore and recovery of queued work per [RUNBOOK](../RUNBOOK.md). Record the actual restore point and downtime against the deployment's agreed recovery targets. The local script test alone cannot pass the offsite gate.

## 8. Workflow acceptance matrix

**Goal.** Requalify all 55 rows in [the workflow catalogue](02-workflows.md) against [the comparison](qa-comparison.md). Its historical evidence counts are seven live implementations tested offline, 44 seams and four untested formal cuts. These are starting points. Later checkpoints fixed framing, added selected PG stores and widened auth coverage. The old snapshot cannot certify the present release.

**Method and pass rule.** For each row run the named test file or module filter, then perform the action on the TS control and Rust candidate with matching fixtures. A short Rust filename is a module under `bins/<binary>/src` or `crates/<crate>/src`. Locate it with `rg --files bins crates` and use `cargo test --locked -p rakazo-api --lib rpc_skills2` as the pattern for a module filter. Use `--test <stem>` for files in `tests/`. Require the last column before marking the workflow complete. Record local, PG, client and external results separately. For stateful rows use a second API, restart and re-read. For each client-facing workflow compare web, mobile and desktop where supported, including reconnect, expired fixtures and the visible error or retry state. Use fresh IDs rather than pre-seeded examples.

### A · User workflows

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| A1 | Onboarding, partial PG | `pg_cutover.rs`, `rpc_account.rs`. Sign up, set a job, reopen and sign in again. | One home space and first Chief, no duplicate bootstrap, first user turn gets a reply. |
| A2 | Account lifecycle, split stores | `rpc_account.rs`, `rpc_orgs.rs`, §6. Change locale, zone and avatar, confirm identity, invite, export and reimport the fixture. Exercise deletion on a separate disposable account. | Settings, membership, usage and export contents match across clients and restart. Missing consumers stay blocked. |
| A3 | Spaces and invitations | `pg_spaces_bots.rs`, `rpc_vault2.rs`. Create two spaces, accept a one-use invite, expire another after seven days and switch between shared and private chats. | Correct state per space and member, intended role persists, invitation lifecycle matches TS. |
| A4 | Chat, split action stores | `rpc_bts.rs`, `rpc_threads2.rs`, §7. Send plain, artifact-only, quoted, dictated and skill turns. Stop, reply, react, pin and reopen. | One continuous thread, complete blocks and quotes, real reply or stop, correct pin and no duplicate retry. |
| A5 | Groups, routing partial | `rpc_vault2.rs`, `scripted_runtime.rs`. Exercise 2 and 10 members, out-of-range sizes, name and everyone mentions, background chatter and handoff. | Exactly the addressed bots respond. Peer messages stay view-only and cards reach terminal state. |
| A6 | Board, job handoff missing | `rpc_mail2.rs`. Toggle the board, assign a task, move through review, blocked and both terminal choices in table and board. | One actual run on assignment, both views agree, history survives restart. |
| A7 | Routines, independent stores | `rpc_rrsm.rs`, `rpc_routines2.rs`, `schedule.rs`, worker `routines.rs`. Run cron across a clock change, watch, webhook, Git, email and Slack fixtures. Test filters, pause, manual retry and stop. | One run per due or matching event, no paused dispatch, persisted schedule and history. |
| A8 | Approvals, policy seam | `crates/core/src/approvals.rs`. Drive Ask, Auto and Never ask, allow once, always, deny, saved rules, spend cap and 30-minute expiry with a fixture clock. | UI stays usable. Decisions apply to exactly the intended actions, persist where promised and match TS on timeout. |
| A9 | Meetings, adapter only | `rpc_meetings2.rs`, §3. Schedule, admit, exercise recording consent and refusal, end, review speaker transcript and ask a question. | One artifact with correct speakers and consent outcome. Recurrence and answers work with configured services. |
| A10 | Voice, emulator | `voice_providers.rs`, `telephony.rs`, `rpc_voice2.rs`. Dictate, speak, call, mute, resume and hang up on a test endpoint. | Ordered audio and transcript, consistent call state and provider cleanup. |
| A11 | Bot and shared memory | `rpc_memory2.rs`, `postgres_memory.rs`. Edit at and above the configured byte limit, download, search and delete. Compare shared and private memory. | Exact Markdown, revision and limit handling across APIs and restart. A PG library test alone cannot pass the RPC. |
| A12 | Pages, compiler gap | `rpc_pages2.rs`, `crates/page-kit/src/lib.rs`. Publish and revise one page, preview, share, comment and export PDF. Test eight versus nine bindings and refresh bounds. | Stable page identity, working viewer and live read-only data with TS limits. Identifier scanning alone is insufficient. |
| A13 | Skills, recording split | `rpc_skills2.rs`, `rpc_registry_fill.rs`. Browse, import instructions, invoke, then teach, append, snapshot, save, test and create a routine. | No imported scripts executed. Recording follows a real lease and one worker run completes from the saved skill. |
| A14 | Computers, real PG switch with partial provider | `pg_set_computer.rs`, `http_control.rs`, `computer_providers.rs`. Switch team/private twice, watch screen and record. | Persisted linkage plus real provider handoff, quota, checkpoint and cleanup with correct user-visible state. |
| A15 | CLI and public tasks | `bins/cli/tests/live_api.rs`, `public_api.rs`. Submit, wait, reconnect, get and follow up across two API instances. Use a local callback receiver. | Stable task ID and output, same chat visible on web, one logical callback and recoverable history. |

### B · Agent execution

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| B1 | Run lifecycle, pure table plus PG store | `run_state.rs`, worker `run_store.rs`. Test all legal and illegal moves, waiting and resume, cancel and lease replacement. | Exact TS transitions and one terminal result. Superseded attempts cannot append or settle. |
| B2 | Trigger inventory | `crates/contracts/src/runs.rs`. Compare each trigger with TS and capture the resulting activity in one run of each type. | All 19 serialize distinctly and reach the correct handler. |
| B3 | Pi tool loop, stream seam | `pi_runtime.rs`, `dispatch.rs`. Feed streamed arguments and require the tool result in a second model call. Include denied and failed tool outcomes. | Exactly one intended execution, correct pause/error, usage by operation and no premature completion. |
| B4 | Steering, policy only | `run_state.rs`, `dispatch.rs`. Interleave a second message with a foreground and a background turn. | TS steering choice, one claim event, no dropped prompt or duplicate run. |
| B5 | Computer actions | `http_lifecycle.rs`, `http_control.rs`, `backend.rs`. Provision, navigate, take control, release, expire and reacquire a screen. | Actions and snapshots reflect the actual instance and lease lifecycle. Test daemon-backed operation separately. |
| B6 | Subagents and groups, scripted | `scripted_runtime.rs`, `agent_runtime.rs`, `events.rs`. Request a child, route a group handoff, fail a child and resume parent. | One real child per intended delegation, correct parent link, cards and terminal propagation. A tool event alone is insufficient. |
| B7 | Context policy | `context.rs`. Run current, retrieval, snapshots and cache-aware strategies against the same long history and resume from a checkpoint. | Expected order, budget and compaction, no duplicate turns or missing recent messages. |
| B8 | Model fallback, classifier seam | `pi_runtime.rs`, worker `runtime.rs`. Make the primary unavailable, throttle it and supply an alternate. Include missing configuration. | Correct classification, allowed fallback sequence, final cause and accounting. No scripted answer unless explicitly selected. |
| B9 | Scripted runtime | `scripted_runtime.rs`. Set `AGENT_RUNTIME=scripted`, repeat an identical scenario and compare normalized event sequences. | Same text, ask, tool, takeover and usage ordering on both runs. No live model activity. |
| B10 | Drain and heartbeat | `drain.rs`, `health.rs`, `live_runtime.rs`. Execute the worker signal scenarios in §7 including mid-turn shutdown. | Fresh heartbeat during operation, no new work during drain, one completed or resumed turn and bounded exit. |

### C · Realtime and messaging

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| C1 | Stream recovery | `thread_subscription.rs`, `threads_stream.rs`, `contract_shapes.rs`. Subscribe from a snapshot, disconnect, publish, resume and simulate 45 seconds of silence. | Replay in ascending order followed by live data. Heartbeats at sequence zero never advance the cursor. Client retry behavior matches the pinned TS client. |
| C2 | Event wire format | `crates/contracts/src/events.rs`. Compare all variants and representative payloads with the TS consumer. | 46 unique event spellings at this pin, matching field casing, optional references and frame decoding. |
| C3 | PG fanout, primitive only | `realtime_postgres.rs`, `realtime_fanout_seam.rs`. Commit on A with subscriber on B, disconnect B's listener and publish from the worker. | Committed events reach the other process and replay exactly once after reconnection. A bare notify receipt is insufficient. |
| C4 | Ingress, builders | `messaging_rest.rs`, `rpc_messaging2.rs`. Exercise every provider descriptor with missing and complete fixture configuration and repeat one synthetic inbound event. | Only intended mounts active, one chat item per inbound ID and correct bot and channel. |
| C5 | Egress, no live sender | `FakeMessagingApi` in `messaging_rest.rs`, worker `dispatch.rs`. Return transient failure then success. Check the same conversation from web and channel. | Correct recipient, durable retry, one visible reply and a genuine provider receipt for live credit. |
| C6 | Read cursor | `rpc_bts.rs`, `store_pg.rs`. Display an older cached page while a later message arrives, mark read, mark unread and reopen. | Advance no further than the displayed and latest sequence, preserve newer unread state and match across devices. |
| C7 | Notifications and mail | `rpc_mail2.rs`, `mailer.rs`. Trigger a lifecycle email and reply notification. Test emulator, configured mail transport, refusal and device deep link. | Exactly one delivery or visible retryable failure. Link opens the right message. SMTP is currently a typed failure. |
| C8 | Inbound mail | `rpc_mail2.rs`, TS `/api/v1/email/inbound`. Replay an inbound fixture with an attachment, a duplicate and a nonmatching routine filter. | Thread, attachment and eligible routine run persist once. No trigger for the filtered case. |
| C9 | Phone calls | `telephony.rs`, `rpc_voice2.rs`. Use emulator test numbers for eligible, ineligible, declined and approved calls. | No real call in offline runs. Matching eligibility, approval, transcript and end state with the provider sandbox. |

### D · Platform and data

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| D1 | Auth, partial PG | Run §§4–6, `auth_routes.rs`, `scim.rs`, `mcp_oauth.rs`. Complete directory create/update/deactivate, social linking and ordinary MCP client grant, expiry and renewal. | Consistent identity, space and lifecycle across workers, browsers and mobile. Protocol helpers alone do not certify served endpoints. |
| D2 | Content and secret stores | §5, `content_crypto.rs`, `health.rs`. Exercise configured encrypted storage, provider outage and recovery. Rehearse forward/reverse Infisical migration in a test project. | Same logical values, truthful readiness, no orphan records. Missing migration tools or degraded-state handling block this deployment variant. |
| D3 | Billing and limits, seeded | `rpc_billing2.rs`. Change plan, apply credit, release a hold and replay one sandbox payment event. Compare local day/week/month boundaries. | One ledger effect per event, correct balance, quota and timezone, preserved on restart. |
| D4 | Durable jobs | `queue_pg_postgres.rs`, `topology_postgres.rs`, `dispatch.rs`. Restart after claim, fail enqueue, send unknown work, expire lease and exercise reconciliation and pruning. | No acknowledged loss or orphan run. Recoverable unsupported jobs and exactly one committed result. Drain or explicitly translate outstanding TS Graphile work before switching queues. |
| D5 | Files and artifacts, memory-heavy | `rpc_artifacts2.rs`, `store_pg.rs`. Upload and retrieve known bytes, attach to a message, move the synthetic space, restart and compare digests. | Same bytes, metadata and associations across local and configured remote storage. Rehearse restore separately. |
| D6 | Search and retrieval | §6, `crates/memory/src/in_memory.rs`, `memory_providers.rs`. Compare Unicode, substring, archive and no-hit results, external provider failure and optional web search. | Correct IDs, ranking and scope after restart and backfill. A disabled provider has a truthful unavailable state. |

### E · Development and verification

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| E1 | Local boot, manual ports | `dev_boot_seam.rs`. Boot on an allocated address and exercise a busy port. Compare TS `scripts/dev.mjs`. | Correct bind and readiness, clear busy-port failure. Automatic port-block search, web and tailnet setup remain TS-side. |
| E2 | Branch database planning | `crates/db/src/branch_db.rs`. Compare long and colliding names, ownership comments, branch-only changes and a prune dry run. | Same deterministic name and candidates as TS. Live template cloning, locks and pruning need a separate disposable operational drill. |
| E3 | Test isolation | §2 plus TS `vitest.config.ts`. Compare test listings, gated early returns and deterministic reruns of failures under the same inputs. | All required suites executed, no leaked environment or cross-test data. Report duplicate worker targets separately. |
| E4 | Integration and browser | §§4–7. In the prepared TS CI environment run `pnpm test:integration` and `pnpm test:e2e` for the control. Repeat journeys with clients configured for the Rust URL and verify destination in traces. | Actual TS client renders the Rust outcomes. TS-only harness success and auto-skipped PG tests earn no Rust end-to-end credit. |
| E5 | Paid evaluations, formal cut | TS `packages/testkit/src/evals` and `pnpm test:evals --help`. With approved funded subject and judge, run the selected versioned suites under a spend cap. | Record suite, rubric, scores, cap and comparison to the TS baseline. Until Rust can run the same harness, report unavailable. |
| E6 | Computer replay | `backend.rs` deterministic replay and TS `pnpm test:computer-replay --help`. Compare recorded action/observation traces on two fresh fake instances, then a provisioned image. | Repeatable replay with no unexplained action or file drift. Live recording requires a configured model and computer. |
| E7 | Latency | `perf_budgets.rs`. On identical hardware, fixtures and network profiles run TS `pnpm perf:web-chat`, `pnpm perf:desktop`, `pnpm perf:mobile-stack` for each reachable backend. | Both in-process handlers below 2 s. Separately require the 200 ms chat-open budget and recorded client baselines. Report sample count and cold/warm p50/p95. |
| E8 | Ratchets and CI | §2, `bins/devops/src/lib.rs`, TS `pnpm checks`. Compare checked-in baselines and report unsupported TS rule families. | No ratchet violation or slack, clean Clippy, TS checks recorded independently. Missing bundle/boundary checks stay visible. |

### F · Release and operations

| ID | Goal and current evidence | Method and reference | Pass criterion |
|---|---|---|---|
| F1 | Image build plans | `bins/updater/src/build_plan.rs`, TS `.github/workflows/publish-server-image.yml`. Compare stable, prerelease, main and fork matrices, then inspect CI artifacts. | Correct repositories and tags, app/updater/computer images on both architectures, matching scan and provenance receipts for the actual candidate. |
| F2 | Deploy and recovery | §7, `bins/updater/src/{engine,http}.rs`. Stage a matching image, stale computer, failed recreation, interruption and rollback. | Correct pin and runtime across all services with working chat after rollback. Scheduled refusal is current behavior, not scheduled deploy proof. |
| F3 | Desktop release, formal cut | TS `.github/workflows/release-desktop.yml`. Validate signed test artifacts, notarization, install, launch and update feed in release CI. | Platform verification and in-app smoke on macOS, Windows and Linux. No Rust desktop release pipeline. |
| F4 | Mobile release, formal cut | TS `.github/workflows/{release-mobile,release-google-play,release-android-apk}.yml`. Use test tracks, devices and a compatible update channel. | Install, sign-in, chat, handoff and update pass on both platforms with store receipts. No Rust mobile packaging pipeline. |
| F5 | Preview deployment, formal cut | TS `.github/workflows/preview-{build,deploy,cleanup}.yml`. Follow one isolated test PR through build, deploy, update and close. | Correct candidate served, expected lifecycle and eviction behavior, no leftover preview. No Rust Fly pipeline. |
| F6 | Backup and restore | §7, `backup_drill_seam.rs`, `scripts/{backup,restore}.sh`. Verify local restore, scheduled backup, independent offsite copy and point-in-time recovery. | Database, files and queued turn agree at the recovery point. Measured recovery meets the target. |
| F7 | Self-host upgrade | `bins/updater/src/{compose,envfile}.rs`, [RUNBOOK](../RUNBOOK.md). Rehearse prior configuration, migration-first startup and rollback on disposable copies. | Unrelated settings and file modes remain intact. Supported storage and network variants pass individually. Kubernetes sandbox and credential proxy remain separate gaps. |

## 9. External prerequisites and release decision

**Goal.** Keep external dependencies, absent implementations and test-environment limitations distinct. **Method.** Record each required device, account, environment and receipt against its row. Use project-owned test tenants and spending limits. No real publication, billing, calls or production changes are part of this plan's local verification.

| Cannot establish offline | Required independent evidence |
|---|---|
| Actual social login, synced or platform passkeys, directory provisioning and push | Registered Google, Apple or OIDC app and callback domains, test directory, supported browser/device pair, notification credentials and device receipts. Local fake sign-in proves protocol behavior only. |
| Paid model quality, live tool sessions, meeting admission, transcription, speech and phone delivery | Funded subject and judge for E5, versioned evaluation reports within the approved cap, consented meeting accounts, media devices and provider sandbox numbers. E6 live recording also requires a model account. |
| Channel callbacks, email, external memory/search, repository import, credit settlement and external secret storage | Test workspaces and webhooks, mail domain or sandbox relay, test provider projects, repository fixtures, Stripe sandbox and Infisical workspace. Check provider-side receipts. Local emulators can still cover state machines. |
| Actual computer provisioning and recovery infrastructure | Isolated Docker or other backend, required provider tenancy, private deployment runner, offsite storage and recovery keys. The 15 unavailable factory branches and Docker client stub in `computer_providers.rs` need implementation before accounts can help. |
| Distribution and hosted previews | For F1–F2 require release CI and a staging host. F3 needs Developer ID, notarization, Windows signing and distribution accounts. F4 needs EAS and Apple/Google store access. F5 needs Fly and GitHub Actions environments. E5 and F3–F5 remain explicit TS-owned cuts. |

**Release gate.** Recheck §1 capacity on the release runner, then build the frozen candidate. Use the same dependency lock and deployment feature set. Preserve release binary checksums with the test receipts.

```bash
cargo build --workspace --release --locked --offline
sha256sum target/release/rakazo-{api,worker,supervisor,updater,cli,devops}
git diff --exit-code HEAD -- Cargo.toml Cargo.lock crates bins
```

**Pass.** Require zero unexplained failures, skips or contract differences in the supported scope. No open critical or high finding, false success, disappearing acknowledged write or unverified rollback on the deployment path. Require independent security sign-off for the sensitive deployment. Record the disposition of each medium and low finding. Match the exact release binaries to a successful stage, restart, failure-recovery and rollback rehearsal. Validate traffic, error rate, queue age, duplicate work, client latency, recovery time and write loss against the measured TS control and the release's stated service objectives. If a required objective has no target, record it as unresolved. A known 503 can pass the unavailable-state test while still blocking feature parity. Track every unsupported feature and TS-owned workflow explicitly with its deployment owner. Do not claim full migration parity on the basis of exclusions.

**Cutover monitor.** Start on a disposable canary copy with the same role, schema and configuration topology. Reconcile counts and pending jobs before enabling a single writer. Repeat sign-in, ordinary chat, a CLI task, a routine, subscription catch-up and artifact download. Pause promotion on any lost receipt, duplicate effect, unexpected fallback or failed reader. Preserve the failed state, switch only to a verified recovery copy, reconcile changes and rerun the same cases. Publish one decision record linking each gate to its run and unresolved differences.

## Prioritized execution order

1. **P0 · QA** — Freeze both inputs, check capacity and run §§1–3. Resolve the loopback test failures on a runner with listener support. Separate registry reachability from successful effects.
2. **P0 · Data and runtime owners** — Run §4 and the §7 ordinary chat, duplicate ID, attachment, nonce, lease and worker-fallback cases. Verify an actual worker reply and restart-safe history before relying on client smokes.
3. **P0 · Data owner** — Run §§5–6 on actual TS-written rows. Prove reverse reads or a reconciled one-way recovery. Rehearse §7 restore before accepting any cutover.
4. **P1 · API, worker and client QA** — Complete A–D, E1–E4 and E6–E8 with local doubles, PG and real client journeys. Recheck each memory-only store and each typed 503 with its configured dependency.
5. **P1 · Integration owners** — Qualify the supported external services and devices in §9, including paid E5 only on a funded runner. Record formal cuts and TS-side release evidence independently.
6. **P0 before promotion · Release engineering** — Run F1–F7 for the supported deployment, verify the release checksums, staged upgrade, rollback and canary results, then issue the §9 decision. Any failed mandatory gate keeps the candidate out of production.
