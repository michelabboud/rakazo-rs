# Operations, schema adoption, encryption, and operator CLIs

12 packages: 0 × A, 0 × B, 12 × C. Paths of TS files are relative to `/home/michel/projects/rakazo` unless a package names another root. All 12 packages are Grade C (database schema, runtime roles, encryption keys, operator commands, and data migrations): each requires its numbered acceptance tests before the run (written by Ari or Opus) and a deep review afterward.

*Skipped IDs:* `OPS-6` (account deletion) and `OPS-9` (`bootstrap`) were dropped as duplicates; those belong to [ACC-25](../account/ACC-25-delete-an-account.md) and [ACC-26](../account/ACC-26-first-load-of-the-app.md).

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [OPS-1](OPS-1-real-base-schema.md) | Real TS base schema (`0001_base.sql`), schema compare, template-DB test helper | C | 350 + SQL | foundation decision settled (runs before all Muse packages) |
| [OPS-2](OPS-2-migrate-program.md) | `rakazo_migrate` CLI, TS DB adoption, `0010`/`0011`, runtime RLS login, startup check | C | 1,100 | OPS-1 |
| [OPS-11](OPS-11-content-encryption-program.md) | `rakazo_content` (`status`, `migrate`, `decrypt`) and `CONTENT_ENCRYPTION` | C | 1,300 | OPS-2 |
| [OPS-13](OPS-13-keys-held-by-a-key-manager.md) | `MASTER_KEY_PROVIDER=aws-kms`, `wrapped:v1:…` env settings, `rakazo_wrap_env` | C | 1,000 | OPS-11, TOOL-47 (`sigv4.rs`) |
| [OPS-3](OPS-3-operator-program.md) | `rakazo_admin` binary/framework + `bot email-policy`, `bot webhook-key` | C | 650 | ORG-1, MOD-3, MEM-21 |
| [OPS-4](OPS-4-owner-and-password.md) | `rakazo_admin bootstrap-owner`, `account password-reset` | C | 650 | OPS-3, ACC-13 (`session_end.rs` E6) |
| [OPS-5](OPS-5-first-account.md) | `rakazo_admin first-account-link` + `POST /api/auth/first-account` | C | 500 | OPS-3, MTG-1 |
| [OPS-7](OPS-7-pause-a-space.md) | `rakazo_admin space pause\|resume\|status` | C | 600 | OPS-3, ORG-7, ORG-34, TOOL-8, TOOL-1, MEM-1 |
| [OPS-8](OPS-8-computer-messaging-plugin-commands.md) | `rakazo_admin computer delete`, `messaging`, `plugin review`, `signup-survey analytics-backfill` | C | 1,000 | OPS-3; TOOL-20/40/T2, MSG-1/MOD-3, CON-16/ACC-21, ACC-9 |
| [OPS-10](OPS-10-start-and-stop.md) | API/worker startup checks, background OAuth/MCP repairs, shutdown order, `--health-check` | C | 900 | OPS-2, OPS-11, ACC-20, TOOL-13, TOOL-14, CON-1 |
| [OPS-12](OPS-12-changing-keys-and-export.md) | `rakazo_content rotate`, `reencrypt`, `export`, plus vault/MCP/credential migration | C | 1,150 | OPS-11, OPS-10, ORG-16, MOD-3 (OPS-13 if KMS used) |
| [OPS-14](OPS-14-storage-migration-commands.md) | `rakazo_home_storage` (`home-storage`) and `rakazo_shared_storage` (`shared-storage`) | C | 550 | OPS-13, TOOL-40/41/42, TOOL-47/PAG-4, MSG-21 |

Independent tracks after `OPS-1` → `OPS-2`:
- Encryption & startup: `OPS-11` → `OPS-13` (also needs `TOOL-47`), `OPS-10`, `OPS-12` → `OPS-14` (also needs storage packages).
- Operator CLI (`rakazo_admin`): `OPS-3` → `OPS-4`, `OPS-5`, `OPS-7`, `OPS-8` (and `BIL-20`, `ORG-20`, `ACC-25` in their areas). Never edit `bins/api/src/admin/{mod,args}.rs` in parallel across those packages.

## Where everything is

| Program, command, route, responsibility | Package |
|---|---|
| `0001_base.sql` export from migrated TS DB, `schema_compare`, `pg_test_schema` DB templates | OPS-1 |
| `rakazo_migrate [--check]`, TS adoption, `0010_rust_tables.sql`, `0011_queue_triggers.sql`, `rakazo_app` runtime role, API/worker `ensure_current` | OPS-2 |
| `rakazo_admin` CLI host (`--json`, account lookup, signal shutdown) + `bot email-policy`, `bot webhook-key` | OPS-3 |
| `rakazo_admin bootstrap-owner`, `rakazo_admin account password-reset` | OPS-4 |
| `rakazo_admin first-account-link`, `POST /api/auth/first-account` | OPS-5 |
| `rakazo_admin space pause\|resume\|status` | OPS-7 |
| `rakazo_admin computer delete`, `messaging status\|set\|pause\|enable\|remove`, `plugin review\|resend-approval\|refresh-actions`, `signup-survey analytics-backfill` | OPS-8 |
| API/worker startup checks & repairs (`oauth_upgrade`, `mcp_args`), graceful shutdown order, `--health-check` | OPS-10 |
| `rakazo_content status\|migrate\|decrypt`, `CONTENT_ENCRYPTION` | OPS-11 |
| `rakazo_content rotate\|reencrypt\|export` (plus vault/credentials/MCP args migration) | OPS-12 |
| `MASTER_KEY_PROVIDER=aws-kms`, `wrapped:v1:…` env settings, `rakazo_wrap_env` | OPS-13 |
| `rakazo_home_storage` (`home-storage migrate\|localize`), `rakazo_shared_storage` (`shared-storage artifacts\|push-tokens`) | OPS-14 |

## Handed over

| What | To |
|---|---|
| Account deletion (`POST /api/auth/delete-user`, `rakazo_admin account delete`) | ACC-25 |
| `/rpc/bootstrap` | ACC-26 |
| `rakazo_admin credit-cap`, `computer-allowance`, `access grant`, `billing cancel\|refund\|analytics-backfill\|model-credit-requeue` | BIL-20 |
| `rakazo_admin account-status deactivate\|reactivate` | ORG-20 |
| Health/readiness HTTP routes (`/health`, `/ready`, etc.) | ACC-20 |
| Remote secret store (`MOD-18`), `deployment_settings` startup row (`BIL-9`), marketplace startup sync (`CON-10`), staging folder cleanup (`TOOL-40`) | their areas |

## Not yet packaged (future cutover / operator items)

- `space-transfer` (`rakazo_space_transfer`, noted in `OPS-3` and `OPS-1`), multi-node/second-listener coordination, and final TS-to-Rust `rakazo_queue_owner` cutover/cleanup (`OPS-21` mentioned in `OPS-1`/`OPS-2`) are cutover/post-porting tasks and not part of these 12 packages.
