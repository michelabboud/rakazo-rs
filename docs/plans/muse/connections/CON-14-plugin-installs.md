# CON-14 · Plugins: preview, install, change parts, remove, list

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1 (policy, names, organization items, secret rows, remove a server), CON-3 (`guarded_http`), CON-5 (`inspect_oauth_requirements`), CON-6 (endpoint check, `assert_not_in_organization`), MEM-24 (front matter reader), ORG-1 (change signals) |
| Grade | C — writes secrets, organization items and the tool permission of a space |
| Size | about 1,400 new lines without tests |
| Files you may create or edit | `crates/adapters/src/plugin_preview.rs`, `crates/adapters/src/plugin_order.rs`, `crates/adapters/src/plugin_reader.rs`, `crates/db/src/capability_installs.rs`, `crates/db/src/plugin_installs.rs`, `bins/api/src/rpc_plugins_pg.rs`, `bins/api/src/capability_dto.rs`, `bins/api/tests/pg_plugins.rs`, `crates/adapters/tests/fixtures/plugin_digests.json` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod plugin_order; pub mod plugin_reader;` · `crates/db/src/lib.rs`: the two modules · `bins/api/src/lib.rs`, `app.rs`, `pg_procedures.rs`: `capabilities/list`, `capabilities/pluginPreview`, `capabilities/pluginParts`, `capabilities/remove`, `capabilities/install` |

## Scope

Five procedures. `capabilities/install` gets its handler here with the branch for `kind: "plugin"`; every other kind answers BAD_REQUEST `This source cannot be added yet.` until CON-26 replaces that one line.

Not here: other kinds, presets, catalog search, device sign-in (CON-26); the plugin directory (CON-16); skills that a person writes (MEM-11).

## Today in Rust

- `crates/adapters/src/plugin_preview.rs` parses and fetches like TS: `parse_plugin_source` (188), `installs_in_part` (1236), `parse_plugin_directory` (1337), `fetch_github_repo` (1652), `preview_plugin_install` (2058). It stays. This package changes the order of files (D1), the reading of front matter (D4) and nothing else in it.
- `bins/api/src/plugin_preview_client.rs` is the reader for memory mode. The PostgreSQL path uses the new `plugin_reader.rs` on top of `guarded_http`.
- `bins/api/src/rpc_registry_fill.rs` has `marketplace: PluginMarketplaceService` with `mark_unreadable` / `clear_unreadable`. Build one shared service in `app.rs` state and use it from here and from CON-16.

## Tables

- `capability_installs`: `spaceId?`, `userId?`, `organizationId?`, `kind`, `name`, `source`, `version?`, `digest?`, `secretId?`, `config` jsonb, `allSpaces`, `createdAt`. No `updatedAt`.
- `capability_install_spaces`, `mcp_server_spaces` (`serverId`), `agent_skill_spaces` (`skillId`): `spaceId`, `userId`.
- `agent_skills`: `installId`, `source = 'plugin'`, `files` jsonb, `name`, `description`, `content`. Deleting an install deletes its skills and servers by the foreign key, but **not** the servers' secrets: remove servers first (R2).
- `mcp_servers`, `secrets` as in CON-1.

## Behaviour

`I` = apps/api/src/integrations/plugin-installs.ts, `C` = apps/api/src/routes/capabilities.ts, `P` = packages/adapters/src/integrations/plugin-connectors.ts, `V` = …/plugin-preview.ts.

### Same digest as TS

Installs saved by TS keep their digest, and adding a part later compares with it.

| Id | Rule | TS |
|---|---|---|
| D1 | Files and skills are ordered as `localeCompare` does. Compare two texts first by the position of each character in `` `space`_-,;:!?.'"()[]{}@*/\&#%`^+<=>|~$0123456789a…z`` where upper and lower case are equal; the shorter one first if it is the start of the other; if all are equal, the first place with different case decides, lower case first. Other characters: after `z`, by code point. | P:803-805 |
| D2 | `digest` = `sha256:` + hex of SHA-256 of the JSON text `[[path, content], …]`, where a companion file with a known blob has `blob:<sha>` instead of its content. | P:805-807, 823 |
| D3 | `legacy_digest`: the same with all contents, only if there are companions with a blob and none was left unfetched. | P:808-811 |
| D4 | Name and description of a skill come from the reader of MEM-24 (`rakazo_core::skills`), instead of the one-line reader in `plugin_preview.rs`. Reasons in `skipped` stay as they are. | P:453-534 |
| D5 | In the preview a companion's content is not loaded; path, size and blob come from the tree. For an install all contents are loaded. | P:957-959; C:414-419 |

### Reader

| Id | Rule | TS |
|---|---|---|
| F1 | Each request through `guarded_http`, HTTPS only, at most 5 redirects, the given byte limit. The header with the deployment's GitHub token (`PLUGIN_GITHUB_TOKEN`) is sent only to the host `api.github.com` and not after a redirect to another host. | P:170-189 |
| F2 | Public repositories on github.com only; errors as `fetch_github_repo` returns them. | exists in Rust |
| F0 | All fetching goes through `trait RepoSource { async fn fetch(&self, source: &PluginSource, options: &FetchOptions, signal) -> Result<RepoFiles, ReadError> }` in `plugin_reader.rs`, held once in the state of `app.rs` as `Arc<dyn RepoSource>`. This package gives `GitHubSource`. CON-16 wraps it with a second source for listed MCP servers, whose addresses start with `https://rakazo.com/mcp/`; until then such an address fails with `Listed MCP server not found`. | apps/api/src/integrations/plugin-submissions.ts:128, 156-174; apps/api/src/app.ts:716 |
| F3 | *Transient*: cancelled, timed out, or text with `HTTP 408`, `429`, `5xx`, `fetch failed`, `timed out`, `aborted`, or a failed name lookup or connection. | P:982-988 |

### Preview

| Id | Rule | TS |
|---|---|---|
| V1 | Order: fetch and parse, then check every server endpoint (CON-6 rule for a remote endpoint), then mark the source unreadable in the directory if the plugin installs only in part, else clear the mark. | C:412-425 |
| V2 | Servers without own headers are asked what their sign-in needs, 4 at a time: `oauthClientRequired: true` and `oauthAuthorizationServer` only when they apply. | C:427-438 |
| V3 | Answer: fields of the contract; `format` is `cursor`, `grok` or else `agent-plugins`; per skill name, description and sorted file paths; per server name, transport, endpoint and the **names** of its headers in the order of the file. Never a skill's text, never a header's value. | V:5-34 |
| V4 | `pinnedSource` = `<git url>@<sha>[#<subdir>]`, `installedSource` = `<git url>[#<subdir>]`. | C:442-443 |
| V5 | Any failure about the source: BAD_REQUEST `Could not preview a supported plugin from this repository`; one warning in the log; the source is marked unreadable unless the failure is transient. A cancelled request and an error of our own code (panic, storage) are not turned into this answer and mark nothing. | C:445-455; I:65-68 |

### Install

| Id | Rule | TS |
|---|---|---|
| N1 | A credential, or a `config` with any key: BAD_REQUEST `Plugin credentials must be configured per MCP server after installation`. Without `pluginDigest`: BAD_REQUEST `Preview and confirm the plugin before installing`. | I:386-395 |
| N2 | `organization: true`: the person must be owner or admin of the space's organization (CON-1 A3, else FORBIDDEN `Only organization admins can share items.`). Checked before loading. | I:396-398 |
| N3 | Load with contents. Failure: BAD_REQUEST `Could not load a supported plugin from this repository`. Digest equal neither to `digest` nor to `legacy_digest`: CONFLICT `Plugin content changed; preview and confirm again`. | I:70-89 |
| N4 | Parts: the wanted ones (default `connector`, `skills`) that the plugin has. None: BAD_REQUEST `Plugin has no supported skills or MCP servers`. | I:92-96, 400-405 |
| N5 | With servers: `assert_tool_allowed` (CON-1 P3) before any request to them. Then per server, in order and before the transaction: endpoint check; sign-in question as V2; the secret material for its headers, sealed. | I:100-135, 406-408 |
| N6 | Inside the transaction (limit 60 s), in this order: L1 locks; organization role again, changed → FORBIDDEN `Organization access changed.`; an install of kind `plugin` with the same source for this person in **any** space (or this organization) → CONFLICT `This plugin is already installed`; skill names (N7); install row; `allow_connected_tool("capability:<id>")` if there are servers; skills; servers. | I:413-471 |
| N7 | Personal only: each skill name must be free in all spaces of the person (`name_claims`, kind `skill`, all spaces), else CONFLICT `A plugin skill name is already in use`. | I:147-168, 440-445 |
| N8 | Install row: personal → space, person, `allSpaces` true; organization → only the organization, `allSpaces` false. `name` = trimmed input or the plugin's name; `source` as `installedSource`; `version` = the full commit sha; `digest`; `config` = the preview of V3 with the hints of V2, without V4's two fields, plus `requestedRef`, `subdir` (null if none), `parts`. | I:409-412, 446-462, 324-341 |
| N9 | Skill row: placement of the install, `name`, `description`, `content`, `files`, `source: "plugin"`, `installId`; a further-space row for each further space of the install. | I:178-207 |
| N10 | Server row: placement of the install; organization → `allBots` true, after `assert_not_in_organization(endpoint)`. Secret row kind `mcp`; its space is null if the install is in more than one space. `slug` = first 48 characters of the plugin's name + `-` + first 12 hex of SHA-256 of `<install id>:<index>`; `name` = `<plugin>: <server>` cut to 120; `description` = `Installed from plugin <plugin>`; `headers` = `{name: true}`; `enabled` true. A server that needs a registered client gets health `error` with the text `MCP_DYNAMIC_REGISTRATION_UNSUPPORTED` (constant of CON-5) and the time. | I:209-284 |
| N11 | A unique violation: CONFLICT `Plugin or skill is already installed`. | I:474-479 |
| N12 | Answer: install DTO; organization installs have `organization: true, manageable: true`, others `availability`. `secretConfigured` is false. | I:343-370 |

### Parts

| Id | Rule | TS |
|---|---|---|
| S1 | The install must be a plugin the person can use here, with version and digest, and for an organization the person must manage it: else NOT_FOUND `Plugin is not installed`. | I:505-518 |
| S2 | `parts` empty, or nothing left: the install is removed (R1–R3), answer `{install: null}`. | I:519, 528; C:478-480 |
| S3 | Stored parts: `config.parts` if it is a list of known parts, else both. A `config` that is no object fails the change. | packages/core/src/integrations/plugin-catalog.ts:464-472; I:520 |
| S4 | Adding loads the plugin from `<repo>@<version>[#subdir]` against the stored digest (N3, including `legacy_digest`). | I:484-487, 521-525 |
| S5 | Transaction (60 s): L1; organization role; the row read again; with new servers `allow_connected_tool`, then `assert_owns_spaces_allowing` for `capability:<id>`; the stored parts must still be the ones the plan was made from, else CONFLICT `Plugin changed. Reload and try again`. | I:532-556 |
| S6 | Then remove the servers (CON-1's removal inside the transaction, which also settles waiting cards) or the skills; add skills (N7 for the install's own placement, N9) or servers (N10). New rows get the install's placement, including its further spaces. | I:557-569 |
| S7 | `config`: the old one, over it the fresh preview if something was loaded, but the old `mcpServers` if no server was added; then `parts`. | I:570-588 |
| S8 | Unique violation: CONFLICT `A plugin skill name is already in use`. | I:595-599 |

### Remove and list

| Id | Rule | TS |
|---|---|---|
| R1 | `remove({id})` for every kind: personal install available here, or one of the organization. Not found → `{ok: true}` without a change. Organization install and not its manager → FORBIDDEN `Only the organization's owner and admins can do that` | C:67-81, 457-460 |
| R2 | Plugin: each server through CON-1's removal, then its skills, then the install. | C:82-92 |
| R3 | The install's own secret is deleted only if no other install names it and CON-1 A4 allows it. | C:93-102 |
| R4 | `list`: usable installs (CON-1 A1/A2 with the install tables). Organization items: `organization: true`, `manageable` = the person manages it; others `availability`. `config` that is no object reads as `{}` with one warning. `config` never contains a secret because none is written there. | C:228-248; I:312-322 |

## Access

All procedures need a member of the active space; guests see no organization items. After a change of an organization item: ORG-1's signal that its capabilities changed, after commit. Message events of removed servers are notified after commit.

## Transactions and order

- L1: `plugin` lock with the organization's id or the person's; with servers for an organization also `mcp-endpoints` with its id; then names; then the space policy; then tool slots; then rows. `remove` takes the managed organization first, then the person's `plugin` lock, then the organization's. (I:287-306; C:72-74)
- All requests to the network and all sealing happen before the transaction. A sealed secret is written inside it, so nothing is left over when it fails.
- Reading and writing rows of the person's other spaces (N6, N7, S6) needs the system context: the whole transaction is a `rakazo_db::system_tx` (see Database).

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- N6, N7 and S6 read other spaces: install, parts and remove are a `rakazo_db::system_tx` with person or organization in every statement; `list` and `preview` use `Tenant`.
- Order: install, its secret, servers' secrets, servers, skills, further spaces. `installId` deletes servers and skills with the install. `capability_installs.secretId` has **no** foreign key: delete that secret too.
- `capability_installs_ownership_check`: organization alone, or person and space. The partial index `capability_installs_organization_plugin_source_key` is on `(organizationId, source) WHERE organizationId IS NOT NULL AND kind = 'plugin'`; its violation is N11. Skill names: `agent_skills_spaceId_userId_name_lower_key`, and `agent_skills_organization_name_key` for an organization; a violation is S8.
- `updatedAt` of `mcp_servers` and `agent_skills` has no default: set it on insert and on update from the database clock.
- Restricted login test: install for a person in two spaces and for an organization; remove leaves no secret.

## Build steps

1. `plugin_order.rs` with the comparison and its tests; use it in `plugin_preview.rs`. 2. Fixture digests (test 1). 3. Reader. 4. Repository functions: list, remove. 5. Preview. 6. Install. 7. Parts.

## Acceptance tests

Must exist before the run: 1, 3–9.

1. Digests: five small plugins whose digest and legacy digest were computed by TS (paths with upper and lower case, `-`, `.`, `/`, a folder that is the start of another). The coordinator writes the fixture file before the run. (D1–D3)
2. Preview of a fake repository: partial plugin → mark; HTTP 503 → no mark; unsupported → mark and the text of V5. The answer contains neither a skill's text nor a header's value. (V1–V5)
3. Install with two servers (one with headers) and two skills: all rows, secret opened again gives the headers, slug from a fixed install id, permission of a space with a limited tool list. (N5–N10)
4. The same plugin a second time, also from another space, and twice at the same moment: one install. (N6, N11)
5. Organization: member, admin, role taken away between load and commit. (N2, N6)
6. A limited space and a person who is not its owner: refused, and no request was sent to the server. (N5)
7. Parts: add connector to a skills-only install made by TS's fixture; changed content → CONFLICT; two changes at the same moment → one gets S5's text. (S1–S8)
8. Remove: servers' secrets gone, a secret used by a second install stays, waiting approval card settled, install of another person untouched with `ok: true`. (R1–R3)
9. Organization install removed by a plain member: FORBIDDEN, nothing changed. (R1)
10. List in a second space, for a guest, and with a damaged `config`. (R4)

## Traps

- `BTreeMap` order is byte order; TS order is D1. The file list must be sorted by D1 right before hashing.
- The header order in V3 is the file's order; `PluginMcpServerEntry.headers` is a `BTreeMap`. Keep an extra list of names.
- 48 and 120 count UTF-16 units; never cut a surrogate pair into a lone half when writing.

## Open points

- Paths with characters outside ASCII can sort differently from TS. The result is the text of N3, not a wrong install.
