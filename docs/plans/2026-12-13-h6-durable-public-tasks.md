# Batch C: durable public tasks and callbacks (finding H6)

**Dev mode: sensitive.** Source: [fix plan, H6](../fix-plan-0.2.11.md#h6). Reference behaviour: the TypeScript repo at `~/projects/rakazo` (read-only).
**Owner of integration:** the coordinator (Claude Opus 5.5). **Implementation:** Ari (`ari-sol-deep`) through hexe, one worktree per lane. **Review:** Claude Opus 5.5, per task, because every slice touches the security floor.
Tasks run back to back. Lanes hand over a working tree plus a written report; the coordinator runs the PostgreSQL gates, commits, tags and pushes.

## Threat sketch

- Worth stealing: a member's task text and output, the callback signing secret, and the server's network position.
- Entry points: `POST /v1/tasks`, `POST /v1/tasks/{id}/messages`, task reads and streams; the worker's outgoing callback request.
- Attackers: anyone holding an API key (a logged-in user), aiming at another member's task or at internal addresses; a callback receiver answering maliciously.
- Floor: no request to a private, loopback, link-local or metadata address, judged on the address actually connected to (DNS rebinding included); no redirects followed; ownership and membership checked on every read and again before each delivery; no secret, output or callback URL query in a log; no silent loss of work.

## Decisions

1. **Task identity stays in `rakazo_runs`.** Add nullable `task_id`, `space_id`, `user_id`, `created_at` columns. A run without `task_id` is its own task. This follows the fix plan's C1 step 3 and avoids a second table of truth while the worker executes only `rakazo_runs`.
2. **A follow-up to a live task is a new run in the same task**, sent through the same durable send as the app. Mid-run steering of a running turn is not part of this batch.
3. **Output is projected from each run's recorded events**, runs in creation order, joined by a blank line.
4. **Re-queueing a key that is being worked on needs its own enqueue mode.** Today it is ignored (correct for `run.continue`), which would end the callback recheck chain.

## Tasks

| Task | Files | Depends on | Evidence |
|---|---|---|---|
| **C1 foundation** | `crates/db/src/{queue,memory_queue}.rs`, new `crates/adapters/src/safe_http.rs`, new `crates/auth/src/task_callback.rs`, module lines in the `lib.rs` files, new `crates/db/tests/pg_named_queues.rs` | none | TS signature vectors; blocked-address table; two-worker named-queue race |
| **C2 durable tasks** | `bins/api/src/{public_api,store_pg}.rs`, new `crates/db/src/public_tasks.rs`, `crates/db/src/routines.rs` (insert columns only), `bins/worker/src/run_store.rs` (schema only), new `bins/api/tests/pg_public_tasks.rs` | none | Create on API A, read and follow up on API B, restart, read again |
| **C3 callbacks** | `bins/api/src/public_api.rs`, new `bins/worker/src/task_callbacks.rs`, `bins/worker/src/{dispatch,main,lib}.rs`, new `bins/worker/tests/pg_task_callbacks.rs` | C1, C2 | One logical notification per state against a local receiver |

### C1 foundation

1. **Named queues.** `claim`/`claim_supported` with no queue selector must also claim jobs that carry a `queue_name`, never two live claims for the same name, in both the PostgreSQL and memory twins. A check inside one `UPDATE` is not enough: two workers can each claim a different job of the same queue at once. Serialize per name (for example a transaction advisory lock plus a recheck). One blocked queue must not starve other due jobs. An expired lease does not block its queue.
2. **Enqueue that survives a live claim.** Keep the current `enqueue` unchanged. Add a second mode: when the keyed row is under a live claim, detach the key from that row (leave its lease alone) and insert a fresh row with the key, atomically. It must also be usable inside a caller's transaction. Prove that a handler can re-queue its own key, then ack, and the new row survives; and that two concurrent callers leave one keyed row.
3. **Safe outbound HTTP** (`safe_http`). Twin of `packages/adapters/src/web/web-ssrf.ts` (`assertSafeWebUrl`, `fetchSafeHttpRequest`) and `packages/adapters/src/network/network-address.ts`, for the callback's needs: HTTPS, allowed ports, no credentials in the URL, resolve once, refuse if **any** answer is not public, connect only to the checked addresses, no redirects, no proxy from the environment, one deadline over everything, a cap on response bytes. Distinguish "refused address" from "lookup failed". Injectable resolver and a test-only connection seam that production code cannot reach by configuration. `bins/api/src/plugin_preview_client.rs` has a smaller guard; read it, do not change it.
4. **Callback crypto** (`task_callback`): root key, secret, signature and delivery header names exactly as `packages/adapters/src/tasks/task-callbacks.ts` and `packages/contracts/src/bot-access/bot-access.ts`. Fixed vectors produced by running the Node crypto calls.

### C2 durable tasks

1. Every bot-targeted send and every routine fire stamps `task_id`, `space_id`, `user_id`, `created_at`. Schema change is additive and idempotent in **both** copies of `CREATE_RUNS_TABLE_SQL` (with `ALTER TABLE … ADD COLUMN IF NOT EXISTS` for existing installs), and must not take heavy locks on every send.
2. Public create goes through the same durable send as the app (`PgStore::send_message` path) with a fresh `api:<random>` nonce, so the message appears in the chat, is sealed when encryption is on, and the deployment model default is kept.
3. A failed dispatch in PostgreSQL mode returns 503 with a retry hint and leaves no task behind. It never falls back to the scripted turn.
4. One scoped read (`crates/db/src/public_tasks.rs`) serves GET, wait, stream and follow-up: newest run decides status; ownership is `user_id` when stamped, otherwise today's bot-owner-or-member rule; membership, deleting and paused state are checked on every read. Absent is 404, paused is 403, storage outage is 503. An outage never marks a task failed. Failed tasks show the TypeScript text `The bot could not finish this task`, not the provider error.
5. Follow-up on a live task creates a run in that task; on a settled task it starts a new task. `created_at`/`updated_at` come from the rows.
6. Memory mode keeps its present behaviour.

### C3 callbacks

1. **Register.** Validate the address before any work starts. In PostgreSQL mode upsert `task_callbacks` and enqueue `task.callback` in one transaction; a changed address or key clears the delivered marks. A callback needs `ENCRYPTION_KEY`; without it, refuse with 503. The one-time secret is the real HMAC from C1. Inheritance on follow-ups as TypeScript `sendToTask`.
2. **Deliver** as TypeScript `deliverTaskCallback`: grant recheck, per-state deduplication with the question fingerprint, stable delivery ID, 64 Ki-character newest output, 15 s deadline, recheck after five minutes, give up after seven days, eight attempts, marks written only after 2xx and only for the same id, address and key.
3. **Prompt** when a run completes, fails (early stream end included), asks, or is cancelled by a superseding send or by a person. Prompting failure must not fail the run; the recheck covers it.
4. Prompts and rechecks use the C1 enqueue mode. Memory mode refuses `callback_url` with 503 rather than accepting what it cannot deliver.

## Gate for each task

`cargo test --workspace --locked`, `cargo clippy --workspace --locked --all-targets -- -D warnings`, then the new PostgreSQL tests and the existing ones for touched files on a fresh PostgreSQL 18 database (coordinator).
