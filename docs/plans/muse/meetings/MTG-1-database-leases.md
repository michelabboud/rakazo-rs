# MTG-1 · Named leases in the database (shared foundation)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing; the base schema has the table and its sequence |
| Grade | **B** (concurrency; every later meeting, calendar and phone package relies on it) |
| Size | no procedure; 1 shared module; about 420 new lines |
| Files you may create or edit | create `crates/db/src/leases.rs`, `crates/db/tests/pg_leases.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod leases;` |

**L** = `/home/michel/projects/rakazo/packages/db/src/database/leases.ts`.

## Scope

One process at a time may do some work, named by a key, across API servers and workers. This package ports that lease and the assertion that guards a write. It also adds the two forms of transaction lock that TS uses, so that packages MTG-5, 7, 8, 14, 16, 17 and 18 exclude the TS server where both run on one database.

Not in it: the job queue's own claims (`crates/db/src/queue.rs`), run leases (`runs.leaseOwner`), every user of a lease.

## Today in Rust

The table `leases` and the sequence `leases_fence_seq` come with the base schema; nothing in Rust uses them. Job claims in `queue.rs` are a different mechanism and stay as they are.

## Tables

- `leases`: `key` text primary key, `fence` bigint not null, `expiresAt` timestamptz(3) not null: the one time column of this area **with** a zone. Nothing is sealed, no foreign key.
- Sequence `leases_fence_seq` (bigint, starts at 1). In a database with older leases TS has set it above the largest `fence`.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| L1 | Take: one statement. Insert key, `nextval('leases_fence_seq')`, `clock_timestamp()` + ttl; on conflict replace fence and expiry only when the stored `expiresAt <= clock_timestamp()`; `RETURNING fence`. No row returned: the lease is held by someone else. | L:118-135 |
| L2 | Held by another: the caller gets a distinct error (`Held { key }`) at once. It never waits. | L:26-31, 61 |
| L3 | All times come from the database clock (`clock_timestamp()`), never from the process. | L:113, 128, 145 |
| L4 | If taking took longer than a fifth of the ttl, the lease is renewed once before any work starts. Renewal finds no row: `Lost`. Renewal fails with an error: release, then return that error. | L:66-77 |
| L5 | Renewal runs every fifth of the ttl while the work runs: update the expiry where key and fence match and the lease has not expired. No row: lost. | L:18-20, 137-149 |
| L6 | A renewal that fails with an error is retried until the lease would lapse; the holder counts it as lost one renewal interval before the database would. | L:157-161 |
| L7 | Once lost, or once the caller's own cancellation fires, the work's cancellation signal fires and the call returns that reason without waiting for the work. | L:78-101 |
| L8 | Release: delete where key **and** fence match. It runs when the work settles, also after an error; a failed release is logged, not returned. | L:84-94, 151-155 |
| L9 | Work that never settles keeps its lease until it lapses after the ttl; nobody else releases it. | L:43-49 |
| L10 | Assertion inside a caller's transaction: `SELECT 1 … WHERE key, fence match AND "expiresAt" > clock_timestamp() FOR SHARE`. No row: `Lost`. The share lock keeps another process from taking the key until the commit. | L:103-116 |
| L11 | Fences come from one sequence, so a later holder of any key has a higher fence than every earlier one, also after a release. | L:8-13, 151 |
| L12 | Transaction lock, form `pair`: `pg_advisory_xact_lock(hashtext(namespace), hashtext(key))`. Form `joined`: `pg_advisory_xact_lock(hashtextextended('namespace:key', 0))`. The two are different locks: each caller must use the form that TS uses for that name. | `packages/adapters/src/locks/advisory-lock.ts:3-21` |
| L13 | **Renewal hook** (optional): runs after each successful renewal of L5 in the database, never at the take or at the check of L4, never two at a time. `Ok(true)`: the lease goes on. `Ok(false)`: lost at once. `Err`: the renewal counts as failed; renewal **and** hook are tried again as in L6 until the lease would lapse, then it is lost. A hook that hangs ends at the same moment. Only a renewal whose hook said `true` moves the holder's own time limit. | L:22-23, 157-222 |
| L14 | Once the work has settled, no hook starts. One that is already running is waited for (at most until the limit of L13), then the lease is released: the next holder never meets a late hook of the former one. | L:84-94, 157-161, 173-177, 203-208 |

## Access

None. Callers decide who may do the work. The module logs the key, never the work's data.

## Transactions and order

The take, renew and release statements each run on the pool outside the caller's transaction. Only L10 and L12 run on the caller's transaction. A lease never replaces the conditions inside an update: a write after a long step still names the old state in its `WHERE`.

## Build steps

1. Types: `pub struct HeldLease { pub key: String, pub fence: i64, pub lost: LeaseSignal }`, where `LeaseSignal` is a cloneable wrapper over `tokio::sync::watch` with `is_lost()` and `async fn lost(&self)`. `pub enum LeaseError { Held { key: String }, Lost { key: String }, Database(DbError) }`.
2. The call:
   ```rust
   pub type LeaseHookError = Box<dyn std::error::Error + Send + Sync>;
   pub type LeaseHookFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, LeaseHookError>> + Send + 'a>>;
   pub type RenewHook<'a> = Box<dyn Fn() -> LeaseHookFuture<'a> + Send + Sync + 'a>;

   pub struct LeaseOptions<'a> { pub ttl: Duration, pub on_renew: Option<RenewHook<'a>> }
   impl From<Duration> for LeaseOptions<'_> { /* no hook */ }
   impl<'a> LeaseOptions<'a> {
       pub fn new(ttl: Duration) -> Self;
       pub fn on_renew<H>(self, hook: H) -> Self where H: Fn() -> LeaseHookFuture<'a> + Send + Sync + 'a;
   }

   pub async fn with_lease<'a, T, E, F, Fut>(
       pool: &PgPool, key: &str, options: impl Into<LeaseOptions<'a>>, work: F,
   ) -> Result<T, LeaseRunError<E>>
   where F: FnOnce(HeldLease) -> Fut, Fut: Future<Output = Result<T, E>>;

   pub enum LeaseRunError<E> { Lease(LeaseError), Work(E) }
   ```
   A caller without a hook passes the `Duration`. A hook that says no, or fails until the end, gives `Lease(Lost { key })`; its errors are logged with the key only. Inside: take (L1), L4, then `tokio::select!` between the work and the renewal loop (L5, L13). A caller cancels by dropping the future: a guard then starts a detached release for that key and fence.
3. `pub async fn assert_lease_held(tx: &mut PgConnection, key: &str, fence: i64) -> Result<(), LeaseError>`.
4. `pub enum AdvisoryLockForm { Pair, Joined }` and `pub async fn advisory_lock(tx: &mut PgConnection, namespace: &str, key: &str, form: AdvisoryLockForm) -> Result<()>`. SQL only, no change to other callers of advisory locks.
5. Tests. Check: `cargo test --locked -p rakazo-db` and Clippy.

## Acceptance tests

`crates/db/tests/pg_leases.rs`. Where a lapse is needed, set `expiresAt` by SQL to three seconds in the past; do not sleep.

1. Two takers at once: one runs its work, the other gets `Held` and its work never starts. (L1, L2)
2. After the first finishes, the next one starts at once, with a higher fence. (L8, L11)
3. The work returns an error: the row is gone. (L8)
4. A lapsed row is taken over; the former holder's renewal finds nothing, its signal fires, and its release does not delete the new holder's row. (L5, L7, L8)
5. `assert_lease_held`: passes for the holder; fails for an older fence, for a lapsed row and for a missing row. (L10)
6. While a transaction holds the assertion, a taker of the lapsed key waits for the commit. (L10)
7. Work longer than the ttl with renewal: no second taker gets in. Ttl 3 s, work 5 s. (L5)
8. The call's future is dropped in the middle of the work: the row disappears soon after. (L8)
9. Both lock forms: the same name and key in the same form exclude each other; in different forms they do not. (L12)
10. The pool is closed while the work runs: the signal fires before the stored expiry. (L6)
11. Hook, ttl 3 s: it runs about every 600 ms and not at the start. It says `false`: `Lost` at once, the work's signal fires, the stored expiry still lies ahead, and the row is gone once the work has ended. (L8, L13)
12. The hook fails twice, then says `true`: the work ends normally. It fails every time, and it hangs: `Lost` before the last expiry that its holder could rely on, and not at the first failure. (L13)
13. The work ends while a hook is running: the row is there until the hook has ended, then gone; no further hook runs. (L14)

## Traps

- The hook's future can be dropped in the middle (limit reached, caller gone). Its write must be one statement or one transaction.
- The hook uses a connection of the pool. Do not call it while the renewal holds one.
- A hook that fails leaves a row whose expiry was just moved. The holder must still count from the last **complete** renewal, otherwise a hook that always fails keeps the lease for ever.
- `now()` is the transaction's start time. The lease needs `clock_timestamp()`.
- Do not write `DELETE … WHERE key = $1` alone: it would free the next holder's lease.
- The host clock can step back by two seconds; only compare database times with database times.
- `fence` is a bigint. Do not pass it through a JSON number in a job payload.

## Open points

- Another area may need leases too (pages, updates, computers). It should depend on this package and not write a second module.
