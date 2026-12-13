# Backlog

- 2026-12-13 · repo audit · `ARCHITECTURE.md`, `PROGRESS.md`, `.env.example` and `LICENSE` are missing; the licence is the owner's choice. · open
- 2026-12-13 · H6 planning · a follow-up sent while a turn is running starts a new run; TypeScript steers the running one. · open
- 2026-12-13 · H12 · durable skill teaching lifecycle is the next batch after the running lanes. · open
- 2026-12-13 · C1 review · jobs that have used up their attempts are never pruned from `rakazo_jobs` in PostgreSQL (the pruner only covers in-memory records); callback rechecks will add more. · open
- 2026-12-13 · C2 review · sign-up creates no organization, home space or membership rows; create them with the account and backfill existing ones. Blocks merging C2. · next
- 2026-12-13 · C2 review · the worker gives the model only the run's own prompt: `AgentRunRequest.history` and `.instructions` are never filled (`bins/worker/src/dispatch.rs:608`), although the runtime supports both. Planned in `docs/fix-plan-0.2.11.md` step 02b. · open, confirmed in source
- 2026-12-13 · C1 gate · `bins/cli/tests/live_api.rs` (PostgreSQL lifecycle) uses a seeded bot without a thread row and never finishes on a fresh database; give it a real identity. · with the home-space task
- 2026-12-13 · C1 gate · `pg_sign_up_sign_in_session_lifecycle` creates its own reduced tables without `user.image` and passes only when another test has loaded the base schema. · with the home-space task
- 2026-12-13 · C1 review · no test proves that `safe_http` refuses an untrusted certificate. · decide in C3
- 2026-12-13 · sign-in review · the session store drops the database error class, so the guard probes the database to classify an outage and can answer 500 for a short one; carry the class in the auth store error and remove the probe. · after the registration-policy lane (same file)
- 2026-12-13 · sign-in review · a live stream ends when its session recheck cannot get a database connection, and a failed first replay is only logged; tell a busy pool from a refusal and retry. · open
- 2026-12-13 · sign-in review · the subscribe lookup exists twice (`app.rs`, `PgStore::resolve_subscribe_thread`); keep one that returns `sqlx::Error`. · with the tenant work, which changes it
- 2026-12-13 · public-tasks review · one storage error while renewing a run's lease aborts the turn, and the worker can then store the text "stopped" as the bot's reply and complete the run; check `lease_lost` before handling `Done` in `bins/worker/src/dispatch.rs` (heartbeat about 575, `Done` about 774). · next worker task, confirmed in source
- 2026-12-13 · public-tasks review · `tick_routines_pg` enqueues `run.continue` after the `claim_due` transaction commits; a crash in between loses that routine occurrence. Enqueue inside the transaction. · next worker task
- 2026-12-13 · registration review · test the sign-in transactions once with the real runtime database role; the test container connects as a superuser, so row-level security is never exercised there. · before any deployment
