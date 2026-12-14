# MOD-5 · The models a Space offers

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-2, MOD-4; BIL-2 and BIL-3 for credit offerings (until they exist the port below answers "none") |
| Grade | **B** outside calls with a member's key through MOD-2 |
| Size | 2 procedures · about 800 new lines |
| Files you may create or edit | new `bins/api/src/models_pg/{space_auth,space_catalog,live_lists,funding}.rs`; new `bins/api/tests/pg_model_list.rs` |
| Shared lines | `bins/api/src/models_pg` `mod` lines · `rpc_models_pg.rs`: two arms · `pg_procedures.rs`: two procedures |

## Scope

`/rpc/models/list`, `/rpc/models/forRole`, and the function behind them, `space_catalog(actor, role)`, which MOD-19 uses to check a choice.

Not here: deciding who has credits (billing); the entries of local CLI connections (MOD-17 adds them through one function).

## Today in Rust

`bins/api/src/rpc_rrsm.rs` (230-232, 1068-1081): a fixed list for memory mode. The contract types exist. MOD-1 has the entries, MOD-2 the live lists and their caches.

## Tables

Read only: `user_model_credentials`, `user_model_preferences`, `secrets` (MOD-4), `user_model_role_choices`, `space_model_role_choices`, `bots` and `routines` for saved choices, `space_members`, `member`, `model_credit_accounts` through the billing port.

## Behaviour

`C` = `apps/api/src/routes/context.ts`, `S` = `packages/adapters/src/models/model-selection.ts`, `L` = `packages/adapters/src/runtime/pi/models/pi-live-catalog.ts`.

| Id | Rule | TS |
|---|---|---|
| M1 | Connections whose provider the allow list refuses are left out before any secret is opened. | `S:284-288` |
| M2 | For each card and each saved preference model of a connected provider, take the connection of MOD-4 H1. When the preference names this very model, the answer is stored per model; else per provider. | `S:296-338, 381-395` |
| M3 | Each needed secret is opened once per request. Its kind is the sign-in kind of the slot; an unreadable one is "disconnected" for a per-model slot and simply absent for a provider slot. A store that does not answer fails the call with 503. | `S:351-379` |
| M4 | Hosted credits: a provider with funded credits and without a connection counts as `api_key` and is "managed". Without the billing port: none. | `S:254-268, 339-348, 396-397`; funding rule `S:1252-1291` |
| M5 | Start: MOD-1 entries filtered by C25 with the kinds of M3. | `C:233` |
| M6 | ChatGPT sign-ins: merge the account's live list (MOD-2 V8). An expired token gives no list now and starts the background refresh (MOD-8), it does not wait. | `C:235-249` |
| M7 | Other providers with a live list: merge it (MOD-2), and with it the member's saved choices. | `C:241-264`, `L:213-250, 293-374` |
| M8 | A live model that the cards do not know takes reasoning, images and levels from the settings saved on the connection that serves it; `defaultCapabilities` then holds what it would be without them. Not for ChatGPT. | `S:529-561` |
| M9 | Role `main` adds the local CLI entries; role `approval` adds the decision models the allow list permits. | `C:253-272` |
| M10 | Approved credit offerings that are funded and missing in the list are added; a listed one gets `creditOfferingId` and `offeringLabel`. | `C:273-294, 324-338` |
| M11 | Removed: entries MOD-1 C10 hides and entries that would run on credits without a price, or on credits outside the offerings. Kept in any case: a `provider:id` the member has saved somewhere (M12). | `C:296-323` |
| M12 | Saved choices, as canonical `provider:model`: the member's preferences; their bots and routines; the account's role rows; the Space's role rows only while the Space overrides `models`; the operator's default of `deployment_settings`. Role rows of `image` and `video` do not count. Read in the tenant context, as in TS: bots, routines and role rows of the session's Space. | `L:327-374` |
| M13 | `managed: true` for an entry paid by credits or hosted; its `billing` text is `Uses Rakazo credits` when it would run on credits. | `C:339-352` |
| M14 | The scripted entry is added last only when the server runs the scripted runtime. | `C:196-199` |
| M15 | `forRole` keeps entries that suit the role (`modelSupportsRole`, `packages/contracts/src/models/model-roles.ts:40`). | `C:498-508` |
| M16 | When the member has two or more connections of a provider (or the entry is a credit offering), `credentialIds` names those that can run the entry (MOD-4 H7), but only when it is not all of them. Not for the placeholder, decision models, and managed entries without an offering. | `C:514-556` |
| M17 | `list` = role `main`, all entries. | `R` = `apps/api/src/routes/models.ts:181-183, 195-197` |

## Access

Signed-in member of the Space of the session. Only the caller's own connections count. Two members of one Space can get different lists. Guests get their own list; who pays for a guest is decided by billing.

## Transactions and order

None; plain reads. All live lists of a request run at the same time, at most 6 together, each with MOD-2's limits. A provider that does not answer leaves the entries of the cards; the request never fails because of it.

## Build steps

1. `space_auth.rs`: M1 to M4 → `struct SpaceAuth { by_provider, by_model, secret_by_provider, secret_by_model, settings_by_secret, managed }`.
2. `funding.rs`: `trait ModelFunding { async fn funded_providers(actor) ; async fn approved_offerings(providers) }` with `NoFunding`. Billing supplies the real one.
3. `live_lists.rs`: M6, M7, with the per-request read cache.
4. `space_catalog.rs`: M5 to M16 as one function over the parts; pure after the reads.
5. Two handlers.

## Acceptance tests

`bins/api/tests/pg_model_list.rs`, local HTTP server as provider:
1. No connection: cards only, no `managed`, the restricted ChatGPT model missing. (M5)
2. Key for one provider whose server lists one unknown model: it appears with `live: true`; after saved settings with reasoning it has levels, and `defaultCapabilities` is there. (M7, M8)
3. The provider's server is down, answers 500, answers slowly: the list has the cards, within the limit of MOD-2. (order)
4. Two ChatGPT accounts with different live lists: an entry only one has carries one id in `credentialIds`. (M6, M16)
5. Allow list without provider X, member has a connection of X: no entry of X, and its secret was not opened (count in a test store). (M1)
6. A hidden model is missing; after a bot has it saved it is listed. (M11, M12)
7. `forRole` approval has the decision models, `main` has not; computer only entries that see images. (M9, M15)
8. Two members of one Space, one with a connection: only that one sees its live models. Signed out: 401.
9. Damaged secret: the call works; store unavailable: 503.
10. Golden: for no connection the answer equals the TS answer (fixture from the coordinator) entry by entry.

## Traps

- "Disconnected" for a per-model slot must block the fall-back to the provider's other key.
- The list is long (about 1,900 entries). Build it once per request and do not open a secret per entry.

## Open points

- The order of entries after merging live models decides what the picker shows; follow `applyProviderLiveCatalog` and `applyCodexLiveCatalog` exactly (MOD-2).
