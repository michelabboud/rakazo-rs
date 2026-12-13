# Batch C progress, 2026-12-13 13:50

Supersedes [2026-12-13-batch-c-start.md](2026-12-13-batch-c-start.md). Owner's instructions there still apply: Ari codes through hexe (`ari-sol-deep`), the Claude session orchestrates, reviews run on Claude Opus 5.5, lanes run in parallel when load and disk allow.

## Merged

- C1 (named queues, successor enqueue, safe outbound HTTP, callback signing): 0.2.49.
- G (sign-in on every product route, browser origins, outage answers): 0.2.50.

## In flight

| Lane | Branch | State |
|---|---|---|
| A, registration policy on every sign-up path | `hexe/run-eccb03cd` | reviewed at `106c1e8`; Ari on the second round |
| C2, durable public tasks | `hexe/run-5e756580` | fixes reviewed at `dbfca8b`; Ari on the last four items |

## Order from here

1. Merge A after review and a full gate; then an own lane for limits on sign-in attempts.
2. Home space: create organization, home space and memberships with the account, backfill existing ones; repairs the two stale PostgreSQL tests in `BACKLOG.md`. Touches the same file as A.
3. Merge C2 after step 2, because its strict membership checks need those rows. Its own PostgreSQL test must set `user.updatedAt` in its fixture.
4. Security follow-ups: `docs/security/backlog.local.md` on the owner's machine only (git-ignored; this repository is public).
5. Conversation history and bot instructions for the worker (`BACKLOG.md`).
6. C3 callbacks, then H12.

## Gate

Workspace tests, Clippy, then every ignored PostgreSQL test on its own fresh database. The tests apply the base schema themselves, so they cannot share one. Build with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`: a default build took the build folder from 6 to 26 GB.

Lanes may share one build folder only if the gate first runs `cargo clean --workspace` and then checks that all 14 crates were compiled from the lane under test. Cargo cannot tell worktrees apart and otherwise reuses another lane's crates; this spoiled the 0.2.49 run (see the correction in `CHANGELOG.md`).

This machine's clock steps back by up to about two seconds, roughly once a minute. Tests must not depend on smaller margins.

## Left running

Container `rakazo-pg18-test` on `127.0.0.1:55489` for the PostgreSQL tests. Stop with `docker stop rakazo-pg18-test`.
