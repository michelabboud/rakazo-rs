# MSG-4 · The outgoing message queue: files, invitations, late answers, delivery status, sweep

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area only. Its output is what MSG-5 and MSG-6 plug into |
| Grade | **B** |
| Size | no procedure; extends the working job `messaging.send`; about 900 new lines |
| Files you may create or edit | `bins/worker/src/messaging_delivery.rs`, `bins/worker/src/messaging_delivery/{port.rs,invite.rs,tests.rs}`, `crates/db/src/messaging_outbound.rs` (only the additions named here), `crates/db/src/messaging_delivery_status.rs`, `bins/worker/tests/pg_messaging_outbound_queue.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod messaging_delivery_status;` · worker `main.rs`: pass the artifact store to `MessagingDelivery::new`, and call `sweep_stalled` from the existing reconciler tick |

**Q** = `packages/adapters/src/messaging/messaging-outbound-queue.ts`, **Z** = `packages/adapters/src/messaging/messaging-delivery-status.ts`.

## Scope
Everything between "a row exists in `messaging_outbound`" and "a platform was called": which row goes next, who may send it, what each result does to the row, plus applying delivery reports and the two clean-ups.
Not in it: platform requests and credentials (MSG-5, MSG-6), writing reply rows (MSG-7), reading delivery reports out of a webhook (MSG-8, MSG-9).

## Today in Rust
Works and is tested, do not rewrite: `MessagingOutboundRepository::{record_in, claim_head, finish_sent, finish_failed, release_retry, release_held, fail_waiting, count_outbound, enqueue_backup, load_identity, space_paused, account_deactivated, source_thread_user}`, the pure functions `normalize_delivery_status`, `merge_delivery_status`, `outbox_status_for_delivery`, and `MessagingDelivery::send_job`'s loop.
Missing: file rows and connection invitations (settled as failed today), opening a direct thread and remembering it, the "paused" result, late results, retrying the settlement, the file notice, applying status reports, sweep, prune.

## Tables
`messaging_outbound`: `id`, `idempotencyKey` unique, `kind` (dm, group, intro, team), `identityId`, `threadId`, `body`, `status` (pending, retry, sent, failed), `provider`, `providerHandle`, `claimedAt`, `deliveryStatus`, `deliveryTransport`, `deliveryErrorCode`, `deliveredAt`, `sourceMessageId`, `createdAt`, `updatedAt`. A row being sent is `sent` with `providerHandle` null and `claimedAt` set.
`messaging_delivery_receipts`: `provider` + `handle` unique, `status`, `transport`, `errorCode`, `occurredAt`, `updatedAt`.
`messaging_identities.dmThreadId`, `.outboundSinceInbound`; `artifacts` (`name`, `mimeType`, `storageKey`, `userId`, `spaceId`); `agent_connections`.

## What the database does itself
- `messaging_outbound` has no foreign keys: rows may outlive their identity or thread, and Q2 to Q8 must cope with a missing one. `updatedAt` has no default here: every insert and update sets it from the database clock.
- The stored time has milliseconds. Compare `updatedAt` as the claim's identity with the value the database returned (`RETURNING`), never with a time made in Rust.
- Row security gives `messaging_delivery_receipts` only a system policy: open a system context (`crates/db/src/row_security.rs`) with a reason, else the rows are simply not visible.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| Q1 | Times: one send 60 s; a claim is stale after 120 s; the sender stops waiting 10 s before that; the backup job is due 150 s after recording; a held row is checked again after 15 min. | Q:30-72 |
| Q2 | A direct row fails for good when: no identity; its person is deactivated; the platform only answers (`replyOnly`) and the key starts with `connect:`, `command:connected:` or `invite:`; the platform has a reply window and the last incoming message is missing or not younger than the window; `can_send_direct` says no. Checked again at every attempt, in this order. | Q:659-688,947-953 |
| Q3 | Sendblue only: with 140 or more messages since the person last wrote, the row is held. | Q:689-695 |
| Q4 | No `dmThreadId` on the identity: ask the platform to open one and store it before sending. | Q:861-876 |
| Q5 | Key `msg:<message>:file:<artifact>`: the file must exist in the identity's space, else the row fails. Read it through the artifact store with the file owner's id, and send it with the row's `body`. | Q:709-726,957-960 |
| Q6 | A file row that fails for good records one more row: key `<key>:notice`, same kind, lane, source message and `createdAt`, text `Could not send "<file name>".`, with its own backup job, in the settlement's transaction. Only when the file was found. | Q:576-601 |
| Q7 | Key `connect:<requester>:<target>`: the send happens while the connection row is locked `FOR UPDATE`. Before it: both bots still allow the contact (lock order: bots by id, then connection), state is pending, requester's person not deactivated, the outbound row still exists; otherwise failed. | Q:789-835 |
| Q8 | An invitation is tried at most once: any error after the call started fails it. A paused platform holds it. A database error before the call leaves it to its job. The whole step is limited to 20 s. It is sent without an idempotency key. | Q:836-855 |
| Q9 | A group or intro row whose source message belongs to a deactivated person fails. | Q:753-766 |
| Q10 | The platform's error carries `permanent`, `paused`, `retry_after`. Paused → held, for every kind. Permanent → failed, next row. Otherwise back to the job, at `retry_after` when given. The job's last attempt fails the row. | Q:387-412,606-638,747-748 |
| Q11 | A database error while preparing a send is not a send failure: the attempt ends with an error, the row is never marked failed for it. | Q:743-746 |
| Q12 | A call still running at the deadline: the row stays claimed, its own job moves to 5 s after the claim is stale, and the call keeps running. If it then succeeds, its handle is written against its own claim, and the lane goes on. | Q:374-386,442-450,908-935 |
| Q13 | Writing the result of a finished send is retried with growing pauses until 60 s after the claim is stale, so a short database outage does not cause a second send. | Q:417-440 |
| Q14 | A successful direct send adds one to `outboundSinceInbound`; failing to count is logged and never fails the send. | Q:779-787 |
| Q15 | `apply_status(provider, handle, status, transport, error_code)`: unknown status words, empty provider or handle → ignored. Under lock L: every outbound row with that provider and handle gets the merged state; the row's `status` follows it (failed → failed, else sent); transport is written only if the incoming state was accepted, the error code only for an accepted failure; `deliveredAt` is set once. | Z:93-125 |
| Q16 | No such row: merge into the receipt for that pair, or create it. `occurredAt` moves to now only when the state becomes delivered or read for the first time. Two first reports at once: unique conflict → run once more. | Z:126-168 |
| Q17 | Sweep, every reconciler tick: rows waiting, or claimed with `claimedAt` set, whose `updatedAt` is older than 5 minutes; 100 per tick, by `updatedAt`, `id`; a full page continues at the next tick, else from the start. Each gets a job due now, unless it already has one that is not locked by a dead worker for more than 5 minutes. | Q:306-355 |
| Q18 | Receipts not updated for 24 hours are deleted in the same tick; a failure is logged. | Q:348-352, Z:235-244 |
| Q19 | Two waiting senders for one lane: sends of different lanes do not wait for each other. | Q:231-244 |

## Access
Runs as the system across spaces. Q5 restricts the file to the identity's space; keep that condition in the SQL.

## Transactions and order
Lane lock: identity or channel row `FOR UPDATE`, then the advisory lock (exists as `lock_lane`). L = `pg_advisory_xact_lock(hashtextextended('messaging_delivery:<provider>:<handle>', 0))` (exists as `lock_delivery_handle`).
**Q7 is the one place of this plan where a network call runs inside a transaction.** Revoking a connection must either win before the call or wait until after it. Keep the 20 s limit on the whole transaction and the 60 s send limit inside it. See Open points.

## Build steps
1. `port.rs`: trait `ChatSender` with `send(request) -> Result<Sent { handle, transport }, SendError { permanent, paused, retry_after, message }>`, `open_direct_thread(provider, address)`, `capabilities(provider)`, `can_send_direct`. `request` = thread id, body, idempotency key, optional file. Implement it for the present `EnvProviderCredentials` + `MessagingTransport` pair so the working platforms keep working.
2. Move `send_row` to the trait; add Q4 to Q8 and the paused result.
3. Late results: run the call in its own task holding the claim time; race it against the deadline; on late success call `finish_sent`, then drain the lane once.
4. `finish_failed` gets an optional notice (Q6).
5. `messaging_delivery_status.rs`: Q15, Q16, Q18. 6. `stalled(before, cursor)` and the sweep.
7. For the API process: `wake_lane(tx, lane)`, which moves the job of the lane's first waiting row to now, so a recorded message does not wait 150 s. TS sends from the API process itself; here the worker sends.

## Acceptance tests
`bins/worker/tests/pg_messaging_outbound_queue.rs`, with a recording fake `ChatSender`:
1. Each refusal of Q2 alone, checked at the second attempt too (state changes between the attempts).
2. 139, 140 messages since the last answer; an answer resets. (Q3, Q14)
3. Missing thread: opened once, stored, used by the next row and after a restart. (Q4)
4. File sent with name and type; file of another space: failed, no read; file deleted: failed, no notice; platform refuses the file: one notice before the rows behind it. (Q5, Q6)
5. Invitation: sent; revoked before, revoked during the call (revoke waits and then finds it sent); error after start: never tried again; paused: held and later sent. (Q7, Q8)
6. Paused platform holds a group row, and it goes out after resuming. (Q10)
7. Answer 5 s after the deadline: one send in total, handle stored, next row goes out. (Q12; use a paused test clock)
8. Database unavailable at settlement for a few tries: one send, row settled. (Q11, Q13)
9. Status before the handle is known, after it, out of order (read, then delivered, then failed), duplicate, unknown word, other provider with the same handle. (Q15, Q16)
10. Two first status reports at once: one receipt with the higher state. (Q16)
11. Sweep: 150 rows need two ticks; a row with a live job is left alone; a claim without `claimedAt` is never sent again; two workers sweep at once and each row goes out once. (Q17)
12. Receipts of 23 and 25 hours. (Q18) 13. Two lanes, one blocked: the other is sent. (Q19)

## Traps
- `updatedAt` is the claim's identity. Any other write to the row while it is claimed breaks the settlement.
- Column precision is milliseconds: compare the value the database returned, as `claim_head` does.
- Moving a job by key keeps its attempt count unless it is cancelled first; see `requeue` in `messaging_delivery.rs`.

## Open points
- Q7 breaks the common rule "no network call inside a transaction". The alternative, a `sending` state on `agent_connections`, changes what TS writes while both run on one database. Decision: keep TS's way; the reviewer should confirm it.
