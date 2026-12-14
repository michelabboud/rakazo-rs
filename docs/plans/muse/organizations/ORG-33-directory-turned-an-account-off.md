# ORG-33 · The company directory turned an account off or on

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | T5 (`run_settlement/cancellation.rs`), ORG-1 (`system_tx`, `security_events`), ORG-34 (`run_teardown`). Run it **early**: until then Rust ends only the sessions |
| Grade | **C** (ends a person's access). Before the run Ari or Opus writes `bins/api/tests/pg_account_status.rs` with every case below. Deep review after the run |
| Size | no procedure; the five writing SCIM routes; about 450 new lines without tests |
| Files you may create or edit | create `crates/db/src/account_status.rs`, `bins/api/src/account_status.rs`; edit `bins/api/src/auth_routes.rs` (only `scim_apply_active`, its five callers and `scim_handler`), `bins/api/src/auth_store_pg.rs` (only `set_user_active`) |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines · `bins/api/src/app.rs`: hand the dependencies to the SCIM routes |

**A** = `apps/api/src/account/account-status.ts`, **D** = `apps/api/src/auth/directory-route.ts`, **L** = `packages/auth/src/directory.ts`, **N** = `packages/db/src/account/account-status.ts`.

## Scope

What follows once `"user"."deactivatedAt"` was set or cleared over SCIM, as far as it is rows of this database: sessions, paired devices, push registrations, codes, page apps, screen links, running work.

Not in it: the SCIM routes themselves and refusing sign-in and new runs (both work); the operator's command, leaving other people's spaces, disconnecting calendars, closing connections that are open now, follow-up runs for teammates (all ORG-20).

## Today in Rust

- `auth_routes.rs`: `scim_dispatch` (5373), `scim_handler` (6087), `scim_apply_active` (5286), which drops the returned `DirectoryAccountChange`. Callers: 5628 delete, 5722 and 5793 create, 5877 replace, 6028 patch.
- `auth_store_pg.rs` `set_user_active` (1090): updates the user and, when off, deletes the sessions. `crates/auth/src/scim.rs`: `reconcile_plan`, `DirectoryAccountChange::should_notify`.
- T5: `cancel_ineligible_attempt` ends a deactivated person's run when a worker looks at it. Runs that wait are not looked at.

## Tables

`"user"`, `session`, `user_devices` (`revokedAt`, `revokedBy`), `push_registrations`, `call_push_devices`, `messaging_link_codes`, `page_apps`, `bots.screenGeneration`, `runs`, `tasks`, `attempts`, `rakazo_runs`, `rakazo_jobs`, `steering_messages`, `computer_execution_leases`, `events`, `security_events`. The trigger `user_devices_revoke_clears_routine_computer` does its work when a device is revoked; do not repeat it.

## Behaviour: the directory

| Id | Rule | TS |
|---|---|---|
| D1 | Every SCIM request that applied `active` reports `{user, active, changed}` when the state changed **or** the account is off. The last report per account counts. | L:79-93; D:38-39 |
| D2 | After the request's writes are committed: read `deactivatedAt`. The user is gone, or the row does not say what the report says → nothing. Else F with "directory". | A:33-45 |
| D3 | Settling failed: log `directory.account_change.unfinished` with the user id, and the answer becomes status 500, `content-type: application/scim+json`, body `{"schemas":["urn:ietf:params:scim:api:messages:2.0:Error"],"status":"500","detail":"Could not finish the change; retry it"}`. The change itself stays, the directory repeats the request, and D1 reports again. | D:40-62 |

## Behaviour: finishing (F)

| Id | Rule | TS |
|---|---|---|
| F1 | Changed: first the event `auth.account.deactivated` or `auth.account.reactivated` with `{by: "directory"}` (ORG-20 adds `"operator"`). Not changed: no event. | A:93-98 |
| F2 | On, and changed: delete the sessions and the `page_apps` of the person. On, not changed: nothing. | A:99-103 |
| F3 | Off, changed or not: the steps below in their order. Each runs also when an earlier one failed. | A:120-153 |
| F4 | All steps can be repeated without harm. | A:113-119 |
| F5 | Its own bots, chats, memories, files, secrets and connections stay. | A:113-119 |
| F6 | One or more failed: one error "Could not finish ending a deactivated account's access"; the single causes are logged. | A:148-152 |

The numbers are those of the whole list; S4 and S9 come with ORG-20.

| Step | What | TS |
|---|---|---|
| S1 | Delete all sessions. | A:123 |
| S2 | Every row of `user_devices` of the person with `revokedAt` null, computers and phones: `revokedAt` = now, `revokedBy` = `session`; for each row really changed the security event `device.revoked` with `{deviceId, by: "session"}`. One that fails does not keep the others. A device that is connected at this moment is cut off by ORG-20 with ACC-13; it cannot connect again. | A:124; `apps/api/src/auth/user-devices.ts:63-87, 161-175` |
| S3 | Delete all `push_registrations` of the person. | A:125; `packages/adapters/src/notifications/push-token-store.ts:303-314` |
| S5 | Delete `call_push_devices` of the person. | A:127 |
| S6 | Delete `messaging_link_codes` of the person. | A:129 |
| S7 | Delete `page_apps` of the person. | A:131 |
| S8 | `bots.screenGeneration` + 1 for every bot of the person. The database's trigger does this only for an archived bot or a changed computer, so here it is a statement. | A:133-134 |
| S10 | Cancel runs, below. | A:147 |

**S10.** The threads in which the person has active runs (`runs.userId`, the five active statuses), one transaction each (N:33-112):

1. lock the thread; the account is active again → nothing;
2. cancel these runs with `run_teardown::cancel_runs` of ORG-34 (both run tables, task, attempts, queue);
3. computer leases of runs without a live worker (not `leased`/`running`, or `leaseExpiresAt` null or past): set to expired. The others are released by their worker;
4. delete the person's `steering_messages` of messages in this thread;
5. *place for the follow-up runs of teammates: ORG-20*;
6. per run the event `run.cancelled` with `{"reason":"account_deactivated"}`; then delete the transient events of these runs;
7. after the commit: thread signal, and signal `runs` of the space.

## Access

The SCIM token, checked today. All statements of F run with ORG-1 `system_tx`, because there is no session of the person; every one names the person's id.

## Transactions and order

The change of `deactivatedAt` is committed before F begins. F has no transaction of its own around the steps. No network call in this package.

## Build steps

1. `crates/db/src/account_status.rs`: `set_active(pool, user, active, now) -> Changed`, the statements S1 to S3 and S5 to S8, `cancel_runs(pool, ring, user, run: Option<&str>)` (S10; with `run` only this one).
2. `bins/api/src/account_status.rs`: `struct AccountStatusDeps`, `settle(&deps, change, by)`, `end_access(&deps, user)` as a list of named steps, so that ORG-20 adds S4 and S9 at their places and replaces none. Mark the two places `// Seam: ORG-20`.
3. `set_user_active`: the update only where the state differs; it keeps deleting sessions inside, so that no session survives a crash before F.
4. `scim_apply_active` returns the report. The callers collect it; `scim_handler` settles after `scim_dispatch` returned and replaces the answer on failure (D3).

## Acceptance tests (`bins/api/tests/pg_account_status.rs`)

1. `PATCH active:false`: sessions gone, sign-in refused, one event with `by: directory`. The same request again: no second event, steps run again. (D1, F1, F4)
2. A request whose writes are rolled back: nothing happens. (D2)
3. One account with one row for every step: all gone or changed; another person's rows untouched. (S1 to S8)
4. A step fails (test double): the later steps ran, answer 500 with the body of D3 and that content type; the repeated request succeeds. (F3, D3)
5. Two paired computers and a phone, one revoked earlier: three rows revoked, two new events, the old time kept; the routine's computer choice is cleared by the database. (S2)
6. Runs queued, waiting for an answer, waiting for a takeover, running with a live lease, running with an old lease: all cancelled in both run tables; the leases of all but the live one expired. (S10)
7. A teammate's waiting message stays; the person's own is gone. (S10)
8. Turned on again before S10 gets the thread: the runs stay. (S10, 1)
9. `active:true` after off: sessions created in between are gone, page apps gone, event. (F2)
10. `DELETE` of a SCIM user: as off.
11. Own bots, chats, secrets and connections: every row still there. (F5)

## Traps

- `changed: false` with `active: false` must still run every step. That is how a failed request is finished.
- `runs.userId` is the person who asked, not the owner of the bot: a run of somebody else on this person's bot goes on.
- `push_registrations` has rows under another lock once MSG-21 is in main. If its `remove(user, None)` exists, call it instead of the plain delete.

## Open points

- Until ORG-20 is in, a waiting message of a teammate (test 7) has no run; it is answered with their next message.
