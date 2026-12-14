# OPS-3 · The operator's program, with the first two commands

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-1 (`system_tx`, `security_events`), MOD-3 (saving the webhook key), MEM-21 (its function that stores a bot's webhook key). Without MEM-21 leave `bot webhook-key` out and say so |
| Grade | **C**: full access to the database, prints one secret. Tests 1–12 exist before the run; deep review |
| Size | 1 program · 2 commands · about 650 new lines |
| Files you may create or edit | new `bins/api/src/bin/rakazo_admin.rs`; new `bins/api/src/admin/{mod,args,account,bot_email_policy,bot_webhook_key}.rs`; new `bins/api/tests/pg_admin_program.rs` |
| Shared lines | `bins/api/src/lib.rs`: `pub mod admin;` |

## Scope

The program `rakazo_admin` that BIL-20, ORG-20, ACC-25, and OPS-4, 5, 7, 8 extend, and the commands `bot email-policy` and `bot webhook-key`.

Not here: every other command. `rakazo_migrate` (OPS-2), `rakazo_content` (OPS-11), `rakazo_wrap_env` (OPS-13), `rakazo_home_storage` and `rakazo_shared_storage` (OPS-14) are programs of their own, as in TS.

## Today in Rust

- `bins/api/src/bin/` does not exist; cargo finds a file there by itself. `bins/api` has no argument parser: read `std::env::args` by hand, add no dependency.
- `bins/cli` is the client for users. It talks to the public API and must not get database access.
- `bins/api/src/env.rs` reads the settings; use it as `main.rs` does. The key of a bot and its rotation: `bins/api/src/rpc_bots2/pg/credentials.rs`.

## Tables

`"user"` (`botEmailDailyLimit`, `botEmailRepliesEnabled`, `botEmailAllowedRecipients` text[]), `bots`, `secrets`, `security_events`.

## Behaviour

TS folder `apps/api/src/cli/`: `A` = `admin.ts`, `C` = `admin/commands.ts`, `T` = `admin/account-target.ts`, `E` = `bot-email-policy.ts`, `W` = `admin/bot-webhook-key.ts`.

### Program

| Id | Rule | TS |
|---|---|---|
| P1 | `rakazo_admin <command words> <arguments> [--flags]`. Arguments that start with `-` are flags and may stand anywhere; the first other words choose the command. Every flag is a switch without a value. Unknown command, unknown flag, a flag of another command, wrong number or form of arguments → usage text on stderr, exit 2, **before** settings are read or the database is opened. | C:62-87; A:22-26 |
| P2 | Usage: `Usage: rakazo_admin <command> [--json]`, then one line per command: two spaces, its words, its arguments. Order of the table: alphabetical by words. | C:53-55 |
| P3 | `--json` everywhere: stdout is one line of JSON; without it the text. Both end with one newline. | C:89-91 |
| P4 | A refusal named in a package, or one that a function returns for the user → its text on stderr, nothing more, exit 1. Any other error → its chain on stderr, exit 1; no key, no connection string, no SQL values. | A:61-64 |
| P5 | An account named by e-mail: trimmed, compared without case. Not exactly one → `No single account has that email`. Where a command also takes an id (no `@`): form `^[A-Za-z0-9_-]{1,128}$`, unknown → `No account has that id`. An organization, space, bot or computer is named by id of that form. | T:9-40 |
| P6 | Start of a command: settings as the API reads them (wrapped ones opened, OPS-13), the pool, the content keys, the secret store. No listener, no sweep, no job handler. Start-up warnings of the API are not repeated. | A:28-60 |
| P7 | Signals reach the running services through PostgreSQL only. Before the program ends the pool is closed and pending signals are sent. Ctrl-C → exit 130, SIGTERM → exit 143, after the running transaction was rolled back. | A:28-60 |
| P8 | Logs go to stderr, from level `warn`, so that stdout can be piped. | — |

### `bot email-policy status <email>` · `limit <email> <n>` · `replies <email> on|off` · `allow|deny <email> <recipient>`

| Id | Rule | TS |
|---|---|---|
| E1 | `n`: `^(?:0\|[1-9][0-9]{0,3})$`, at most 1000. Recipient: one e-mail address as `BotEmailRecipientSchema`, trimmed, lower case. | E:7-23; `packages/contracts/src` (search the schema name) |
| E2 | One transaction as system: find the account (P5), lock it `FOR NO KEY UPDATE`, read it again. Its address is no longer the given one: `Account email changed while waiting; no policy change was applied`. | E:29-49 |
| E3 | `allow` adds the recipient when it is not there, at the end. `deny` removes it. `limit` and `replies` set the value. `status` writes nothing. | E:50-69 |
| E4 | Every command except `status` writes the event `bot_email.policy.changed` in the same transaction, also when nothing changed: `by: "operator"`, `previousLimit`, `previousReplies`, `limit`, `replies`, `recipientCount`, `previousRecipientCount`, `change` (the word), `changed`, and for allow and deny `recipient`. | E:70-94 |
| E5 | Text: `Daily recipient allowance: <n>`, `External replies: on\|off`, `Approved recipients: <count>`; with `status` then one address per line. JSON: `dailyLimit`, `replies`, `recipients` (the list only with `status`, else `recipientCount`). | E:95-100 |

### `bot webhook-key <bot-id> [--rotate]`

| Id | Rule | TS |
|---|---|---|
| W1 | `No bot has that id`; archived: `That bot is archived; restore it first`. | W:26-31 |
| W2 | Address: `<INGRESS_PUBLIC_URL, else API_URL>` + the bot's webhook path, as MEM-21 builds it. | W:32 |
| W3 | Without `--rotate` a key is made only when the bot has none; an existing one is never printed: `<url>\nThis bot already has a webhook key. --rotate replaces it.`, JSON `created: false`. Two starts at once make one key. | W:33-51 |
| W4 | New key: event `credential.changed` with `{procedure: "admin.bot.webhookKey", kind: "webhook", botId, by: "operator"}` for the bot's owner and space; then `<url>\n<key>`; JSON `botId`, `url`, `key`, `created: true`. The bot vanished during a rotation → W1's first text. | W:45-58 |

## Access

Whoever can start a program on the server with the API's settings. No role check, no network port. All queries run as the server itself, because they cross spaces.

## Transactions and order

E2 to E4 are one transaction. W3: prepare the secret outside, write the row with its pointer in one transaction (MOD-3), then the event, then print. If the event cannot be written, the key is still printed and the failure goes to stderr with exit 1: the old key is gone already.

## Build steps

1. `args.rs`: `pub fn parse(argv: &[String]) -> Option<Invocation>`; pure. `pub enum Command { … }` with one variant per command; later packages add variants, one line in the table and one match arm.
2. `mod.rs`: `pub struct AdminContext { pool, env, keys, secrets, http, now }`, `pub struct AdminResult { text: String, json: serde_json::Value }`, `pub enum AdminError { Refused(String), Other(anyhow-free boxed error) }`, `pub async fn run(argv) -> ExitCode`.
3. `account.rs`: `by_email`, `by_email_or_id`.
4. The two commands. 5. The binary: five lines.

## Acceptance tests

TS cases: `admin/commands.test.ts`, `bot-email-policy.postgres.test.ts`, `admin/bot-webhook-key.test.ts`, `admin/bot-webhook-key.postgres.test.ts`.
1. Every usage error → exit 2, with an unreachable `DATABASE_URL`. (P1) 2. Flag before the words, flag twice, flag of another command. (P1) 3. `--json` gives one parsable line. (P3) 4. A database error: the stderr text contains neither the URL nor the password. (P4) 5. Two accounts whose addresses differ only by case → refused. (P5) 6. E-mail policy: limit 0, 1000, 1001, 01. (E1) 7. Allow twice → one entry, two events, the second with `changed: false`. (E3, E4) 8. The address changes while the command waits for the lock. (E2) 9. Webhook key: none, existing, rotate; the old key is refused by the webhook route afterwards, the new one works. (W3, W4) 10. Two starts at once. (W3) 11. Archived and unknown bot. (W1) 12. SIGTERM while waiting for the lock: exit 143, nothing changed. (P7)

## Traps

- `println!` after a closed pipe panics: write with `writeln!` and treat `BrokenPipe` as success.
- The key appears on stdout only. No log line, no event, no JSON field other than `key` contains it.
- Values in `"botEmailAllowedRecipients"` are compared exactly; normalise before E3.

## Open points

- TS has several programs (`admin.js`, `account-status.js`, `bot-email-policy.js`, `bootstrap-owner.js`, …). Here they are one. OPS-19 puts small scripts with the old names into the image, because the guides in `docs/` name them.
