# CON-10 · The list of app connectors, their credentials, and the gate for provider calls

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-17 (`connector_tool.rs`), CON-P0, MOD-3 or the shared `secret_seal` helpers that exist already |
| Grade | C — reads the deployment's provider keys |
| Size | about 1,000 new lines without tests |
| Files you may create or edit | `crates/adapters/src/apps/{mod,provider,registry,settings,accounts,fake}.rs`, `crates/db/src/provider_gate.rs`, `crates/db/src/integration_provider_configs.rs`, `bins/api/src/rpc_integration_setup_pg.rs`, `crates/adapters/tests/pg_app_settings.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod apps;` · `crates/db/src/lib.rs`: the two modules · `bins/api/src/lib.rs`, `app.rs`, `pg_procedures.rs`: `integrationSetup/get`, `integrationSetup/save` |

## Scope

The trait every connector of apps implements, the registry that sends a call to its connector, the settings that turn saved or environment credentials into a connector, the gate that limits transactions waiting for a provider, a fake connector for tests, and the two procedures `integrationSetup/get` and `integrationSetup/save`.

Not here: Composio itself (CON-20, CON-21), Pipedream and DigitalOcean (CON-13), connections of people (CON-11, CON-12, CON-24).

## Today in Rust

- `crates/adapters/src/connectors.rs`: `ComposioSettings::from_env` (478), `PipedreamSettings` (559), `connector_actor_id` (162) are usable. `ConnectorRegistry` (658) and `FakeConnector` (836) describe fixtures only: leave them for memory mode.
- `bins/api/src/rpc_registry_fill.rs` answers both procedures in memory (routes 326-327).

## Tables

`integration_provider_configs`: `id` (= provider id), `ciphertext`, `updatedAt`. Sealed with record id `integration-provider:<id>`, JSON:
`{"provider":"composio","apiKey"}` · `{"provider":"pipedream","clientId","clientSecret","projectId","environment"}` · `{"provider":"digitalocean","token"}`. The row `mcp-oauth-default-clients` belongs to CON-1.

## Contract

```rust
pub struct AppContext { pub operation_id: String, pub space_id: String, pub user_id: String, pub organization_id: Option<String>,
    pub connected: Vec<ConnectedAccount>, pub signal: AbortSignal, pub deadline: Option<Instant>, pub read_file: Option<Arc<dyn FileReader>>, pub ask: Option<Arc<dyn AskPerson>> }
pub struct ConnectedAccount { pub id, pub connector_id, pub external_id /* provider slug */, pub display_name, pub provider_ref: Option<String>, pub organization_id: Option<String> }
pub trait AppConnector: Send + Sync {
    fn id(&self) -> &str;
    fn traits(&self) -> ConnectorTraits; // which optional parts exist
    async fn catalog / list_app_tools / discover_tools / resolve_call / execute
    async fn connected_external_ids / connected_refs -> Option<Vec<String>> / reconnect_refs / needs_reconnect / connection_ready
    async fn begin(BeginRequest) -> Begin { authorization_url: Option<String>, state: Option<String>, requires_completion: bool, expires_at: Option<String> }
    async fn complete / revoke
    async fn resolve_account_id / accounts_before_sign_in / account_identity / cancel_authorization / revoke_unreferenced
}
pub struct ConnectorTraits { pub resolves_accounts, pub lists_before_sign_in, pub identifies_accounts, pub cancels_authorizations, pub revokes_unreferenced: bool,
    pub legacy_sign_in_lifetime_ms: Option<i64> }
pub enum AppError { Refused(String), AuthUnavailable(String), PreDelete(Box<AppError>), Http { status: Option<u16>, message: String }, Aborted, Other(String) }
```

Use boxed futures like the rest of the crate if it has no `async_trait`.

## Behaviour

`I` = packages/adapters/src/integrations/integration-provider-settings.ts, `G` = …/connector-registry.ts, `K` = packages/adapter-kit/src/interfaces.ts:349-405.

### Settings

| Id | Rule | TS |
|---|---|---|
| S1 | Provider ids in this order: the list `INTEGRATION_PROVIDER_IDS` (`composio`, `pipedream`, `digitalocean`). A saved row wins over the environment, also when it cannot be used. | I:78-113 |
| S2 | `prepare(id) -> (connector or none, reference)`; the reference is the stored text of the row, none for environment credentials. The row is read every time; the connector is kept while text and SHA-256 of the opened JSON are the same. A connector keeps its own caches, so it must not be built again for each call. | I:105-135 |
| S3 | The JSON's `provider` must be the row's id, else `Integration provider configuration does not match`. An error of a row never shows its content. | I:126-128 |
| S4 | `prepare_for_transaction()` → the connector plus `recheck(conn)`: true while the row's text is still the same. It is asked inside the transaction, before the first provider call. | I:235-249 |
| S5 | Without credentials: catalog, tools and connected lists are empty; `needs_reconnect` false; `begin`, `complete`, `revoke`, `connection_ready`, `execute` fail with `Set up an integration provider in Integrations first`. `resolve_call` fails only if the call has a route. | I:258-312 |
| S6 | The optional parts of a connector are known only after preparing; code that asks `traits()` uses the prepared one. | I:226-234 |
| S7 | `configured_ids()`: saved rows and environment, in S1's order. | I:95-99 |
| S8 | `connected_plugins(user)`: from `composio` only, 15 s for all: connected slugs, and the refs of signed-in accounts; failing refs alone → `refs_failed = true`, the slugs stay. | I:170-192 |
| S9 | At start each configured connector warms its directory in the background; a failure is a warning. | I:199-209 |

### Registry

| Id | Rule | TS |
|---|---|---|
| R1 | Default connector `composio`: stored cards and older clients name none. Two connectors with one id are a start error. | G:17-29 |
| R2 | `managed(id)`, `managed_all()`: connectors that people can sign in to, in the order of registration. `end_run(run_id)` goes to all. | G:31-43 |
| R3 | Discovery asks all connectors at the same time; one that fails gives no tools and one log line with its id. | G:54-68 |
| R4 | A name that is taken becomes `<connector>.<name>`, then `<connector>.<name>.2`, `.3` … in the order of registration. A tool without a route gets `{connectorId, toolName}` with its first name. | G:69-87 |
| R5 | `execute`: connector from the route, else the default. Unknown → error event `unknown connector <id>`. A connection id (route first, then the call) that is not among the context's accounts of this connector → `The selected connected account is unavailable.` Otherwise the connector sees only that account, and the route's `toolName` as tool name. | G:89-119 |
| R6 | `resolve_call` without a connector in the route: the first connector that answers; with one: only that one. | G:121-135 |

### Accounts (pure)

| Id | Rule | TS |
|---|---|---|
| A1 | `scope_tools(tools, account)`: suffix = first 16 hex of SHA-256 of `JSON.stringify([account id, tool name])`; name `<tool>__<suffix>` up to 46 characters of tool name, else `account_<suffix>__<tool>`. Description plus `\nConnected account: "<display name>" (<id>)`. Route: `resourceId` = app, `connectionId`, `resourceRevision` = provider ref, group `<app> (<display name>; <id>)`; values already in the route stay. | integrations/connector-accounts.ts:20-58 |
| A2 | `approved_accounts(context, connector, app)`: accounts with a ref that is not the app's slug, each ref once. | :65-87 |
| A3 | `resolve_account_call`: exact name, else the only account tool with that action. | :11-18 |
| A4 | `connector_actor_id`: exists; check it against the cited lines with a fixed example. | :90-101 |

### Gate (`provider_gate.rs`)

| Id | Rule | TS |
|---|---|---|
| G1 | `run(key, wait, work)`: at most one running piece of work per key and at most `max(1, pool_max / 2)` altogether, in one process. Waiting work starts in the order of arrival, skipping keys that are busy. | packages/db/src/billing/provider-transactions.ts:18-79 |
| G2 | Waiting longer than `wait` → `ProviderBusy`, at the API SERVICE_UNAVAILABLE `Try again in a moment.` | :10-15; apps/api/src/rpc-errors.ts:131-136 |
| G3 | A slot is free again when the work ends, fails or is dropped. | :53-66 |

### Procedures

| Id | Rule | TS |
|---|---|---|
| P1 | `integrationSetup/get` → `{canConfigure:false, needsSetup:false, webUrl:"<web origin>/integrations/setup", providers:[]}` for everyone. | apps/api/src/routes/onboarding.ts:128-133 |
| P2 | `integrationSetup/save` → always FORBIDDEN without an own text; nothing is stored. Saved rows are written by the operator's tool of the TS installation and only read here. | onboarding.ts:134-138 |

## Access

`integration_provider_configs` belongs to the deployment and has no row security: the administrator check of the procedure decides. No answer, log or error carries a key, a token or part of one.

## Transactions and order

`prepare` is outside any transaction. The gate is taken **before** a pool connection, never while holding one. Transactions under the gate have a limit of 60 s; the packages that hold one across a provider call (CON-11, CON-12) name that as their exception.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `integration_provider_configs.updatedAt` has no default: set it in the insert and in `ON CONFLICT (id) DO UPDATE`, from the database clock.

## Build steps

1. Gate with tests on paused time. 2. Trait, accounts, fake: the fake records calls, can be told to wait, fail or return accounts, and has each trait switchable. 3. Registry. 4. Settings with a factory, so tests build fakes from saved JSON. 5. Procedures.

## Acceptance tests

Must exist before the run: 1–4, 6.

1. Row saved, changed, removed: new connector, new connector, environment connector; unchanged row: the same one (its call counter goes on). (S1, S2)
2. `recheck` after a change in another connection → false. (S4)
3. Broken row: error without content, and no fall back to the environment. (S1, S3)
4. A call with the connection id of another person, of another connector, of a revoked account: refused before the connector is asked. (R5)
5. Two connectors with a tool `search`, three times. (R4)
6. Gate: 3 slots, keys a, a, b, c, d: order of start; a busy key does not block others; waiting time; dropped work frees its slot. (G1–G3)
7. One connector fails in discovery: tools of the other ones. (R3)
8. Names of A1 for 46 and 47 characters, equal to values computed by TS and written into the test. (A1, A4)
9. P1, P2.

## Traps

- `JSON.stringify` writes non-ASCII characters as they are; so does `serde_json`.
- The gate counts one process. API and worker each have their own.

## Open points

- TS can also save credentials through `IntegrationProviderSettings.save` (I:137-163), but no procedure reaches it. Not ported; if the operator's tool moves to Rust, it belongs there.
