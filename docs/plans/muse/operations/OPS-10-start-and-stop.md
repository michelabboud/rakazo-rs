# OPS-10 · What API and worker check, repair and wait for when they start and stop

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-20 (health and readiness routes), TOOL-13 (stop order of the worker), TOOL-14 (worker sweeps), CON-1 (saving an MCP server's secret), OPS-2 (runtime login), OPS-11 (`ContentKeys` with its list of keys; before it use `ContentKeyRing`) |
| Grade | **C**: rewrites stored sign-in tokens and tool secrets. Tests 1–12 exist before the run; deep review |
| Size | about 900 new lines |
| Files you may create or edit | new `bins/api/src/startup/{mod,checks,oauth_upgrade,mcp_args}.rs`, `crates/db/src/server_checks.rs`, `bins/api/tests/pg_startup.rs`, `bins/worker/tests/health_program.rs`; edit `bins/api/src/main.rs`, `bins/worker/src/main.rs` (argument, checks, unhandled panics), `bins/worker/src/health.rs` (only `pub` where needed) |
| Shared lines | `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: module lines |

## Scope

Checks and warnings at start · two repairs of old rows in the background · stopping the API in the right order · `--health-check` of both programs.

Not here, but started at the same place by its own package: list of the marketplace (CON-10 S9), `deployment_settings` row (BIL-9 U4), choice of the desktop's computers (TOOL-35 T35-5), left-over staging folders (TOOL-40 T40-6), the second listener (OPS-17), all hourly sweeps.

## Today in Rust

- `bins/api/src/main.rs`: settings → router → `app::prepare_postgres` (`app.rs:412`) → listen. Signals SIGINT, SIGTERM, SIGUSR2: up to 20 s for open requests, then 5 s for mail. An open stream uses up the 20 s.
- `bins/worker/src/main.rs`, `bins/worker/src/health.rs`: file `/tmp/rakazo-worker-health.json`, `worker_health_is_fresh` (136); no program reads it.
- `crates/auth/src/oauth_tokens.rs`: `seal_oauth_tokens` (276), `open_oauth_tokens_with_ts_secret` (337), `oauth_token_needs_sealing` (372).
- Neither program looks at the time zone, the row rights or the master keys.

## Tables

`account` (`accessToken`, `refreshToken`, `idToken`), `mcp_servers` (`args`, `hasArgs`, `secretId`), `secrets` (kind `mcp`), `space_keys`, catalogue tables.

## Behaviour

**A** = `apps/api/src/app.ts`, **I** = `apps/api/src/index.ts`, **D** = `packages/db/src/database/database-access.ts`, **F** = `packages/adapters/src/server/server-foundation.ts`, **T** = `packages/auth/src/token-storage.ts`, **M** = `apps/api/src/integrations/mcp-args-migration.ts`, **W** = `apps/worker/src/index.ts`.

### Checks, API and worker alike, after the pool and before the listener or the first claim

| Id | Rule | TS |
|---|---|---|
| K1 | Schema: `rakazo_migrate`'s start check (OPS-2 M6). It is the only one that stops the program. | new |
| K2 | Row rights, warning: the login's password no longer matches what `rakazo_migrate` registered: ``Background work across Spaces is blocked: DATABASE_URL's password changed since `rakazo_migrate` last ran. Run it again.`` Else, rights not enforced: `Row-level security is not enforced: the app connects as <role>, which <is a superuser / has BYPASSRLS / owns the tables>. Point DATABASE_URL at a runtime login and DATABASE_MIGRATION_URL at the owner (docs/self-host-configuration.md#database-roles).` With option A of OPS-1 (no policies) this check is left out. | D:277-303, 318-323; F:121-122 |
| K3 | Time zone of a session, warning: not matching `^(Etc\/)?(UTC\|UCT\|Universal\|Zulu\|GMT\|GMT[+-]?0\|Greenwich)$` (any case): `The database time zone is <zone>, so stored times are compared hours off. As the database owner, run ALTER DATABASE <db> SET timezone TO 'UTC'; if the <login> login has its own time zone, also run ALTER ROLE <login> SET timezone TO 'UTC'.` The check failing is itself only a warning. | D:306-316; F:123-124 |
| K4 | Master keys: distinct `masterKeyId` of `space_keys` that this process cannot open → **error** line `Stored space keys need master keys that are not configured` with the field `masterKeyIds`. The program starts: other spaces work. | F:140-144; `packages/db/src/encryption/content-keys.ts:504-518` |
| K5 | `ENCRYPTION_KEY` shorter than 32 characters or the example value, API only, warning: ``ENCRYPTION_KEY is shorter than 32 characters or still the example value, so stored credentials are weakly protected. It is still used because changing it makes them unreadable; new installs should use `openssl rand -hex 32` (docs/self-host-secrets.md).`` Not in development (`RAKAZO_ALLOW_DEV_SECRETS`). | `packages/core/src/node/secrets-guard.ts:76-81`; A:277-278 |
| K6 | Remote secret store not reachable (MOD-18): `Secret storage degraded; encrypted credentials remain available`. | F:135-136 |

### Repairs, API only, in the background after the listener is up

| Id | Rule | TS |
|---|---|---|
| R1 | Sign-in tokens: `account` rows with any of the three tokens, 100 per page by id. A token already sealed stays. Plain or in the older form → sealed as a new sign-in would store it; the id token by its own function. Write only if all three old values are still there. Failure: one error line `oauth token encryption upgrade failed`; sign-in keeps working, because reading accepts both forms. | T:46-90; A:521-523 |
| R2 | Arguments of local MCP servers: rows of `mcp_servers` with non-empty `args` and `organizationId` null, 100 per page by id. Read its secret's JSON, or `{}`; not an object → `Stored MCP credentials are not a JSON object`. `args` is put into it only if it has none. New secret of kind `mcp`; then in one transaction: the lock that CON-1 takes for this server's secrets; revision, `secretId` and stored text still as read, else leave it (concurrent); pointer to the new secret, `args = []`, `hasArgs = true`; the old secret is recorded for clean-up. | M:14-113 |
| R3 | Lines: `mcp server arguments encrypted` with `count`, when above 0. One failure: error with `mcpServerId`, continue. Whole repair failed: `mcp server arguments move failed`. | A:524-530; M:60-113 |
| R4 | Both look at the stop signal between two rows. Two API processes at once do no harm (conditional writes). | A:977-988 |

### Stopping

| Id | Rule | TS |
|---|---|---|
| E1 | First SIGINT or SIGTERM: no new connections; streams and web sockets are closed **at once**, ordinary requests get 20 s. | `apps/api/src/http/drain.ts:10-58`; I:58-79 |
| E2 | SIGUSR2 is the same for the API, except that a deploy has already started its successor. In TS the API runs chat turns and lets them end; in Rust only the worker runs them, so nothing more waits. | I:77-79 |
| E3 | Order: stop receiving from chat platforms that are polled → E1 → abort open device sign-ins and OAuth sign-ins → sweeps and repairs → push, mail and product events, 5 s together → pools. Whole stop ≤ 28 s: containers kill after 30. | A:963-997 |
| E4 | A second signal does not start a second stop and does not extend it. | I:59-66 |
| E5 | Worker: TOOL-13. Here only: a panic in a background task is logged with the task's name and ends the process with code 1 after the stop, unless its cause is a database outage (class as `rakazo_db::error` gives it); then the task is started again after 1 s, doubled up to 30 s. | W:347-364 |

### Programs' own health check

| Id | Rule | TS |
|---|---|---|
| H1 | `rakazo-worker --health-check`: reads the file of `WORKER_HEALTH_FILE`; exit 0 when `worker_health_is_fresh` (heartbeat ≤ 90 s, last sweep ≤ 300 s, jobs not down), else 1, also for a missing or broken file. No settings read, no database, no output. | `apps/worker/src/health-check.ts:1-10`; `health.ts:70-88` |
| H2 | `rakazo-api --health-check`: `GET http://127.0.0.1:<API_PORT>/health`, 4 s; 200 → 0, else 1. It replaces `curl` in the image. | `infra/compose/docker-compose.yml:603-608` |
| H3 | `--version` of both: `VERSION` and `GIT_SHA`. Any other argument: one line on stderr, exit 2. | new |

## Access

No route. K2 to K4 print names of roles and ids of keys, never a key, a password or an address.

## Transactions and order

K1 to K6 are reads. R1: one conditional update per row. R2: prepare the secret before the transaction, as MOD-3 says.

## Build steps

1. `server_checks.rs`: `row_security(pool)`, `time_zone(pool)`, `unreadable_master_keys(pool, keys)`, each with its text. 2. `oauth_upgrade.rs`, `mcp_args.rs`: `run(pool, deps, stop) -> Counts`. 3. `startup/mod.rs` runs K then, after listening, R. 4. Stop order. 5. Arguments.

## Acceptance tests

TS cases: `apps/api/src/integrations/mcp-args-migration.postgres.test.ts`, `apps/worker/src/health.test.ts`, `packages/db/src/database/{row-security.postgres,database-time-zone.postgres,database-access}.test.ts`.
1. Superuser, owner, runtime login, wrong registered password: texts of K2. 2. Database in `Europe/Berlin`, `Etc/UTC`, `GMT+0`. (K3) 3. A space key of another master key: one error line with its id, the server answers. (K4) 4. Tokens: plain, older form, sealed, mixed; afterwards all sealed and readable; a second run writes nothing. (R1) 5. A sign-in stores a new token while the page is processed: the new one stays. (R1) 6. Arguments with and without a secret; secret that already has `args`; secret changed meanwhile. (R2) 7. One broken secret among three: two moved, one error line. (R3) 8. Open event stream and SIGTERM: ended in under 2 s; a request of 3 s ends normally. (E1) 9. Two signals. (E4) 10. Mail still waiting at the stop is sent. (E3) 11. Panic in a task: exit 1; database down for 5 s: the process lives and the task runs again. (E5) 12. Health programs: fresh, old, missing file; API up, down. (H1, H2)

## Traps

- `axum`'s graceful shutdown waits for streams. They must watch the stop signal themselves; give the streams' handlers one `CancellationToken`.
- R1 must not touch rows whose tokens it cannot open: leave them and count them.
- Do not run K2 as the owner's login and then report the owner's rights: use the server's own pool.

## Open points

None.
