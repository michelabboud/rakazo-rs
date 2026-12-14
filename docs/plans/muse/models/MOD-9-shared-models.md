# MOD-9 · Models shared by an organization, and the server's own model

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-3, MOD-4, MOD-6 (its check of a new connection), ORG-1 and ACC-1 (`system_tx`, change signals, `rakazo_db::security_events::record`), ORG-2 (organization roles) |
| Grade | **C** shared keys and roles. Tests by Ari or Opus before the run |
| Size | 9 procedures · about 900 new lines |
| Files you may create or edit | new `crates/db/src/organization_models.rs`, `crates/db/src/deployment_model.rs`; new `bins/api/src/models_pg/{organization_connections,deployment_model}.rs`; new `crates/adapters/src/models/deployment_env.rs`; new `bins/api/tests/{pg_organization_models,pg_deployment_model}.rs` |
| Shared lines | `crates/db/src/lib.rs`: two `pub mod` lines · `crates/adapters/src/models/mod.rs`: `pub mod deployment_env;` · `rpc_models_pg.rs`: nine arms · `pg_procedures.rs`: nine procedures |

## Scope

`/rpc/models/organizationConnections/{available,select,list,create,remove}`; `/rpc/models/deployment/{get,update}`; `/rpc/deployment/{get,update}`; and for others: the model of the environment, the model an administrator saved, and its key.

Not here: which model a run takes (MOD-10); the administrator flag (T2, taken as a function); credit offerings (BIL-13).

## Today in Rust

`bins/api/src/rpc_models*.rs` answers from memory. Contract types in `crates/contracts/src/models.rs`. `crates/db/src/secrets` of MOD-3 knows the cleanup kind `deployment_model`.

## Tables

- `organization_model_connections`: `id`, `organizationId`, `provider`, `modelId`, `label`, `supportsImages`, `secretId` (a record id; there is **no** row in `secrets`), `ciphertext`, `createdAt`.
- `space_members`: `organizationModelConnectionId`, `organizationModelProvider`, `organizationModelId`.
- `deployment_settings` (row `default`): `deploymentModelProvider`, `deploymentModelId`, `deploymentModelCredentialCipher`, `defaultModelProvider`, `defaultModelId`, `modelCreditsEnabled`.

## Behaviour

`R` = `apps/api/src/routes/organization-model-connections.ts`, `D` = `apps/api/src/models/deployment-model-settings.ts`, `M` = `packages/adapters/src/models/deployment-model.ts`.

| Id | Rule | TS |
|---|---|---|
| S1 | Usable connection: its organization is live, owns this Space (Space not being deleted), and the caller is a member of the Space and not a guest of the organization. One statement. | `packages/db/src/spaces/organization-items.ts:26-49` |
| S2 | `available`: `{connections, selectedId, canManage}`. Not a member → empty list, null, false. Order `createdAt`, `id`. Each: `id, provider, modelId, label, supportsImages`. `selectedId` is the stored column, also when it is not usable any more. `canManage` = may manage the organization (ORG-2). | `R:33-55` |
| S3 | `select` `{id or null, expectedId?}`: with an id the connection must be usable (S1), else 404 `Organization model connection not found`. Writes the three columns (or nulls) of the caller's `space_members` row; with `expectedId` only when the present one equals it, else 409 `The selected organization model changed.` No row → the 404. | `R:56-94` |
| S4 | `select` publishes `preferences` on `preferences:<userId>`. | `R:89-92` |
| S5 | `list`: only who may manage; else the refusal of ORG-2 for "organization admin required". `id, provider, modelId, label`. Never a key. | `R:95-107` |
| S6 | `create`: authority; then the connection check of MOD-6 for a new connection (no saved one is used); then MOD-4 H6 for this model; a sealed value **always** sealed locally (`ephemeral`), so that the row holds everything. | `R:108-134` |
| S7 | `create`, in the transaction: lock the organization's members (ORG-2), check authority **again** and for the same organization, insert. Then publish the organization change. | `R:136-162` |
| S8 | `remove`: find the Space's organization, lock its members, check authority, delete by id **and** organization; none → 404. | `R:164-190` |
| S9 | The members' three columns stay after a removal. A run then refuses (MOD-10 K2); it does not change to another model. | `R:164-190`, `packages/adapters/src/runs/turn/run-model.ts:291-294` |
| D1 | `deployment/get` and `deployment/update` always answer 403 `FORBIDDEN` (signed in). | `apps/api/src/routes/account.ts:389-397` |
| D2 | `models/deployment/get`: administrator only (T2). `{provider, modelId, keySaved, providers}`. | `D:46-72` |
| D3 | It can be set only when credits are off (flag and setting) and no offerings are configured; else `provider`, `modelId` null and `providers` empty; `keySaved` still says whether a key is stored. | `D:37-58` |
| D4 | `providers`: catalog order; a provider appears with its models that need only a key: not a placeholder, no presets, no routing fields, sign-in `api-key` or `both`, no host configuration needed, not hidden (MOD-1 C10). | `M:139-170` |
| D5 | The saved model counts only when all three columns are set, D3 holds and D4 still has it. | `M:94-111` |
| U1 | `update` with a provider: D3 → 400 `This server's model is set by its operator`; allow list text; provider not in D4 → `Choose a provider that connects with a key`; model not in its list → `Unknown model for this provider`. | `D:165-180` |
| U2 | New key: MOD-2 K1 to K4, then one trial call (MOD-6 `TrialCall`). A refusal → 400 with the safe text, else `Invalid model connection`. Sealed as `{"kind":"api_key","key":…}` with record id `deployment-model`. | `D:182-196, 217-239` |
| U3 | Without a key: the saved provider must be the same and have a key, else `Enter an API key`. Another model → the trial call with the saved key. | `D:197-207` |
| U4 | In the transaction: credits switched on meanwhile → U1's first text; a kept key that is not the stored one any more → 409 `The model settings changed. Try again.`; nothing changed → no write, no event. | `D:100-126` |
| U5 | `provider: null`: the three columns null; no stored key → nothing. | `D:85-92, 109` |
| U6 | A replaced or removed key is cleaned up by MOD-3 (kind `deployment_model`); a new one that was not saved as well. | `D:127-133, 156-161` |
| U7 | Security event after the commit, written here with `security_events::record` and not by ACC-1's table: `credential.deleted` without provider, `credential.changed` when a key was there, else `credential.created`; metadata `{procedure:"models.deployment.update", kind:"deployment_model", provider}` (the old one after a removal). | `D:136-150, 160` |
| U8 | Then publish on `deployment:model` the kind `deploymentModel`. The answer is D2's. | `apps/api/src/routes/models.ts:819-833` |
| V1 | Environment: provider `PI_DEFAULT_PROVIDER` or `openrouter`; model `PI_DEFAULT_MODEL`, else the registry's for this provider, else the OpenRouter default; key from the variable the registry names for **this** provider; unknown provider → no key. | `M:49-64` |
| V2 | Host sign-in: no key, a model named, `PI_DEFAULT_CREDENTIALS=host`, and: `local` → the model is in `RAKAZO_LOCAL_MODELS`; others → the registry says the host supplies it. | `M:54-61` |
| V3 | `configured` = key or host sign-in. With offerings: the default offering, no key. | `M:38-48, 62-68` |
| V4 | `saved_key(store, settings)`: open with record id `deployment-model`; another kind than a key → error. | `M:126-133` |

## Access

| Procedure | Who |
|---|---|
| `available`, `select` | member of the session's Space, for their own row |
| `list`, `create`, `remove` | who may manage the organization of the session's Space |
| `models/deployment/*` | administrator of the server |

No answer, event or log has a key, a sealed text or a record id.

## Transactions and order

`select`: SERIALIZABLE with a repeat on conflict, or READ COMMITTED with `SELECT … FOR SHARE` on the connection row; use the second. `create`, `remove`: organization members' lock first, then rows. `update`: SERIALIZABLE, at most 3 repeats; row `default` by upsert. The trial calls run before any transaction. When the organization is deleted, the foreign key deletes its connections; no code for it. `space_members."organizationModelConnectionId"` has no foreign key, so S9 holds after a removal, and `select` needs its lock.

`organization_model_connections` is visible only in the system context: every statement on it runs on ORG-1's `system_tx::begin` and has the organization id, and for S1 the caller's membership, in the same statement. The upsert of `deployment_settings` sets `updatedAt` and names only its own columns; a trigger keeps `computerHostEnabledAt`.

## Build steps

1. `deployment_env.rs`: V1 to V3 as a pure function of a map and the catalog; `struct DeploymentModel { provider, model, key: Option<SecretText>, configured, host_credentials }`.
2. `organization_models.rs`: `usable(conn, user, space, id)`, `selected(conn, user, space, id, provider, model)` (additionally the caller's column equals the id; MOD-10 uses it), list, insert, delete.
3. `deployment_model.rs`: read, `active(settings, catalog)`, update. 4. Handlers and arms.

## Acceptance tests

`pg_organization_models.rs`:
1. Owner creates; member of the Space sees and selects it; guest, member of another organization, member of a Space that is being deleted: not listed, `select` 404 with the same text as an unknown id.
2. Member calls `list`, `create`, `remove`: refused; no trial call is made.
3. The owner loses the role between check and insert (hook): nothing stored.
4. `select` with the right and a wrong `expectedId`; `null`; two parallel with the same `expectedId`: one 409.
5. Remove: the member's columns stay, `available` shows `selectedId` and no such connection.
6. Two Spaces: the choice is per Space.
6a. The organization is deleted: its connections are gone, the columns of a member elsewhere are untouched.
7. The row's sealed text opens with `secretId`; there is no `secrets` row; a remote store (fake) is never called.

`pg_deployment_model.rs`:
8. Not an administrator: 403 for both; `deployment/get` and `update`: 403 also for an administrator.
9. First key, second key, other model without key, other provider without key, remove, remove again: rows, answers and exactly one event each (none for the last).
10. Key replaced by another administrator during the trial call: 409 for the kept-key case.
11. Credits on: view empty but `keySaved` true; update 400.
12. V1, V2, V3 as a table, with made-up values. A provider with an unknown id never gets another provider's key.

## Traps

- `secretId` of an organization connection is only the record id of its sealed text. Do not join `secrets`.
- `selected` (runs) and `usable` (choosing) differ: a run needs the column to point at this connection.
- The administrator's key is for everyone on the server and is not the environment's key. They are never mixed (MOD-10 K7).

## Open points

- The test for `requireAdmin` comes from T2. Until then use the same function as the administrator procedures that exist in Rust.
