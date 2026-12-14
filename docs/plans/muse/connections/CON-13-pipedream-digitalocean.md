# CON-13 · Two more connectors: Pipedream and DigitalOcean, and hints for known MCP servers

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-10, CON-17, CON-3 (MCP session for Pipedream), CON-21 (T3, T4) |
| Grade | C — provider credentials, sign-in, ends access |
| Size | about 1,300 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/{pipedream,digitalocean,safety}.rs`, `crates/adapters/src/apps/mcp_hints.rs`, `crates/adapters/tests/{pipedream,digitalocean}.rs` |
| Shared lines | `crates/adapters/src/apps/mod.rs`, factory entries in the settings; `crates/adapters/src/mcp/` of CON-7: one call of `mcp_tool_fields` |

## Scope

Both connectors with all parts of the trait; `executorApprovalFields` and `mcpToolFields`; the cleaning functions both use.

## Today in Rust

`crates/adapters/src/connectors.rs`: `PipedreamSettings` (559), constants of its addresses, `connector_actor_id` (162). Use them. DigitalOcean is missing.

## Behaviour

`P` = packages/adapters/src/providers/integration/pipedream/pipedream-connector.ts, `D` = …/digitalocean/digitalocean-connector.ts, `S` = packages/adapters/src/integrations/connector-safety.ts.

### Both

| Id | Rule | TS |
|---|---|---|
| C1 | 30 s per request, together with the caller's signal; at most 2 MiB per answer: `Pipedream response is too large.` / `DigitalOcean response is too large.` No redirects to other hosts with the key. | P:41-43, 601-627; D:39-42, 578-609 |
| C2 | Error text: `… returned HTTP <status>: <text>`, cleaned: `Bearer …`, `trg_live_…`, `trg_test_…`, the key and token themselves; 2,000 characters. | S:20-43; P:620-624; D:599-621 |
| C3 | Results: every text, key and number that contains a secret of the connector is replaced; what cannot be copied becomes `{ok:true}`. | S:45-68 |
| C4 | Directory 10 min, callers share one load. | P:552-579; D:476-511 |
| C5 | The sign-in address must be https without user and password: `… did not return a secure HTTPS connect URL`. | P:101-112; D:623-634 |
| C6 | Tools: for each app its accounts (CON-10 A2), named per account (A1); more than 20 → the three catalog tools with the connector's prefix and label `app`. One failing app or account is logged and left out. | P:192-282; D:251-260, 409-441 |
| C7 | Resolve: without route by account tool name, else only `execute` of the catalog. | P:284-292; D:262-270 |
| C8 | Execute: no app in the route → `Pipedream app route is missing` / `The app route is missing`. Account = the named one, or the only one; its revision must fit. None at all → `No connected <app> account can be identified. Reconnect <app>.`, else `The selected connected account is unavailable. Reload the account's tools.` The actor is the **account's** owner. | P:294-364; D:272-333 |
| C9 | `needs_reconnect` = no approved account of the app. | P:165-167; D:149-151 |
| C10 | Complete returns the state. A revoke whose list fails is `PreDelete`. | P:401-403, 477-487; D:193-195, 222-232 |

### Pipedream

| Id | Rule | TS |
|---|---|---|
| P1 | Token: `POST /v1/oauth/token` (client credentials, scope `connect:*`), kept until 60 s before its end (default 1 h), one request for all callers, dropped after a 401. Failure: `Pipedream authentication failed: <error or status>`. | P:618, 629-672 |
| P2 | Headers `authorization`, `x-pd-environment`. Environment `production` only if so named, else `development`. | P:61-71, 608-617 |
| P3 | Apps: `/v1/connect/apps?limit=100&has_actions=true`, cursor `after`, at most 100 pages or 5,000 apps. | P:563-579 |
| P4 | Accounts by `external_user_id` = `connector_actor_id`, 100 per page, at most 20 pages, optional `app`. Usable = `healthy` not false and `dead` not true. | P:532-534, 581-599 |
| P5 | Active refs only for an organization; for a person "not known". | P:173-178 |
| P6 | Begin: `POST /v1/connect/<project>/tokens` with both return addresses, scope `connect:accounts:read connect:accounts:write`; organization: `expires_in: 600`, `app_id`. Address + `app=<slug>`. State is the slug. End only for an organization. | P:374-399 |
| P7 | Lists accounts before sign-in: all of the app, also unusable ones, slug without case. Old links live 4 h. | P:366-372 |
| P8 | Resolve: an own ref stays (unless excluded); slug: usable accounts minus excluded, exactly one. Without a Space only an own ref. | P:410-440 |
| P9 | Identity for `gmail` through `/proxy/<address base64url>`; 401, 403, 404 → none. | P:442-467 |
| P10 | Revoke: every account whose id or slug is the ref. Unreferenced: usable accounts of the app not in the list. | P:477-530 |
| P11 | Tools and calls through the MCP server `https://remote.mcp.pipedream.net/v3` with the six headers; app list for settings: all accounts fail → the first error. | P:192-267, 335-350, 536-550 |

### DigitalOcean

| Id | Rule | TS |
|---|---|---|
| D1 | Actor = `connector_actor_id` cut to 64. Never change it: accounts hang on it. | D:573-576 |
| D2 | Apps from `/tools/providers`: no required extra values, and sign-in `oauth`, or `user_oauth_app` with an active team credential for it. | D:484-530 |
| D3 | Connections by `user_id`, 100 per page, 20 pages. **The filter finds parts of names: keep only exact matches.** Active = `active`. | D:532-559 |
| D4 | Begin: `POST /connections`, with the team credential if there is one; state = connection id; end from the answer. | D:165-191 |
| D5 | Delete by id, 404 is done. Unreferenced as P10. | D:222-245, 561-571 |
| D6 | Tools: `toolkit_id`, pages as D3, kept 10 min per app. Name = `toolSlug`, else `<app>_<name>`. | D:443-474 |
| D7 | Call: an endpoint per actor, found by exact name or created with policy `allow`; created by somebody else (409) → found again. `POST https://actions.do-ai.run/tools/invoke` with both headers. 404 → endpoint looked up again, and the call is sent once more only if the endpoint is another one. | D:335-407 |
| D8 | `succeeded` → output. `requires_authorization`, `requires_connection_configuration` → `Reconnect <app>.` Else the message, or `The action failed`. | D:310-332 |
| D9 | Traits: resolves accounts, removes unreferenced ones. Not: list before sign-in, cancel, identity. | D:113-245 |

### Hints for MCP servers

| Id | Rule | TS |
|---|---|---|
| H1 | `mcp_tool_fields(tool, endpoint, peer, approval)`: schema, read-only mark, then CON-21 T4, then H2. | packages/adapters/src/integrations/mcp-tool-metadata.ts:7-18 |
| H2 | Server named `executor` (no case), tool `call` with a field `calls`: not read-only; batch `calls`/`path`/`input`, also a single call. With an approval scope: all paths valid; asked by `describe`, 20 at a time; every answer from the same binding, no error, nothing missing, exactly the asked paths; else no scope (then the approval asks for the whole call). | …/providers/integration/executor/executor-approval.ts:1-80 |

## Access

Accounts only from the context. The identity secret is the deployment's encryption key: never log an actor id together with a key.

## Transactions

None; callers may hold a provider lock, so every call obeys the deadline of the context.

## Build steps

1. `safety`. 2. Pipedream with a test server. 3. DigitalOcean. 4. Hints.

## Acceptance tests

Must exist before the run: 1–5.

1. Account of another actor whose id contains ours → ignored (connections and endpoints). (D3, D7)
2. Route with another revision, with the id of a revoked connection; two accounts and none named. (C8)
3. Invoke 404 with the same endpoint → not sent again. (D7)
4. Secrets in error, text, key and number of a result. (C2, C3)
5. Delete with a list error; with 404; unreferenced with one kept account. (C10, D5, P10)
6. 30 callers → one token request; 401 → new token next time. (P1)
7. http address, address with a user. (C5)
8. Two new accounts → no resolution. (P8)
9. Describe with 41 paths → three requests; one missing → no scope; binding changes → no scope. (H2)
10. 2 MiB + 1 byte. (C1)

## Traps

- `x-pd-external-user-id` must be the account owner's, not the caller's.
- Pipedream returns the address of its connect page: add `app` as a query value, do not build the address by text.

## Open points

- None.
