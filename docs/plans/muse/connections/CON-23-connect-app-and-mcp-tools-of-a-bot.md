# CON-23 · A bot connects an app, adds or removes an MCP server

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-18, CON-1, CON-6 (`insert_server`), CON-10, CON-26 (presets), TOOL-1, TOOL-2, TOOL-4 |
| Grade | C — stores credentials and registers servers |
| Size | about 900 new lines without tests |
| Files you may create or edit | `crates/core/src/app_connect.rs`, `crates/db/src/run_mcp_tools.rs`, `bins/worker/src/run_tools/connect/{mod,connect_app,add_server,remove_server,search,definitions}.rs`, `bins/worker/tests/pg_connect_tools.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod app_connect;` · `crates/db/src/lib.rs`: `pub mod run_mcp_tools;` · `bins/worker/src/run_tools/mod.rs`: one line between the area marks |

## Scope

Bot tools `connect_app`, `add_mcp_server`, `remove_mcp_server`; the app catalog as a search source; the catalog entries for built-in MCP presets and the matching of app names (ACC-8 uses both).

Not here: what happens when the person uses the card (CON-11, CON-2, CON-26, ACC-8), settings pages (CON-6, CON-24).

## Today in Rust

None of the three tools. Reuse: CON-6 `insert_server` and its checks of an address, CON-1 P3, P4 and R1 (removal), CON-18 `connectable`, `allowed_context`.

## Tables

`mcp_servers`, `secrets`, `capability_installs` (read), `messages`, `events`, `threads`, `space_policies`.

## Contract

```rust
// crates/core/src/app_connect.rs — pure
pub struct CatalogItem { pub connector_id: String, pub slug: String, pub name: String, pub description: Option<String>, pub logo: Option<String>, pub connected: bool, pub no_auth: bool }
pub const MCP_PRESET_CONNECTOR_ID: &str = "mcp_preset";
pub fn match_app<'a>(items: &'a [CatalogItem], app: &str) -> Option<&'a CatalogItem>;   // M1
pub fn same_app(left: &str, right: &str) -> bool;                                       // M2
pub fn app_card(item: &CatalogItem) -> Value;                                           // M3
pub fn append_presets(managed: Vec<CatalogItem>, presets: Vec<CatalogItem>) -> Vec<CatalogItem>;
// crates/db/src/run_mcp_tools.rs
pub async fn preset_items(conn, space_id, user_id, presets: &[Preset]) -> sqlx::Result<Vec<CatalogItem>>;  // M4
```

If CON-24 already has a `CatalogItem`, use it.

## Behaviour

TS paths are under `packages/adapters/src/`. `C` = integrations/connect-app.ts, `V` = mcp/mcp-server-tool.ts, `A` = tools/tool-search/app-catalog-source.ts, `O` = packages/core/src/integrations/app-connect.ts, `F` = packages/core/src/integrations/featured-connectors.ts.

### Offer

| Id | Rule | TS |
|---|---|---|
| D1 | Texts and schemas word for word: `connect_app` from tools/builtin-computer.tool-definition.ts:392-403; the other two from tools/builtin-conversation.tool-definition.ts:322-367. | as named |
| D2 | `standard_offer` of TOOL-4 for all three; `remove_mcp_server` is hidden in a run from a messaging channel. `connect_app` is `Listed`, the MCP tools as TOOL-4 says. All are `Effect`, `Sequential`. | runs/tools/run-tool-selection.ts:372-394 |

### Names and catalog

| Id | Rule | TS |
|---|---|---|
| M1 | Text trimmed, no case: first entry whose slug or name is equal; else the first whose slug is the same app by M2. | O:70-77 |
| M2 | Equal text, or both belong to the same of five apps by an alias; compared in lower case with only a–z and 0–9 kept: gmail (gmail, googlemail) · google-calendar (googlecalendar, gcal) · google-drive (googledrive, gdrive) · slack (slack, slackbot) · notion (notion, notionso). | F:21-27, 40-60 |
| M3 | Card `{kind:"app_connect", connectorId, provider: slug, name, description, logo or null, status: connected ? "connected" : "pending"}`. Description: one of the six fixed texts by slug or M2; else the catalog's with white space made single, over 200 characters cut to 199 without its last blank + `…`. | O:61-109 |
| M4 | Presets with a fixed address become items with `connectorId` `mcp_preset`, slug = preset id. Connected: an install of kind `mcp` or an enabled server of the person or their organization (CON-1 A1, A2) has the same address (as a parsed address) **and** a stored credential; a preset with `noAuth` needs no credential. | C:31-79; O:46-59 |
| M5 | A preset is added only if no managed entry is the same app: use the rule of `presetsOutsideCatalog` in packages/core/src/integrations/mcp-source-presets.ts. | C:81-94 |

### `connect_app {app}`

| Id | Rule | TS |
|---|---|---|
| N1 | Before anything the progress and the text written so far are posted (TOOL-9), so that the card stands below it. | runs/tools/run-tools-integrations.ts:208-212 |
| N2 | Not a text, empty after trimming or over 100 characters (untrimmed) → `{"error":"Provide an app name or slug of at most 100 characters."}`. | C:115-117 |
| N3 | All managed connectors at the same time: catalog with the trimmed text as query; no match by M1 → the whole catalog. Entries of another connector id are dropped. A shared account of the organization for an entry marks it connected. A connector that fails gives nothing. | C:118-146 |
| N4 | Plus M4 and M5. The connected entries are matched first, then all. None → `{"error":"No such app is available in the connector catalog."}`. | C:147-158 |
| N5 | CON-1 P3 with `app:<slug>`; refused → its text as `error`. | C:159-164 |
| N6 | *Reconnect*: accounts of this app only from the organization → true if every one of them fails the check of CON-24 (a ref that is missing, or is the slug, never counts as failed; the check itself fails → false). Else, if connected, `needs_reconnect` of the connector, default false. | C:165-191; integrations/connection-context.ts:112-124 |
| N7 | Connected and no reconnect → `{"status":"connected","message":"This app is already connected and its tools are available."}`, no card. | C:192-196 |
| N8 | Card M3 with status `pending`; with only shared accounts plus `organizationConnectionId` of the first. | C:197-200 |
| N9 | Transaction: thread `FOR UPDATE`; nonce `connect-app:<effect id>` exists → no new card; among the last 50 messages **of this run** a pending card for the same connector and app (M2, a card without connector id counts as `composio`) with the same `organizationConnectionId` → no new card; else message with nonce, event, notice after commit. | C:201-244 |
| N10 | Answer `{"status":"pending","message":…}`: `Connection card shown.` or `Connection card already shown.`, then ` Wait for the user to connect the app.`, or on reconnect ` The saved connection gives this app no tools, so the user must reconnect it. Wait for them to do so.` The run is not paused. | C:245-251 |

### `add_mcp_server`

| Id | Rule | TS |
|---|---|---|
| S1 | `transport` `stdio` → `Bots can't add local (stdio) MCP servers. Ask an admin to add it in Settings.` | V:144-149 |
| S2 | Name trimmed, cut to 120, not empty; transport `streamable_http` or `sse`; address by the remote-address rule of CON-1; headers only text values, at most 32; description cut to 2,000; secret cut to 16,384; `assign_to_self` true unless `false`. Else `Invalid MCP server details. Required: name, transport (streamable_http\|sse), and an endpoint URL.` | V:37-63, 150-156 |
| S3 | Address check of CON-6 (public address unless the deployment allows private ones, no credential in the address); its text is the `error`. No key ring → `Secret storage is not available in this deployment.` | V:157-173 |
| S4 | CON-1 P3 without keys → its text. | V:174-179 |
| S5 | A server of the organization at the same address (compared as CON-6 does) → `Your organization already added this MCP server as "<name>".` | V:180-182 |
| S6 | Material `{secret, env:{}, headers}` sealed before the transaction; none if there is neither secret nor header. | V:67-119, 183-194 |
| S7 | Transaction: run lease (TOOL-1 `begin_thread_write`), names lock and N1 of CON-1, secret row kind `mcp` of person and space, server row (slug from the name, header names with `true`, enabled), CON-1 P4 with `mcp:<id>`; with `assign_to_self` the card `{kind:"mcp_approval", name, serverId, transport, endpoint, needsOAuth, status:"pending"}` through TOOL-2. **No assignment is written**: the person's answer does that (CON-2). | V:199-251 |
| S8 | `needsOAuth` = neither secret nor header. | V:121-133 |
| S9 | Name taken → `An MCP server named "<name>" already exists. Ask the user to remove it first or pick another name.` | V:252-261 |
| S10 | Answer `{"ok":true,"server_id","next_step"}`; `next_step` word for word from the cited lines, with `authorize` (S8) or `approve`; without assignment `The server was registered without assigning it to this bot.` | V:270-278 |
| S11 | `prepare` sets `effect_request`: the arguments with `secret` and every header value replaced by `[redacted]`, plus `credential` = S6's material sealed with the content key of the space (null without one). It also adds the values to the run's redaction list. The handler takes the values from the call, or on a replay from `credential`. | Rust form |

### `remove_mcp_server {name}`

| Id | Rule | TS |
|---|---|---|
| R1 | Empty → `Give the name of the MCP server to remove.` Candidates: only the **person's own** servers here (CON-1 A1). Match by name without case; none → by the slug of the name. | V:281-293 |
| R2 | None → `No MCP server named "<name>". Remote servers here: <names by comma, or none>.` · several → `More than one MCP server matches "<name>"; ask the user to remove it in Settings.` · local → `Local (stdio) MCP servers are removed in Settings.` | V:294-310 |
| R3 | CON-1 R1 in one transaction under the run lease, notices after commit. `{"ok":true,"removed":<name>}`. | V:311-319 |

### Search source (label `apps`)

| Id | Rule | TS |
|---|---|---|
| Q1 | Only when `connect_app` is offered and there is a managed connector or a preset. Catalogs of all connectors, accounts mark connected, M4, M5, then CON-18 C7. One that fails → incomplete. | A:26-55; runs/tools/run-tool-search.ts:57-69 |
| Q2 | Words = runs of letters and digits, lower case. Rank 3: one to four neighbouring words joined equal the name or slug without other characters; 2: a word of ≥ 4 characters is a word of the name or slug; 1: it starts one. 0 → no hit. Highest first, otherwise catalog order, cut to the limit. | A:12-19, 58-74, 87-99 |
| Q3 | `find`: slug or name equal without case, **before** Q4. | A:75-83 |
| Q4 | Same name (letters and digits only) in several catalogs → one; the first connected one, else the first. | A:101-110 |
| Q5 | Hit: id = slug, name, `Connected.` or `An app the user can connect.`, next `ConnectApp`. These hits do not taint. | A:112-119 |

## Access

Person, space, thread and run from the claimed run. The tools never change a server of an organization or another person.

## Transactions and order

Catalog requests, N6 and address checks are outside transactions. N9 and S7 lock the thread before the run row, as `begin_thread_write` does; S7 takes the names lock before both (order of CON-1).

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- As CON-6 for servers and CON-18 for cards: `Tenant`; N1 of CON-1 makes the transaction of `add_mcp_server` a `rakazo_db::system_tx` with the run's person and space in every statement. Order: secret, server, assignment, card.
- Restricted login test: add and remove by a bot; a server with the same name of another member stays.

## Build steps

1. `app_connect.rs` with the TS test cases. 2. `preset_items`. 3. `search.rs`. 4. `connect_app`. 5. `add_server`. 6. `remove_server`. 7. Tests.

## Acceptance tests

**Must exist before the run:** 4, 6, 7, 9 and 10.

1. M1, M2: `GCal`, `Google Mail`, `notion.so`, an unknown name; a connected entry further down wins.
2. M3: 200 and 201 characters, an emoji at the cut.
3. M4: saved without credential → not connected; `noAuth` → connected; organization server counts; other person's does not.
4. N5: app not on the Space's list: refused for a member, card for the owner.
5. N6, N7: only shared accounts, one of two works → connected; none works → card with `organizationConnectionId`.
6. N9: the same call after a restart → one card; two calls for one app in one run → one; a later run → a new card.
7. S11: a marker in `secret` and in a header is in no readable column of `external_effects`, `audit_events`, `messages`, `events`, and in no log line; with a rule that asks first, the approved call after a restart sends the marker to the new server.
8. S1–S5, S9: each text; nothing is stored.
9. S7: the server exists, **no** assignment, the card is pending; `assign_to_self: false` → no card.
10. S7: the lease is lost before the write → no server, no secret row.
11. R1, R2: organization server of the same name is not found; two matches; a name in other case.
12. R3: cards in other chats are `dismissed`, the secret row is gone.
13. Q2–Q4: `box` against `inbox`, `google calendar`, `to` against `Microsoft To Do`, one app in two catalogs.

## Traps

- `connect_app` ends without pausing; the bot ends its turn itself.
- The slug of S7 comes from `derive_slug`, which CON-6 makes public,, not from the app slug.
- An address in S5 and M4 is compared after parsing: `https://x.com` equals `https://x.com/`.

## Open points

- S11 needs TOOL-1 T1-7 (`effect_request` replaces the stored arguments). Its effect key stays the one over the arguments (T1-8): the key is a digest.
