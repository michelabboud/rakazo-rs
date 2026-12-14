# Tool connections: MCP servers, apps, added sources, plugins, the bots' own MCP endpoint

32 packages: 1 × A, 7 × B, 24 × C. For a C package the tests named under "Must exist before the run" are written first and must fail first; a deep review follows. The area is mostly C because it holds credentials of people, decides whose account a bot uses, or gives a program access. CON-3 and CON-21 are B with a deep review after the run.

## Preparation by the coordinator: CON-P0

Not a Workflow run. One commit before CON-1, CON-3 and CON-21. It is the only change of dependencies in this area.

1. `crates/adapters/Cargo.toml`: path dependencies `rakazo-db`, `rakazo-auth`, `rakazo-contracts`; from the workspace what is missing of `sqlx`, `getrandom`. No new crate in `Cargo.lock`. Check that neither `rakazo-db` nor `rakazo-auth` depends on `rakazo-adapters`.
2. `md-5` as a direct dependency of `crates/adapters` for the file upload of CON-21 (the provider asks for an MD5 of the file). This is a new direct dependency: it needs the owner's check of dependencies first. Without it CON-21 is done without file arguments.
3. `ring` stays where it is (`bins/api`): CON-29 to CON-32 and CON-19 use it there.

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [CON-17](CON-17-lazy-tool-catalog.md) | Shape of a connected tool; the catalog instead of more than 20 tools | B | 900 | nothing |
| [CON-1](CON-1-mcp-server-rows.md) | MCP servers: who sees and changes them, Space policy; list, agents, remove | C | 1,400 | P0, T3, T6, TOOL-1 |
| [CON-3](CON-3-mcp-remote-client.md) | MCP client over HTTP | B | 1,450 | P0, TOOL-1 |
| [CON-4](CON-4-mcp-local-servers.md) | MCP servers as local processes | C | 750 | CON-3 |
| [CON-5](CON-5-mcp-oauth-broker.md) | Sign-in at MCP servers, renewing tokens | C | 1,500 | CON-1, 3 |
| [CON-2](CON-2-mcp-assignments.md) | Which bot has which server; the card's answers | C | 800 | CON-1, T5 |
| [CON-7](CON-7-mcp-connector-runtime.md) | The MCP tools of a bot, one call, health; test, tools | C | 1,400 | CON-1, 3, 4, 5 |
| [CON-6](CON-6-mcp-add-and-sign-in.md) | Add a server, sign in, default clients | C | 1,100 | CON-1, 2, 5, 7, ORG-1 |
| [CON-8](CON-8-mcp-server-edit.md) | Edit a server, more accounts; old arguments into the secret | C | 1,250 | CON-1, 5, 6 |
| [CON-9](CON-9-availability.md) | In which spaces an item is | C | 750 | CON-1, 5 |
| [CON-10](CON-10-connector-registry-and-settings.md) | Trait and registry of app connectors; provider settings | C | 1,000 | P0, CON-17 |
| [CON-12](CON-12-connection-cleanup-and-revoke.md) | End a connection; three jobs | C | 1,300 | CON-10, ORG-1 |
| [CON-11](CON-11-connection-sign-in.md) | Begin and complete a connection, also for an organization | C | 1,300 | CON-10, 12, CON-1 |
| [CON-24](CON-24-connection-lists.md) | List, directory, rename, tools of an app | B | 700 | CON-10, 11, 17 |
| [CON-20](CON-20-composio-accounts.md) | Composio: accounts | C | 1,400 | CON-10 |
| [CON-21](CON-21-composio-tools.md) | Composio: tools | B | 1,300 | CON-20, 17, P0 |
| [CON-13](CON-13-pipedream-digitalocean.md) | Pipedream, DigitalOcean | C | 1,300 | CON-3, 10, 17, 21 |
| [CON-25](CON-25-connected-calendars.md) | Google and Outlook calendars through Composio | B | 700 | CON-20, MTG-10 |
| [CON-27](CON-27-import-api-and-graphql.md) | Read an OpenAPI or GraphQL source | B | 1,450 | CON-3, MEM-24 |
| [CON-14](CON-14-plugin-installs.md) | Plugins: preview, install, parts, remove | C | 1,400 | CON-1, 3, 5, 6, MEM-24, ORG-1 |
| [CON-15](CON-15-added-sources-in-a-run.md) | Tools of added sources | C | 1,000 | CON-1, 3, 7, 17, 27 |
| [CON-26](CON-26-add-sources-and-device-sign-in.md) | Add MCP, API, GraphQL and skill sources; presets; device sign-in | C | 1,100 | CON-1, 10, 14, 27 |
| [CON-18](CON-18-connected-tools-in-a-run.md) | Connected tools in a run, app card, reconnect card | C | 1,300 | CON-7, 10, 15, 17, 24; TOOL-1, 2, 4, 5, 37; PAG-19 |
| [CON-23](CON-23-connect-app-and-mcp-tools-of-a-bot.md) | Bot tools `connect_app`, `add_mcp_server`, `remove_mcp_server`; app search | C | 900 | CON-6, 18, 26 |
| [CON-16](CON-16-marketplace-and-review.md) | Plugin directory and review | B | 1,300 | CON-3, 6, 14 (PAG-5 for one rule) |
| [CON-22](CON-22-plugin-submission-routes.md) | Public routes for submitted plugins | C | 1,000 | CON-14, 16 |
| [CON-28](CON-28-plugin-share-picture.md) | Share picture | A | 350 | CON-22, PAG-5 |
| [CON-29](CON-29-mcp-oauth-keys-and-clients.md) | Sign-in server: keys, description documents, registration | C | 1,150 | nothing |
| [CON-31](CON-31-mcp-client-documents.md) | Sign-in server: clients named by a web address | C | 800 | CON-29 |
| [CON-19](CON-19-bots-mcp-endpoint.md) | `/api/mcp`; connected clients of a person | C | 1,150 | CON-29, 31 |
| [CON-30](CON-30-mcp-oauth-authorize.md) | Sign-in server: authorize, consent | C | 900 | CON-29, 31 |
| [CON-32](CON-32-mcp-oauth-tokens.md) | Sign-in server: tokens | C | 1,300 | CON-19, 29, 30, 31 |

Four lines that can run side by side: MCP (1, 3, 4, 5, 2, 7, 6, 8, 9) · apps (10, 12, 11, 24, 20, 21, 13, 25) · sources and plugins (27, 14, 15, 26, 16, 22, 28) · the bots' own endpoint (29, 31, 19, 30, 32). The endpoint line needs nothing from the others. `/api/mcp` with API keys works after CON-19. Sign-in needs all five: do not deploy the description documents of CON-29 before CON-32 is in, or clients start a sign-in that cannot end.

## Where everything is

| Item | Package |
|---|---|
| `availability/{chooseForSpace, items, set}` | CON-9 |
| `capabilities/{list, pluginPreview, pluginParts, remove}`, `capabilities/install` for plugins | CON-14 |
| `capabilities/install` for other kinds, `{sourcePresets, catalogSearch, deviceFlow/begin, deviceFlow/poll}` | CON-26 |
| `connections/{begin, beginForOrganization, complete, reconnectOrganization}` | CON-11 |
| `connections/{catalog, list, rename, tools}` | CON-24 |
| `connections/revoke` | CON-12 |
| `integrationSetup/{get, save}` | CON-10 |
| `marketplace/{catalog, review, skillDirectorySearch, submissionCounts, submissions}` | CON-16 |
| `mcp/servers/{list, agents, remove}` | CON-1 |
| `mcp/servers/{create, createForBots, createForOrganization, connect}`, `mcp/oauth/{begin, complete, disconnect}`, `mcp/defaultClients/{get, save, remove}` | CON-6 |
| `mcp/servers/{update, save, addAccount}` | CON-8 |
| `mcp/servers/{test, tools}` | CON-7 |
| `mcp/assignments/{all, approve, dismiss, list, replace}` | CON-2 |
| `mcpClients/{list, disconnect}` | CON-19 |
| `mcpConsent` | CON-30 |
| Routes `plugin-submissions` (preview, submit, approved, share page), `integration-claims`, `integration-claims/confirm` | CON-22 |
| Route `plugin-submissions/{id}/share.jpg` | CON-28 |
| Route `/api/mcp` | CON-19 |
| Description documents, `/api/auth/jwks`, `/api/auth/oauth2/register` | CON-29 |
| `/api/auth/oauth2/authorize` | CON-30 |
| `/api/auth/oauth2/{token, introspect, revoke}` | CON-32 |
| Jobs `connection.cleanup`, `connection.hosted-sign-in-cleanup`, `connection.organization-cleanup` | CON-12 |
| Start-up pass for old MCP arguments | CON-8 |
| Bot tools of connectors; `<prefix>_search_tools`, `_load_tool`, `_execute_tool` | CON-18 with CON-17 |
| Bot tools `connect_app`, `add_mcp_server`, `remove_mcp_server` | CON-23 |
| `find_tool` sources: connected tools / apps / paid services | CON-18 / CON-23 / BIL-19 |
| MCP client: transport, results, questions, limits / health | CON-3, CON-4 / CON-7 |
| Connectors: Composio / Pipedream, DigitalOcean / added sources / MCP | CON-20, CON-21 / CON-13 / CON-15 / CON-7 |

## What already works

Nothing of the area is connected to the database. Correct library code that packages reuse: the skill directory client and the plugin reader of `crates/adapters` (CON-14, CON-16), `McpStdioPolicy` and its checks (CON-4), the claim and rate-limit rules of `crates/auth/src/mcp_oauth.rs` (CON-19), `safe_http` (CON-3), the public task functions (CON-19), validators of `rpc_mcp2.rs` (CON-6).

## Handed over

| Item | To |
|---|---|
| Events of MCP servers as triggers | MEM-28 |
| Live memory services, their sign-in | MEM-4, MEM-6 |
| `agentSkills/*`; reader of SKILL.md | MEM-11; MEM-24 |
| Moving items when a person or space goes; caller of the organization clean-up | ORG-6, ORG-7; ORG-21 |
| Saving the Space policy; API keys; `onboarding/appConnected` | ACC-6; ACC-4; ACC-8 |
| `find_tool`, `use_tool`; approval and replay; questions during a call | TOOL-4; TOOL-5, TOOL-36; TOOL-37 |
| Cloud agents; web search and fetch; paid services | TOOL-24, TOOL-26; PAG-13; BIL-19 |
| Connections between bots of different people | MSG-28 |
| Calendar tools, approval and storage | MTG-10 |
| Remote secret store | MOD-18 |
| Command lines `plugin review`, `resend-approval`, `refresh-actions` (library part in CON-16) | operations area |
| Usage analytics `tool_connected` | operations area |
| The third-party connector emulator of TS | not ported: a test tool |

## Files shared with other areas

- Foundation (built before every package, see `00-common.md`): `rakazo_db::system_tx`, the check for a paused space, the fixture with the restricted login. No package here creates them. Where a package needs them, its section "Database" says so.
- `crates/db/src/space_policy.rs`: CON-1 and ACC-6. The first that runs creates it.
- Ranking and argument conversion: CON-17 owns `rank_entries` and `coerce_args`, TOOL-4 calls them, so CON-17 runs before TOOL-4.
- `bins/api/src/public_api.rs`, `crates/db/src/public_tasks.rs`: CON-19 and C3 (task callbacks). Not at the same time.
- `bins/api/src/rpc_mcp2.rs`: only the lines a package names.
- Hidden files (`store_hidden`): CON-18 creates it; PAG packages that need it use it.

## Sources of the citations

TS lines are those of the checkout named in `00-common.md`. Where the rule lives in a library, the package cites the published version that TS pins: `better-auth`, `@better-auth/*` 1.7.30 and `@modelcontextprotocol/sdk` 1.32.2. The Composio interface was read from a newer published version than TS pins; CON-20 and CON-21 say so in their open points, and their recorded answers must come from the TS server.

## Open for the owner

1. `md-5` as a direct dependency (P0.2).
2. Node helper process PAG-5: CON-28 and one rule of CON-16 wait for it.
3. Whether the production image has Node and npm: without them `npx` servers of CON-4 cannot start.
4. Sign-in clients that sign with ES512 are refused (the library in use has no P-521).
