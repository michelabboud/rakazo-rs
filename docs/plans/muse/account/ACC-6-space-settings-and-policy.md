# ACC-6 · What a space changes: own copies of settings, and the owner's policy

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1, ACC-5 (`settings_scope`) |
| Grade | **C** (roles, and one step deletes credentials): acceptance tests 1 to 10 exist before the run |
| Size | 4 procedures, 1 repository of checks for other areas; about 1,000 new lines without tests |
| Files you may create or edit | create `crates/db/src/space_overrides.rs`, `crates/db/src/space_policy.rs`, `bins/api/src/rpc_space_settings_pg.rs`, `bins/api/tests/pg_space_settings_acceptance.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod space_overrides; pub mod space_policy;` · `bins/api/src/lib.rs`: `mod rpc_space_settings_pg;` · `rpc_account_pg.rs` `dispatch`: the four procedures · `pg_procedures.rs`: the same four |

## Scope

`/rpc/spaceSettings/overrides`, `/rpc/spaceSettings/setOverride`, `/rpc/spacePolicy/get`, `/rpc/spacePolicy/save`. The functions with which other areas obey the policy (P10 to P15).

Not in it: calling those functions from bot creation, bot update, connections and MCP servers (bots lane, connections plan); reading and writing the model, voice and credential copies themselves (models, organizations/vault); the list of models everyone can use (models plan, see P6).

## Today in Rust

`bins/api/src/rpc_misc2.rs`: in-memory `spacePolicy` get/save (806-807, validation 1891-1923) and `spaceSettings` (808-809, 1978). Reuse the input validation of `save`, the contract types in `crates/contracts/src/spaces.rs` (`SpacePolicy`, `SpacePolicyView`, `SpaceToolKind`), `rakazo_db::system_tx` (foundation), `audit_events::record_in` (TOOL-1, extended by ORG-1), `settings_scope` (ACC-5), `space_owner_role_sql!` (T6).

## Tables

- `space_setting_overrides`: key (`spaceId`,`userId`,`setting`), `createdAt`.
- Copied: `user_model_role_choices` (`userId`,`role`,`position`,`provider`,`modelId`,`thinkingLevel`,`creditOfferingId`,`credentialId`) → `space_model_role_choices` (+`spaceId`); `user_voice_preferences` (`credentialId`,`voiceId`,`speechModel`,`isDefault`) → `space_voice_preferences` (own `id`, unique space+user+credential); `user_action_approval_rules` → `action_approval_rules`; `user_action_auto_review_preferences` → `action_auto_review_preferences`.
- Deleted when the own credentials end: `vault_credentials` with this `spaceId` and `userId`.
- `space_policies`: key `spaceId`, `modelProvider` null, `modelId` null, `membersCreateBots` default true, `restrictTools` default false, `allowedTools` text[], `updatedAt`.
- Read: `space_members` (`role`), `connections` (`provider`, `displayName`, `status`, `spaceId`, `organizationId`, `createdAt`), `mcp_servers` (`id`, `name`, `installId`, `userId`, `spaceId`, `allSpaces`, `organizationId`), `capability_installs` (`id`, `name`, `kind`, `config`, the same owner columns), and the relation tables for `availableIn`.

Foreign keys: `space_setting_overrides` goes with the `space_members` row, `space_policies` with the space; nothing here repeats that. No key links an override to the copies: ending an own setting deletes exactly what O5 says.

## Behaviour

TS: **S** = `packages/db/src/spaces/space-settings.ts`, **P** = `packages/db/src/spaces/space-policy.ts`, **A** = `apps/api/src/spaces/space-policy.ts`, **R** = `apps/api/src/routes/spaces.ts`.

**Own copies**

| Id | Rule | TS |
|---|---|---|
| O1 | `overrides`: the settings for which this member has an own copy in this space, always in the order `models`, `voice`, `confirmations`, `credentials`. Unknown stored names are left out. | S:24-34 |
| O2 | `setOverride {setting, enabled}`. Already in that state: nothing is written. | S:88-89 |
| O3 | Any change first empties the member's space copy of that setting: role choices; voice preferences; rules and mode; or the member's credentials of this space. | S:90, 106-120 |
| O4 | Starting copies the account's settings into the space: role choices with all columns; voice `credentialId`, `voiceId`, `speechModel`, `isDefault`; rules `effect`, `matchKind`, `matchValue` (new ids and times); the mode row when there is one. Nothing is copied for `credentials`: a space's own credentials start empty. Then the override row is created. | S:91-95, 122-167 |
| O5 | Ending deletes the override row. For `credentials` this ends with the credentials saved for this space deleted (O3). The account's own settings are never touched. | S:96-98 |
| O6 | Answer: the list of O1 after the change. Then the `preferences` signal of the account, also when nothing changed. | R:77-89 |

**Policy**

| Id | Rule | TS |
|---|---|---|
| P1 | A space without a row has no limits: `{model:null, membersCreateBots:true, allowedTools:null}`. A stored row: `model` only when provider and id are both set; `allowedTools` null unless `restrictTools`. | P:48-59; `packages/contracts/src/spaces/space-policy.ts:43-47` |
| P2 | `get`: a member who is not an owner gets the policy with `canEdit:false` and no `tools` key. An owner gets `canEdit:true` and `tools`. | A:24-38 |
| P3 | `tools` in this order, each key once, the first name wins: apps of connected connections of the space or its organisation, by `createdAt` (key `app:<provider trimmed, lower case>`, name `displayName`); MCP servers without an install, by name; capability installs whose kind is not `skill`, by name, a `plugin` only when its installed parts include a connector; then apps that are allowed but no longer connected, with the id as name. | A:130-182 |
| P4 | "In the space" for servers and installs: the row belongs to a current member of the space and is for this space, for all spaces, or made available in it; or it belongs to the space's organisation (only when the actor may share with the organisation, `sharingOrganizationId`). | A:67-85; `packages/db/src/spaces/organization-items.ts:60-69` |
| P5 | `save` input: `model` null or `{provider trimmed 1..100, modelId 1..300}`; `membersCreateBots`; `allowedTools` null or at most 5000 keys, each at most 240 characters and matching `^(app\|mcp\|capability):\S+$`. | `contracts/…/space-policy.ts:10-27` |
| P6 | Only for an owner: a model that differs from the saved one must be one the deployment runs for every member; otherwise 400 `Choose a model everyone in this Space can use`. Provider and id are stored as the catalog writes them. The saved model stays without a check. Through `trait SharedModels { async fn find(&self, actor, provider, model_id) -> Option<(String, String)> }`; the version of this package knows only the deployment's own default model, the models plan replaces it. | A:44-64 |
| P7 | `mcp:` and `capability:` keys that are not in the space (P4) are dropped without an error. App keys stay. | A:91-124; R:95-102 |
| P8 | Keys are put in canonical form (kind kept; app ids trimmed and lower case), de-duplicated, sorted. | P:151-155 |
| P9 | Saving needs an owner; otherwise 403 `FORBIDDEN` `Only the space owner can do that`. Equal to the saved policy: nothing is written. Equal to "no limits": the row is deleted. Else upsert. Each real change records the audit event `space.policy.changed` in the same transaction with actor, space, target `space`/id and metadata `modelProvider`, `modelId`, `membersCreateBots`, `toolsRestricted`, `allowedToolCount` (null when unrestricted). After the commit: space signal `capabilities`. Answer as `get`. | P:146-199; `packages/db/src/spaces/space-members.ts:32-37, 90-106`; R:103-106 |

**For other areas**

| Id | Function | TS |
|---|---|---|
| P10 | `may_create_bots(conn, space, user)`: `membersCreateBots` or owner. Refusal text: 403 `Only this Space's owner can create bots here`. | P:25-30, 140-143 |
| P11 | `refuse_locked_model_change(tx, space, bot, provider, model)`: takes the shared policy lock; no locked model → fine; a value that is given, not null and different from the bot's → 403 `This Space's owner chose the model for every bot`. Clearing is fine. | P:32-37, 122-137 |
| P12 | `assert_tool_allowed(conn, space, user, keys)`: fine without a limit or when any key is allowed, or for an owner; else 403 `This Space's owner hasn't allowed this tool`. No keys = a new tool without an id, refused under a limit. Server keys: its own, then `capability:<installId>`. | P:39-45, 210-240 |
| P13 | `allow_connected_tool(tx, space, user, keys)`: shared policy lock; allowed → nothing; not an owner → the refusal of P12; an owner → the first key is appended in one statement (not when present, not at 5000), audit event with `allowedToolAdded`; at the limit: 403 `This Space has reached its tool limit`. | P:263-289 |
| P14 | Filters for runs: `allowed_server_ids`, `allowed_install_ids`, `connection_allowed(provider)`. | P:72-116 |
| P15 | `assert_owns_spaces_allowing(tx, user, keys)`: for a change of what an allowed server or plugin runs. Takes the tool slots of `keys`, then refuses unless the caller owns every space that allows one of them. Port the query and the refusal text from the cited lines. | P:308-350 |

## Access

| Call | Who | Otherwise |
|---|---|---|
| `overrides`, `setOverride`, `spacePolicy/get` | any member of the space, for their own copies | 401 when the membership is gone; 403 `SPACE_PAUSED` as for every call |
| `spacePolicy/save` | an owner of the space (`owner` in the role list) | P9 |

## Transactions and order

- `setOverride`: one `SERIALIZABLE` transaction as the tenant, at most three attempts on a serialization failure: member row `FOR UPDATE` → override row → clear → copy → insert or delete.
- `save`: own-tools filter (read in the system context) → model check → transaction: owner check → `pg_advisory_xact_lock(hashtextextended('space-policy:<space>', 0))` → read saved policy → tool locks → compare → write → audit → commit → signal.
- Tool locks: for every newly allowed key that is not an app, slot = first four bytes of SHA-256 of the key, big-endian, modulo 64; unique slots in ascending order; `pg_advisory_xact_lock(hashtextextended('space-policy-tool:<slot>', 0))`. (P:291-306)
- Functions P11 and P13 take the same key with `pg_advisory_xact_lock_shared`.

## Build steps

1. `space_overrides.rs`: `list(conn, …)`, `set(pool, space, user, setting, enabled)`.
2. `space_policy.rs`: `SpacePolicyRow`, `read`, `save(tx, …)`, `tools_in_space`, `own_tools`, and P10 to P15. Every function with its refusal as a typed error.
3. `rpc_space_settings_pg.rs`: four handlers and the trait of P6.
4. Check with two psql sessions or a test that the lock keys are those of TS (`SELECT hashtextextended('space-policy:x', 0)`).

## Acceptance tests

1. Rules and mode are copied on start and are independent afterwards: a change of the account's rule does not show in the space. (O4)
2. Role choices with two positions and a credential id; voices with one default: copied column by column. (O4)
3. Own credentials: start leaves the account's credentials and an empty space list; a credential saved for the space is gone after the end; the account's credentials and another member's credentials of the space are not touched. (O3-O5)
4. A repeated `enabled:true` keeps changes made in the copy. (O2)
5. A settings write (ACC-5) and an override change at once, 20 rounds: no row in a copy that is not in force. (order)
6. The order of `overrides`; an unknown stored name. (O1)
7. Policy: owner sees `tools`, a member does not; a member's save is 403 and writes nothing, no audit row. (P2, P9)
8. `tools` with two accounts of one app, a server of a guest, a server of another space, a server for all spaces, a skill install, a plugin without connector, an allowed app without account. (P3, P4)
9. Save with keys `app: Gmail` (refused), `app:Gmail` twice, a foreign `mcp:` id: stored `app:gmail` only. (P5, P7, P8)
10. Saving "no limits" deletes the row; saving the same policy writes neither row nor audit event. (P9)
11. A model that is not shared: 400; the saved model after it left the list: accepted. (P6)
12. Save and `allow_connected_tool` at once: the connected tool is either in the saved list or refused, never lost. (P13)
13. The first lock key and one tool slot are equal to values computed by the TS code and written into the test as numbers.
14. After a restart everything is as before; signed out: 401.

## Traps

- `allowedTools: []` is a policy that allows nothing; null allows everything. Keep the two apart in the column pair `restrictTools`, `allowedTools`.
- P9 compares after P8: a save that only changes the order of keys writes nothing.
- The vault of a space is per member: `vault_credentials."spaceId"` and `"userId"` both belong in the `DELETE`.
- `sort()` in JavaScript orders by UTF-16 units; keys outside ASCII are possible in app ids.

## Open points

- The relation behind `availableIn` is owned by the connections plan (CON-1). If its table names differ there, use theirs.
- `spaceSettings.setOverride` is in the security-event table: ORG-1 already lists it. Do not add it a second time.
