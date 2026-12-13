# Batch C start, 2026-12-13

- `main` is at 0.2.48, pushed, clean. The previous session (agy) ran out of quota while planning Batch C; no work was lost.
- Plan: `docs/plans/2026-12-13-h6-durable-public-tasks.md`. C1 and C2 run in parallel, then C3.
- Running: container `rakazo-pg18-test` on `127.0.0.1:55489` (database `rakazo_test`), used for the PostgreSQL gates.

## Lanes in flight (updated 10:59)

Michel's order: Ari codes through hexe (`ari-sol-deep`), the Claude session orchestrates, in parallel where feasible, and stale worktrees are cleaned after merging.

- Briefs, receipts and errors: `/tmp/claude-1000/-home-michel-projects-rakazo-rs/8c04cb0e-653a-4617-9901-ec5a9b99aff1/scratchpad/{C1,C2,G}.{md,receipt.json,err}`. Each receipt names its run and worktree.
- C1 and C2 run in `~/.local/share/hexe/worktrees/hexe-run-{542bd30b,5e756580}` (base b28f531). `5e756580` is the one editing `public_api.rs` (C2).
- G (sign-in on every product route) starts by itself when the 1-minute load is below 25. Details: `docs/security/backlog.local.md` (this machine only).
- The lanes cannot reach PostgreSQL, and loopback tests may fail in their sandbox. The coordinator runs both.

## Next, in order

1. For each finished lane: read the receipt, review the diff against the plan (a fresh Opus 5.5 reviewer, since each touches the security floor), apply it to `main`, run the full offline tests, strict Clippy and the PostgreSQL 18 tests on a fresh `rakazo_test`.
2. Bump `VERSION` (next is 0.2.49), changelog, commit, tag `checkpoint/<VERSION>`, push. One checkpoint per lane.
3. Remove the merged lane's worktree: commit leftovers to its branch, unlock, `git worktree remove` without `--force`. hexe's own cleanup cannot release it because no trusted push source is configured.
4. Dispatch C3 from `main` once C1 and C2 are merged. Then H12 (durable skill teaching).
