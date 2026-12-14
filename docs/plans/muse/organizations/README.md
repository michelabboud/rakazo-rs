# Organizations, spaces, groups, vault, and the runs of a chat

33 packages: 0 × A, 14 × B, 19 × C. Paths of TS files are relative to `/home/michel/projects/rakazo`. C packages need the tests named in their table from Ari or Opus before the run, and a deep review after it. There is no ORG-23: its content is in MSG-27, TOOL-12 and ORG-13 (G17).

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [ORG-1](ORG-1-change-signals-and-security-log.md) | Roster and organization signals, security log, audit rule of the vault, statements without a member | B | 750 | T6, TOOL-1, MEM-1 |
| [ORG-11](ORG-11-every-chat-run-in-both-tables.md) | Every run of a chat in both run tables; the rule when a bot is busy | B | 700 | T5, MEM-1 |
| [ORG-34](ORG-34-stopping-a-conversation.md) | Stopping the runs of a conversation and their computers | B | 600 | T2, T5, MEM-1 |
| [ORG-33](ORG-33-directory-turned-an-account-off.md) | The company directory turned an account off or on | C | 450 | 1, 34 |
| [ORG-16](ORG-16-vault-items.md) | The vault: list, save, remove, who may use it | C | 1,450 | 1, MOD-3, ACC-5 |
| [ORG-2](ORG-2-organizations-and-roles.md) | Organizations, roles, join domains | C | 1,050 | 1 |
| [ORG-3](ORG-3-organization-invitations.md) | Invitations to an organization | C | 800 | 2 |
| [ORG-4](ORG-4-spaces-and-their-members.md) | Spaces and who is in them | C | 600 | 2, 3 |
| [ORG-5](ORG-5-space-invite-links.md) | Invite links to a space | C | 500 | 3, 4 |
| [ORG-10](ORG-10-groups-archive-restore-remove.md) | Archive, restore, remove a group; rows no foreign key removes | B | 600 | 4, 34, T2, T4; MEM-8 for one step |
| [ORG-9](ORG-9-groups-read-create-change.md) | Groups: read, create, change, copy | B | 700 | 4, 10, 34, T4, T5 |
| [ORG-15](ORG-15-stop-and-retry.md) | Stop a chat, stop a helper, try again | B | 450 | 11, 34, TOOL-8 |
| [ORG-31](ORG-31-chat-snapshot-and-export.md) | Opening a chat: snapshot, head, export | B | 950 | 9, 15, T2 |
| [ORG-8](ORG-8-space-navigation-and-avatar-files.md) | Navigation across spaces, picture file of a bot | B | 600 | 2, 9, MSG-26 |
| [ORG-14](ORG-14-work-that-waits-for-a-busy-chat.md) | Scheduled work and bots' messages wait for a busy chat | B | 500 | 11, T5, TOOL-8, 10 |
| [ORG-32](ORG-32-next-run-for-a-computer.md) | The next run that waits for a bot's computer | B | 350 | 11, 14, TOOL-43 |
| [ORG-12](ORG-12-messages-to-a-busy-bot.md) | A message to a bot that is working | B | 350 | 11, 34, TOOL-8, 10, 11 |
| [ORG-13](ORG-13-messages-to-a-group.md) | A message to a group starts its members | B | 900 | 9, 11, 12, 34, TOOL-11 |
| [ORG-30](ORG-30-chat-clear-snooze-send-with-routines.md) | Clear, snooze, send together with routines | B | 600 | 11 to 13, 34, MEM-8, MEM-18 |
| [ORG-22](ORG-22-bot-archive-and-removal-complete.md) | Bot archive and removal with work, computer and files | B | 900 | 10, 34, T4, MSG-2, MTG-5, MEM-8 |
| [ORG-6](ORG-6-leaving-and-removing-people.md) | Someone leaves or is removed; hand-over | C | 900 | 2, 4, 22, 34, TOOL-8, MTG-5, 8 |
| [ORG-20](ORG-20-account-turned-off-or-on.md) | Operator's command for an account; the steps in other areas | C | 350 | 6, 33, TOOL-8, OPS-3 |
| [ORG-7](ORG-7-delete-a-space.md) | Delete a space | C | 800 | 4, 6, 10, 22, MTG-1, 8 |
| [ORG-21](ORG-21-delete-an-organization.md) | Delete an organization, hourly sweep | C | 600 | 2, 7, BIL-8, 11, CON-12 |
| [ORG-17](ORG-17-vault-reveal-import-and-older-routes.md) | Show a value, import, activity, two older route sets | C | 800 | 1, 16 |
| [ORG-18](ORG-18-organization-logins.md) | Logins an organization lends to its bots | C | 800 | 1, 2, MOD-3, MTG-1 |
| [ORG-28](ORG-28-protected-browser.md) | The separate browser that signs these logins in | C | 500 | 18 |
| [ORG-19](ORG-19-asking-for-a-secret.md) | A bot asks for a secret; unsaved secrets of a run | C | 1,200 | 16, TOOL-1, 5, 8, 10, 11, 14, CON-10 |
| [ORG-27](ORG-27-vault-tools.md) | Four vault tools of a bot | C | 900 | 16, 17, 19, TOOL-1, CON-3 |
| [ORG-24](ORG-24-vault-values-in-runs.md) | Vault values on pages and in commands | C | 1,150 | 16, 17, 19, 27; TOOL-19 for the last step |
| [ORG-25](ORG-25-password-manager-connections.md) | Password managers: protocol, connection, pairing | C | 1,000 | 1, 16, 17, MOD-3, MTG-1 |
| [ORG-29](ORG-29-password-manager-logins.md) | Password managers: items and their logins | C | 900 | 16, 25, MTG-1 |
| [ORG-26](ORG-26-password-manager-in-runs.md) | Password managers in a run | C | 550 | 24, 27, 29, TOOL-1, 19, BIL-18 |

Independent lines: **a** 1 → 2 → 3 → 4 → 5 · **b** 11 and 34 at once after T5 and MEM-1, side by side; then 15, and 33 after 1 · **a and b join** at 10 → 9 → 31, 12 → 13 → 30 · 14 → 32 · **c** 22 → 6 → 7 → 21, and 20 after 6 · **d** 16 as soon as 1, MOD-3 and ACC-5 are in → 17 → 19 → 27 → 24, 25 → 29 → 26 · **e** 18 → 28.
Never at the same time: 11, 12, 13, 30, 31, TOOL-11, MTG-10 (`store_pg.rs`); 2, 3, 4, 5, 6, 7, 18, 21 (`rpc_orgs_pg.rs`); 10, 22, 7, 21 (`row_cascade.rs`); 14, TOOL-9, TOOL-13 (`dispatch.rs`); 32, TOOL-43 (`run_computer`); 34, ORG-22 (`rpc_computer2.rs`).
ORG-12 goes to main only after TOOL-8 and TOOL-10: they answer the messages it lets wait.

## Where everything is

| Procedure, route, job, tool | Package |
|---|---|
| `organizations/list`, `create`, `rename`, `members/list`, `members/setRole`, `members/addAllowedDomain`, `members/removeAllowedDomain` | ORG-2 |
| `organizations/invitations/create`, `cancel`, `preview`, `accept` | ORG-3 |
| `organizations/members/remove`, `spaces/members/remove`, `spaces/members/leave` | ORG-6 |
| `organizations/remove`, its hourly sweep | ORG-21 |
| `organizations/vault/settings`, `signIn`, `revokeSession`, `list`, `create`, `setAgents`, `remove` | ORG-18 |
| `spaces/create`, `rename`, `members/list`, `members/add` | ORG-4 |
| `spaces/invites/create`, `cancel`, `preview`, `accept` | ORG-5 |
| `spaces/remove` | ORG-7 |
| `spaces/list`, route `GET /api/v1/bot-avatars/{space}/{bot}/{version}` | ORG-8 |
| `groups/list`, `listArchived`, `get`, `create`, `duplicate`, `update` | ORG-9 |
| `groups/archive`, `restore`, `remove` | ORG-10 |
| `threads/send`: run in both tables · busy bot · group | ORG-11 · ORG-12 · ORG-13 |
| `threads/stop`, `stopHelper`, `retry` | ORG-15 |
| `threads/get`, `head`, `exportMarkdown` | ORG-31 |
| `threads/clear`, `snooze`, `sendWithRoutines` | ORG-30 |
| `bots/archive`, `restore`, `remove`: the parts T4 leaves out; job `computer.member-cleanup` | ORG-22 |
| `vault/list`, `bots`, `put`, `remove` | ORG-16 |
| `vault/reveal`, `import`, `activity`, `botSecrets/*`, `agentSecrets/*` | ORG-17 |
| `credentialProviders/status`, `connect`, `createPairing`, `disconnect` | ORG-25 |
| `credentialProviders/sync`, `logins`, `saveLogin` | ORG-29 |
| `threads/answer` for a request for a secret; tool `request_secret`; job `run.forget-secrets` | ORG-19 |
| Tools `list_secrets`, `generate_secret`, `forget_secret`, `secret_request` | ORG-27 |
| Steps `fill_secret`, `fill_code`, secrets in shell commands | ORG-24; the page side TOOL-19, the shell side TOOL-17 |
| SCIM routes `/api/auth/scim/v2/*`: what follows `active` | ORG-33; calendars, leaving spaces, follow-up runs ORG-20 |
| Operator command `account-status` | ORG-20 |
| Waking the next run that waits for a bot's computer (`startNextWaitingRun`) | ORG-32 |
| Signals of roster and organization; `security_events`; which organizations see an audit row | ORG-1 |

## What works today

- The SCIM routes with their token check and user resources; ORG-33 adds what follows a change of `active`.
- Single sign-on: sign-in with a configured provider. It is set up by environment variables; TS has no procedure or route to administer it, so there is nothing to port.
- The home space and the active space of a session; `spaces/get` (TS declares it, Rust answers it).
- `threads/messages`, `pins`, `setPin`, `markRead`, `markUnread`, `subscribe`, and `threads/send` to a free bot (ORG-11 completes its run rows).

## Handed over

| What | To |
|---|---|
| `externalConversations/*` | MSG-26 |
| `threads/react`, `followUp`, `skipImage` | TOOL-35 |
| `threads/answerToolQuestion`, the approval branch and the question branch of `threads/answer` | TOOL-37, TOOL-5, TOOL-11 |
| `threads/answerCall`, `confirmCallAnswer`, `releaseCallAnswer`, `declineCall`, `endCall` | MTG-14 |
| `threads/nativeCalendar*` | MTG-10 |
| Tools `message_bot`, `handoff_to_bot`, `post_to_group`; text about groups in the instructions | MSG-27, TOOL-12 |
| Tools with which a bot manages groups and other bots; `create_space` | TOOL-28, TOOL-21, TOOL-25 |
| Settings and policy of a space; audit log pages; sidebar sections | ACC-6, ACC-2, ACC-10 |
| A running turn reads waiting messages; the follow-up run | TOOL-10, TOOL-8 |
| Remote secret store; job `secret.cleanup` | MOD-18, MOD-3 |
| Alerts to other members of a group | MSG-22, MSG-24 |
| Signal `space-changes` · the call after every procedure and the rest of the security table · insert into the audit log | MEM-1 · ACC-1 · TOOL-1 |
| An outside message written into a chat (`append_turn`) | MSG-10, on ORG-11 and ORG-34 |
| `runs/list` · `content-encryption` | MEM-30 · OPS-11 |
| Deleting an account (uses ORG-6, 7, 22); `bootstrap` | ACC-25; ACC-26, OPS-5 |
| Forgetting what was learned from a chat, a group or a bot | MEM-8 |
| Removing connections of a space or organization at their provider | CON-12 |

## One owner for each shared function

| Function | Owner | Used by |
|---|---|---|
| A run in both tables with its job: `run_create::{create, wake, space_takes_work}` | ORG-11 | ORG-12 to 15, 32, MSG-10, TOOL |
| Is the bot busy, does the message join: `send_routing::{choose, active_runs, add_steering}` | ORG-11 | ORG-12, 13, MSG-10 |
| Stopping: `run_teardown`, `thread_stop`, `run_stop`, `is_stop_word` | ORG-34 | ORG-6, 7, 9, 10, 12, 13, 15, 22, 30, 33, MSG-10, OPS-7 |
| An outside message into a chat: `messaging_turns::append_turn` | MSG-10 | MSG-14, MSG-27 |
| A saved value for a page: `FillValues`, `FillGuard` | declared by TOOL-19 | filled by ORG-24, BIL-17 |
| Rows that no foreign key removes: `row_cascade` | ORG-10 | ORG-7, 21, 22, account deletion |

There is no limit of simultaneous runs per bot or person, in TS neither.

## Decisions and preparations of the coordinator

1. All packages are written for the exported schema of TS (guide, last section): foreign keys remove dependents, triggers do their work, and the packages remove by hand only worker rows, share secrets and files. The export lands before any package starts.
2. `rakazo_db::system_tx` is built in the foundation step (`00-common.md`) before any package runs (including MOD-3 and ORG-1).
3. ORG-16 needs the path dependency `rakazo-contracts` in `crates/db` (also ACC-5, ACC-17). ORG-24 needs `hmac`, `sha1` and `sha2` in `crates/core`, or its one-time codes move to `crates/auth`.
4. Preparation step before ORG-28, done by the coordinator. Source: `infra/sandboxes/protected-browser/` of the TS repository (`Dockerfile`, `browser.mjs`, `browser.test.mjs`, `egress.mjs`, `package.json`, `package-lock.json`, `seccomp-profile.sh`, `seccomp_profile.json`). Destination: `infra/sandboxes/protected-browser/` in this repository, the same path, because the `COPY` lines of the `Dockerfile` start at the repository root. Also useful: `packages/adapters/src/providers/browser/docker/protected-browser-smoke.mjs`, the image part of `.github/workflows/protected-browser.yml`, and lines 296 to 312 of `docs/self-host-configuration.md`. `seccomp_profile.json` comes from microsoft/playwright v1.64.1: keep its licence and origin. ORG-28 also needs the addresses of the machine's network interfaces (its open point).
5. Mails of ORG-3 and ORG-5 need ACC-21's frame and the translated texts. Before that they go out in English.
6. ACC-1 right after ORG-1: until then nobody calls `after_success`. No handler of these packages calls it; handlers write only the events that their package names.
7. ORG-11 and ORG-34 right after T5 and MEM-1. Until then a run started from a chat has only its copy row, and the packages that read `runs` do not see it.
8. `rakazo_admin` is created by OPS-3; ORG-20, BIL-20 and ACC-25 add commands to it. ORG-33 does not wait for it and should run early.
9. Settled: account deletion is `ACC-25` and `bootstrap` is `ACC-26` (the duplicate `OPS-6` and `OPS-9` were dropped).

## What must hold after every package

1. A member sees and changes only rows of spaces they belong to at the moment of the statement; a role is read inside the transaction that uses it.
2. Every lock follows: organization → space → group → thread → run → message → vault (person) → secret rows. A package that needs another order says so in "Transactions and order".
3. A secret value is in no answer, log line, event, error text or `Debug` output, except in the answers of `vault/reveal` and `credentialProviders/createPairing`.
4. No network call while a transaction is open.
5. Running the same request, job or sweep twice changes nothing the second time.
