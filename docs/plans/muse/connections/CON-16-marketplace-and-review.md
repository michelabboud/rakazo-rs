# CON-16 · The plugin directory, submissions for administrators, listed MCP servers

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-3 (`guarded_http`, endpoint check), CON-14 (`RepoSource`, `plugin_reader.rs`, the shared `PluginMarketplaceService`), CON-6 (check of a remote endpoint with a name lookup); PAG-5 only for W2 |
| Grade | B |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `crates/adapters/src/plugin_marketplace.rs`, `crates/adapters/src/mcp/remote_details.rs`, `crates/adapters/src/mcp/page_head.rs`, `crates/adapters/src/listed_servers.rs`, `crates/db/src/plugin_submissions.rs`, `bins/api/src/rpc_marketplace_pg.rs`, `bins/api/src/plugin_review.rs`, `bins/api/src/plugin_mail.rs`, `bins/api/tests/pg_marketplace.rs`, `crates/adapters/tests/remote_details.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod listed_servers;` · `crates/adapters/src/mcp/mod.rs`: `pub mod remote_details; mod page_head;` · `crates/db/src/lib.rs`: `pub mod plugin_submissions;` · `bins/api/src/lib.rs`, `app.rs` (wrap the `RepoSource` of CON-14), `pg_procedures.rs`: `marketplace/catalog`, `marketplace/skillDirectorySearch`, `marketplace/submissions`, `marketplace/submissionCounts`, `marketplace/review` |

## Scope

The five procedures above, the listed-server source used by preview and install, and library functions for the three operator commands `plugin review`, `plugin resend-approval`, `plugin refresh-actions`.

Not here: the public web routes (CON-22), the share picture (CON-28), the command lines themselves (operator tool).

## Today in Rust

- `crates/adapters/src/plugin_marketplace.rs`: `PluginMarketplaceService` (548) with `catalog` (599), `mark_unreadable`, `clear_unreadable`, `is_unreadable`, `warm`; `curated_skill_packs` (216), `compare_plugins` (164), `matches_plugin_query` (211), `plugin_category`. Reused; M2–M4 change it.
- `bins/api/src/skill_directory.rs`: `SkillDirectoryService` (103), `search` (125) is complete. Connect it, do not rewrite it.
- `bins/api/src/rpc_misc2.rs` answers submissions from samples; `rpc_registry_fill.rs` answers the catalog. Both stay for memory mode.
- Wire types: `crates/contracts/src/integrations.rs` 1055–1195. `PluginSubmissionStatus` has no `unconfirmed`; a row with that status is never sent as a submission, and `related_claim.status` is a string, so no change is needed.
- `EmailProvider`, `TransactionalEmail` in `crates/adapters/src/mailer.rs`; the sending queue is `AuthMailQueue` in `bins/api/src/auth_mail.rs`.

## Tables

`plugin_submissions`: `id`, `email`, `name`, `website?`, `logo?`, `claim?`, `pageSubmissionId?` (→ the claim's row), `confirmToken?` unique, `confirmExpiresAt?`, `source?`, `endpoint?`, `description`, `testing?`, `status` (`unconfirmed`, `pending`, `approved`, `rejected`), `reason?`, `pinnedSource?`, `hasConnector`, `skillCount`, `actions` jsonb?, `reviewedAt?`, `createdAt`, `updatedAt`. Exactly one of `source`, `endpoint`, `claim` is set.

## Contract

```rust
// crates/adapters/src/mcp/remote_details.rs
pub struct RemoteDetails { pub name: Option<String>, pub description: Option<String>, pub website: Option<String>, pub logo: Option<String>, pub tools: Vec<ApprovedPluginAction> }
pub enum DetailsError { NotAnMcpServer, Cancelled, Failed(String) }
pub trait RegistrableDomain: Send + Sync { async fn of(&self, host: &str) -> Option<String>; }
pub async fn read_remote_details(endpoint: &str, with_tools: bool, http, domains: Option<&dyn RegistrableDomain>, signal) -> Result<RemoteDetails, DetailsError>;
// bins/api/src/plugin_review.rs, also called by the operator tool
pub async fn review_submission(deps, input, signal) -> Result<PluginSubmission, RpcFailure>;
pub async fn resend_approval(deps, id) -> Result<String, RpcFailure>;        // the plugin's name
pub async fn refresh_actions(deps, signal) -> RefreshCount { checked, updated, failed }
```

## Behaviour

`S` = apps/api/src/integrations/plugin-submissions.ts, `C` = apps/api/src/routes/capabilities.ts, `M` = packages/adapters/src/integrations/plugin-marketplace.ts, `R` = …/remote-mcp-details.ts, `E` = packages/auth/src/plugin-submission-email.tsx.

### Catalog

| Id | Rule | TS |
|---|---|---|
| M1 | `marketplace/catalog` = approved entries (M5) + curated packs + registry entries, each filtered by the query, all sorted together with `compare_plugins`. A pack is left out if an approved entry has the same `installedSource` or its source is unreadable now; a registry entry if an approved entry or a shown pack has the same `installedSource`. `unavailableRegistries` and `skippedEntries` come from the registries. | C:184-204 |
| M2 | Both registries are loaded at the same time; the order of results stays the fixed one. | M:356-365 |
| M3 | Data past its 10 minutes is still given at once, while one refresh runs in the background; a failed refresh leaves the old data. Only a registry without any data waits. | M:317-353 |
| M4 | At most one refresh per registry. Details of plugins are read 16 at a time. | M:38, 327-353 |
| M5 | Approved entries: rows `approved` with `pinnedSource`, newest `reviewedAt` first, the first per `installedSource`. `id` `Rakazo:<pinned source>`, `name` the slug of the name, `displayName` the name, `keywords` and `domains` empty, `category` from `plugin_category(slug, none)`, `registry` `Rakazo`. | S:806-839 |
| M6 | Slug: lower case, every run of characters other than `a-z0-9` becomes `-`, one `-` removed at each end. | S:176-181 |
| M7 | At start the catalog is warmed in the background; a failure is one warning. | M:377-384 |
| M8 | `marketplace/skillDirectorySearch` → `{results}` of `SkillDirectoryService::search`. Any signed-in person. | C:205-213 |

### Listed MCP servers

| Id | Rule | TS |
|---|---|---|
| L1 | A git address that starts with `https://rakazo.com/mcp/` is read from the database: the rest is the row id; the row must be `approved` with an `endpoint`, else `Listed MCP server not found`. Everything else goes to the wrapped source. | S:156-174 |
| L2 | Its files: `plugin.json` = `{"$schema":"https://agent-plugins.org/schemas/1.1.0/plugin.schema.json","name":<slug>,"description":…,"homepage":…}` (homepage only if there is a website) and `mcp.json` = `{"mcpServers":{<slug>:{"type":"http","url":<endpoint>}}}`. Key order as written: the text goes into the digest of CON-14, so write it with structs, not with a map. | S:130-149 |
| L3 | Its commit = hex SHA-1 of the JSON text `[name, description, website or null, endpoint]`. | S:150-152 |

### What a remote server says about itself

| Id | Rule | TS |
|---|---|---|
| R1 | POST `initialize` (id 1, protocol `2025-06-18`, client `{"name":"Rakazo","version":"1"}`, accept JSON and event stream), 4 s, answer at most 64 KiB, through `guarded_http`. At the same time the homepage (W1); its failure only leaves it out. | R:29-61, 87-107 |
| R2 | Status 200 with a `serverInfo` object: title, name, description, `websiteUrl`, the first icon with an https address. An event-stream answer is read from its first `data:` line. | R:117-165 |
| R3 | Status 401: name and website from `resource_name` and `resource_documentation` of the resource metadata. Address: `resource_metadata="…"` of the challenge, else origin + `/.well-known/oauth-protected-resource` + path without a last `/`. 64 KiB. Any failure → nothing. | R:108-116, 243-267 |
| R4 | Anything else: `NotAnMcpServer`, text `This URL is not an MCP server`. | R:119 |
| R5 | With tools: send `notifications/initialized`, its result does not matter; then `tools/list` (id 2) with the session id and the protocol version of the answer, 256 KiB. No tools, or status 401 in R3: `<origin>/.well-known/mcp/server-card.json`, field `tools`, 256 KiB. | R:123-134, 189-241 |
| R6 | A tool: name trimmed, without NUL, at most 120 code points; description at most 300; `readOnly` only for `annotations.readOnlyHint === true`. First of equal names, 100 in all. | R:167-187 |
| R7 | Result name = server title, server name, homepage name — the first that exists — without an ending like ` MCP`, ` Remote MCP Server`, ` MCP Server (beta)` (any case); if nothing is left, the name as it was. Description, website and logo: server first, then homepage. Addresses count only as https without user and password. | R:34, 63-70, 323-331 |
| W1 | Homepage = `https://<registrable domain of the host>/`, first 256 KiB, 3 redirects, 4 s. Name: `og:site_name`, else the title up to the first ` | `, ` · `, ` – `, ` — `, ` - ` or `: `. Description: `og:description`, else `description`. Website: origin of the final address. Logo: the largest declared icon. | R:269-317 |
| W2 | The registrable domain comes from the helper operation `registrable_domain` of PAG-5. Without a helper there is no homepage part; the rest of R7 still works. | R:273-274 |
| W3 | `page_head.rs` reads only `<meta>`, `<title>` and `<link>` by a small scan: tag name and attribute names in any case; values in double, single or no quotes; the entities `&amp; &lt; &gt; &quot; &#39;` and numeric ones; comments, `<script>` and `<style>` are skipped. Size of an icon: first number of `sizes` written `NxN`, else 180 for a touch icon, 512 for an svg type, 16 otherwise; the first of equal size wins. | R:281-317 |

### Administrators

| Id | Rule | TS |
|---|---|---|
| A1 | `submissions {status}` → at most 200 rows, `pending` oldest first, others newest first (`createdAt`). | S:632-643 |
| A2 | A row as DTO: `source` = web address of the repository (`<git url>` or `<git url>/tree/<ref or HEAD>[/<subdir>]`), else the endpoint; `relatedClaim` only when the linked row has a `claim`; `relatedPlugins` = web addresses of the different sources of rows linked to this one. | S:94-99, 208-237 |
| A3 | `submissionCounts` → counts of the three statuses, 0 when none. `unconfirmed` is not counted. | S:645-660 |
| A4 | `review`: no row → NOT_FOUND `Submission not found`; status not `pending` → CONFLICT `Already reviewed`. | S:667-669 |
| A5 | Approve with an endpoint: endpoint check of CON-6, then R1–R7 with tools; a failure → BAD_REQUEST `This URL did not answer as an MCP server`. Saved: `pinnedSource` `https://rakazo.com/mcp/<id>@<L3>`, `hasConnector` true, `skillCount` 0, `actions` = the tools. | S:672-688 |
| A6 | Approve with a repository: preview of the **saved** source; a failed read → BAD_REQUEST `Could not preview a supported plugin from this repository`. Each server endpoint is checked. No skill and no server → BAD_REQUEST `This plugin has no skills or MCP servers`. Saved: source pinned to the commit that was read, `hasConnector`, `skillCount`, `actions`. | S:689-718 |
| A7 | Actions: first the skills (never read-only), then the tools of each server in order; cleaned as R6, first of equal names, 100 in all; a server that does not answer is skipped. | S:844-882 |
| A8 | A claim has nothing to check. | S:671 |
| A9 | Decision: one UPDATE with `status = 'pending'` and the `updatedAt` that was read. Nothing changed → CONFLICT `Changed or already reviewed. Reload to see it.` `reason` only for a rejection. | S:719-728 |
| A10 | Afterwards the decision mail goes into the queue; a failure is logged and never changes the answer. | S:733-740 |
| A11 | `resend_approval`: row must be approved with `pinnedSource`, else NOT_FOUND `No approved plugin submission has that id`; without a mail provider BAD_REQUEST `This deployment sends no email`. It waits for the delivery. | S:791-803 |
| A12 | `refresh_actions`: approved rows with `pinnedSource` and `actions IS NULL`, one after another, as A5 or A7; a failing row is a warning with its id and counted, the next one goes on. | S:885-938 |

### Mail

`plugin_mail.rs` holds builders in English, in the pattern of the sign-in mails. CON-22 uses the first three.

| Id | Rule | TS |
|---|---|---|
| E1 | Received, claim to confirm, notice to administrators: subject, sentences, button and small print word for word. The received mail repeats nothing the sender typed. | E:8-73 |
| E2 | Decision: subject and sentences for claim/plugin and approved/rejected; then the reason as its own paragraph if there is one. | E:167-187 |
| E3 | Names and reasons are escaped in the HTML part. | E:176-185 |
| E4 | The special approval mail with share links and badges exists only in deployments with their own mail copy. Not built; see open points. | E:94-166 |

## Access

`catalog` and `skillDirectorySearch`: signed in. `submissions`, `submissionCounts`, `review`: administrators of the deployment, the check of the administration package (T2); it runs before the input's row is looked up.

## Transactions and order

No transaction spans a request to another server. The only write of `review` is the conditional UPDATE of A9; `updatedAt` is compared with full precision as read (bind the timestamp, not text) and set to now in the same statement.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `plugin_submissions` has no row security; the administrator check decides. `updatedAt` has no default. Compare it in SQL with the bound value as read; no conversion through text or milliseconds.

## Build steps

1. `plugin_submissions.rs` (rows, A1–A3, M5, A9) with tests.
2. `page_head.rs`, then `remote_details.rs` against a local test server.
3. `listed_servers.rs`; wrap the source in `app.rs`.
4. M2–M4 in `plugin_marketplace.rs`; its present tests stay green.
5. `plugin_mail.rs`, `plugin_review.rs`, handlers, allow list.

## Acceptance tests

1. M1: a repository in an approved row, a curated pack and a registry appears once, as the approved one.
2. M3: expired data is returned while the reader is blocked; after release the next call has the new data. M4: ten calls at once read the index once.
3. L2, L3: files and commit equal a fixture made by the TS functions for a name with blanks, a website and none.
4. L1: install of a listed server through CON-14's handler; a rejected row gives the error.
5. R2, R3, R4, R5 with JSON and event-stream answers; R7 for `Acme MCP Server (beta)` and for a server called `MCP`.
6. W3: attributes in other order and quoting, an icon list with sizes, a title with each separator; text inside a script is not read.
7. A1, A2 with `@ref`, with `#subdir`, with both, with an endpoint.
8. A5 and A6 save the stated columns; each error text.
9. A9: the author changes the row between read and decision → CONFLICT and status still `pending`.
10. A10: a mail provider that fails → the answer is the reviewed row.
11. Non-administrator: FORBIDDEN for the three procedures, also with an unknown id.
12. A12 continues after a failing row.

## Traps

- `serde_json` maps sort their keys here. L2 and L3 need the written order.
- The approval reads the repository again with the saved source; do not trust the preview that the sender saw.
- `PluginTextReader` errors are told apart by text (`404`). Keep that for the existing reader.
- `compare_plugins` already exists in two steps (featured, then name); sort once after the merge, not per part.

## Open points

- E4: the copy of such a deployment is not in the TS repository's public part. The builder takes the deployment's copy when the package for mail copy exists.
- `actions` is read leniently by CON-22; rows that TS wrote before the column existed have NULL.
