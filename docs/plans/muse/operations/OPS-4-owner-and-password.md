# OPS-4 · The first owner from the settings, and a new password by the operator

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-3, ACC-13 (`session_end.rs` rule E6, `revoke_all`), MSG-21 (`end_session` calls) |
| Grade | **C**: sign-in. Ari or Opus writes tests 1–16 before the run; deep review |
| Size | 2 commands · about 650 new lines |
| Files you may create or edit | new `bins/api/src/admin/{bootstrap_owner,password_reset,password_input}.rs`, `bins/api/tests/pg_admin_password.rs`; edit `bins/api/src/admin/{mod,args}.rs` (two commands), `bins/api/src/auth_home_pg.rs` (only add `pub(crate)` where needed) |
| Shared lines | — |

## Scope

`rakazo_admin bootstrap-owner` and `rakazo_admin account password-reset <email|user-id> [--stdin | --generate]`.

Not here: turning an account off and on (ORG-20), deleting one (ACC-25), the one-time link for the first account (OPS-5).

## Today in Rust

`crates/auth/src/password.rs` `hash_password` (30), `verify_password` (41). `bins/api/src/auth_home_pg.rs` `create_home` (134), `backfill_homes`. The check against known breached passwords and the length limits: in `bins/api/src/auth_password_registration.rs`; reuse, do not copy.

## Tables

`"user"`, `account` (`providerId = 'credential'`, `password`), `session`, `verification`, `page_apps`, the paired device rows, `spaces`, `space_members`, `organization`, `member`, `security_events`.

## Behaviour

**B** = `apps/api/src/cli/bootstrap-owner.ts`, **R** = `apps/api/src/cli/admin/account-password-reset.ts`.

### `bootstrap-owner`

| Id | Rule | TS |
|---|---|---|
| O1 | Reads the environment. Order of checks: `DATABASE_URL`, `OWNER_EMAIL` (trimmed, lower case); an account that exists and is confirmed needs nothing else. Then `OWNER_PASSWORD`, `BETTER_AUTH_URL`, `BETTER_AUTH_SECRET`. Missing: `<NAME> is required`, exit 1. Password under 16 characters: `OWNER_PASSWORD must contain at least 16 characters`. | B:6-30 |
| O2 | Account exists and is confirmed: only its home is made sure (`create_home`). | B:31-45 |
| O3 | Account exists, not confirmed: the password must match its stored one, else `Existing account password does not match; account was not verified`. Then `emailVerified` true. No stored password counts as no match. | B:31-60 |
| O4 | No account: one transaction with the user (name `Account`, confirmed), the password row, the home. | B:46-70 |
| O5 | Prints `Account verified`. Run again: O2, exit 0. Two starts at once: one account. | B:60-74 |
| O6 | The rules about who may sign up are not asked; the operator decides. | B:1-5 |

### `account password-reset`

| Id | Rule | TS |
|---|---|---|
| S1 | Password sign-in switched off (`AUTH_PASSWORD_ENABLED`): `Password authentication is disabled on this deployment`. Account known only from a chat app (its address is of the kind MSG-3 makes): `Cannot reset password for a messaging-only account`. Both before a password is asked for. | R:50-56 |
| S2 | `--stdin` and `--generate` together → usage. Neither, and stdin is no terminal: `Interactive password prompt requires a TTY; pass --stdin or --generate instead`. | R:28-48, 162-170 |
| S3 | Terminal: `New password: `, then `Confirm password: `, both without echo. Different: `Passwords do not match`. Ctrl-C: the terminal is put back, `Password reset cancelled`, exit 1. Backspace and pasted text work as at the cited lines. | R:170-180, 198-298 |
| S4 | `--stdin`: at most `4 × longest password + 2` bytes; one newline at the end (`\n` or `\r\n`) is removed, nothing else is trimmed. | R:182-196 |
| S5 | `--generate`: 24 random bytes as base64url. Printed once, see S9. | R:171-176 |
| S6 | Length below or above the limits of registration: the texts of the cited lines. Typed or piped passwords are checked against the breach list when that check is on: `This password appears in a known data breach; choose another`. A generated one is not checked. The check fails for technical reasons → as registration treats it. | R:57-66, 146-153 |
| S7 | One transaction: locks `password-reset` then `user-devices` for this account (lock names of the cited lines; they are shared with the running API), read the account again, write or create the password row, delete all `verification` rows whose value is the user id, and end all sessions/devices through ACC-13's `session_end.rs` (rule E6) so sessions, paired devices (`by: "session"`), push registrations, `page_apps`, and live status cards all end together. | R:68-104 |
| S8 | After it: `device.revoked` events per device (from `session_end.rs`), then `auth.password.changed` `{by: "operator", via: "admin-cli"}`, plus live device/card connection cleanup through ACC-13's `session_end.rs` (rule E6). | R:105-132 |
| S9 | The four texts of the cited lines (account, whether a generated password follows, how many sign-ins and devices ended). JSON with the same facts; the generated password only there and in the text. | R:134-143 |

## Access

As OPS-3. The reset ends every way in that the old password opened: that is its purpose.

## Transactions and order

Hash the password before the transaction (it is slow by design). The locks are transaction locks in the order of S7; the sign-in routes take the same two in the same order. Nothing is printed before the commit.

## Build steps

1. `password_input.rs`: the three sources; the terminal part behind a small trait so that tests feed bytes. Echo off with `libc` (already a dependency of `bins/api`). A guard restores the terminal on every way out. 2. `bootstrap_owner.rs`. 3. `password_reset.rs`. 4. Table lines.

## Acceptance tests

TS cases: `bootstrap-owner.postgres.test.ts`, `admin/account-password-reset.test.ts`, `admin/account-password-reset.postgres.test.ts`.
1. Each missing setting by name, in order. (O1) 2. New, confirmed, unconfirmed with right and wrong password. (O2–O4) 3. Twice, and two at once. (O5) 4. Sign-ups closed by the settings: still works. (O6) 5. The new owner signs in through the route. 6. Reset: the old password is refused, the new one works, the old cookie is refused, a paired device is refused. (S7) 7. Another person's sessions stay. (S7) 8. An account that only had a provider sign-in gets a password row. (S7) 9. A pending mail code for the account no longer works. (S7) 10. A sign-in with the old password that runs at the same time leaves no session behind. (S7) 11. `--stdin`: `secret\n`, `secret\r\n`, `secret \n`, too long, empty. (S4) 12. Generated: 32 characters, in stdout once, in no log and no event. (S5, S9) 13. Breached: typed refused, generated not asked. (S6) 14. Terminal: backspace, paste, Ctrl-C, different second entry; echo is on again afterwards. (S3) 15. Both switches; no terminal. (S2) 16. Password sign-in off; chat-only account. (S1)

## Traps

- The password limits count UTF-16 units in TS; use the function of registration.
- S7 deletes `verification` rows by `value`, not by `identifier`.
- `libc`: only `isatty`, `tcgetattr` and `tcsetattr` on stdin, each in one small `unsafe` block with a comment.

## Open points

- None.
