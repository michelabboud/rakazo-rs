# Batch C progress, 2026-12-13 18:50

Supersedes [2026-12-13-batch-c-start.md](2026-12-13-batch-c-start.md). Owner's instructions there still apply: Ari codes through hexe (`ari-sol-deep`), the Claude session orchestrates, reviews run on Claude Opus 5.5, lanes run in parallel when load and disk allow.

## Merged

- C1 (named queues, successor enqueue, safe outbound HTTP, callback signing): 0.2.49.
- G (sign-in on every product route, browser origins, outage answers): 0.2.50.
- A (sign-up policy on every path, mailbox proof): 0.2.51.
- H (home space created with the account, backfill, active space): 0.2.52.

## In flight

| Lane | Branch | State |
|---|---|---|
| C2, durable public tasks | `hexe/run-5e756580` | home space merged in, in test; release next |
| W, conversation and instructions for the worker | `hexe/run-a750c8a1`, on top of C2 | reviewed, ready at `936942b`; merges after C2 |
| R, limits on sign-in attempts | `hexe/run-f35ccb21` | reviewed, fix round running |

## Order from here

1. Merge C2, then W, then R, each with its own gate.
2. Timestamps and decode errors in `crates/db` (see `BACKLOG.md`).
3. Data separation and administrator checks; security follow-ups are in `docs/security/backlog.local.md` on the owner's machine only (git-ignored; this repository is public).
4. C3 callbacks, then H12.

## Gate

Workspace tests, Clippy, then every ignored PostgreSQL test on its own fresh database. The tests apply the base schema themselves, so they cannot share one. Build with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`: a default build took the build folder from 6 to 26 GB.

Lanes may share one build folder only if the gate first runs `cargo clean --workspace` and then checks that all 14 crates were compiled from the lane under test. Cargo cannot tell worktrees apart and otherwise reuses another lane's crates; this spoiled the 0.2.49 run (see the correction in `CHANGELOG.md`).

This machine's clock steps back by up to about two seconds, roughly once a minute. Tests must not depend on smaller margins.

## Left running

Container `rakazo-pg18-test` on `127.0.0.1:55489` for the PostgreSQL tests. Stop with `docker stop rakazo-pg18-test`.
