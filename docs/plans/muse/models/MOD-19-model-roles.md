# MOD-19 · Which model runs for what: main, backups, computer, approval, pictures and video

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-4, MOD-5; ACC-5 (`settings_scope::{settings_target, lock_space_settings}`); MOD-9 for the operator's saved model (until then "none saved") |
| Grade | **B** ordered lists under concurrent saves |
| Size | 8 procedures · about 1,300 new lines |
| Files you may create or edit | new `crates/db/src/model_roles.rs`; new `bins/api/src/models_pg/{roles,role_checks,default_model,media_choices,deployment_default}.rs`; new `bins/api/tests/pg_model_roles.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod model_roles;` · `models_pg` `mod` lines · `rpc_models_pg.rs`: eight arms · `pg_procedures.rs`: eight procedures |

## Scope

`/rpc/models/role`, `/setRole`, `/replaceFallback`, `/backups`, `/setBackups`, `/media`, `/setMedia`, `/setDefault`, and the functions other packages call: the member's main model, the effective list of a role, the model that checks actions. `setDefault` is the older form of "set the main model" and stays.

Not here: the list of available models (MOD-5), removing choices when a connection goes (MOD-6), copying lists when a Space starts its own settings (ACC-6), credits (billing), the run itself (MOD-10, MOD-12).

## Today in Rust

`bins/api/src/rpc_models2.rs` (memory mode), pure and reusable: `choice_key` (303), `validate_choice` (317), `validate_backup_list` (392). `crates/contracts/src/models.rs`: `ModelRole`, `MediaModelRole`, `backup_choice_key`, `MAX_MODEL_BACKUPS` (10), view types.

## Tables

- `user_model_role_choices`: key (`userId`,`role`,`position`); `provider`, `modelId`, `thinkingLevel`?, `creditOfferingId`?, `credentialId`?. Position 0 is the primary, 1 and up the fallbacks.
- `space_model_role_choices`: the same with `spaceId` first in the key. It applies only while `space_setting_overrides` has (`spaceId`,`userId`,`models`).
- `user_model_preferences` (MOD-4); `space_members.organizationModelConnectionId/Provider/Id`; `deployment_settings` row `default`.
- Unique: (owner, role, provider, model, connection, offering), where null equals null. L6 removes repeats before the insert; a violation (23505) is a bug, not an answer for the person.
- Check: a row never has both `credentialId` and `creditOfferingId`. `validate_choice` refuses it before.
- Foreign keys: (`credentialId`,`userId`) on the connection, (`spaceId`,`userId`) on the membership, `userId` on the user; the rows go with each of them. The database leaves a gap in the positions when a connection goes: readers order by `position` and only the value 0 means primary, so a list without 0 has fallbacks but no primary.

## Behaviour

`Q` = `packages/db/src/models/model-roles.ts`, `R` = `apps/api/src/routes/models.ts`, `C` = `apps/api/src/routes/context.ts`, `E` = `packages/adapters/src/models/model-roles.ts`, `M` = `packages/adapters/src/media/media-model-choices.ts`.

**The list**

| Id | Rule | TS |
|---|---|---|
| L1 | Which copy: the `scope` of the request; else the Space's when it overrides `models`, else the account's. | `Q:87-101` |
| L2 | Read: ordered by position; a stored level that is no known level is left out. | `Q:64-73, 114-130` |
| L3 | Save: T1 below. With `requireActiveOverride` and the Space's copy, but without an active override → 409 `Turn on model customization for this Space before saving.` | `Q:150-182` |
| L4 | `primary` absent keeps it, null removes it; `backups` absent keeps them. | `Q:224, 267-268` |
| L5 | Level absent: the one this row already had (same key), else the one the same model had on another connection, else none. Level null: none. Connection absent and no credit offering: the connection this model already had, when exactly one row had it. | `Q:241-266` |
| L6 | Fallbacks equal to the primary (provider, model, connection or offering) and repeated ones are dropped. Positions are rewritten from 0 and 1. Provider ids are stored canonical. | `Q:269-292` |
| L7 | `replaceFallback` `{key, choice}`: no fallback with this key → 409 `This fallback changed. Open the picker again.` Same key again, or the model already there (same row, or a row of this model without a connection) → 409 `This model is already in the list.` The saved connection is not filled in for the new row. | `Q:225-240`, `packages/contracts/src/models/model-backups.ts:32-43` |
| L8 | A main model saved for the copy this Space runs clears the member's organization model in this Space (the three columns). | `Q:183-203` |

**Checks before a save** (MOD-5 list for the role; in order of the choices)

| Id | Rule | TS |
|---|---|---|
| V1 | Provider refused by the allow list: MOD-1 C23. | `C:569` |
| V2 | Local CLI provider: as fallback of `main` → `Local CLI connections can only be used as the main model, not as a backup model.`; in another role → `Local CLI connections can only be used as the main model.`; then MOD-17's "available" check. | `C:570-585` |
| V3 | With `creditOfferingId`: must be approved, funded, listed with this offering, and see images for `computer`; else 400 `Selected credit offering is unavailable` (data code `MODEL_CREDIT_OFFERING_UNAVAILABLE`). A level the entry does not list: 400 `Unsupported thinking level` (`UNSUPPORTED_THINKING_LEVEL`). Then done. | `C:590-614`, `apps/api/src/routes/model-role-errors.ts:3-17` |
| V4 | Connection by MOD-4 H1 to H3. None, and (role `computer`, or a named connection, or the entry is not managed) → 400 `Connect that model provider first`. | `C:615-632` |
| V5 | Named connection missing in the entry's `credentialIds` → `That model is not available for this connection`. | `C:633-643` |
| V6 | `computer` needs a model that sees images on this connection, else `Choose a model that can see images`. | `C:644-655` |
| V7 | Level not allowed (MOD-4 H10) → `Thinking level must be one of: {levels joined by ", "}`. | `C:656-668` |
| V8 | Listed, no placeholder, not `openai-compatible` → fine. Else MOD-4 H8's text; without a text but neither compatible nor CLI → `That model is not available for this connection`. | `C:669-682` |

**Procedures**

| Id | Rule | TS |
|---|---|---|
| P1 | `role`, `setRole`, `replaceFallback`, `media`, `setMedia`: `expectedUserId` present and not the caller → 403 `FORBIDDEN`. | `R:199-200, 212-213, 242-243, 264, 270` |
| P2 | `role` answers `{primary, backups, deploymentPrimary, deploymentIncluded?, seesImages?}`. | `R:198-210` |
| P3 | `deploymentPrimary` for `main`: null without an operator model; else the model of E1 when this member may use it (MOD-10 `deployment_access`), else null. A failure to read it leaves the field out. | `C:361-383` |
| P4 | For `computer`: null. For `approval`: the configured checker (TOOL-36 or billing supplies `resolveAutoReviewChecker`); when it can not run for this member, the review model of their main provider on the same connection (E3), else null; a store outage gives null. `deploymentIncluded: true` when the server pays for it. | `C:384-428` |
| P5 | `seesImages` only for `main`, for the primary or else the default; left out when it can not be told. | `C:429-497` |
| P6 | `setRole`: check the primary, then the fallbacks (no CLI), save, then for a changed main publish `preferences` on `preferences:<userId>`, answer as `role`. | `R:211-239` |
| P7 | `replaceFallback`: check, save, publish, `{ok:true}`. | `R:240-262` |
| P8 | `backups`: the fallbacks of `main` as applied here, without level. | `R:287-296` |
| P9 | `setBackups` (at most 10): a choice without connection and offering takes those of the saved row of the same model; two such rows → 409 `Choose one funding connection`. Check, save to the applying copy, publish. | `R:297-325` |
| P10 | `media`: per kind (`image`, `video`) all models the member's connections offer, and the one in use; a chosen model no longer listed is put first with its id as label. | `M:33-108` |
| P11 | `setMedia`: the connection must be the member's and offer this kind, the model must be in its list; list not readable: accept an id of 1 to 200 characters of `A-Z a-z 0-9 _ . : / @ + -`. Else 400 `This model is not available on that connection.` (data code `media_model_unavailable`). Saves the primary, no fallbacks. | `M:111-135`, `packages/adapters/src/media/` |
| P12 | `setDefault`, start: allow list; unusable id → 400 `Choose a model`; CLI check. Candidates by MOD-4 H4; each one's readiness (H6) is read before the transaction. | `R:535-617` |
| P13 | `setDefault` on `openai-compatible`: a listed connection must enable the id, else 400 `Unknown model for that provider`; and pins on an outgoing own model that is not in the list refuse it, with the text and the search of MOD-6 D3 (all Spaces of the member, on ORG-1's `system_tx::begin`); here every such pin counts, only the main primary that is being replaced does not. The search is in MOD-6's `pins.rs`, which comes later: this package calls `trait ModelPins { async fn refuse(&self, user, model_id, replaced_copy) -> Result<(), Refusal> }` with a version that finds nothing; MOD-6 supplies the real one. | `R:618-635`, `apps/api/src/bots/model-pins.ts:137-166` |
| P14 | `setDefault`, in the transaction: no candidate → 404 `No model credential is connected for {provider}.`; a secret that changed since P12 → 409 `Model credentials changed; retry.`; choose by H5 among ready ones (for compatible only the checked connection); all unreadable → the first candidate, not for CLI; else 400 with the first refusal text, else MOD-1 C25's. | `R:636-693` |
| P15 | Level absent: that of the saved main row of this model on the chosen connection, else of any such row. Clamped to what the model allows (`clampCatalogThinkingLevel`, `packages/core/src/models/model-providers.ts:59`). A level that appeared since P12 → 409 `Model preferences changed; retry.` | `R:547-560, 618-622, 694-705` |
| P16 | Writes the main primary and the connection's own model and level (MOD-4), publishes, `{ok:true}`. | `R:706-726` |

**For other packages**

| Id | Rule | TS |
|---|---|---|
| E1 | Operator default of `main`: with an unspent credit grant the cheapest offering; else the model an administrator saved (MOD-9); else `defaultModelProvider`/`defaultModelId`; else the environment. With offerings configured it must be one of them, else the default offering. | `E:48-87` |
| E2 | `effective_role`: own primary → own list; else the operator's primary with the member's fallbacks. | `E:95-113` |
| E3 | `main_provider_review_model`: the registry's review model of the member's main provider, on the connection that serves the main model; none for credits or an organization model. | `E:145-159` |
| E4 | `effective_approval_model`. | `E:115-143` |
| E5 | `member_main_model`: an organization model chosen in this Space first (all three columns set), unless the account's copy is asked for; else the applied primary with its connection (H2); an offering has none. | `E:196-248` |

## Access

Signed-in member of the session's Space; rows by `userId` = caller. The Space's copy belongs to (Space, member): another member never sees it. Being owner gives no access to another member's list.

## Transactions and order

T1. Save of a list, READ COMMITTED: 1. `lock_space_settings` (member row, `FOR UPDATE`) 2. pick the copy (L1), L3 3. for the account's copy also `SELECT … FROM "user" … FOR UPDATE` 4. read, compute, delete the role's rows, insert 5. L8 6. commit, publish.
`setDefault` runs SERIALIZABLE in TS without these locks. Here use T1's locks first and READ COMMITTED; the re-read of each secret's `ciphertext` in the transaction stays. A serialization or deadlock error repeats the whole operation, at most 3 times.
Checks V1 to V8 run before the transaction: they call servers. The foreign key closes the race with a disconnect: violation 23503 of `user_model_role_choices_credentialId_userId_fkey` or `space_model_role_choices_credentialId_userId_fkey` → 400 `Connect that model provider first`. No extra lock or read for this. A violation of the key on the membership → the refusal for somebody who is not a member. `space_model_role_choices` needs the tenant context of the target Space and caller.

## Build steps

1. `model_roles.rs`: pure `rewrite(current, patch) -> Result<RoleList, RoleConflict>` (L4-L7), `read`, `save(pool, target, role, patch)`.
2. `role_checks.rs`: V1-V8 over MOD-5's list. 3. `deployment_default.rs`: E1-E5, P3-P5. 4. `roles.rs`, `default_model.rs`, `media_choices.rs` (the media lists through a trait `MediaOffers`; the images area supplies it, until then "no models"). 5. Arms.

## Acceptance tests

`bins/api/tests/pg_model_roles.rs`:
1. Set primary and three fallbacks, reorder without levels: levels stay; restart: same order. (L2, L5, L6)
2. The primary also sent as fallback, and one fallback twice: stored once. Eleven fallbacks: 400.
3. The same model on two connections: two rows. Sent without connection: kept only when one row existed. (L5)
4. `replaceFallback`: success in place; stale key; duplicate; exact texts. (L7)
5. Account copy and Space copy: member with override in Space 1 saves; Space 2 still shows the account's. `requireActiveOverride` without override: 409. (L1, L3)
6. Twenty parallel `setRole` with different lists: the stored list equals one of them completely, positions 0..n without a gap. (T1)
7. Organization model chosen, then a main model set: the three columns are null in this Space only. (L8)
8. V1 to V8, one case each with the exact text; V3 with a fake funding port.
9. `setDefault`: two keys of a provider, the newer damaged → the older; both damaged → the first; a secret replaced between check and commit (hook) → 409; level kept, clamped, removed. (P12-P16)
10. `setBackups` with an ambiguous model: 409. (P9)
11. `expectedUserId` of another person: 403. Other member of the Space: own empty list. Removed member: refused. Signed out: 401.
12. `media`/`setMedia` with a fake offer list: listed, not listed, list not readable.
13. A connection deleted at the same moment as `setRole` names it: either 400, or the row is gone after the disconnect. The same with a connection deleted between check and insert (hook): 400, and the old list is unchanged. The primary's connection deleted: the fallbacks still read in order, the primary is absent.

## Traps

- `primary: null` and `primary` absent are different.
- The level rule looks at the list *before* the save, so moving a fallback to the top keeps its level.
- `setDefault` works on the applying copy, without `scope`.
- Two members share a Space's id but never a list.

## Open points

- TS keeps `position` gaps impossible by rewriting all rows; do the same, do not update single rows.
- The check of P4 needs `resolveAutoReviewChecker` (`packages/adapters/src/approvals/`), which belongs to the approval judge of the tools area. Take it as a port.
