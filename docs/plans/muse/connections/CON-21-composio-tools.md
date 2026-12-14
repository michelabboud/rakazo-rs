# CON-21 · Composio, part 2: finding and running an app's tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-20, CON-17, CON-P0 (`md-5`) |
| Grade | B; the account rules (S, A) need review as Grade C |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/composio/{execute_session,tools,account_tools,batch,files,refusals,app_action}.rs`, `crates/adapters/tests/composio_tools.rs` |
| Shared lines | `crates/adapters/src/apps/composio/mod.rs` |

## Scope

`list_app_tools`, `discover_tools`, `resolve_call`, `execute` of the Composio connector.

## Additional calls

`GET tools ?toolkit_slug,limit,cursor` → `items, next_cursor` · `GET tools/{slug}` → `slug, name, description, input_parameters, tags, toolkit.slug` · `GET tool_router/session/{id}/tools` → session tools · `POST tool_router/session/{id}/execute {tool_slug, arguments, account?}` → `{data, error, log_id, result_type}` · `POST files/upload/request {filename, mimetype, md5, tool_slug, toolkit_slug}` → `{key, new_presigned_url}` or the address of a file already there. Samples into `testdata/` first, as in CON-20.

## Behaviour

Files in packages/adapters/src/providers/integration/composio: `C` = composio-connector.ts, `A` = composio-account-tools.ts, `F` = composio-file-inputs.ts, `E` = composio-errors.ts.

### Which account: two ways

| Id | Rule | TS |
|---|---|---|
| S1 | **Scoped** accounts: every organization account, and personal accounts of an app of which the person has more than one. They get one tool per account and action (CON-10 A1). All others go into the **personal session**, which shows Composio's own search and run tools. | A:43-57, 82-94 |
| S2 | A call through the personal session that uses an app which exists only as scoped accounts is refused: `<app> has more than one connected account.` or `<app> is connected through an organization account.` + the text with the group labels. | A:96-123 |
| S3 | `uses_toolkit`: the slug of the call, or of one of `tools[].tool_slug`, starts with `<app>_` — but a longer connected app name owns it (`github_mcp_` before `github_`). | A:60-79 |

### Execute session

| Id | Rule | TS |
|---|---|---|
| X1 | Apps of the connections in canonical spelling; active accounts of the owner are listed once. A row's own ref pins the app to it; a slug ref pins nothing. Refs that are not active are dropped; the list cannot be read → no ref is dropped. | C:334-364, 857-868 |
| X2 | A pinned app without a remaining ref goes to `reconnect` and is **not** in the session: without a pin the provider would choose another account. | C:329-333, 365-371 |
| X3 | Provider refuses accounts (E2 of CON-20): drop the named ones we hold, or all if none is named; apps without an account go to `reconnect`; again until it works or no app is left. | C:372-402 |
| X4 | One kept session per owner with key = sorted unique apps + `\|` + sorted `app:ids`. Same key → check with GET and use, else create. | C:157-173, 415-428, 448 |
| X5 | `multi_account` only if an app has two or more pinned accounts. | C:429-447 |

### Tools

| Id | Rule | TS |
|---|---|---|
| T1 | App tools: pages of 200, at most 200 pages and no repeated cursor, else `App tool catalog pagination did not terminate`. | C:579-600 |
| T2 | Mapping of an entry, both shapes (function, plain): name, description or name, input schema (first of four field names, else an empty object), `readOnly` only `true` with the tag `readOnlyHint`, label, batch, outgoing draft, `tool_discovery` for `COMPOSIO_SEARCH_TOOLS` and `COMPOSIO_GET_TOOL_SCHEMAS`. | composio-tool-mapping.ts:6-84 |
| T3 | Batch for `COMPOSIO_MULTI_EXECUTE_TOOL`: `tools` / `tool_slug` / `arguments`; the three outgoing drafts word for word. | composio-batch.ts:3-46 |
| T4 | `composio_mcp_tool_fields(name, endpoint)`: drafts only at the two known addresses; the batch everywhere. Used by CON-7 through CON-13. | composio-batch.ts:48-60 |
| T5 | Discovery = personal session tools + account tools. An outage hides them for this turn with a warning; other errors go up. | C:632-655 |
| T6 | Account tools: the app's tools once per app, for each account. Slug ref: only if the directory says the app needs no sign-in; directory unavailable → shown if the row has a ref. | A:144-169; C:607-619 |
| T7 | More than 20 → the three catalog tools, prefix `composio`, label `app`; the search tool is named `composio_search_account_tools`, previous name `composio_search_tools`, with the hint in front of its description. | A:228-246; composio-account-tools.tool-definition.ts |

### Resolve

| Id | Rule | TS |
|---|---|---|
| R1 | The previous search name without route → the new tool. `execute` of the catalog → the tool behind it. | A:250-260 |
| R2 | A bare app action (no route, no connection): its app is decided among all personal accounts by its name; only if that app is in the personal session is the action fetched by name. 404 → nothing; the answer's app or name differs → nothing; other errors go up. | composio-app-action.ts:15-48 |

### Execute

| Id | Rule | TS |
|---|---|---|
| P1 | Route with a connection or a catalog control → account way (P7), else personal way. | C:657-661 |
| P2 | S2; then an app in `reconnect` that the call uses: `The <app> connection is no longer active. Ask the user to reconnect <app>.`; no session: `No active Composio connection for this tool.` | C:664-689 |
| P3 | A multi call is split: the two Dropbox folder listings run alone with `path` taken from beside `arguments` if missing inside, arguments also as JSON text (`Dropbox folder listing arguments must be a JSON object.`); the others keep their order in groups. | C:178-273 |
| P4 | A named account must be pinned for that tool: `The account requested for <tool> is not connected to this workspace.` It is sent only if the app has more than one. | C:690-701, 707-711 |
| P5 | **All** files of all parts are uploaded before the first part runs. Parts run in order; the first failure ends it. | C:702-727 |
| P6 | Result: one part → its data, else a list of data; `{data, logId, logIds?}`, all `logId`/`log_id` found in the data included, first one in front; data cleaned; schemas in answers of schema tools shown with file inputs as paths. | C:728-745; E:29-55 |
| P7 | Account way: the route's connection, app **and** revision must fit an account of the context, else `The selected connected account is unavailable.`; own ref not in the session → `The selected account needs to be reconnected.` | A:171-226 |
| P8 | Failure = an error text, or a result type other than `completed` (`<tool> failed`). Text: summary + the first five errors of `data.results`, each cut at 500, `; +N more`; cleaned; then the hint. Log ids of finished parts go with it. | E:70-97; C:712-725, 746-753 |
| P9 | Hints: shared scope of Microsoft; else the four reasons with their sentences, by the codes in the text. | E:99-150; composio-refusals.prompt.ts |

### Files

| Id | Rule | TS |
|---|---|---|
| F1 | Every `file_uploadable` part of a schema is shown as a path on the bot's computer. | F:55-63; integrations/computer-file-input.tool-definition.ts |
| F2 | Before running: the tool's raw schema (kept for 500 tools, also "has no files"). A lookup that fails fails the call. | F:102-117 |
| F3 | Walk schema and value together: `anyOf`, `oneOf`, `allOf`, `items`, `properties`. A text that a plain text alternative accepts stays text. | F:65-96 |
| F4 | Session tools (`COMPOSIO_…`) have no files, but each entry of a multi call is prepared by its own slug. | F:41-44, 119-154 |
| F5 | Upload: MD5 of the content, request, PUT of the bytes to the given address with the type; the value becomes `{name, mimetype, s3key}`. The address comes from outside: it goes through `safe_http`. | F:126-133; vendor package |

## Access

An account may be used only if it is in the context; the context is read again from the database for each call (CON-18).

## Transactions

None.

## Build steps

1. `batch`, `tools`, `refusals` (pure). 2. `execute_session`. 3. `account_tools`. 4. `files`. 5. `app_action`, `execute`.

## Acceptance tests

Must exist before the run: 1–5.

1. Own ref not active, other account of the same app active → `reconnect`, the other account is never used. (X1, X2)
2. List not readable and provider refuses one of three accounts. (X3)
3. Two personal accounts and one organization account: tools, names, refusal of the bare way with labels. (S1, S2)
4. Route with an old revision. (P7)
5. Account named in a multi call that belongs to another Space. (P4)
6. `GITHUB_MCP_X` with `GITHUB` and `GITHUB_MCP` connected. (S3)
7. Three parts with a Dropbox listing in the middle; second part fails: data, log ids. (P3, P6, P8)
8. File missing in part 2 → nothing ran. (P5)
9. Schema with `anyOf` text or file; list of files. (F3)
10. Seven failed results → five and `+2 more`; hints for each reason. (P8, P9)
11. 21 tools → three catalog tools, search by previous name. (T7, R1)

## Traps

- The personal way runs as the person, the account way as the owner of the account.
- Never repeat an execute after a time-out: it may have worked.

## Open points

- If MD5 is not available as a dependency, F5 is the only part that cannot be built: report it, leave file uploads refused with `File uploads are not available.`
