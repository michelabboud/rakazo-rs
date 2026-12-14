# Detailed PostgreSQL Work Packages (Muse & Ari)

These **306 work packages** (8 × A, 132 × B, 166 × C) cover the remaining TypeScript procedures, HTTP routes, background jobs, built-in bot tools, and operator CLIs needed to run `rakazo-rs` on PostgreSQL with parity to `/home/michel/projects/rakazo`.

- Master strategy and trial criteria: [../2026-12-13-areas-on-postgresql.md](../2026-12-13-areas-on-postgresql.md)
- Common execution rules, real-schema rules, and foundation contract: [00-common.md](00-common.md)
- Package template & planner brief: [01-template.md](01-template.md) · [PLANNER.md](PLANNER.md)
- Reference inventories: [procedures.txt](procedures.txt) · [http-routes.txt](http-routes.txt) · [jobs.txt](jobs.txt)

## Areas

| Area | Packages | Grades (A / B / C) | Primary focus |
|---|---|---|---|
| [account](account/README.md) | 25 | 1 / 7 / 17 | Call events/audit middleware, account preferences, API keys, approval rules, paired computers, devices, export/import, email, account deletion (`ACC-25`), `bootstrap` (`ACC-26`) |
| [billing](billing/README.md) | 20 | 0 / 1 / 19 | Credit ledger, model call metering, Stripe reads/writes/webhooks, billing accounts & trials, allowances, spending limits, payment wallet, purchases, paid services, billing CLI |
| [connections](connections/README.md) | 32 | 1 / 7 / 24 | MCP servers & assignments, lazy tool catalog (`CON-17`), OAuth broker/clients/tokens, connector runtime, Pipedream/DigitalOcean/Composio, plugins & marketplace, OpenAPI/GraphQL import |
| [meetings](meetings/README.md) | 19 | 1 / 9 / 9 | Named DB leases (`MTG-1`), workspace/personal calendars & sync, meeting providers/lifecycle/Q&A, voice providers & speech, in-chat calls, phone calls & live media |
| [memory](memory/README.md) | 32 | 2 / 21 / 9 | Sidebar pins (`MEM-1`), collections, memory docs & learning, Honcho/Hindsight/Serenity, compaction, skills & taught skills, memory/history/ticket tools, routines, watches, webhooks, activity list |
| [messaging](messaging/README.md) | 30 | 1 / 14 / 15 | Platform registry, Slack/Telegram/WhatsApp/Sendblue/Linq/Lark/Teams/Photon outbound/inbound/webhooks, team chat tools, email mailbox/inbound/outbound, push registrations, notifications & live status cards |
| [models](models/README.md) | 23 | 1 / 12 / 10 | Model catalog & servers, saved secrets (`MOD-3`), model connections & subscription OAuth, model roles, Anthropic/OpenAI/Google/chat-completions adapters, backup models, local CLI agent programs |
| [operations](operations/README.md) | 12 | 0 / 0 / 12 | Real TS base schema (`OPS-1`), `rakazo_migrate` & runtime RLS role (`OPS-2`), `rakazo_admin` CLI (`OPS-3`..`8`), startup/shutdown (`OPS-10`), content encryption/rotation/KMS (`OPS-11`..`13`), storage migration CLIs (`OPS-14`) *(OPS-6 & OPS-9 skipped: covered by ACC-25 & ACC-26)* |
| [organizations](organizations/README.md) | 33 | 0 / 14 / 19 | Roster/org change signals & security/audit rules (`ORG-1`), orgs/roles/invites, spaces/members/departures/deletion, groups, chat runs in both tables (`ORG-11`), stop/teardown (`ORG-34`), vault & password managers, protected browser, SCIM & account status |
| [pages](pages/README.md) | 20 | 1 / 11 / 8 | Pages CRUD/review/share, artifacts & image markup, render helper (`PAG-5`), web app/scripts/revisions/installed apps/live sources, web search/fetch (`PAG-12`..`13`), media providers & video/plot/product tools |
| [tools](tools/README.md) | 60 | 0 / 36 / 24 | Run tool framework (`TOOL-1`), approval gate (`TOOL-5`), `find_tool`/`use_tool` (`TOOL-4`), model loop & saved turns, helpers/bot-to-bot, computer leases/files/shell/screen/browser, sweeps/idle/retention, cloud agents, sandbox & object-storage providers |

## Foundation prerequisites (built before any package)

Per [00-common.md](00-common.md), Ari builds the shared foundation together with the real TS schema (`OPS-1`) before Muse or Ari executes area packages:

1. **Real base schema (`0001_base.sql`)** exported from the migrated TypeScript database (including foreign keys, checks, partial indexes, triggers, RLS policies, and `leases_fence_seq`), plus the template-database test helper.
2. **`rakazo_db::system_tx`**: shared system-context transaction helper replacing all plan-local `begin_system` / `enter_system` / `system_tx.rs` copies.
3. **Shared `RKZ01` (paused-space) check** for API handlers and worker jobs.
4. **Restricted-login PostgreSQL test fixture** (a non-owner role enforcing RLS).
5. **Empty `crates/model-access` crate** and workspace/path dependencies needed before area runs (`rakazo-contracts` in `crates/db` for `ACC-5`, `ACC-17`, `ORG-16`; `rakazo-db`/`rakazo-auth`/`rakazo-contracts` in `crates/adapters` for `CON-P0`/`MOD-1`; `serde_json` + `url` in `crates/core` for `TOOL-36`; `aws-lc-rs` in `crates/auth` for `TOOL-37`; empty `crates/computers` for `TOOL-20`; `infra/sandboxes/protected-browser/` copied before `ORG-28`).

## Shared-file serialization rules

Never run two packages in parallel when they modify the same shared file or module:

- **`bins/worker/src/dispatch.rs`**: `TOOL-1`, `TOOL-8`, `TOOL-9`, `TOOL-10`, `TOOL-39`, `TOOL-43`, `TOOL-13`, `BIL-13`, `MEM-8`, `MEM-10`, `MEM-12`, `MSG-7`, `MSG-22`, `MOD-3`, `MOD-10`, `MOD-12`, `ORG-14` (run `TOOL-1, 10, 8, 9, 39` first to split code out).
- **`bins/api/src/store_pg.rs`**: `ORG-11`, `ORG-12`, `ORG-13`, `ORG-30`, `ORG-31`, `TOOL-11`, `MTG-10`, `OPS-13`.
- **`bins/api/src/artifacts_pg.rs`**: `MEM-1` first, then `MEM-2`, `PAG-4`, `PAG-6`, `PAG-19` strictly one at a time.
- **`bins/api/src/admin/{mod,args}.rs`**: `OPS-3` first, then `OPS-4`, `OPS-5`, `OPS-7`, `OPS-8`, `BIL-20`, `ORG-20`, `ACC-25` sequentially.
- **`crates/db/src/space_policy.rs`**: `CON-1` and `ACC-6` (first creates, second extends).
- **`bins/api/src/public_api.rs` / `crates/db/src/public_tasks.rs`**: `CON-19` and C3 (`public_tasks` callbacks) never together.
- **`bins/api/src/rpc_orgs_pg.rs` / `crates/db/src/row_cascade.rs`**: `ORG-2..7, 18, 21` and `ORG-10, 22, 7, 21` sequentially within each file.
- **`bins/api/src/auth_store_pg.rs` / `auth_routes.rs`**: `ACC-13`, `ACC-21`, `ORG-20` on `auth_store_pg.rs`; `ACC-25`, `ORG-20` on `auth_routes.rs`.
- **`crates/db/src/billing/mod.rs` / `crates/adapters/src/billing/mod.rs` / `bins/api/src/billing_pg/mod.rs` / `bins/worker/src/billing/`**: serialize per `billing/README.md`.

## Consolidated open owner decisions

1. **Trial outcome first:** `MUSE1` (boards & tickets) runs after `T6` and the real-schema foundation land; its trial score decides which areas go to Muse vs Ari ([../2026-12-13-areas-on-postgresql.md](../2026-12-13-areas-on-postgresql.md)).
2. **Page compiler (`PAG-5`):** Node 24 helper process running the unchanged TS compiler (recommended ADR) vs full Rust rewrite (blocks `PAG-5`, `CON-28`, `CON-16`).
3. **Model subscription client identity (`MOD-7`, `MOD-8`, `MOD-20`):** Whether Rakazo may present itself as another program (Claude Code with a signed-in Claude account, GitHub Copilot as VS Code extension, or third-party public client IDs); default is **no**.
4. **New direct dependencies to vet before their packages run:**
   - WebSocket client with `rustls` (e.g. `tokio-tungstenite`) for `ACC-14`, `MTG-17`, `TOOL-55`, `TOOL-57`.
   - `md-5` in `crates/adapters` (`CON-21`), deflate/zip crate e.g. `flate2` (`ACC-19`, `ACC-20`), `hmac`/`sha1`/`sha2` in `crates/core` vs `crates/auth` (`ORG-24`), TOML parser (`MOD-26`), `reqwest` `http2` feature (`MTG-15`, `MSG-23`), Markdown parser (`MSG-25`), MIME/DKIM/HTML-to-text crates (`MSG-29`), AES-CBC for Lark (`MSG-9`), gRPC/Teams/Photon choices (`TOOL-54`, `MSG-30`), `regex` in `crates/adapters` (`MOD-24`).
5. **Runtime/external prerequisites before cutover:** Node/npm in production image for `npx` MCP servers (`CON-4`); S3/Azure object storage decision for existing `object:` artifacts (`PAG`); `mppx` live wallet wire format (`BIL-16..18`); Stripe test keys (`BIL-9`, `BIL-11`); live test workspaces for messaging/calendar/sandbox vendor SDKs (`TOOL-50..58, 61`, `MSG-5..13`).
