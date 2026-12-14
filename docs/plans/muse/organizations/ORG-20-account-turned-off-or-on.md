# ORG-20 · An account turned off: the operator's command and the steps in other areas

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-33 (the steps and their frame), ORG-6 (`departures::depart`, `departure_effects`), TOOL-8 (follow-up run), OPS-3 (program `rakazo_admin`). Step functions of ACC-13, MSG-21, MTG-8, MTG-15, PAG-9: see build step 2 |
| Grade | **C** (ends a person's access). Before the run Ari or Opus adds every case below to `bins/api/tests/pg_account_status.rs`. Deep review after the run |
| Size | no procedure; 1 operator command, 2 steps; about 350 new lines without tests |
| Files you may create or edit | create `bins/api/src/admin/account_status.rs`; edit `bins/api/src/account_status.rs`, `crates/db/src/account_status.rs` (both of ORG-33), `bins/api/src/admin/{mod,args}.rs` (one command) |
| Shared lines | `bins/api/src/app.rs`: the calendar, device and departure functions in `AccountStatusDeps` |

**A** = `apps/api/src/account/account-status.ts`, **M** = `packages/db/src/spaces/space-members.ts`, **N** = `packages/db/src/account/account-status.ts`, **K** = `apps/api/src/cli/account-status.ts`.

## Scope

The operator turns an account off or on with a command. The steps that ORG-33 left open: calendars, leaving other people's spaces, follow-up runs for teammates, closing connections that are open now.

Not in it: what the directory triggers and the steps that are only rows (ORG-33); deleting an account (ACC-25); what leaving a space means (ORG-6).

## Today in Rust

ORG-33: `account_status::{set_active, cancel_runs}` in `crates/db`, `account_status::{AccountStatusDeps, settle, end_access}` in `bins/api`, with the named steps S1 to S3, S5 to S8 and S10 and two marked places. The rules F1 to F6 are there and hold for this package.

## Tables

`"user"`, `space_members` (ORG-6), `runs`, `steering_messages`, `security_events`, `scim_users`, `scim_identity_tombstones`.

## Behaviour: the operator

| Id | Rule | TS |
|---|---|---|
| O1 | `rakazo_admin account-status deactivate|reactivate <email>`. Other arguments: usage text on stderr, exit code 2. | K:29-33 |
| O2 | Address trimmed and in lower case: the account with exactly this address, else the only one that differs by case. None or several: stderr `No single account has that email`, exit 1. | K:48-63 |
| O3 | The directory is switched on (a SCIM token is configured): any `scim_users` row of the account with `active` → turning off is refused; turning on is refused when there are rows or tombstones and none is active. Text `The identity provider manages this account; turn it off or on there`, exit 1. | A:61-71 |
| O4 | Update only where the state differs; then F with "operator", also when nothing changed. Output `Deactivated`, `Reactivated`, `Already deactivated`, `Already active`. | A:72-78; K:105-113 |
| O5 | A failure in F: the text of F6 on stderr, exit 1; the command can be repeated. | A:80-85 |

## Behaviour: the steps that are added

| Step | What | TS |
|---|---|---|
| S2, S3 | If ACC-13 `revoke_all` and MSG-21 `remove(user, None)` are in main, they replace the plain statements: they also close the connections of devices that are online now. One security event for each device, as before. | A:124-125 |
| S4 | Disconnect the person's meeting calendars in every space: MTG-8 `disconnect_scope(None, Some(user))`. Between S3 and S5. | A:126 |
| S9 | Leave invited spaces, below. Between S8 and S10. | A:138-146 |
| S10, 5 | In the transaction of each thread: for each bot of a cancelled run the follow-up run for what teammates wrote meanwhile (TOOL-8 `run_followup`), before the events are written. Its job after the commit. | N:78-83 |

**S9.** For each membership, except in organizations of the person's own kind (`personalOrganizationIds`, the same rule as ORG-6) and except where the role is owner: ORG-6 `depart` with `Deactivated`, and after each commit its after-effects. "Not a member", "an owner cannot leave": go on. "Active again": stop the loop without error. Any other error ends this step. (M:283-321)

## Access

Whoever can start programs on the server. All statements of F run with ORG-1 `system_tx`, because there is no session of the person.

## Transactions and order

The change of `deactivatedAt` is committed before F begins. F has no transaction of its own around the steps. S9 runs before S10, so that each departure handles its own runs and follow-ups. No network call inside a transaction; S4 marks rows and lets the job of MTG-8 do the call.

## Build steps

1. `directory_refuses(…)` (O3) in `crates/db/src/account_status.rs`; `settle` takes `by: Directory | Operator`.
2. The steps S4, S9 and the follow-up run at their places in `end_access` and `cancel_runs`; S2 and S3 as above. A step whose owner has not landed: leave it out, keep the mark `// Seam: <package>`, and list it in the report. Never a step that claims success without doing anything.
3. Command in `rakazo_admin`.

## Acceptance tests

1. Member of two other spaces, owner of a third, own space: left the two, stays in the others; a bot made in one belongs to that space's owner afterwards. (S9)
2. A teammate's waiting message starts a follow-up run of the teammate; the person's own does not. (S10, 5)
3. Turned on again while S9 runs: the rest of the memberships stay. (S9)
4. The calendar step fails (test double): S5 to S10 ran, the error is F6; repeated: success. (S4, F3)
5. A device that is connected: its connection is closed, one event. (S2)
6. Operator: every text and exit code of O1 to O5; upper-case address; two accounts that differ by case.
7. Operator with the directory on: the six combinations of O3 (active, inactive, only a tombstone; on and off).
8. All tests of ORG-33 stay green; its test 7 now expects the follow-up run.

## Traps

- The role test of S9 uses "owner" of the space, not of the organization.
- S9 runs before S10, so that each departure handles its own runs and follow-ups.
- The program has no open chats: it writes signals through PostgreSQL only, and it does not stop machines itself.

## Open points

- `revoke_all`, `remove` and `disconnect_scope` are named after the plans of their areas. Take the names that landed.
