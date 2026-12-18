# Rakazo Rust RUNBOOK

Operator guide for the Rust binaries in this repository: build, run,
cut over from the TypeScript stack, back up, restore, and roll back.
Environment variable names are unchanged from TypeScript, so the same
`.env` that ran the TS stack points the Rust binaries at the same
services. Ports are unchanged too.

> Status at `checkpoint/0.1.4` plus the Wave 8 hardening pass: the
> cutover below is the supported path, but the final Wave 8 gate
> (full suite + topology + backup drill) is still pending. See
> "Known cuts and gaps" before scheduling a production cutover.

## Build

Prerequisite: Rust 1.98.1, pinned in `rust-toolchain.toml`. Nothing
else is needed at build time; there is no `node_modules`.

```bash
CARGO_BUILD_JOBS=4 cargo build --release --workspace
cargo test --workspace
cargo clippy --workspace -- -D warnings
```

Binaries land in `target/release/`:

| Binary | Crate | Role |
|---|---|---|
| `rakazo-api` | `bins/api` | HTTP API: `/health`, `/ready`, `/rpc/*`, `/api/auth/*`, `/api/v1/*`, thread SSE stream |
| `rakazo-worker` | `bins/worker` | Job claim/dispatch loop, run drain, routine tick, health heartbeat file |
| `rakazo-supervisor` | `bins/supervisor` | Sandbox computer supervisor (Docker or fake backend) |
| `rakazo-updater` | `bins/updater` | Self-update sidecar: plan/apply/rollback Compose deployments |
| `rakazo-cli` | `bins/cli` | Terminal client (`login`, `bots`, `chat`, `task`) against the public bot API |

## Run

All binaries read `.env` values from the process environment (export
them or use your service manager's env file — the binaries do not
parse a `.env` file themselves). `RUST_LOG` sets the log filter where
the binary uses `tracing_subscriber`'s env filter
(`rakazo-api`, `rakazo-worker`); logs are structured and secret-shaped
values are redacted by `crates/logging`.

### Render helper (PAG-5)

Page compilation, picture encoding, chart rendering and article
text extraction run in a Node 24 child process
(`render-helper/dist/main.mjs`, ADR-0003) spawned by the API and
worker. The service starts and stays ready without it; its calls
then fail as unavailable. Two variables point at it:

| Variable | Default | Meaning |
|---|---|---|
| `RAKAZO_RENDER_HELPER_DIR` | unset (helper off) | Directory holding `dist/main.mjs` and `node_modules` (the `render-helper/` tree). Ship both together in the image |
| `RAKAZO_RENDER_NODE` | `node` on PATH | Node 24 program; any other major version is refused |

The child gets an empty environment, Node's permission model
scoped to its own folder plus native addons for sharp, and a
512 MiB heap cap; a hung or crashed call kills and respawns it.
Rebuilding the bundle is a reviewed act:
`cd render-helper && npm install && npm run build` (installs the
exact pins in `package.json`, rebuilds `dist/main.mjs` and the
page-kit assets from the vendored TS sources — see
`render-helper/src/vendor/SOURCE.md`), then `npm run golden` to
refresh `crates/page-kit/tests/golden/golden.json`. The image
needs Node 24 beside the Rust binaries; a pure-Rust build does not.

### `rakazo-api` — port 3100

```bash
DATABASE_URL=postgres://rakazo_app:...@127.0.0.1:5432/rakazo \
  ./target/release/rakazo-api
```

| Variable | Default | Meaning |
|---|---|---|
| `API_HOST` | `127.0.0.1` | Bind address |
| `API_PORT` | `3100` | Bind port |
| `DATABASE_URL` | unset (degraded) | App database login (RLS-enforced role). Without it `/ready` answers 503 degraded instead of crashing |
| `WEB_ORIGIN` | `RAKAZO_WEB_ORIGIN`, then `http://127.0.0.1:5173` | Primary web client origin for browser session requests. Blank selects the fallback. An invalid HTTP(S) URL stops startup. Using the development default logs a warning |
| `RAKAZO_WEB_ORIGIN` | unset | Legacy alias used when `WEB_ORIGIN` is unset or blank. Blank uses the development default. An invalid HTTP(S) URL stops startup when this alias is selected |
| `BETTER_AUTH_URL` | Effective web origin for browser checks. `http://127.0.0.1:3100` for OAuth callbacks | Configures the authentication service's base URL and adds its origin for browser session requests. Blank uses the defaults. An invalid HTTP(S) URL stops startup |
| `API_URL` | `http://127.0.0.1:3100` when unset | Adds the API's origin for browser session requests. Blank adds no origin. A malformed or non-HTTP(S) URL is ignored with a warning |
| `RAKAZO_EXTRA_AUTH_ORIGINS` | none | Extra browser origins separated by commas or whitespace. Use bare HTTPS origins or bare HTTP origins on loopback or private networks. Invalid entries are ignored with a warning |
| `NODE_ENV` | unset | Exactly `production` omits the built-in Expo web development origins on loopback ports `8081` and `19006`. An unset or misspelled value keeps those origins enabled. With `RAKAZO_STORE=postgres`, every value except `development` and `test` requires `ENCRYPTION_KEY` and `BETTER_AUTH_SECRET` |
| `RUST_LOG` | `info` | Log filter |
| `SIGNUPS_ENABLED` | `true` | Set to `false` to close public registration. Existing accounts and accounts provisioned through the directory can still sign in. |
| `SIGNUP_ALLOWLIST` | unset | Comma-separated exact email addresses and domains prefixed with `@`. A domain entry matches that domain only. A nonempty list requires verified addresses for sessions, subject to the configured OpenID Connect (OIDC) bypass. Password sign-up with an allowlist requires outbound mail. |
| `AUTH_PASSWORD_ENABLED` | `true` | Set to `false` to turn off password sign-up, password sign-in, password reset, email-code sign-in, and passkeys. Startup requires a complete OIDC configuration in this mode. |
| `AUTH_RATE_LIMIT_ENABLED` | `true` | Enables client and email limits in every environment. Accepts `true`, `false`, `1`, or `0`, ignoring case and surrounding whitespace. Blank uses the default. Invalid or unreadable values stop startup. |
| `TRUSTED_PROXIES` | Loopback IPs on a host and `local-networks` in a container | Proxy IPs, CIDR ranges or hostnames, separated by commas or whitespace. `local-networks` expands to the API's attached interface networks. Use `none` alone to disable forwarding trust. Invalid entries stop startup. |
| `CLIENT_IP_HEADER` | `x-forwarded-for` | Header used for the forwarding chain reported by trusted proxies. Blank uses the default. Invalid names stop startup. |
| `ENCRYPTION_KEY` | unset | Key material for stored credentials and content. The API does not start without it, or with the development placeholder, when `NODE_ENV=production` or when `RAKAZO_STORE=postgres` runs without `NODE_ENV=development`, `NODE_ENV=test` or `RAKAZO_ALLOW_DEV_SECRETS=1`. Use the value of the existing installation: another key cannot read what is already stored |
| `ENCRYPTION_MASTER_KEYS` | unset | Optional ring of content keys. An invalid value stops startup wherever `ENCRYPTION_KEY` is required |
| `RAKAZO_ALLOW_DEV_SECRETS` | unset | `1` lets a PostgreSQL server start without the two secrets on a development machine. It has no effect with `NODE_ENV=production` |
| `BETTER_AUTH_SECRET` | unset | Session signing secret. Required wherever `ENCRYPTION_KEY` is, and when request limits are enabled with `RAKAZO_STORE=postgres`. All API instances that share a database need the same value for email quotas. |

For a closed server, temporarily set `SIGNUPS_ENABLED=true` and restart
the API to create the first account. To restrict that opening, also set
`SIGNUP_ALLOWLIST` to the intended email address. With password sign-up,
configure outbound mail and open the verification link in the browser
used for sign-up. Then sign in with the password you chose. In a different
browser, sign in with an emailed code instead. Once the account can sign
in, restore `SIGNUPS_ENABLED=false` and restart the API. Operators
who have configured OIDC can use it for the first sign-in instead.
On an open server, password sign-up signs the person in at once. With an
allowlist, sign-up returns without a session and the browser shows the
email instructions. Set the same `BETTER_AUTH_SECRET` on each API
instance so the sign-up cookie remains valid across instances.

Behind a reverse proxy, set `TRUSTED_PROXIES` to the addresses, narrow
network ranges, or hostnames of the proxies that report the chain. The
public-facing proxy should replace inbound forwarding values with the
client address it observed. Each trusted proxy inside that boundary
should append its observed peer. Set `CLIENT_IP_HEADER` if the proxies
use another header with the same address-list format. Container defaults
trust all attached networks, so configure an explicit list when any of
those networks are shared with other workloads. Hostnames resolve at
startup and refresh every 30 seconds. A failed refresh keeps the last
answer, and an unresolved name grants no trust until it resolves.

When publishing the API port directly from a container, set
`TRUSTED_PROXIES=none`. The API then uses the connection's peer address
and ignores forwarding headers supplied by clients.

Authentication limits return 429 with a retry delay in seconds in both
`Retry-After` and `X-Retry-After`. A cached refusal still returns 429 while
the counter store is down. Refusals are cached for at most 10 seconds.
A check that needs an unavailable counter store returns 503.

In PostgreSQL mode, every API instance checks the same `"rateLimit"`
table. The first check at least 60 seconds after startup or the start of
the last cleanup starts another cleanup. It removes expired rows in batches of
512 for up to two seconds and skips rows locked by other requests.

Each API process runs at most one password hash or check per available
logical CPU, with a minimum of one worker. A request that waits three
seconds for a worker returns 503 with `Retry-After`. Only invalid
credentials add a sign-in failure. A worker stays busy until its hash
or check ends, even if the request goes away.

Set `WEB_ORIGIN` (or its legacy alias `RAKAZO_WEB_ORIGIN`) to the public
web origin in production. It supplies the origin for default password
reset links in mail, the return destination for email verification, and
relative return targets. The verification endpoint itself uses
`BETTER_AUTH_URL`. If only `BETTER_AUTH_URL` is set, the web destinations
fall back to `http://127.0.0.1:5173`.

`RAKAZO_FIRST_ACCOUNT_SETUP=true` has no effect in this server. The API
logs an error naming the setting at startup.

An active account created by the directory can use a matching, verified
OIDC address for its first sign-in, including accounts provisioned before
the API tracked first sign-ins. An account that has already signed in
must link a new provider from account settings.

Non-Unicode values for `RAKAZO_EXTRA_AUTH_ORIGINS` or `NODE_ENV` stop startup.

API shutdown allows up to 20 seconds for HTTP requests and then up to
5 seconds for authentication mail. Configure the process manager to
allow at least 25 seconds total before forcing the API to exit.

In PostgreSQL mode, the API creates missing personal home spaces before it
starts listening. A skipped account still lacks a home. Use the user ID and
error class in the startup log to investigate, fix the underlying data or
restore the required encryption key, then restart an instance to retry. After
a rolling upgrade, restart any upgraded instance once more to give homes to
accounts an old server created during the rollout.

Health checks: `GET /health` is liveness (`{"ok":true}`, always 200).
`GET /ready` probes Postgres with a 1500 ms deadline: 200 when the
database answers, 503 with `{"ok":false,"degraded":...,"database":"unreachable"}`
otherwise. Point your load balancer at `/ready`, not `/health`, to
keep a database-less instance out of rotation. A malformed
`DATABASE_URL` also leaves `/ready` degraded while `database_url`
stays set, so check the startup logs if `/ready` is stuck at 503.

### `rakazo-worker` — no HTTP port

```bash
DATABASE_URL=postgres://rakazo_app:...@127.0.0.1:5432/rakazo \
  ./target/release/rakazo-worker
```

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | unset | Job-queue database login; falls back to `TEST_DATABASE_URL` when unset |
| `WAKEUP_DRIVER` | `graphile` | `memory` selects the in-memory queue twin (tests/dev); anything else selects the Postgres lease queue when a database URL is present |
| `DB_POOL_MAX` | `8` | Queue pool size; the Postgres path refuses to boot below 6 (TS parity) |
| `RUN_DRAIN_ENABLED` | unset | Exactly `true` enables run draining on shutdown |
| `AGENT_RUNTIME` | unset | `scripted` selects the deterministic fake runtime; otherwise Pi when a model key resolves, scripted-with-warning as a loud fallback |
| `TEST_DATABASE_URL` | unset | Fallback database URL (also preserves the current gated-test pattern, see below) |

With no database URL the worker logs a warning and falls back to the
in-memory queue: jobs do not survive a restart. Treat that warning as
a misconfiguration in production. Liveness is the heartbeat file
`/tmp/rakazo-worker-health.json`, rewritten every 30 s (fresh within
90 s); Docker health checks should run the equivalent of the TS
`health-check.ts` freshness rule against it. The file is unlinked on
clean shutdown.

### `rakazo-supervisor` — port 7091

```bash
SANDBOX_SUPERVISOR_TOKEN=$(openssl rand -hex 32) \
  ./target/release/rakazo-supervisor
```

| Variable | Default | Meaning |
|---|---|---|
| `SUPERVISOR_HOST` | `127.0.0.1` | Bind address |
| `SUPERVISOR_PORT` | `7091` | Bind port |
| `SANDBOX_SUPERVISOR_TOKEN` | required outside dev | Bearer token; at least 32 chars, must differ from `BETTER_AUTH_SECRET` and `SCREEN_PROXY_SECRET`, never a known placeholder |
| `DATA_DIR` | `./data` | Host directory for computer state; protected from computer mounts |
| `DOCKER_SOCKET` / `DOCKER_HOST` | platform default | Docker endpoint for the real backend; unset/`fake` backends run without Docker |
| `SANDBOX_CONTROL_VIA_LOOPBACK` | unset | `true` publishes a loopback control port |
| `SANDBOX_COMMAND_TIMEOUT_MS` | provider default | Per-command timeout for the fake backend |

Dev exception: with `RAKAZO_ALLOW_DEV_SECRETS=1` or
`NODE_ENV=development|test`, a missing token falls back to the TS dev
placeholder. Never set that on a real host.

### `rakazo-updater` — port 7092

```bash
RAKAZO_DEPLOY_DIR=/srv/rakazo \
RAKAZO_UPDATER_TOKEN=$(openssl rand -hex 32) \
  ./target/release/rakazo-updater
```

| Variable | Default | Meaning |
|---|---|---|
| `RAKAZO_DEPLOY_DIR` | required, absolute | Deployment directory Compose paths resolve from; the updater refuses a relative path |
| `RAKAZO_UPDATER_TOKEN` | required (dedicated secret) | Bearer token for `/state /plan /apply /rollback` |
| `RAKAZO_UPDATER_HOST` | `127.0.0.1` | Bind address |
| `RAKAZO_UPDATER_PORT` | `7092` | Bind port |
| `RAKAZO_IMAGE` | official server image | Application image the updater pulls and recreates |
| `RAKAZO_COMPUTER_IMAGE` | official computer image | Managed computer image |
| `RAKAZO_COMPOSE_FILE` | `infra/compose/docker-compose.prod.yml` | Compose files inside the deploy dir, separated by `COMPOSE_PATH_SEPARATOR` (default `:`) |
| `RAKAZO_UPDATE_SERVICES` | built-in recreate set | Extra services to pull/recreate; must never contain `updater` itself |
| `RAKAZO_AUTO_UPDATE_INTERVAL_HOURS` | `0` (disabled) | `1`–`168` enables scheduled stable updates; scheduled applies also require the official images and refuse until runtime-state verification lands (manual apply/rollback still work) |

Routes: `GET /health`, `/state`, `/plan`, `POST /apply`, `/rollback`,
all behind the bearer token except `/health`. The updater flips the
`current` release symlink in `RAKAZO_DEPLOY_DIR` and recreates the
Compose services; move the updater itself deliberately by changing
its own image tag and restarting it, exactly as with the TS sidecar.

### `rakazo-cli` — no port

```bash
./target/release/rakazo-cli login --url https://your-host --key rkz_...
./target/release/rakazo-cli bots
./target/release/rakazo-cli chat <bot> "hello"
./target/release/rakazo-cli task create <bot> "do the thing" --wait
RAKAZO_URL=https://your-host RAKAZO_API_KEY=rkz_... \
  ./target/release/rakazo-cli task get <task-id>
```

`login` saves the server and API key under the XDG config dir;
`RAKAZO_URL` and `RAKAZO_API_KEY` override the saved login per
invocation. `--json` prints one machine-readable object; a failed or
cancelled task exits 1 so scripts see the failure. `<bot>` is a bot id
or exact name.

### Database roles (shared with TS)

`crates/db` resolves the same three logins as the TS stack:
`DATABASE_URL` (app role, RLS-enforced),
`DATABASE_MIGRATION_URL` (migration owner, falls back to
`DATABASE_URL`), and `REALTIME_DATABASE_URL` (realtime LISTEN pool,
falls back to `DATABASE_URL`). If one URL serves both app and
migrations, startup logs the TS `SINGLE_DATABASE_URL_WARNING` and RLS
is not enforced — set the two roles before production cutover. The
schema is the exported base DDL in `crates/db/migrations/0001_base.sql`
(182 tables from the TS Prisma schema); the Rust queue tables and
RLS policies ship with `crates/db`. Postgres is the only datastore:
queue and realtime stay on it, no Redis.

## Migration cutover (TS → Rust, same `.env`)

The TS and Rust stacks share one Postgres database, one `.env` file,
and the same ports and secrets. Cutover is a process swap, not a data
migration. Work through the steps in order; do not run both stacks'
writers against the same database at once.

1. **Back up first.** Take a verified backup (next section) and keep
   the pre-cutover snapshot until rollback is no longer needed.
2. **Build and stage.** Build the release binaries on the target host
   (`CARGO_BUILD_JOBS=4 cargo build --release --workspace`) and place
   them where the service manager expects them. Do not start them yet.
3. **Check the environment.** Confirm the target `.env` carries
   `DATABASE_URL` (app role), `DATABASE_MIGRATION_URL` (owner role),
   `REALTIME_DATABASE_URL` if used, `BETTER_AUTH_SECRET`,
   `SCREEN_PROXY_SECRET`, `SANDBOX_SUPERVISOR_TOKEN` (dedicated, 32+
   chars), `RAKAZO_UPDATER_TOKEN`, and `RAKAZO_DEPLOY_DIR` for the
   updater. Secrets keep their TS names and values: sealed-box
   ciphertext (`rkz1:` format) decrypts identically in Rust, and
   `rkz_` API keys are hash-only in both stacks, so existing keys keep
   working.
4. **Stop TS writers.** Stop the TS worker first (let in-flight runs
   drain; `RUN_DRAIN_ENABLED=true` waits for them), then the TS API,
   then the TS supervisor. Stop bot computers and any other process
   writing to the database or the `data/` tree.
5. **Start Rust in dependency order.**
   - `rakazo-worker` — confirm the log shows the Postgres lease queue
     (not the in-memory fallback warning) and
     `/tmp/rakazo-worker-health.json` goes fresh within 30 s.
   - `rakazo-api` — confirm `GET /ready` returns 200. A 503 here means
     the database login or URL is wrong; fix it before admitting
     traffic.
   - `rakazo-supervisor` — confirm it answers on 7091 with the bearer
     token.
   - `rakazo-updater` — confirm `/health` answers on 7092 and `/state`
     reports the current release.
6. **Smoke test.** Sign in through the web client, open a chat, send a
   message, and watch the reply stream (`threads.subscribe` SSE). Run
   one CLI round trip (`rakazo-cli task create <bot> "..." --wait`)
   against the scripted or Pi runtime. Create a routine and a task
   board card if those surfaces matter to your install.
7. **Admit traffic.** Point the reverse proxy / load balancer at the
   Rust API port and mark the worker healthy in your supervisor.
   Watch logs for `violates row-level security` or
   `without a tenant or system context` lines: they mean a request ran
   without tenant context and should be reported, not ignored.

Notes on shared state:

- **Jobs:** unfinished TS queue rows are claimed by the Rust worker
  under the same job names and payloads. Rows the Rust worker does
  not know yet are acked with a warning, not failed (see gaps below).
- **Sessions and keys:** existing Better Auth sessions, API keys, and
  passkeys live in the same tables; users stay signed in across the
  swap when `BETTER_AUTH_SECRET` is unchanged.
- **Files:** `DATA_DIR` (supervisor) and the app `data/` tree keep
  their paths. Do not move them during cutover.
- **Schema:** do not run TS Prisma migrations and Rust migrations
  against each other mid-cutover. The exported base schema is a
  snapshot of the TS schema; if the TS database has newer migrations,
  re-export (`scripts/export-schema.sh`) before cutover.

## Backup and restore

There is no Rust backup binary; backup is a database-and-files
procedure, identical in shape to the TS one (`scripts/backup.sh` /
`scripts/restore.sh` in the TS checkout, and the production
`backup-prod.sh` systemd timer). Postgres custom-format dumps plus
the `data/` tree are the unit of recovery.

Take a backup:

```bash
pg_dump -Fc -d "$DATABASE_URL" -f "rakazo-$(date +%Y%m%d-%H%M%S).dump"
tar -czf "appdata-$(date +%Y%m%d-%H%M%S).tgz" data/
```

Production shape (from the TS deployment): nightly timer, dumps under
`/var/backups/rakazo` with `0600` files, keep 3 local, age-encrypt,
copy offsite with rclone (14 kept offsite), and drill restores on a
scratch host. Local snapshots alone do not survive losing the host.

Restore:

1. Stop every writer: Rust API, worker, supervisor, bot computers.
2. Create or empty the target database. The SQL import runs in one
   transaction and stops on the first error; conflicts with existing
   tables fail the restore rather than merging.
3. Restore the dump (`pg_restore -d "$DATABASE_URL" rakazo-<stamp>.dump`),
   then replace `data/` with the archived tree. Files absent from the
   snapshot must not remain in the active tree.
4. Restart worker, API, supervisor in that order and re-run step 6 of
   the cutover smoke test before admitting traffic.

A failure after the SQL commit cannot roll back the database
automatically: leave the stack stopped, preserve both trees, and
recover a matching database before moving anything back. Keep the
pre-restore backup until the restored stack passes smoke tests.

Drill requirement (Wave 8 gate): a queued run must survive a worker
restart, and a restore drill must prove a backup actually restores.
Run both before declaring a host cut over.

## Rollback (point TS back)

Rollback is the cutover in reverse because the database, `.env`, and
file trees are shared. It is safe only while both stacks write the
same schema; once a stack has run migrations the other does not know,
restore the pre-cutover backup instead (see below).

1. **Stop admitting traffic.** Point the proxy back at nothing (or a
   maintenance page) so no new sessions start mid-swap.
2. **Stop Rust writers in reverse order.** Stop `rakazo-api`, let the
   worker drain (`RUN_DRAIN_ENABLED=true`; in-flight runs finish or
   are fenced, never silently dropped), then stop `rakazo-worker`,
   `rakazo-supervisor`, and bot computers.
3. **Restart the TS stack on the same `.env`.** Same ports
   (3100/7091/7092), same `DATABASE_URL` roles, same secrets. Confirm
   TS `/ready` returns 200 and the TS worker health file goes fresh
   before re-admitting traffic.
4. **Smoke test the TS stack** exactly as in cutover step 6 (sign-in,
   chat reply, one routine or task), then re-admit traffic.
5. **Keep the Rust binaries staged.** Do not delete logs, health
   files, or the pre-cutover backup until the incident that forced
   rollback is understood.

If the Rust stack ran a migration, encrypted new content, or wrote
rows the TS stack cannot read, do not roll the processes back onto
that database. Restore the pre-cutover backup (previous section),
then start TS against the restored database. When in doubt, restore:
a process rollback onto an incompatible schema corrupts quietly,
while a restore is loud and complete.

To roll the updater back on its own: `POST /rollback` redeploys the
previously cached release; the updater never recreates itself during
an apply, so its own binary moves only by deliberate restart with a
new image tag (see `rakazo-updater` above).

## Tests and gated Postgres tests

Offline tests need no services: `cargo test --workspace`. Tests that
need a real Postgres are gated on `TEST_DATABASE_URL` and skip-pass
when it is unset, following the
`crates/db/tests/queue_pg_postgres.rs` pattern. To run them:

```bash
TEST_DATABASE_URL=postgres://rakazo_test:...@127.0.0.1:5432/rakazo_test \
  CARGO_BUILD_JOBS=4 cargo test --workspace
```

The ignored API tests use a disposable test database. Run them with
`cargo test --locked -p rakazo-api -- --ignored`, `TEST_DATABASE_URL`
and any non-empty `BETTER_AUTH_SECRET`: the sign-in limits are on and
need it. Counters live in the database, so give each test a fresh one,
or set `AUTH_RATE_LIMIT_ENABLED=0` when several tests share a database.

A skip-pass means "not run", never "passed against a live database".
The Wave 8 gate requires the gated tests to actually run against a
disposable Postgres 18 before cutover is declared done.

## Known cuts and gaps

Recorded cuts (deliberate, re-confirmed for Wave 8; see
[docs/02-workflows.md](docs/02-workflows.md) §G):

- **Exact app** (`.contract` DSL experiment): no Rust twin in v1.
- **Page-kit JavaScript compiler:** pages keep their data model and
  validation in `crates/page-kit`; the JS compile step is cut.
- **Marketing site** (`apps/www`): stays a static site; not part of
  the Rust server.

Known gaps at `checkpoint/0.1.4` carried into Wave 8 hardening (full
list in [docs/wave7-contract-gaps.md](docs/wave7-contract-gaps.md);
re-run that inventory before relying on counts):

- **RPC coverage:** of 388 client-called procedures, 25 were
  implemented, 1 partial (`threads.subscribe`), and 362 missing
  (typed 404) at the Wave 7 snapshot. Unimplemented procedures fail
  loudly with a typed 404; they never return fabricated data.
- **Envelope findings F1–F6:** error envelope `json` wrapping,
  `threads.subscribe` request/frame envelopes, error `data` field,
  validation message wording, and the production `ActorResolver`
  wiring for the signed-in guard. Streaming clients depend on
  F1/F3 being fixed; shape tests pin them.
- **In-memory stores:** the Wave 7 `rpc_bts`/`rpc_rrsm` stores, the
  auth-routes session store, and the worker run/routine stores are
  in-memory at the checkpoint; Postgres swaps are the Wave 8 work.
  Until they land, restarts lose that state — the worker queue itself
  is already Postgres-backed when `DATABASE_URL` is set.
- **Worker background loops:** no reconciler/leadership loop or
  realtime `runs:ready` handoff yet; unregistered jobs are acked with
  a warning instead of failing the queue.
- **Updater scheduled verification:** computer-image caching/pruning
  and scheduled-run runtime verification are deferred by name;
  scheduled applies refuse, manual apply/rollback work.
- **API boot parity:** TS connection tracking, run drain on the API
  side, and the dual ingress listener are deferred; shutdown is plain
  Axum drain on SIGINT/SIGTERM.
- **Rust-only extras:** a few procedures with no TS contract
  counterpart (`bots/delete` alias, `spaces/get`, `runs/get` family)
  exist offline; keep-or-drop is an integrator decision before
  cutover.

## Release checklist (Wave 8 gate)

- `cargo build --workspace`, `cargo test --workspace` (including
  gated Postgres tests with `TEST_DATABASE_URL` set), and
  `cargo clippy --workspace -- -D warnings` green.
- Topology drill: a queued run survives a worker restart.
- Backup drill: a backup restores onto a scratch host and passes the
  smoke test.
- Cut list above re-confirmed in writing with the owner.
- Version bump in `VERSION`, tag `checkpoint/<VERSION>`, changelog
  entry in [CHANGELOG.md](CHANGELOG.md).
