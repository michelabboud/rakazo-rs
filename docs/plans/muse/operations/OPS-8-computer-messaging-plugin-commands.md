# OPS-8 · Operator commands for computers, chat platforms, plugins and the survey

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-3. Per part: **a** TOOL-20, TOOL-40 (`remove_agent_home`), T2 · **b** MSG-1, MOD-3 · **c** CON-16, ACC-21 · **d** ACC-9. The parts share no code; build those whose needs are there and report the rest |
| Grade | **C** for a (deletes files) and b (keys); B for c and d. Tests 1–10 exist before the run; deep review of a and b |
| Size | 10 commands · about 1,000 new lines |
| Files you may create or edit | new `bins/api/src/admin/{computer_delete,messaging,plugin_review,signup_survey}.rs`, `crates/db/src/messaging_provider_settings.rs`, `bins/api/tests/{pg_admin_computer,pg_admin_messaging,pg_admin_plugins}.rs`; edit `bins/api/src/admin/{mod,args}.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod messaging_provider_settings;` |

## Scope

`computer delete` · `messaging status|set|pause|enable|remove` · `plugin review|resend-approval|refresh-actions` · `signup-survey analytics-backfill`.

Not here: reading the stored platforms (MSG-1), reviewing itself (CON-16), changing a bot's computer through the app (TOOL-34; there is no in-app computer deletion procedure).

## Today in Rust

None of the commands. `integration_provider_configs` is read nowhere (MSG-1 adds it). `computer_runs`: `crates/db/src/computer_runs.rs` if TOOL-27 landed, else T2's `pg_usage.rs`.

## Tables

`computers`, `bots`, `computer_runs`, `computer_home_versions` (by foreign key), `integration_provider_configs`, the secret clean-up records of MOD-3, `plugin_submissions`, `signup_surveys`, the audit log.

## Behaviour

### a · `computer delete <computer-id> [--confirm]`

**X** = `apps/api/src/cli/admin/computer-delete.ts`, **Y** = `apps/api/src/computers/computer-deletion.ts`.

| Id | Rule | TS |
|---|---|---|
| A1 | Refusals, in this order: `No computer has that id` · kind that runs on a person's machine: `This computer runs on its owner's machine; only cloud computers can be deleted here` · bots on it: `<n> bot(s) still use this computer; move them to another first` · `memberBotId` set: `A member's private chat with a bot still uses this computer`. | X:27-41 |
| A2 | Without `--confirm` nothing is written: `Add --confirm to permanently delete the <scope> <kind> computer in Space <space id>, <state>, with its sandbox and saved files.`; JSON `computerId`, `deleted: false`; exit 0. | X:42-47 |
| A3 | With it, in this order: if `providerRef` is set, destroy the machine at its provider without saving first; close open rows of `computer_runs` with end reason `deleted`; remove the saved home by `homeKey`; delete the row, only if `providerRef` is the one read, no bot is on it and `memberBotId` is null. | Y:36-54 |
| A4 | The destruction fails → stop, nothing else happened. The conditional delete finds no row → `The computer changed during deletion; its sandbox and files may already be gone, so check it before retrying`, exit 1. | X:48-51; Y:38 |
| A5 | Audit `computer.deleted` (system, `operator`, the space, target type `computer`). `Computer deleted.` or `Computer deleted, but its audit log entry could not be recorded.`; JSON `computerId`, `deleted: true`, `audited`. | X:52-63 |

### b · `messaging status [provider]`, `set|pause|enable|remove <provider>`

**M** = `apps/api/src/cli/admin/messaging-commands.ts`, **S** = `packages/adapters/src/messaging/deployment-messaging-settings.ts`.

| Id | Rule | TS |
|---|---|---|
| B1 | Providers: the two codecs of MSG-1 (`linq`, `linq-whatsapp`). Row id `messaging-<provider>`, secret record id `integration-provider:messaging-<provider>`. | S:43-58 |
| B2 | One provider as text: `<provider>: not configured`, `enabled` or `paused`, then ` (<address>)` if it has one. JSON fields `provider`, `configured`, `enabled`, `address?`; never a key. | M:215-224; S:173-179 |
| B3 | `status <p>`: unknown → `Unknown deployment messaging provider: <p>`; JSON `{connection}`. `status` alone: one line each in the codecs' order, JSON `{connections}`; one that cannot be read counts as not configured and is logged with its provider and the kind of error. | M:95-119; S:185-211 |
| B4 | `set` reads JSON from stdin: more than 64 KiB `Configuration JSON exceeds 64 KiB limit`; empty `Provide JSON configuration on stdin`; not JSON `Stdin must be valid JSON`. | M:10, 75-93 |
| B5 | For an object: `provider` is replaced by the argument; `enabled`, when absent, is true, or false if the stored one is paused. | M:131-141 |
| B6 | Save: check with the codec; a failure gives the codec's own text for people or `Invalid configuration for messaging provider <p>`, never a submitted value. Store the sealed JSON; in one serializable transaction: read the row, write the new reference, mark the new secret as saved, record the old one for clean-up. On failure the unsaved secret is cleaned up. After the commit finish the clean-up. `Saved <B2>`, JSON `{connection}`. | M:142-153; S:213-283 |
| B7 | `pause`/`enable`: not stored → `Messaging provider <p> is not configured`. Already so: `Already <B2>`. Else save the same configuration with the other value, only if the stored reference is still the one read; up to 3 tries; then `Messaging provider <p> changed concurrently; retry the command`. First line `Enabled <B2>`, `Paused <B2>` or `Already <B2>`; second line `API webhooks and worker outbound sends are active on this line.` or `API webhooks now refuse traffic and worker pending sends stay held until re-enabled.` JSON `{changed, connection}`. | M:159-190; S:285-328 |
| B8 | `remove`: delete the row and record its secret for clean-up in one transaction. `Removed deployment messaging configuration for <p>.` or `No deployment messaging configuration saved for <p>.`; JSON `provider`, `removed`. Unknown provider: `Unknown messaging provider: <p>`. | M:192-213; S:330-360 |

### c · `plugin review <id> approve` | `plugin review <id> reject <reason…>` | `plugin resend-approval <id>` | `plugin refresh-actions`

**R** = `apps/api/src/cli/admin/plugin-review.ts`. All three call CON-16 and pass on its refusal texts.

| Id | Rule | TS |
|---|---|---|
| R1 | The words after `reject` joined with one space are the reason; the limits are those of `PluginSubmissionReviewSchema`. Words after `approve`, an empty reason, another decision → usage, exit 2. | R:19-27 |
| R2 | `<id>: <status>`, JSON `id`, `status`. If the mail fails the decision stays: stderr `Decision email to the submitter failed: <error>`, exit 1. Wait for the mail before the program ends. | R:30-54 |
| R3 | `resend-approval`: `<id>: sent`, JSON `id`, `sent: true`. | R:62-78 |
| R4 | `refresh-actions`: `checked=<n> updated=<n> failed=<n>`, the same as JSON. | R:81-101 |

### d · `signup-survey analytics-backfill [--dry-run]`

**V** = `apps/api/src/cli/admin/signup-survey-analytics-backfill.ts`.

| Id | Rule | TS |
|---|---|---|
| V1 | No analytics configured: `Product analytics is not configured`; a dry run does not need it. | V:22-34 |
| V2 | Rows of `signup_surveys` with `reason` or `source` not null, by `userId`, 200 at a time. ACC-9's redacted text gives `signupSurveyReason` and `signupSurveySource`; neither left → the row counts as blank. Else set them on the person; wait until a page is delivered before reading the next. | V:35-56; `packages/contracts/src/account/signup-survey.ts:97-107` |
| V3 | `Set` or `Would set`, then ` signup survey text for <set> of <surveys> surveys; <empty> were blank after trimming.` JSON `dryRun`, `surveys`, `set`, `empty`. | V:57-61 |

## Access

As OPS-3. The keys of B4 come from stdin, never from the arguments: arguments are visible in the process list.

## Transactions and order

A3 is four steps without a common transaction; each may be repeated. If the program is killed after the destruction, running it again finishes: the provider answers that the machine is gone, which counts as success.

## Build steps

1. Part b's library: `load`, `summaries`, `save(expected: Option<&str>)`, `set_enabled`, `remove`, on MOD-3's `put`, `record_in`, `finish`, `clean_up_unsaved`. 2. Its commands. 3. a. 4. c. 5. d.

## Acceptance tests

TS cases: `admin/computer-delete.test.ts`, `admin/messaging-commands.test.ts`, `admin/signup-survey-analytics-backfill.test.ts`, `packages/adapters/src/messaging/deployment-messaging.test.ts`.
1. Each refusal of A1; nothing changed. 2. Without `--confirm`: no provider call. (A2) 3. Full deletion with a fake provider and a home directory: order of calls, row gone, usage closed and kept. (A3) 4. Destroy fails: home and row are there. (A4) 5. A bot moves onto the computer during the destruction: row stays, text of A4. 6. `set` with a wrong key form: the submitted value is in no output and no log line. (B6) 7. `set` on a paused provider without `enabled`: still paused. (B5) 8. `pause` while another `set` commits: the new configuration is kept and paused. (B7) 9. After `set` twice exactly one secret remains. (B6) 10. 64 KiB and one byte more; empty; `[]`; `"x"`. (B4) 11. Review: approve, reject with three words, mail failure. (R1, R2) 12. 201 surveys, one blank. (V2, V3)

## Traps

- The API and the worker keep read settings. They compare the stored reference at each use (MSG-1), so no signal is needed; do not add one.
- In A3 the files go before the row: the row is the only place that names them.
- Without `OBJECT_STORAGE_BUCKET` the home is on the server's disk: the program must run where `DATA_DIR` is mounted. If the directory does not exist, stop with a text that says so instead of reporting a deletion.

## Open points

None.
