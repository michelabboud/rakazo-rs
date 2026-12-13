# Batch C progress, 2026-12-13 22:50

Supersedes [2026-12-13-batch-c-start.md](2026-12-13-batch-c-start.md). Owner's instructions there still apply: Ari codes through hexe (`ari-sol-deep`), the Claude session orchestrates, reviews run on Claude Opus 5.5, lanes run in parallel when load and disk allow.

## Merged

- C1 (named queues, successor enqueue, safe outbound HTTP, callback signing): 0.2.49.
- G (sign-in on every product route, browser origins, outage answers): 0.2.50.
- A (sign-up policy on every path, mailbox proof): 0.2.51.
- H (home space created with the account, backfill, active space): 0.2.52.
- C2 (durable public tasks): 0.2.53.
- W (conversation and instructions for the worker): 0.2.54.
- R (limits on sign-in attempts): 0.2.55.
- K (stored rows are read correctly or reported as unreadable): 0.2.56.
- T1 (members see only the conversations that are theirs): 0.2.57.
- T4 (archive, restore, copy and import of bots, groups and templates): 0.2.58.

## In flight

| Lane | Branch | State |
|---|---|---|
| T5, finished runs recorded in the main run table | `hexe/run-a963643a` | tests pass; Ari corrects the review: foreign worker leases, one bad run blocking the sweep, row security of the worker login |
| T2, administrator checks and computers | `hexe/run-2f00020f` | second correction by Ari read, PostgreSQL tests running |
| T6, example area and ticket acceptance tests | hexe worktree from `fa02329` | Ari is coding |
| Work packages for the remaining areas | planners | being written; they go to `docs/plans/muse/` |

## Order from here

1. T5, then T2: read, test on PostgreSQL, review, gate, release each. T2 must not be released before T5: its Stop and Reset refuse while another bot has an active run, and without T5 every finished run counts as active. Security follow-ups are in `docs/security/backlog.local.md` on the owner's machine only (git-ignored; this repository is public).
2. T3: settings areas that still serve sample data answer "not available" in PostgreSQL mode until they are ported.
3. C3 callbacks, then H12.

## Gate

Workspace tests, Clippy, then every ignored PostgreSQL test on its own fresh database. The tests apply the base schema themselves, so they cannot share one. Build with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`: a default build took the build folder from 6 to 26 GB.

Lanes may share one build folder only if the gate first runs `cargo clean --workspace` and then checks that all 14 crates were compiled from the lane under test. Cargo cannot tell worktrees apart and otherwise reuses another lane's crates; this spoiled the 0.2.49 run (see the correction in `CHANGELOG.md`).

This machine's clock steps back by up to about two seconds, roughly once a minute. Tests must not depend on smaller margins.

## Left running

Container `rakazo-pg18-test` on `127.0.0.1:55489` for the PostgreSQL tests. Stop with `docker stop rakazo-pg18-test`.
