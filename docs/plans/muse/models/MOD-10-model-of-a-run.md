# MOD-10 · Which model, key and limits a run uses

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-1, MOD-2, MOD-3, MOD-4, MOD-8, MOD-9, MOD-19; BIL-10 (`model_funding_access`); ACC-7 (`declined_keys`) |
| Grade | **C** decides whose key pays and which server gets the conversation. Tests by Ari or Opus before the run |
| Size | 0 procedures · about 1,300 new lines |
| Files you may create or edit | new `crates/model-access/src/{select,connection,limits,background}.rs`; new `bins/worker/src/run_model/{mod,start,computer}.rs`; new `bins/api/src/models_pg/setup.rs`; new `bins/worker/tests/pg_run_model.rs`, `crates/model-access/tests/pg_background_model.rs`; edit `crates/adapters/src/pi_runtime.rs` (only `PiRuntimeConfig::resolve`, B7), `bins/worker/src/run_context/pg.rs` and `run_context/mod.rs` (only the model part), `bins/worker/src/runtime.rs` (only where the default model is set); delete `bins/worker/src/run_context/model_settings.rs` after moving its tests |
| Shared lines | `crates/model-access/src/lib.rs`: four module lines · `bins/worker/src/lib.rs`: `pub mod run_model;` · `bins/worker/src/dispatch.rs`: one call `run_model::start(...)` between `run_context::prepare` and `runtime.run` · `bins/worker/src/main.rs`: pass catalog and secret store into the worker state |

## Scope

From the run, its bot, the Space's locked model, the member's main model and the server's model to one ready `AgentRunModel`; the failure texts when there is none; limits, images and thinking level from the saved settings; the model for computer steps; `deployment_access`.

Not here: building requests (MOD-11, 20, 21, 22, 23); changing the model while a run goes on (MOD-12); charging (BIL-13); one answer outside a run (MOD-13; it calls `for_background`). The choice and the opening live in `crates/model-access` (created before MOD-8), because the API needs them too; only what belongs to a run lives in the worker.

## Today in Rust

- `run_context/pg.rs:412-470` takes `rakazo_runs` model columns and reads limits through `run_context/model_settings.rs`. It opens the connection's secret for limits only: the saved **key, address and headers never reach the request**. `BACKLOG.md` names this.
- `crates/adapters/src/pi_runtime.rs:184-256` then takes a key from the environment by provider name.
- `AgentRunModel`, `ModelOAuth`, `ModelBilling` in `crates/adapters/src/agent_runtime.rs:256-301` have all fields that are needed.

## Tables

Read: `rakazo_runs` (made by the worker itself, not in the base schema), `runs` (`modelProvider`, `modelId`, `modelPinned`, `thinkingLevel`), `bots` (`modelProvider`, `modelId`, `modelCredentialId`, `thinkingLevel`), space policy (model lock), and the tables of MOD-4, MOD-9, MOD-19. Written: `modelProvider`, `modelId` of the run (A8).

Context: the tenant context of the run's Space and `userId` for all reads; `organization_model_connections` through MOD-9's functions, which use the system context. A deleted connection leaves `bots."modelCredentialId"` null (foreign key): then the bot has no preferred connection. A run keeps its own pin.

## Behaviour

`T` = `packages/adapters/src/runs/turn/run-model.ts`, `S` = `packages/adapters/src/models/model-selection.ts`, `L` = `packages/adapters/src/models/model-roles.ts`, `C` = `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts`, `G` = `packages/adapters/src/runs/turn/run-model-start.ts`, `P` = `packages/adapters/src/runtime/pi/`.

**Choosing**

| Id | Rule | TS |
|---|---|---|
| A1 | Own choice: pinned run with provider and usable id → the run's provider, model, level. Else the bot's, with its preferred connection. Columns of an unpinned run only record what was used; they are never a choice. | `S:1169-1186` |
| A2 | A model locked by the Space replaces A1: no preferred connection; the level of A1 is kept only when A1 had no provider or the same provider and model. | `packages/adapters/src/runs/assembly/run-assembly-records.ts:387-402` |
| A3 | Connection of the choice: MOD-4 H2 with the bot's preferred id, then H1, H3. | same file `:404-414` |
| A4 | Member's main model: MOD-19 E5. | `L:224-248` |
| A5 | Which wins: the choice, if it has a connection, or if the server pays for its provider (credits on and it is the server's provider, or an approved offering). Else the main model, if it is pinned to a connection, an offering or an organization model, or has a connection or is paid the same way. Else the server's default (MOD-19 E1). Provider, model and connection always come from the same source. | `L:251-298` |
| A6 | Level: the choice's, else the main model's when the selected model is the main model. If there was a choice that could not be used: none. | `L:299-318` |
| A7 | Pinned or locked: first check the connection (not for a provider the server pays for): none → `Connect that model provider first`; a model neither the cards nor a live list know, and not the connection's own → `Unknown model for that provider` (not checked here for `openai-compatible` and CLI). If A5 selected another provider or model → `Connect that model provider first`. Such a run never uses another model. | `S:1223-1246`, `C:132-143, 188-199` |
| A8 | An unpinned run stores the provider and model it starts with, guarded by status `running`, this worker and this fence. In `runs` and `rakazo_runs`. | `C:240-247` |
| A9 | `fixed_personal_connection` = A5 took the choice on exactly the bot's preferred connection. Then, for a locked model and for an organization model, there are no backups. | `L:309-311`, `C:202-211` |
| A10 | Nothing selected → `Connect a model in Settings before running bots.` | `G:120, 179-185` |
| A11 | A Space lock set after a paused turn began, for another model than its own: the run fails with `This Space's owner chose the model for every bot` (`packages/db/src/spaces/space-policy.ts:32-36`). | `run-assembly-records.ts:460-467` |

**Opening the connection**

| Id | Rule | TS |
|---|---|---|
| K1 | First the allow list, with the provider's canonical id: `This model provider is not allowed on this server.` Before any request and before a key is opened. | `T:282-283, 432-433, 543-545` |
| K2 | Organization model (id starts with `organization:`, the constant at `packages/adapters/src/models/model-roles.ts:33`): `organization_models::selected` (MOD-9); none → `Choose an available organization model or switch to your saved model.`; a sign-in or CLI → `The organization model requires an API key.`; sign-in rule MOD-1 C25; no key → A10's text. Billing `organization`. | `T:269-315` |
| K3 | Personal connection: its provider equals the wanted one (canonical), else `Model connection does not match provider`. The secret is read with user and `spaceId IS NULL`. | `T:429-437` |
| K4 | Secret row gone: fixed connection → retired error `Connect that model provider again.`; otherwise the run fails with this text too. **Differs from TS**, which in one configuration continues with the server's key (`T:445-449`): do not port that branch. | `T:438-450` |
| K5 | MOD-1 C25 refuses, unless the account's live list has the model (wait at most 8 s). Then MOD-8 `usable_auth`. A connection with a list must enable the model: `Unknown model for that provider`. | `T:155-171, 470-495` |
| K6 | Address of a compatible server: MOD-2 E1 to E5, with its text. Account, gateway, project, region and zero data retention as stored; a Cloudflare provider without its ids → its text. | `T:317-363` |
| K7 | No connection: only for the server's model. Credits off and the saved model of MOD-9 matches provider and model → its key. Else the environment's key, only when its provider is this provider. With offerings: BIL-13's material. | `T:540-563`, `T:146-148` |
| K8 | No key and none needed: `local`; `openai-compatible` with an address; CLI; the scripted runtime; host sign-in of exactly the server's provider. Else A10's text. | `T:231-246` |
| K9 | `connection_id` = the connection, the organization prefix id, or `credits:{offering}`. Billing: server pays with credits; own key; own subscription (`model_secret::billing`). | `T:249-266`, `packages/adapters/src/models/model-secret.ts` |
| K10 | Every secret value that was opened (key, tokens, header values) goes into the run's list of values to hide before any other step uses it. | `T:302-303, 452, 532-534, 248` |
| K11 | A connection of the member pays for itself: never charged, also when credits are on. | `T:249-259` |

**Limits**

| Id | Rule | TS |
|---|---|---|
| M1 | Settings: MOD-4 G1 to G3. A card keeps its own images and thinking; the live list of a ChatGPT account adds window, thinking and images. | `T:339-362, 497-509` |
| M2 | Level: the run's (A6), else the model's own saved one, else the connection's for its own model. | `T:504-508, 595-597`, `packages/core/src/models/model-settings-form.ts:264` |
| M3 | Card: by canonical provider and exact id. Else OpenRouter: a made-up card when the id is the server's default or a window was saved: thinking on, text only, price 0, window saved or the default, output min(32,768, half the window). Else the sibling of MOD-1 C29. Else `No model`: the run fails with kind "model". | `P pi-runtime-models.ts:70-130` |
| M4 | Saved window and output replace the card's. An unlisted model takes thinking and images from the saved settings. | `:131-145` |
| M5 | Level sent: not a thinking model → off; else the wanted one or the default level, clamped (MOD-1 C6). | `:61-68` |
| M6 | Output limit: saved, else `RAKAZO_LOCAL_MAX_TOKENS` for `local`, else 32,768 for a thinking model, else the default 4,096; not above the card's; not above a quarter of the window. | `P pi-runtime-limits.ts:151-202` |
| M7 | Window = min(model, the run's own budget). | `:143-145` |

**Starting**

| Id | Rule | TS |
|---|---|---|
| B1 | Credits on, not an organization model, and BIL-10 says no → `Subscribe in Billing to keep running bots.` before a key is opened. (BIL-13's `access::check`; call it here once it exists.) | `G:117-129` |
| B2 | The member declined the receiving company (ACC-7) for a resumed turn's models → `Review AI data sharing in Account settings before continuing.` Recipient key: provider, or the origin of a compatible address. | `G:113-115`, `packages/adapters/src/models/model-ai-recipient.ts:32-106` |
| B3 | Errors of K1 to K8 and a retired sign-in are final: the run fails with their text. A refused sign-in that may work later: first the backups, else the error goes back to the queue. Anything else (store down, database): retry of the job. | `G:167-185`, `T:89-99` |
| B4 | A final failure first tries the backups (MOD-12 N1) unless A7 or A9 forbids it. The backup is opened with "a stored secret is required": a missing one is an error, never the server's key. | `G:55-90, 182` |
| B5 | Failure of the account (retired, not connected, credits) in a routine's run: the routine backs off and may pause. Call the hook of the routines area. | `C:165-183` |
| B6 | Computer steps: only when the run has a graphical computer and is not resuming a saved turn, and the main model has a `connection_id`: the role `computer`, primary then fallbacks; take the first that opens and can do computer steps; the main model itself on the same connection → none. Failures are logged with the provider only. | `packages/adapters/src/computers/computer-model-settings.ts:23-65` |
| B7 | `PiRuntimeConfig::resolve` takes key and address from `AgentRunModel` only. No environment lookup by provider name on the PostgreSQL path: `run_model` supplies the key. Memory mode keeps the present lookup behind an explicit `KeySource::Environment`. `local` address from `RAKAZO_LOCAL_MODELS_URL`; a keyless compatible server gets the placeholder `local`. | `P pi-runtime-models.ts:146-153` |
| D1 | `deployment_access(actor)`: `credits_available`, and `has_deployment` = (environment configured or MOD-9 D5) and (no credit purchases, or credits available). Used by MOD-5 and MOD-19. | `apps/api/src/routes/shared.ts:142-164` |
| D2 | `model_setup(actor)`: the main model when it has a connection, an organization model, or hosted credits; else the server's default; `needs_model` = not scripted, no main, no deployment. `has_usable_model` for sending messages (ORG-11) is `!needs_model`. | `shared.ts:167-196` |
| D3 | `for_background`: the bot's own choice (bot by id **and** Space), with A2 for a locked model and A3 for its connection; then A4, A5. No run columns, no pin, no A7, no A8, no backups. | `T:742-807` |
| D4 | Nothing selected → A10's text. A locked model and A5 selected another one → A10's text. | `T:808-811` |
| D5 | The connection is opened as K1 to K11. A selected personal or organization connection whose secret is missing is an error, never the server's key. Limits M1 to M7. Whether the person may use credits (B1) and consent (B2) are checked by the caller. | `T:812-836` |

## Access

The run's `userId` decides every read, never the bot's owner: a shared bot runs on the connection of the person who asked. Organization models need that person's membership at this moment. Any lookup by connection id has `userId` in the statement.

## Transactions and order

No transaction around the whole. Order: read run, bot, policy, main, settings (one connection, REPEATABLE READ READ ONLY) → choose (pure) → B1 → B2 → open (MOD-8 takes its own lease) → A8 as one guarded update; 0 rows → the run is not ours any more, stop. `ModelOAuth` gets the functions of MOD-8 (`store_refreshed`, refresh, retire) as callbacks.

## Build steps

1. `select.rs` (pure): A1, A2, A5, A6, A9 over structs, with the table test of step 1 below first.
2. `limits.rs` (pure): M1 to M7; move the tests of `model_settings.rs`.
3. `connection.rs`: `async fn open(deps, scope, Selected, OpenOptions) -> Result<OpenedModel, ModelSetupError>`; `enum ModelSetupError { Final{text, account: bool}, Rejected(text), Temporary(..) }`.
4. `background.rs`: `pub async fn for_background(access: &ModelAccess, user: &str, space: &str, bot: Option<&str>) -> Result<OpenedModel, ModelSetupError>`, rules D3 to D5. `start.rs`: `start(deps, run, …) -> Result<Started, ModelSetupError>`. 5. `computer.rs`. 6. B7, then the wiring in `dispatch.rs`: failure text through the existing `settle_…` path with kind `model` or `key`. 7. D1, D2: `bins/api/src/models_pg/setup.rs`, on MOD-9's functions.

## Acceptance tests — `bins/worker/tests/pg_run_model.rs`, with a local server that records each request

1. Pure table (at least 20 rows): pinned, bot, locked, main, organization, offering, server default; each with and without connection, credits on and off; expected provider, model, connection, level.
2. A saved compatible server: the request arrives at its address with its key, its headers, its window and output limit. Nothing arrives at the default address.
3. Saved key for `openrouter` and an environment key: the saved one is sent. No saved one: the server's only when its provider matches.
4. Connection row without its secret: the run fails with `Connect that model provider again.`; **no request is sent**, also with an environment key for this provider.
5. Pinned run whose connection is gone, with a working backup: fails, no backup. Unpinned: starts on the backup.
6. Two members, one shared bot: each run uses the caller's key. The bot's preferred connection belongs to the owner: the other member's run ignores it.
7. Organization model: selected, then removed → K2's text; member made guest → the same; another Space of the member → own model.
8. Expiring sign-in: one refresh, the new token is sent. Ended sign-in: `This code expired. Start again.`, the routine hook is called.
9. Provider outside the allow list: text, no request, no refresh.
10. Space lock: the bot's model is ignored; locked model not connected → text, no other model.
11. M6 as a table. M3 for an unlisted OpenRouter id with and without saved window.
12. The store does not answer: the job is retried, the run is not failed.
13. The answer of the run, its events and the log have none of the keys, tokens or header values.
14. A8 with a moved fence: no request is sent.
15. `pg_background_model.rs`: bot with own choice, without, with a connection of its owner while another member asks, Space lock connected and not connected, organization model, nothing configured (A10's text).

## Traps

- `rakazo_runs` and `runs` both have model columns; the pin is `modelPinned`, not "columns are set".
- The connection's `provider` may be an old name of the same provider: compare canonical ids, send the canonical one.
- `thinkingLevel` null and "off" differ: null lets M5 choose the default.
- Public API tasks (`deployment_model`) take the server's model only (as `run_context/pg.rs:415-426` today).

## Open points

- TS also accepts an openrouter key from the environment for runs of the provider `openrouter` in general (`T:239-246`). Here that is only K7: the key belongs to the server's own model. Report it if an existing deployment depends on the wider form.
- Vertex, Bedrock and Azure are sent by none of the packages (README). Their models fail with kind "model" and the text `This model provider is not available on this server yet.`
