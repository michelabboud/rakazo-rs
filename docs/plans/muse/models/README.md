# Models, keys and the model of a run

23 packages: 1 of grade A, 12 of grade B, 10 of grade C. Run them in this order.

| # | Package | Grade | New lines | Waits for |
|---|---|---|---|---|
| 1 | MOD-1 Model catalog: cards, names, aliases, `resolve_runtime_model` | A | 1,100 | nothing |
| 2 | MOD-2 Requests to model servers: addresses, probes | C | 1,200 | MOD-1 |
| 3 | MOD-3 Saved secrets: one store for all areas, job `secret.cleanup` | C | 750 | ORG-1, build step 1 only |
| 4 | MOD-24 Reading a provider's error | B | 1,150 | nothing |
| 5 | MOD-4 Saved model connections | C | 1,500 | MOD-1, 2, 3; MEM-1, ACC-5 |
| 6 | MOD-5 The model list | B | 800 | MOD-2, 4 |
| 7 | MOD-19 Model roles and backups | B | 1,300 | MOD-4, 5; ACC-5 |
| 8 | MOD-6 Connect and disconnect | C | 1,300 | MOD-2, 3, 4, 19 |
| 9 | MOD-7 Sign-in with a subscription | C | 1,400 | MOD-6 |
| 10 | MOD-8 Renewing the tokens of a subscription | C | 700 | MOD-2, 4; MTG-1 |
| 11 | MOD-9 Models shared in an organization, the server's model | C | 900 | MOD-3, 4, 6; ORG-1, 2; ACC-1 |
| 12 | MOD-10 The model of a run | C | 1,300 | MOD-1 to 4, 8, 9, 19; ACC-7, BIL-10 |
| 13 | MOD-11 Model requests: frame, limits, cancel, usage counts | B | 1,250 | TOOL-3, MOD-10 |
| 14 | MOD-23 Protocol: chat completions | B | 1,000 | MOD-11 |
| 15 | MOD-20 Protocol: Anthropic messages | B | 800 | MOD-11, 23 |
| 16 | MOD-21 Protocol: OpenAI responses, ChatGPT account | B | 850 | MOD-11, 23, 8 |
| 17 | MOD-22 Protocol: Google | B | 550 | MOD-11 |
| 18 | MOD-13 One answer of a bot's model outside a run | C | 450 | MOD-1, 8, 10, 11, 24; BIL-3 |
| 19 | MOD-12 Backup models and repeats | B | 1,300 | MOD-10, 11, 19, 24; TOOL-3, TOOL-10, ACC-7 |
| 20 | MOD-17 Local program: connect and probe (Antigravity) | B | 900 | MOD-5, 6, 10 |
| 21 | MOD-25 A turn on an agent program | B | 1,250 | MOD-12, 17; TOOL-1, 3, 9, 10 |
| 22 | MOD-26 OpenCode, Kimi Code, Claude Code | B | 1,150 | MOD-11, 25 |
| 23 | MOD-18 Secrets in an Infisical server | C | 700 | all packages that save secrets |

MOD-1, MOD-3 (it may build `system_tx.rs`, step 1 of ORG-1, itself) and MOD-24 can run at the same time. After MOD-11 the four protocol packages touch different files; MOD-23 first, because two others use its `wire/copilot.rs`. Numbers 14 to 16 are not used.

**Smallest set for a server with hosted models and members' API keys:** 1, 2, 3, 24, 4, 5, 19, 6, 9, 8, 10, 11, 23, 20, 21, 12, 13. Not needed when nobody uses them: 7 (signing in with a subscription; MOD-8 stays, because MOD-10 opens every connection through it), 22 (Google), 17, 25, 26 (programs on the server), 18 (`SECRET_STORE=infisical`).

## Before the runs (coordinator)

| For | What |
|---|---|
| MOD-1 | `rakazo-contracts` as a dependency of `crates/adapters`; the two generated data files, license and source note |
| MOD-11, 20 to 23 | the unpacked package `@earendil-works/pi-ai` 1.7.0 in a read-only folder outside the repository |
| MOD-24 | `regex` as a direct dependency of `crates/adapters` (already in `Cargo.lock`); `runs.error` keeps the provider's cleaned text, as TS does (decided) |
| MOD-8 | the empty library crate `crates/model-access`, used by API and worker (reason in the package) |
| MOD-7, MOD-22 | recorded answers with made-up tokens |
| MOD-20 | nothing. Rule P9 is planned without presenting Rakazo as another program; the other form (P9b) is not built and waits for the owner |
| MOD-26 | a vetted TOML crate for Kimi Code (report under `docs/reports/`); all three programs are in scope |
| all grade C | tests by Ari or Opus before the run; deep review after it |

`crates/adapters/src/pi_runtime.rs` is edited by TOOL-3 and MOD-11: TOOL-3 first. `bins/worker/src/run_failure.rs` is edited by TOOL-8 and MOD-24: one after the other, the second starts from the merged file.

Schema (read from the export of the migrated TypeScript database; `00-common.md`, last section, applies to every package):

- The database itself deletes or clears what hangs on a connection: own-model preferences and role rows go, `bots."modelCredentialId"` becomes null. It also removes secrets, connections and sign-ins with their user, Space or organization. Packages test this effect and have no code for it.
- **No** foreign key leads from `user_model_credentials."secretId"`, `user_voice_credentials."secretId"`, `space_members."organizationModelConnectionId"` or `model_oauth_sessions."userId"`. What the packages say about these columns is therefore code.
- `updatedAt` has no default in `user_model_credentials`, `user_model_preferences`, `space_model_preferences`, `space_policies` and `deployment_settings`: every insert and update sets it.
- Row security: the `user_model_*` tables show rows of `app.user_id`; `space_model_role_choices` only rows of `app.user_id` **in** `app.space_id`; `secrets` without a Space the rows of `app.user_id`; `model_oauth_sessions` rows of `app.space_id`; `organization_model_connections` only to the system context. Work across Spaces runs in the system context (ORG-1's `system_tx`) and keeps `"userId" = caller` in each statement.
- Only `leases."expiresAt"` is a time **with** zone. All other time columns of these tables are without.

## Every procedure, job and tool of this area

| Name | Home |
|---|---|
| `models/credentials`, `models/rename`, `models/saveModelSettings` | MOD-4 |
| `models/list`, `models/forRole` | MOD-5 |
| `models/connect`, `models/probeOpenAiCompatible`, `models/probeCatalog`, `models/disconnectPreview`, `models/disconnect` | MOD-6 (`connect` with `cli: true`: MOD-17) |
| `models/beginOAuth`, `models/submitOAuthCode`, `models/finishOAuth`, `models/completeOAuth`, `models/cancelOAuth` | MOD-7 |
| `models/role`, `models/setRole`, `models/setDefault`, `models/backups`, `models/setBackups`, `models/replaceFallback`, `models/media`, `models/setMedia` | MOD-19 |
| `models/organizationConnections/{available,select,list,create,remove}`, `models/deployment/{get,update}`, `deployment/{get,update}` | MOD-9 |
| `models/probeCli` | MOD-17 |
| `analytics/modelSignInStep` | ACC-9; it reads the sign-in rows of MOD-7 |
| job `secret.cleanup` | MOD-3 (durable, all kinds) |
| job `run.forget-secrets` | ORG-19 |
| `credentialProviders/{status,connect,createPairing,disconnect}` | ORG-25 |
| `credentialProviders/{sync,logins,saveLogin}` | ORG-29 |
| `botSecrets/*`, `agentSecrets/*` | ORG-17 |
| `availability/*` | CON-9; there is nothing about models in it |
| tool `request_secret` | ORG-19 |
| tools `list_secrets`, `generate_secret`, `forget_secret`, `secret_request` | ORG-27 |
| vault values and password managers in a run | ORG-24, ORG-26 |
| model, key, limits, thinking level of a run | MOD-10 |
| backup models, repeats, smaller limits after an error | MOD-12 |
| text and class of a provider error | MOD-24 |
| the real cost of a past model call, for BIL-13 | MOD-11 (rules O3, O5, O6) |
| key of a person's model connection for voice (`linked_model_key`) | MOD-8 (rules L1 to L5) |
| one answer of a bot's model without a run (`AskModel`) | types MOD-1, real one MOD-13 |
| tools `generate_image`, `generate_video` | PAG-16 |

## Known gaps of `BACKLOG.md`

| Entry | Home |
|---|---|
| model cards, context window and output limit (line 11) | MOD-1, MOD-10 |
| limits of another compatible connection, provider aliases (15) | MOD-10 |
| main model whose saved key is gone (16) | MOD-10 |
| an invalid limit hides a valid one (17) | MOD-4 (rule F6) |
| run secrets when a run is stopped (33) | TOOL-8, ORG-19 |
| `secret.cleanup` in memory (39) | MOD-3 |

## Already works

- AES-GCM envelope and record ids of saved secrets: `crates/auth`; MOD-3 and MOD-4 use it unchanged.
- The contract types of all procedures above: `crates/contracts/src/models.rs`.
- Memory mode of all `models/*` procedures: `bins/api/src/rpc_models2.rs`. It stays as it is.
- Reading the operator's default model and running a turn with it: the worker today. MOD-10 and MOD-11 replace the parts they name.

None of the procedures above answers from PostgreSQL today.

## For other areas

- Save secrets only through `SecretStore` of MOD-3: `put`, then `record_in` inside the transaction, then `finish`; `clean_up_unsaved` when the transaction failed. Used by ORG-16, ORG-18, CON-10, TOOL-37, PAG-16, BIL-16.
- One answer outside a run: build against the trait `AskModel` in `crates/adapters/src/models/ask.rs` (MOD-1). The real one is MOD-13. Callers: MTG-6, MTG-13, MTG-18, PAG-8.
- The key of a linked model connection: `linked_model_key` in `crates/model-access` (MOD-8). Callers: MTG-12, MTG-13, MTG-18.
- BIL-13 plans its charge observer in `bins/worker/src/billing/metered_model.rs`. The API needs the same observer for MTG-6, MTG-13 and MTG-18 when the server sells credits: put that file into `crates/model-access`.
- BIL-13's `trait UsageLookup` is in `crates/db`; its `sweep.rs` connects it to `ProviderUsageLookup` of MOD-11.
- "Can this person use a model": `has_usable_model` of MOD-10. A routine's chosen model: its routine check.
- The model for transcription, speech and images: `models/setMedia` saves the choice (MOD-19), MOD-10 gives the key. Calling those services belongs to the meetings, voice and pages areas.
- Usage rows: MOD-11 and MOD-25 give the counts of each call; BIL-13 writes them.

## Not planned

- The protocols of Amazon Bedrock, Google Vertex, Azure, Mistral and `pi-messages`: 324 of about 1,700 chat cards. MOD-11 ends such a run with a clear error (its rule W1). A further package per protocol can follow the pattern of MOD-22.
- Keys of the server wrapped by a key service (`wrapped:v1:`): operations area.
- Private certificate authorities for a member's model server.
