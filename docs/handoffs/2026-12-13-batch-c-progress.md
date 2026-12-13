# Batch C progress, 2026-12-13 12:55

Supersedes [2026-12-13-batch-c-start.md](2026-12-13-batch-c-start.md). Owner's instructions there still apply: Ari codes through hexe (`ari-sol-deep`), the Claude session orchestrates, reviews run on Claude Opus 5.5, lanes run in parallel when load and disk allow.

## Merged

- C1 (named queues, successor enqueue, safe outbound HTTP, callback signing): 0.2.49.

## In flight

| Lane | Branch | State |
|---|---|---|
| G, sign-in on every product route | `hexe/run-238352c3` | review fixes in `5b04de5`, merged with 0.2.49; full gate and a review of the fixes running |
| A, registration policy on every sign-up path | see `git worktree list` (base `09d1d65`) | Ari coding |
| C2, durable public tasks | `hexe/run-5e756580` | reviewed at `c00ae94`, two blockers; Ari fixing items in its brief |

## Order from here

1. Merge G, then A, each after review and a full gate.
2. Home space: create organization, home space and memberships with the account, backfill existing ones; repairs the two stale PostgreSQL tests in `BACKLOG.md`. Touches the same file as A.
3. Merge C2 after step 2, because its strict membership checks need those rows. Its own PostgreSQL test must set `user.updatedAt` in its fixture.
4. Security follow-ups: `docs/security/backlog.local.md` on the owner's machine only (git-ignored; this repository is public).
5. Conversation history and bot instructions for the worker (`BACKLOG.md`).
6. C3 callbacks, then H12.

## Gate

Workspace tests, Clippy, then every ignored PostgreSQL test on its own fresh database. The tests apply the base schema themselves, so they cannot share one. Build with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`: a default build took the build folder from 6 to 26 GB.

## Left running

Container `rakazo-pg18-test` on `127.0.0.1:55489` for the PostgreSQL tests. Stop with `docker stop rakazo-pg18-test`.
