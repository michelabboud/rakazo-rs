# Wave 7 — RPC Contract Gaps (web/mobile clients vs Rust registry)

Snapshot: inventory taken against TS `~/projects/rakazo` and Rust
`~/projects/rakazo-rs` as the sibling Wave 7 modules (`rpc_bts.rs`,
`rpc_rrsm.rs`, `auth_routes.rs`, `public_api.rs`) landed in the shared
tree. Re-run the extraction before relying on counts after further merges.

## Method

- TS contract surface: every `oc.*` procedure in the 17 contract files
  imported by `packages/contracts/src/rpc/app-contract.ts` (487 procedures,
  including 3-segment paths such as `mcp/servers/list` and the imported
  `organizations/vault/*` sub-contract at `spaces-rpc.ts:72` →
  `integrations/organization-vault.ts:37`).
- Web calls: dot-chains called as `rpc.<chain>(...)`,
  `rpcForSpace(...).<chain>(...)`, or TanStack
  `queries.<chain>.queryOptions()/mutationOptions()` in
  `apps/web/src`, intersected with the contract set (366 procedures).
  Three further procedures verified by inspection are included:
  `mail/thread` (`pages/space/Mail.tsx:197` queryOptions),
  `capabilities/sourcePresets` and `mcp/oauth/complete` (mock receivers in
  web tests). Test-only call sites still count: they pin client shapes.
- Mobile calls: `rpc("<domain>/<procedure>", ...)` string paths plus
  `subscribeRpcEvents("<path>", ...)` in `apps/mobile` (118 procedures;
  mobile client is `lib/api/api.ts:682` `rpc<P extends RpcPath>`, not the
  web RPCLink). Mobile-only procedures are marked `(mobile)` below.
- Client-called union: **388 procedures**. The remaining 99 contract
  procedures are not called by web or mobile (desktop/CLI/worker surface;
  out of scope here, not listed).
- Rust registry at snapshot: generic dispatch in `bins/api/src/rpc.rs`
  (`runs.list`, `bots.list` fixtures; everything else typed 404), static
  routes in `bins/api/src/rpc_bts.rs` and `bins/api/src/rpc_rrsm.rs`
  merged in `bins/api/src/app.rs:93-94` (static segments shadow the
  generic route), SSE route in `bins/api/src/threads_stream.rs`, raw-HTTP
  `auth_routes.rs` (`/api/auth/*`) and `public_api.rs` (`/api/v1/*`, not
  RPC procedures). Shape tests: `bins/api/tests/contract_shapes.rs`.

Counts: implemented 387, partial 1 (`threads/subscribe`), missing 0.

## Findings — envelope mismatches (integrator-owned, `bins/api/src`)

Success and request envelopes match: clients send `{"json": <input>}`
(mobile `lib/api/api.ts:769`, web RPCLink standard serializer in
`apps/web/src/lib/query/rpc.ts:82-114`) and Rust unwraps it
(`rpc.rs:95-106`); success answers `{"json": <output>}` (`rpc.rs:109`)
which both clients read (mobile `api.ts:926` `parsed.json`). The errors
and the subscribe stream do not match:

- **F1 — Error envelope not wrapped in `json`.** TS oRPC answers errors as
  `{"json": {"code", "message", "status"}}` at the mapped HTTP status
  (`apps/api/src/router.test.ts:171-173`, `:631-633`;
  `apps/mobile/lib/api/api.ts:805-807` parses `parsed.json` for
  code/message; web mocks at `apps/web/src/lib/query/rpc.test.ts:24`
  return that shape and the client extracts `status` from it).
  Rust answers the bare object: `bins/api/src/rpc.rs:117-128`
  (`error_response`), same pattern in
  `bins/api/src/auth_guard.rs:209-219` and
  `bins/api/src/threads_stream.rs:102-122`. Effect today: web
  `ORPCError.code/status` and the mobile user-facing message come out
  empty/undefined for every Rust error. Fix: wrap the error object in
  `json` in all three responders (keep HTTP status mapping). Pinned by
  the ignored `error_envelope_*` / `*_error_envelope_*` tests in
  `contract_shapes.rs` — un-ignore after the fix.
- **F2 — `threads.subscribe` request envelope not unwrapped.** Clients
  POST `{"json": input}` (mobile `lib/api/api-live.ts:208`; web RPCLink
  likewise). Rust parses the body directly as the input struct
  (`threads_stream.rs:539-557`, `subscribe` handler + `validate_single`
  at `:552`), so a real client body yields no target and answers 400.
  Fix: unwrap `.json` like `rpc.rs:99` (keep bare-body tolerance).
- **F3 — `threads.subscribe` frames are bare events.** TS oRPC
  event-iterator frames are SSE `data:` lines of `{"json": <event>}`
  (mobile `lib/api/api-live.ts:247-257` keeps only `parsed.json`; web
  wraps the async iterator at `rpc.ts:165-171`). Rust emits the bare
  `ProductEvent` JSON per frame (`threads_stream.rs:368-375`,
  `product_event_to_sse`). Effect: mobile drops every frame
  (`parsed.json` undefined → `read(null)`), web deserializer mismatches.
- **F4 — Error `data` field absent (minor).** Mobile reads `error.data`
  (`api.ts:900`); TS `ORPCError` may carry `data`. Rust `RpcError`
  (`rpc.rs:63-67`) has no `data` field. Add an optional `data` when
  porting validation/conflict payloads.
- **F5 — Validation message text differs (minor).** Rust embeds the serde
  error in the client-visible message (`rpc.rs:101-103`, `:142`); TS
  oRPC validation answers generic `BAD_REQUEST` ("Input validation
  failed", issues carried server-side per `rpc-errors.ts:182-189`).
  Status/code agree; message wording does not.
- **F6 — Auth guard not wired into the binary mount.** TS resolves the
  session per RPC request and `signedIn` guards procedures
  (`apps/api/src/http/rpc-route.ts:51-57`). Rust: `auth_guard.rs`
  implements the guard and `rpc_bts` can mount it
  (`app.rs:65-73` `router_with_bts`), but the binary uses
  `app::router` with `None` (`bins/api/src/main.rs:19`), so BTS
  procedures answer 401-by-`require_actor` (except the `bots.list`
  fixture fallback) and RRSM procedures answer unauthenticated, while
  TS session/actor resolution (Better Auth read + membership) has no
  production resolver yet — `auth_routes.rs` provides the session store,
  the `ActorResolver` seam is integrator work.
- **Rust-only extras (not in the TS contract, not client-called):**
  `bots/delete` alias and `spaces/get` (rpc_bts header admits TS has no
  `spaces.get`), `runs/get|history|cancel` and
  `routines/pause|resume` (rpc_rrsm header: Wave-7 additions /
  `update(active)` toggles). Harmless offline, but they are surface the
  TS contract does not define — integrator to keep or drop before cutover.
- **`runs.list` recent section:** TS recent = terminal statuses, latest
  finished run per chat (`apps/api/src/threads/runs.ts:81-92`,
  `latestFinishedRunPerChat`). rpc_rrsm implements the section but not
  the per-chat dedupe; rpc.rs falls behind the static route in the
  merged router. Shape tests assert section semantics only.

## How to read the table

`Rust state` = implemented in the merged router at snapshot (in-memory
stores, not Postgres — the production swap is Wave 8), the subscribe
partial, or missing (typed 404 from `rpc.rs` dispatch). `Owner wave`
follows `docs/04-ember-execution-plan.md`: Wave 7 completes the API
surface the web gate needs; streaming rows need F1/F3 fixed first.
TS source = contract definition (`packages/contracts/src/...:line`)
plus the first web/mobile call site found.

## Gap table

### `accessGrants` (4)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `accessGrants/codes` | `packages/contracts/src/billing/billing-rpc.ts:134`; web `pages/auth/AdminAccessPage.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `accessGrants/create` | `packages/contracts/src/billing/billing-rpc.ts:135`; web `pages/auth/AdminAccessPage.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `accessGrants/list` | `packages/contracts/src/billing/billing-rpc.ts:133`; web `pages/auth/AdminAccessPage.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `accessGrants/revoke` | `packages/contracts/src/billing/billing-rpc.ts:136`; web `pages/auth/AdminAccessPage.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |

### `agentSkills` (5)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `agentSkills/create` | `packages/contracts/src/skills/skills-rpc.ts:67`; web `pages/space/KnowledgeSection.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `agentSkills/get` | `packages/contracts/src/skills/skills-rpc.ts:52`; web `components/integrations/plugin-marketplace.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `agentSkills/list` | `packages/contracts/src/skills/skills-rpc.ts:51`; web `components/integrations/plugin-marketplace.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `agentSkills/remove` | `packages/contracts/src/skills/skills-rpc.ts:69`; web `pages/space/KnowledgeSection.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `agentSkills/update` | `packages/contracts/src/skills/skills-rpc.ts:68`; web `pages/space/KnowledgeSection.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |

### `aiConsent` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `aiConsent/allow` | `packages/contracts/src/account/account-rpc.ts:52`; web `components/pages/PageReviewComments.tsx`; mobile `lib/api/api.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `aiConsent/decline` | `packages/contracts/src/account/account-rpc.ts:65`; mobile `lib/api/api.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `aiConsent/status` | `packages/contracts/src/account/account-rpc.ts:51`; web `components/pages/PageReviewComments.tsx`; mobile `lib/api/api.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `analytics` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `analytics/modelSignInStep` | `packages/contracts/src/account/account-rpc.ts:46`; web `lib/models/use-model-oauth-signin.ts`; mobile `lib/auth/use-subscription-sign-in.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `analytics/screen` | `packages/contracts/src/account/account-rpc.ts:44`; web `App.tsx`; mobile `app/_layout.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `apiKeys` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `apiKeys/create` | `packages/contracts/src/account/account-rpc.ts:40`; web `components/settings/ApiKeysSettings.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `apiKeys/list` | `packages/contracts/src/account/account-rpc.ts:37`; web `components/settings/ApiKeysSettings.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `apiKeys/revoke` | `packages/contracts/src/account/account-rpc.ts:41`; web `components/settings/ApiKeysSettings.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `approvalRules` (4)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `approvalRules/effective` | `packages/contracts/src/integrations/integrations-rpc.ts:368`; web `pages/plugins/tool-permissions.tsx` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |
| `approvalRules/list` | `packages/contracts/src/integrations/integrations-rpc.ts:367`; web `components/settings/ApprovalRulesSettings.tsx`; mobile `lib/settings/approval-settings.ts` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |
| `approvalRules/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:390`; web `components/settings/ApprovalRulesSettings.tsx` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |
| `approvalRules/set` | `packages/contracts/src/integrations/integrations-rpc.ts:375`; web `components/settings/ApprovalRulesSettings.tsx` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |

### `artifacts` (7)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `artifacts/create` | `packages/contracts/src/artifacts/artifacts-rpc.ts:120`; web `lib/query/rpc.test.ts` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/get` | `packages/contracts/src/artifacts/artifacts-rpc.ts:140`; web `pages/shell/chat/message-view.test.tsx`; mobile `lib/artifacts/artifact-open.ts` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/getById` | `packages/contracts/src/artifacts/artifacts-rpc.ts:141`; web `pages/space/Artifacts.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/listSpace` | `packages/contracts/src/artifacts/artifacts-rpc.ts:103`; mobile `lib/artifacts/artifacts.ts` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/listVersions` | `packages/contracts/src/artifacts/artifacts-rpc.ts:119`; web `pages/space/Artifacts.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/markUp` | `packages/contracts/src/artifacts/artifacts-rpc.ts:143`; web `pages/shell/chat/image-markup.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `artifacts/remove` | `packages/contracts/src/artifacts/artifacts-rpc.ts:156`; web `pages/shell/chat/image-markup.tsx`; mobile `lib/artifacts/artifacts.ts` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |

### `audit` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `audit/events` | `packages/contracts/src/account/account-rpc.ts:123`; web `components/audit/AuditLog.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `autoReview` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `autoReview/get` | `packages/contracts/src/integrations/integrations-rpc.ts:408`; web `components/settings/ApprovalRulesSettings.tsx`; mobile `lib/settings/approval-settings.ts` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |
| `autoReview/set` | `packages/contracts/src/integrations/integrations-rpc.ts:409`; web `components/settings/ApprovalRulesSettings.test.tsx`; mobile `lib/settings/approval-settings.ts` | Implemented — rpc_routines2 (Wave 9 batch 2) | Wave 7 |

### `availability` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `availability/chooseForSpace` | `packages/contracts/src/skills/skills-rpc.ts:78`; web `pages/shell/shell-dialogs.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `availability/items` | `packages/contracts/src/skills/skills-rpc.ts:76`; web `pages/shell/shell-dialogs.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `availability/set` | `packages/contracts/src/skills/skills-rpc.ts:72`; web `components/integrations/space-availability.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |

### `billing` (11)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `billing/changeTier` | `packages/contracts/src/billing/billing-rpc.ts:109`; web `components/billing/ModelCredits.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/checkout` | `packages/contracts/src/billing/billing-rpc.ts:87`; web `components/billing/CreditChoice.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/endTrial` | `packages/contracts/src/billing/billing-rpc.ts:103`; web `components/billing/ModelCredits.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/portal` | `packages/contracts/src/billing/billing-rpc.ts:99`; web `components/billing/CreditChoice.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/purchaseCredits` | `packages/contracts/src/billing/billing-rpc.ts:70`; web `components/billing/CreditChoice.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/redeemCreditCode` | `packages/contracts/src/billing/billing-rpc.ts:127`; web `pages/auth/Redeem.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/renewTrial` | `packages/contracts/src/billing/billing-rpc.ts:113`; web `components/billing/ModelCredits.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/selectFunding` | `packages/contracts/src/billing/billing-rpc.ts:55`; web `components/billing/CreditChoice.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/setMonthlyCredits` | `packages/contracts/src/billing/billing-rpc.ts:79`; web `components/billing/ModelCredits.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/status` | `packages/contracts/src/billing/billing-rpc.ts:37`; web `lib/billing/referral.test.ts`; mobile `app/(settings)/account.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `billing/switchToYearly` | `packages/contracts/src/billing/billing-rpc.ts:105`; web `components/billing/ModelCredits.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |

### `bootstrap` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `bootstrap` | `packages/contracts/src/account/account-rpc.ts:114`; web `lib/bootstrap.test.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `botAvatars` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `botAvatars/createDesigner` | `packages/contracts/src/bots/bots-rpc.ts:316`; web `pages/shell/bots/custom-avatars-option.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `botAvatars/generation` | `packages/contracts/src/bots/bots-rpc.ts:314`; web `pages/shell/bots/bot-panel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `botSections` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `botSections/create` | `packages/contracts/src/bots/bots-rpc.ts:176`; web `pages/shell/shell-dialogs.tsx`; mobile `lib/inbox/use-inbox-chat-actions.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `botSections/remove` | `packages/contracts/src/bots/bots-rpc.ts:196`; web `pages/shell/shell-dialogs.tsx`; mobile `lib/inbox/use-inbox-chat-actions.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `botSections/update` | `packages/contracts/src/bots/bots-rpc.ts:195`; web `pages/shell/shell-dialogs.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `bots` (30)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `bots/archive` | `packages/contracts/src/bots/bots-rpc.ts:135`; web `pages/shell/chat/chat-context-menu.tsx`; mobile `lib/bots/bot-lifecycle.ts` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/browserEgress` | `packages/contracts/src/bots/bots-rpc.ts:131`; web `pages/shell/bots/bot-panel.test.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/claimEmailAddress` | `packages/contracts/src/bots/bots-rpc.ts:151`; web `components/BotEmailAddressField.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/clearBrowserEgress` | `packages/contracts/src/bots/bots-rpc.ts:134`; web `pages/shell/bots/bot-panel.test.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/create` | `packages/contracts/src/bots/bots-rpc.ts:79`; web `pages/shell/bots/create-bot-in-space.ts`; mobile `lib/api/api.test.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `bots/createFromTemplate` | `packages/contracts/src/bots/bots-rpc.ts:105`; web `components/bot-templates/bot-templates-dialog.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/duplicate` | `packages/contracts/src/bots/bots-rpc.ts:117`; web `pages/shell/chat/chat-context-menu.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/emailAddress` | `packages/contracts/src/bots/bots-rpc.ts:149`; web `pages/routines/RoutineEditor.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/emailAddresses` | `packages/contracts/src/bots/bots-rpc.ts:150`; web `components/vault/BotEmailAddresses.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/ensureWebhookSecret` | `packages/contracts/src/bots/bots-rpc.ts:162`; web `pages/shell/use-routine-editor.ts`; mobile `lib/routines/routine-store.ts` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/get` | `packages/contracts/src/bots/bots-rpc.ts:78`; web `components/bot-templates/bot-templates-dialog.tsx`; mobile `lib/api/api.test.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `bots/importCreate` | `packages/contracts/src/bots/bots-rpc.ts:81`; web `pages/shell/bots/agent-import.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/importGroups` | `packages/contracts/src/bots/bots-rpc.ts:93`; web `pages/shell/bots/bot-export-picker.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/importMany` | `packages/contracts/src/bots/bots-rpc.ts:83`; web `pages/shell/bots/bot-export-picker.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/importPreview` | `packages/contracts/src/bots/bots-rpc.ts:80`; web `pages/shell/bots/use-agent-import-source.ts` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/list` | `packages/contracts/src/bots/bots-rpc.ts:76`; web `components/bot-templates/bot-templates-dialog.test.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_bts in-memory store (fixture fallback unguarded) | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `bots/listArchived` | `packages/contracts/src/bots/bots-rpc.ts:77`; web `pages/shell/sidebar/use-space-roster.ts`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/remove` | `packages/contracts/src/bots/bots-rpc.ts:137`; web `pages/shell/bots/delete-bot-dialog.test.tsx`; mobile `lib/bots/bot-lifecycle.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `bots/removePreview` | `packages/contracts/src/bots/bots-rpc.ts:148`; web `pages/shell/bots/delete-bot-dialog.test.tsx`; mobile `lib/bots/bot-lifecycle.ts` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/reorder` | `packages/contracts/src/bots/bots-rpc.ts:118`; web `pages/shell/sidebar/use-space-roster.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `bots/restore` | `packages/contracts/src/bots/bots-rpc.ts:136`; web `pages/shell/sidebar/archived-chats.tsx`; mobile `app/(settings)/archived-bots.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/restoreInstructions` | `packages/contracts/src/bots/bots-rpc.ts:120`; web `components/messages/AskCard.test.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/revealWebhookSecret` | `packages/contracts/src/bots/bots-rpc.ts:169`; web `pages/shell/chat/routine-event-row.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/reviewTemplateShare` | `packages/contracts/src/bots/bots-rpc.ts:116`; web `pages/bot-templates/SharedBotsPanel.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/rotateWebhookSecret` | `packages/contracts/src/bots/bots-rpc.ts:154`; web `pages/shell/use-routine-editor.ts` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/setComputer` | `packages/contracts/src/bots/bots-rpc.ts:130`; web `pages/shell/side-panel.tsx`; mobile `app/computer.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/shareTemplate` | `packages/contracts/src/bots/bots-rpc.ts:108`; web `components/bot-templates/share-bot-template-dialog.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/templateShares` | `packages/contracts/src/bots/bots-rpc.ts:112`; web `pages/bot-templates/SharedBotsPanel.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/unshareTemplate` | `packages/contracts/src/bots/bots-rpc.ts:110`; web `components/bot-templates/share-bot-template-dialog.tsx` | Implemented — rpc_bots2 (Wave 9 batch 1) | Wave 7 |
| `bots/update` | `packages/contracts/src/bots/bots-rpc.ts:119`; web `components/messages/AskCard.test.tsx` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |

### `calendar` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `calendar/createEntry` | `packages/contracts/src/artifacts/artifacts-rpc.ts:306`; web `pages/space/Calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 |
| `calendar/deleteEntry` | `packages/contracts/src/artifacts/artifacts-rpc.ts:308`; web `pages/space/Calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 |
| `calendar/updateEntry` | `packages/contracts/src/artifacts/artifacts-rpc.ts:307`; web `pages/space/Calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 |

### `capabilities` (8)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `capabilities/catalogSearch` | `packages/contracts/src/integrations/integrations-rpc.ts:149`; web `components/integrations/IntegrationSetup.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/deviceFlow/begin` | `packages/contracts/src/integrations/integrations-rpc.ts:127`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/deviceFlow/poll` | `packages/contracts/src/integrations/integrations-rpc.ts:136`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/install` | `packages/contracts/src/integrations/integrations-rpc.ts:162`; web `components/integrations/plugin-marketplace.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/list` | `packages/contracts/src/integrations/integrations-rpc.ts:124`; web `components/integrations/skills-dialog.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/pluginParts` | `packages/contracts/src/integrations/integrations-rpc.ts:182`; web `components/integrations/plugin-marketplace.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:190`; web `pages/plugins/PluginsOverlay.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `capabilities/sourcePresets` | `packages/contracts/src/integrations/integrations-rpc.ts:125`; web `pages/plugins/PluginsOverlay.test.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `cloudComputers` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `cloudComputers/size/get` | `packages/contracts/src/computers/computers-rpc.ts:44`; web `components/computers/CloudComputerSizes.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `cloudComputers/size/set` | `packages/contracts/src/computers/computers-rpc.ts:48`; web `components/computers/CloudComputerSizes.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `collections` (7)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `collections/archive` | `packages/contracts/src/artifacts/artifacts-rpc.ts:288`; web `pages/space/Collections.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/create` | `packages/contracts/src/artifacts/artifacts-rpc.ts:286`; web `pages/space/collection-dialogs.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/records/activities` | `packages/contracts/src/artifacts/artifacts-rpc.ts:298`; web `pages/space/collection-dialogs.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/records/archive` | `packages/contracts/src/artifacts/artifacts-rpc.ts:294`; web `pages/space/collection-dialogs.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/records/list` | `packages/contracts/src/artifacts/artifacts-rpc.ts:292`; web `pages/space/Collections.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/records/relations` | `packages/contracts/src/artifacts/artifacts-rpc.ts:295`; web `pages/space/collection-dialogs.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `collections/records/save` | `packages/contracts/src/artifacts/artifacts-rpc.ts:293`; web `pages/space/Collections.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |

### `computer` (15)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `computer/boot` | `packages/contracts/src/computers/computers-rpc.ts:59`; web `components/teach/TeachComputerOverlay.tsx`; mobile `lib/api/api.test.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/dismissDiskWarning` | `packages/contracts/src/computers/computers-rpc.ts:69`; web `pages/shell/computers/use-computer-controls.tsx`; mobile `app/computer.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/dismissUpdate` | `packages/contracts/src/computers/computers-rpc.ts:68`; web `lib/computers/computer-updates.ts`; mobile `lib/computers/computer-updates.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/heartbeat` | `packages/contracts/src/computers/computers-rpc.ts:146`; web `pages/shell/computers/use-computer-controls.tsx`; mobile `app/computer.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/homeVersions` | `packages/contracts/src/computers/computers-rpc.ts:71`; web `components/computers/ComputerHomeVersions.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/input` | `packages/contracts/src/computers/computers-rpc.ts:91`; web `components/teach/TeachCaptureOverlay.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/preview` | `packages/contracts/src/computers/computers-rpc.ts:137`; web `components/computers/SaveScreenshotButton.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/recover` | `packages/contracts/src/computers/computers-rpc.ts:61`; web `components/computers/ComputerMaintenanceActions.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/release` | `packages/contracts/src/computers/computers-rpc.ts:79`; web `pages/shell/computers/use-computer-controls.tsx`; mobile `app/computer.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/reset` | `packages/contracts/src/computers/computers-rpc.ts:62`; web `components/computers/ComputerMaintenanceActions.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/restoreHomeVersion` | `packages/contracts/src/computers/computers-rpc.ts:73`; web `components/computers/ComputerHomeVersions.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/screenUrl` | `packages/contracts/src/computers/computers-rpc.ts:125`; web `pages/shell/computers/use-computer.test.tsx`; mobile `lib/computers/use-computer-boot.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/status` | `packages/contracts/src/computers/computers-rpc.ts:58`; web `pages/shell/computers/use-computer-controls.tsx`; mobile `lib/api/api.test.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/takeover` | `packages/contracts/src/computers/computers-rpc.ts:76`; mobile `lib/computers/use-computer-boot.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computer/updates` | `packages/contracts/src/computers/computers-rpc.ts:64`; web `lib/computers/computer-updates.ts`; mobile `lib/computers/computer-updates.ts` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `computerProvider` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `computerProvider/account/signIn/begin` | `packages/contracts/src/computers/computers-rpc.ts:33`; web `components/computers/ComputerProviderSettings.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `computerProvider/account/signIn/complete` | `packages/contracts/src/computers/computers-rpc.ts:36`; web `pages/settings/ComputerSignInCallback.tsx` | Implemented — rpc_computer2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `connections` (8)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `connections/begin` | `packages/contracts/src/integrations/integrations-rpc.ts:296`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/catalog` | `packages/contracts/src/integrations/integrations-rpc.ts:292`; web `pages/plugins/use-plugin-connections.ts`; mobile `lib/thread/thread-mention-catalog.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/complete` | `packages/contracts/src/integrations/integrations-rpc.ts:299`; web `pages/plugins/use-plugin-connections.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/list` | `packages/contracts/src/integrations/integrations-rpc.ts:295`; web `pages/plugins/use-plugin-connections.ts`; mobile `lib/thread/thread-mention-catalog.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/reconnectOrganization` | `packages/contracts/src/integrations/integrations-rpc.ts:298`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/rename` | `packages/contracts/src/integrations/integrations-rpc.ts:302`; web `pages/plugins/use-plugin-connections.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/revoke` | `packages/contracts/src/integrations/integrations-rpc.ts:310`; web `pages/plugins/use-plugin-connections.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `connections/tools` | `packages/contracts/src/integrations/integrations-rpc.ts:312`; web `pages/plugins/use-plugin-connections.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `devices` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `devices/claim` | `packages/contracts/src/devices/devices-rpc.ts:17`; mobile `lib/devices/device-runtime.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `devices/phone` | `packages/contracts/src/devices/devices-rpc.ts:14`; mobile `lib/devices/paired-phone.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `devices/result` | `packages/contracts/src/devices/devices-rpc.ts:18`; mobile `lib/devices/device-runtime.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `export` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `export/accountToken` | `packages/contracts/src/account/account-rpc.ts:170`; web `components/settings/AccountDataSettings.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `export/bot` | `packages/contracts/src/account/account-rpc.ts:164`; web `pages/shell/side-panel.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `externalConversations` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `externalConversations/answer` | `packages/contracts/src/threads/threads-rpc.ts:370`; web `pages/ConversationAsksPage.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `externalConversations/botChoices` | `packages/contracts/src/threads/threads-rpc.ts:365`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `externalConversations/updatePolicy` | `packages/contracts/src/threads/threads-rpc.ts:361`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `groups` (8)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `groups/archive` | `packages/contracts/src/spaces/spaces-rpc.ts:128`; web `pages/shell/chat/chat-context-menu.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/create` | `packages/contracts/src/spaces/spaces-rpc.ts:122`; web `pages/shell/side-panel.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/duplicate` | `packages/contracts/src/spaces/spaces-rpc.ts:126`; web `pages/shell/chat/chat-context-menu.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/list` | `packages/contracts/src/spaces/spaces-rpc.ts:123`; web `pages/settings/ExportBotsDialog.tsx`; mobile `lib/thread/thread-bots.ts` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/listArchived` | `packages/contracts/src/spaces/spaces-rpc.ts:124`; web `pages/shell/sidebar/use-space-roster.ts`; mobile `lib/inbox/archived/archived-chats.ts` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/remove` | `packages/contracts/src/spaces/spaces-rpc.ts:130`; web `pages/shell/shell-dialogs.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/restore` | `packages/contracts/src/spaces/spaces-rpc.ts:129`; web `pages/shell/sidebar/archived-chats.tsx`; mobile `app/(settings)/archived-bots.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `groups/update` | `packages/contracts/src/spaces/spaces-rpc.ts:127`; web `pages/shell/chat/chat-context-menu.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |

### `health` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `health` | `packages/contracts/src/account/account-rpc.ts:79`; web `lib/computers/computer-sandbox.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `links` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `links/favicon` | `packages/contracts/src/threads/threads-rpc.ts:355`; web `App.tsx`; mobile `lib/messages/link-favicons.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `mail` (7)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `mail/labels/create` | `packages/contracts/src/artifacts/artifacts-rpc.ts:321`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/labels/delete` | `packages/contracts/src/artifacts/artifacts-rpc.ts:322`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/labels/setOnThread` | `packages/contracts/src/artifacts/artifacts-rpc.ts:323`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/mailboxes` | `packages/contracts/src/artifacts/artifacts-rpc.ts:312`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/send` | `packages/contracts/src/artifacts/artifacts-rpc.ts:318`; web `pages/space/mail/MailViewers.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/setThreadState` | `packages/contracts/src/artifacts/artifacts-rpc.ts:315`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `mail/thread` | `packages/contracts/src/artifacts/artifacts-rpc.ts:314`; web `pages/space/Mail.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |

### `marketplace` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `marketplace/review` | `packages/contracts/src/integrations/integrations-rpc.ts:121`; web `pages/plugins/PluginSubmissionsPanel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `marketplace/submissionCounts` | `packages/contracts/src/integrations/integrations-rpc.ts:119`; web `pages/plugins/PluginSubmissionsPanel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `marketplace/submissions` | `packages/contracts/src/integrations/integrations-rpc.ts:115`; web `pages/plugins/PluginSubmissionsPanel.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `mcp` (22)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `mcp/assignments/all` | `packages/contracts/src/integrations/integrations-rpc.ts:251`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/assignments/approve` | `packages/contracts/src/integrations/integrations-rpc.ts:252`; web `components/integrations/plugin-marketplace.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/assignments/dismiss` | `packages/contracts/src/integrations/integrations-rpc.ts:253`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/assignments/list` | `packages/contracts/src/integrations/integrations-rpc.ts:250`; web `pages/plugins/use-plugin-connections.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/defaultClients/get` | `packages/contracts/src/integrations/integrations-rpc.ts:243`; web `components/integrations/McpDefaultClientsSettings.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/defaultClients/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:245`; web `components/integrations/McpDefaultClientsSettings.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/defaultClients/save` | `packages/contracts/src/integrations/integrations-rpc.ts:244`; web `components/integrations/McpDefaultClientsSettings.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/oauth/begin` | `packages/contracts/src/integrations/integrations-rpc.ts:270`; web `lib/integrations/mcp-connect.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/oauth/complete` | `packages/contracts/src/integrations/integrations-rpc.ts:281`; web `lib/integrations/mcp-connect.test.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/oauth/disconnect` | `packages/contracts/src/integrations/integrations-rpc.ts:284`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/addAccount` | `packages/contracts/src/integrations/integrations-rpc.ts:221`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/agents` | `packages/contracts/src/integrations/integrations-rpc.ts:237`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/connect` | `packages/contracts/src/integrations/integrations-rpc.ts:208`; web `lib/integrations/mcp-connect.ts` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/create` | `packages/contracts/src/integrations/integrations-rpc.ts:195`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/createForBots` | `packages/contracts/src/integrations/integrations-rpc.ts:198`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/createForOrganization` | `packages/contracts/src/integrations/integrations-rpc.ts:205`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/list` | `packages/contracts/src/integrations/integrations-rpc.ts:194`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:231`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/save` | `packages/contracts/src/integrations/integrations-rpc.ts:228`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/test` | `packages/contracts/src/integrations/integrations-rpc.ts:233`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/tools` | `packages/contracts/src/integrations/integrations-rpc.ts:235`; web `pages/integrations/McpServersOverlay.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `mcp/servers/update` | `packages/contracts/src/integrations/integrations-rpc.ts:222`; web `components/integrations/McpOAuthClientSetup.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `mcpClients` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `mcpClients/disconnect` | `packages/contracts/src/account/account-rpc.ts:33`; web `components/settings/McpClientsSettings.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 |
| `mcpClients/list` | `packages/contracts/src/account/account-rpc.ts:32`; web `components/settings/McpClientsSettings.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 |

### `mcpConsent` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `mcpConsent` | `packages/contracts/src/account/account-rpc.ts:28`; web `pages/auth/McpConsent.tsx` | Implemented — rpc_mcp2 (Wave 9 batch 1) | Wave 7 |

### `me` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `me` | `packages/contracts/src/account/account-rpc.ts:80`; web `components/account/SignupSurvey.tsx`; mobile `app/(settings)/account.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `meetingCalendar` (8)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `meetingCalendar/begin` | `packages/contracts/src/meetings/calendar.ts:47`; web `lib/integrations/meeting-calendar-connect.ts` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/complete` | `packages/contracts/src/meetings/calendar.ts:63`; web `lib/integrations/meeting-calendar-connect.ts` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/disconnect` | `packages/contracts/src/meetings/calendar.ts:81`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/removeSeries` | `packages/contracts/src/meetings/calendar.ts:80`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/select` | `packages/contracts/src/meetings/calendar.ts:71`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/skip` | `packages/contracts/src/meetings/calendar.ts:79`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/status` | `packages/contracts/src/meetings/calendar.ts:45`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetingCalendar/upcoming` | `packages/contracts/src/meetings/calendar.ts:46`; web `pages/shell/meetings/meeting-calendar.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `meetings` (6)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `meetings/deleteTranscript` | `packages/contracts/src/meetings/meetings.ts:96`; web `pages/shell/meetings/meeting-transcript.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetings/join` | `packages/contracts/src/meetings/meetings.ts:88`; web `pages/shell/meetings/meetings-dialog.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetings/leave` | `packages/contracts/src/meetings/meetings.ts:93`; web `pages/shell/meetings/meetings-dialog.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetings/list` | `packages/contracts/src/meetings/meetings.ts:87`; web `pages/shell/meetings/meetings-dialog.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetings/shareTranscript` | `packages/contracts/src/meetings/meetings.ts:95`; web `pages/shell/meetings/meeting-transcript.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `meetings/transcript` | `packages/contracts/src/meetings/meetings.ts:94`; web `pages/shell/meetings/meeting-transcript.tsx` | Implemented — rpc_meetings2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `memory` (12)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `memory/budget` | `packages/contracts/src/bots/bots-rpc.ts:208`; web `pages/space/KnowledgeSection.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/connectProvider` | `packages/contracts/src/bots/bots-rpc.ts:231`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/disconnectProvider` | `packages/contracts/src/bots/bots-rpc.ts:260`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/list` | `packages/contracts/src/bots/bots-rpc.ts:205`; web `pages/settings/SharedNotesSettings.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/providerConfig` | `packages/contracts/src/bots/bots-rpc.ts:226`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/providers` | `packages/contracts/src/bots/bots-rpc.ts:230`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/remove` | `packages/contracts/src/bots/bots-rpc.ts:218`; web `pages/settings/SharedNotesSettings.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/reviewSuggestion` | `packages/contracts/src/bots/bots-rpc.ts:222`; web `pages/shell/bots/memory-suggestions-section.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/setDefaultScope` | `packages/contracts/src/bots/bots-rpc.ts:242`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/suggestions` | `packages/contracts/src/bots/bots-rpc.ts:220`; web `pages/shell/bots/memory-suggestions-section.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/update` | `packages/contracts/src/bots/bots-rpc.ts:209`; web `pages/settings/SharedNotesSettings.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |
| `memory/updateProvider` | `packages/contracts/src/bots/bots-rpc.ts:251`; web `pages/settings/MemorySettingsOverlay.tsx` | Implemented — rpc_memory2 (Wave 9 batch 1) | Wave 7 |

### `messaging` (14)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `messaging/channels/leave` | `packages/contracts/src/integrations/integrations-rpc.ts:356`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/channels/list` | `packages/contracts/src/integrations/integrations-rpc.ts:350`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/channels/respond` | `packages/contracts/src/integrations/integrations-rpc.ts:353`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/connections/list` | `packages/contracts/src/integrations/integrations-rpc.ts:359`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/connections/respond` | `packages/contracts/src/integrations/integrations-rpc.ts:360`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/connections/revoke` | `packages/contracts/src/integrations/integrations-rpc.ts:363`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/identities/unlink` | `packages/contracts/src/integrations/integrations-rpc.ts:347`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/installations/complete` | `packages/contracts/src/integrations/integrations-rpc.ts:322`; web `pages/integrations/SlackInstallCallback.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/installations/list` | `packages/contracts/src/integrations/integrations-rpc.ts:319`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/installations/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:325`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/installations/setBot` | `packages/contracts/src/integrations/integrations-rpc.ts:327`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/installations/start` | `packages/contracts/src/integrations/integrations-rpc.ts:321`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/link/start` | `packages/contracts/src/integrations/integrations-rpc.ts:334`; web `pages/settings/MessagingSettingsPanel.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `messaging/status` | `packages/contracts/src/integrations/integrations-rpc.ts:329`; web `pages/settings/MessagingSettingsPanel.tsx`; mobile `app/(settings)/account.tsx` | Implemented — rpc_messaging2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `models` (22)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `models/beginOAuth` | `packages/contracts/src/models/models-rpc.ts:161`; web `lib/models/use-model-oauth-signin.ts`; mobile `lib/auth/use-subscription-sign-in.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/cancelOAuth` | `packages/contracts/src/models/models-rpc.ts:192`; web `lib/models/use-model-oauth-signin.ts`; mobile `lib/auth/use-subscription-sign-in.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/completeOAuth` | `packages/contracts/src/models/models-rpc.ts:182`; web `lib/models/model-auth.test.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/connect` | `packages/contracts/src/models/models-rpc.ts:126`; web `pages/model-settings/use-model-settings.ts`; mobile `app/(settings)/model-connection.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/credentials` | `packages/contracts/src/models/models-rpc.ts:121`; web `pages/model-settings/model-settings-panel.test.tsx`; mobile `app/(settings)/model-connection.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `models/deployment/get` | `packages/contracts/src/models/models-rpc.ts:218`; web `pages/model-settings/deployment-model-settings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/deployment/update` | `packages/contracts/src/models/models-rpc.ts:219`; web `pages/model-settings/deployment-model-settings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/disconnect` | `packages/contracts/src/models/models-rpc.ts:213`; web `pages/model-settings/use-model-settings.ts`; mobile `app/(settings)/model-connection.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/disconnectPreview` | `packages/contracts/src/models/models-rpc.ts:209`; mobile `lib/models/model-disconnect.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/finishOAuth` | `packages/contracts/src/models/models-rpc.ts:191`; web `lib/models/use-model-oauth-signin.ts`; mobile `lib/auth/use-subscription-sign-in.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/forRole` | `packages/contracts/src/models/models-rpc.ts:75`; web `pages/model-settings/ModelRoleSettings.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `models/list` | `packages/contracts/src/models/models-rpc.ts:120`; web `pages/model-settings/use-model-settings.ts`; mobile `app/(settings)/model-connection.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `models/media` | `packages/contracts/src/models/models-rpc.ts:107`; web `pages/model-settings/media-model-settings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/organizationConnections/select` | `packages/contracts/src/models/models-rpc.ts:66`; web `pages/model-settings/ModelRoleSettings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/probeCli` | `packages/contracts/src/models/models-rpc.ts:155`; web `pages/model-settings/use-model-connection-form.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/probeOpenAiCompatible` | `packages/contracts/src/models/models-rpc.ts:136`; web `pages/model-settings/use-model-connection-form.ts`; mobile `app/(settings)/model-connection.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/rename` | `packages/contracts/src/models/models-rpc.ts:204`; web `pages/model-settings/providers-section.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/role` | `packages/contracts/src/models/models-rpc.ts:78`; web `pages/model-settings/ModelRoleSettings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/saveModelSettings` | `packages/contracts/src/models/models-rpc.ts:207`; web `pages/model-settings/model-settings-panel.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/setMedia` | `packages/contracts/src/models/models-rpc.ts:110`; web `pages/model-settings/media-model-settings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/setRole` | `packages/contracts/src/models/models-rpc.ts:87`; web `pages/model-settings/ModelRoleSettings.tsx` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |
| `models/submitOAuthCode` | `packages/contracts/src/models/models-rpc.ts:179`; web `lib/models/use-model-oauth-signin.ts`; mobile `lib/auth/use-subscription-sign-in.ts` | Implemented — rpc_models2 (Wave 9 batch 1) | Wave 7 (handler; adapters landed Wave 6) |

### `notifications` (7)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `notifications/declineIncomingCall` | `packages/contracts/src/threads/threads-rpc.ts:292`; web `components/call/IncomingCall.test.tsx`; mobile `lib/calls/incoming-calls.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `notifications/followWorkActivity` | `packages/contracts/src/threads/threads-rpc.ts:327`; mobile `lib/notifications/work-activity.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 streaming (envelope fix F1/F3 first) |
| `notifications/registerCallPush` | `packages/contracts/src/threads/threads-rpc.ts:295`; mobile `lib/notifications/push.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `notifications/registerPush` | `packages/contracts/src/threads/threads-rpc.ts:312`; mobile `lib/notifications/push.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `notifications/registerWorkActivityStarts` | `packages/contracts/src/threads/threads-rpc.ts:341`; mobile `lib/notifications/work-activity.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `notifications/subscribe` | `packages/contracts/src/threads/threads-rpc.ts:270`; web `pages/shell/use-browser-notifications.ts`; mobile `lib/api/api-live.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 streaming (envelope fix F1/F3 first) |
| `notifications/subscribeCalls` | `packages/contracts/src/threads/threads-rpc.ts:284`; web `components/call/use-incoming-calls.ts`; mobile `lib/api/api-live.ts` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 streaming (envelope fix F1/F3 first) |

### `onboarding` (7)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `onboarding/appConnected` | `packages/contracts/src/account/account-rpc.ts:148`; web `pages/plugins/use-plugin-connections.ts`; mobile `components/integrations/use-connection-actions.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/choose` | `packages/contracts/src/account/account-rpc.ts:142`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/dismissFocus` | `packages/contracts/src/account/account-rpc.ts:146`; web `pages/shell/chat/message-cards.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/firstBot` | `packages/contracts/src/account/account-rpc.ts:134`; web `pages/onboarding/Onboarding.test.tsx`; mobile `lib/inbox/use-inbox.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/promptFocus` | `packages/contracts/src/account/account-rpc.ts:140`; web `pages/shell/composer/use-composer-actions.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/signupSurvey` | `packages/contracts/src/account/account-rpc.ts:127`; web `components/account/SignupSurvey.tsx` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `onboarding/start` | `packages/contracts/src/account/account-rpc.ts:136`; web `pages/shell/composer/use-composer-actions.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `organizations` (18)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `organizations/create` | `packages/contracts/src/spaces/spaces-rpc.ts:74`; web `components/spaces/CreateOrganizationDialog.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/invitations/accept` | `packages/contracts/src/spaces/spaces-rpc.ts:118`; web `pages/auth/JoinOrganization.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/invitations/cancel` | `packages/contracts/src/spaces/spaces-rpc.ts:113`; web `components/spaces/OrganizationMembersSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/invitations/create` | `packages/contracts/src/spaces/spaces-rpc.ts:110`; web `components/spaces/OrganizationMembersSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/list` | `packages/contracts/src/spaces/spaces-rpc.ts:73`; web `lib/query/rpc.ts` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/members/addAllowedDomain` | `packages/contracts/src/spaces/spaces-rpc.ts:100`; web `components/spaces/OrganizationMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/members/list` | `packages/contracts/src/spaces/spaces-rpc.ts:84`; web `components/spaces/OrganizationMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/members/remove` | `packages/contracts/src/spaces/spaces-rpc.ts:96`; web `components/spaces/OrganizationMembersSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/members/removeAllowedDomain` | `packages/contracts/src/spaces/spaces-rpc.ts:104`; web `components/spaces/OrganizationMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/members/setRole` | `packages/contracts/src/spaces/spaces-rpc.ts:86`; web `components/spaces/OrganizationMembersSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/remove` | `packages/contracts/src/spaces/spaces-rpc.ts:80`; web `pages/settings/OrganizationSettingsPanel.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/rename` | `packages/contracts/src/spaces/spaces-rpc.ts:77`; web `pages/settings/OrganizationSettingsPanel.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/create` | `packages/contracts/src/integrations/organization-vault.ts:62`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/remove` | `packages/contracts/src/integrations/organization-vault.ts:66`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/revokeSession` | `packages/contracts/src/integrations/organization-vault.ts:60`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/setAgents` | `packages/contracts/src/integrations/organization-vault.ts:65`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/settings` | `packages/contracts/src/integrations/organization-vault.ts:38`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `organizations/vault/signIn` | `packages/contracts/src/integrations/organization-vault.ts:45`; web `pages/settings/OrganizationVaultSettings.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |

### `pageApps` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `pageApps/install` | `packages/contracts/src/artifacts/artifacts-rpc.ts:266`; web `components/pages/PageAppButton.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |

### `pageReviews` (10)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `pageReviews/askRevision` | `packages/contracts/src/artifacts/artifacts-rpc.ts:191`; web `components/pages/PageReviewComments.tsx`; mobile `lib/api/api.test.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/comment` | `packages/contracts/src/artifacts/artifacts-rpc.ts:177`; web `components/pages/PageReviewComments.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/get` | `packages/contracts/src/artifacts/artifacts-rpc.ts:166`; web `components/pages/PageReviewHost.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/grant` | `packages/contracts/src/artifacts/artifacts-rpc.ts:170`; web `components/pages/PagePeople.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/grants` | `packages/contracts/src/artifacts/artifacts-rpc.ts:169`; web `components/pages/PagePeople.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/image` | `packages/contracts/src/artifacts/artifacts-rpc.ts:197`; mobile `lib/pages/pages.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/publish` | `packages/contracts/src/artifacts/artifacts-rpc.ts:200`; web `components/pages/PageReviewHost.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/resolve` | `packages/contracts/src/artifacts/artifacts-rpc.ts:188`; web `components/pages/PageReviewComments.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/revoke` | `packages/contracts/src/artifacts/artifacts-rpc.ts:171`; web `components/pages/PagePeople.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pageReviews/saveState` | `packages/contracts/src/artifacts/artifacts-rpc.ts:203`; web `lib/pages/page-state.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |

### `pages` (9)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `pages/ask` | `packages/contracts/src/artifacts/artifacts-rpc.ts:249`; web `lib/pages/pages.ts`; mobile `lib/api/api-live.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 streaming (envelope fix F1/F3 first) |
| `pages/followSource` | `packages/contracts/src/artifacts/artifacts-rpc.ts:261`; web `lib/pages/pages.ts`; mobile `lib/api/api-live.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 streaming (envelope fix F1/F3 first) |
| `pages/get` | `packages/contracts/src/artifacts/artifacts-rpc.ts:225`; web `components/pages/PageBlockCard.tsx`; mobile `lib/pages/pages.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/list` | `packages/contracts/src/artifacts/artifacts-rpc.ts:210`; mobile `lib/pages/use-paged-pages.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/pin` | `packages/contracts/src/artifacts/artifacts-rpc.ts:246`; mobile `app/pages.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/readSource` | `packages/contracts/src/artifacts/artifacts-rpc.ts:256`; web `lib/pages/pages.ts`; mobile `lib/pages/page-source.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/remove` | `packages/contracts/src/artifacts/artifacts-rpc.ts:247`; mobile `lib/pages/pages.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/rename` | `packages/contracts/src/artifacts/artifacts-rpc.ts:234`; web `components/pages/PageViewHost.tsx`; mobile `lib/pages/pages.ts` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |
| `pages/setVisibility` | `packages/contracts/src/artifacts/artifacts-rpc.ts:241`; web `components/pages/PageViewHost.tsx`; mobile `lib/pages/pages-screen.test.tsx` | Implemented — rpc_pages2 (Wave 9 batch 2) | Wave 7 |

### `paymentWallet` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `paymentWallet/status` | `packages/contracts/src/billing/billing-rpc.ts:157`; web `pages/settings/PaymentWalletSettingsPanel.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |

### `phoneCalls` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `phoneCalls/end` | `packages/contracts/src/phone-calls/phone-calls.ts:64`; web `components/phone-calls/PhoneCallCard.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `phoneCalls/say` | `packages/contracts/src/phone-calls/phone-calls.ts:66`; web `components/phone-calls/PhoneCallCard.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `phoneCalls/transcript` | `packages/contracts/src/phone-calls/phone-calls.ts:62`; web `components/phone-calls/PhoneCallCard.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |

### `pins` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `pins/pin` | `packages/contracts/src/artifacts/artifacts-rpc.ts:274`; web `pages/space/Collections.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |
| `pins/unpin` | `packages/contracts/src/artifacts/artifacts-rpc.ts:275`; web `pages/shell/sidebar/sidebar-pins.tsx` | Implemented — rpc_artifacts2 (Wave 9 batch 2) | Wave 7 |

### `preferences` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `preferences/adoptTimezone` | `packages/contracts/src/account/account-rpc.ts:112`; web `pages/shell/timezone-prompt.test.tsx`; mobile `lib/i18n/device-timezone.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |
| `preferences/update` | `packages/contracts/src/account/account-rpc.ts:82`; web `pages/settings/AccountSettingsOverlay.tsx`; mobile `lib/i18n/device-timezone.ts` | Implemented — rpc_account (Wave 9 batch 1) | Wave 7 |

### `routines` (6)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `routines/create` | `packages/contracts/src/routines/routines-rpc.ts:45`; web `pages/shell/use-routine-editor.ts`; mobile `lib/routines/routine-store.ts` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `routines/list` | `packages/contracts/src/routines/routines-rpc.ts:30`; web `pages/shell/chat/use-message-jump.ts`; mobile `lib/thread/thread-mention-catalog.ts` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `routines/listForMentions` | `packages/contracts/src/routines/routines-rpc.ts:27`; web `pages/shell/composer/use-composer-mentions.ts`; mobile `lib/thread/thread-mention-catalog.ts` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `routines/remove` | `packages/contracts/src/routines/routines-rpc.ts:106`; web `pages/shell/use-routine-editor.ts`; mobile `lib/routines/routine-store.ts` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `routines/testRun` | `packages/contracts/src/routines/routines-rpc.ts:107`; web `pages/shell/composer/use-composer-actions.test.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `routines/update` | `packages/contracts/src/routines/routines-rpc.ts:46`; web `pages/shell/use-routine-editor.ts`; mobile `lib/routines/routine-store.ts` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |

### `runs` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `runs/list` | `packages/contracts/src/runs/runs-rpc.ts:8`; web `pages/space/ActivityList.tsx`; mobile `lib/inbox/activity.ts` | Implemented — rpc_rrsm seeded in-memory store (seeded store shadows rpc.rs) | — done (Wave 7, in-memory; Postgres swap Wave 8) |

### `scratchpad` (4)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `scratchpad/create` | `packages/contracts/src/bots/bots-rpc.ts:278`; web `pages/space/ScratchpadSection.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `scratchpad/list` | `packages/contracts/src/bots/bots-rpc.ts:269`; web `pages/space/ScratchpadSection.test.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `scratchpad/remove` | `packages/contracts/src/bots/bots-rpc.ts:289`; web `pages/space/ScratchpadSection.test.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `scratchpad/update` | `packages/contracts/src/bots/bots-rpc.ts:279`; web `pages/space/ScratchpadSection.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `search` (1)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `search/query` | `packages/contracts/src/threads/threads-rpc.ts:346`; mobile `lib/search/search.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `skills` (6)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `skills/list` | `packages/contracts/src/skills/skills-rpc.ts:22`; web `components/teach/TeachComputerOverlay.tsx` | Implemented — rpc_rrsm seeded in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `skills/save` | `packages/contracts/src/skills/skills-rpc.ts:41`; web `components/teach/SkillDraftCard.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `skills/start` | `packages/contracts/src/skills/skills-rpc.ts:24`; web `components/teach/TeachComputerOverlay.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `skills/stop` | `packages/contracts/src/skills/skills-rpc.ts:31`; web `pages/shell/bots/use-teaching.ts` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `skills/testRun` | `packages/contracts/src/skills/skills-rpc.ts:44`; web `components/teach/SkillDraftCard.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |
| `skills/updateDraft` | `packages/contracts/src/skills/skills-rpc.ts:32`; web `components/teach/SkillDraftCard.tsx` | Implemented — rpc_skills2 (Wave 9 batch 2) | Wave 7 |

### `spacePolicy` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `spacePolicy/get` | `packages/contracts/src/spaces/spaces-rpc.ts:142`; web `lib/spaces/space-policy.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `spacePolicy/save` | `packages/contracts/src/spaces/spaces-rpc.ts:144`; web `pages/settings/SpacePolicySettings.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `spaceSettings` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `spaceSettings/overrides` | `packages/contracts/src/spaces/spaces-rpc.ts:134`; web `pages/Shell.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `spaceSettings/setOverride` | `packages/contracts/src/spaces/spaces-rpc.ts:136`; web `pages/settings/SpaceSettingOverrides.tsx` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `spaces` (11)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `spaces/create` | `packages/contracts/src/spaces/spaces-rpc.ts:31`; web `pages/shell/shell-dialogs.tsx` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `spaces/invites/accept` | `packages/contracts/src/spaces/spaces-rpc.ts:64`; web `pages/auth/Invite.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/invites/cancel` | `packages/contracts/src/spaces/spaces-rpc.ts:68`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/invites/create` | `packages/contracts/src/spaces/spaces-rpc.ts:58`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/list` | `packages/contracts/src/spaces/spaces-rpc.ts:28`; web `components/integrations/space-availability.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `spaces/members/add` | `packages/contracts/src/spaces/spaces-rpc.ts:41`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/members/leave` | `packages/contracts/src/spaces/spaces-rpc.ts:49`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/members/list` | `packages/contracts/src/spaces/spaces-rpc.ts:39`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/members/remove` | `packages/contracts/src/spaces/spaces-rpc.ts:45`; web `components/spaces/SpaceMembersSettings.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/remove` | `packages/contracts/src/spaces/spaces-rpc.ts:35`; web `pages/shell/use-space-actions.ts`; mobile `lib/inbox/inbox-spaces.ts` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |
| `spaces/rename` | `packages/contracts/src/spaces/spaces-rpc.ts:32`; web `lib/query/query-save.test.tsx` | Implemented — rpc_orgs (Wave 9 batch 1) | Wave 7 |

### `spendingLimit` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `spendingLimit/get` | `packages/contracts/src/billing/billing-rpc.ts:147`; web `components/billing/SpendingLimitSettings.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `spendingLimit/set` | `packages/contracts/src/billing/billing-rpc.ts:149`; web `components/billing/SpendingLimitSettings.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |

### `threads` (25)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `threads/answer` | `packages/contracts/src/threads/threads-rpc.ts:218`; web `components/messages/OutgoingDraftCard.tsx`; mobile `lib/calls/call-deps.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/answerCall` | `packages/contracts/src/threads/threads-rpc.ts:182`; web `components/call/IncomingCall.test.tsx`; mobile `lib/calls/incoming-calls.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/answerToolQuestion` | `packages/contracts/src/threads/threads-rpc.ts:231`; web `components/messages/ToolQuestionCard.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/clear` | `packages/contracts/src/threads/threads-rpc.ts:217`; web `pages/shell/shell-dialogs.tsx`; mobile `lib/bots/bot-lifecycle.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/endCall` | `packages/contracts/src/threads/threads-rpc.ts:162`; web `components/call/IncomingCall.test.tsx`; mobile `lib/calls/call-deps.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/followUp` | `packages/contracts/src/threads/threads-rpc.ts:150`; web `lib/calls/call-session.test.ts`; mobile `lib/calls/call-deps.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/get` | `packages/contracts/src/threads/threads-rpc.ts:77`; web `lib/calls/call-session.test.ts`; mobile `app/(settings)/archived-bots.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/head` | `packages/contracts/src/threads/threads-rpc.ts:71`; web `lib/calls/call-session.test.ts`; mobile `lib/thread/thread-live.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/markRead` | `packages/contracts/src/threads/threads-rpc.ts:244`; web `pages/shell/chat/use-chat-read.ts`; mobile `lib/thread/thread-read.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `threads/markUnread` | `packages/contracts/src/threads/threads-rpc.ts:254`; web `pages/shell/chat/use-chat-read.ts`; mobile `lib/thread/thread-read.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `threads/messages` | `packages/contracts/src/threads/threads-rpc.ts:78`; web `pages/settings/PeerMessagesOverlay.tsx`; mobile `lib/thread/thread-paging.ts` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `threads/nativeCalendarClaim` | `packages/contracts/src/threads/threads-rpc.ts:112`; mobile `lib/personal-calendar/use-device-calendar.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/nativeCalendarPending` | `packages/contracts/src/threads/threads-rpc.ts:109`; mobile `lib/personal-calendar/use-device-calendar.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/nativeCalendarResult` | `packages/contracts/src/threads/threads-rpc.ts:119`; mobile `lib/personal-calendar/use-device-calendar.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/pins` | `packages/contracts/src/threads/threads-rpc.ts:127`; web `pages/shell/chat/message-pins.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/react` | `packages/contracts/src/threads/threads-rpc.ts:131`; web `pages/shell/composer/use-composer-actions.ts`; mobile `lib/thread/send/thread-send.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/retry` | `packages/contracts/src/threads/threads-rpc.ts:145`; web `pages/shell/composer/use-composer-actions.test.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/send` | `packages/contracts/src/threads/threads-rpc.ts:100`; web `lib/calls/call-session.test.ts`; mobile `app/computer.tsx` | Implemented — rpc_bts in-memory store | — done (Wave 7, in-memory; Postgres swap Wave 8) |
| `threads/sendWithRoutines` | `packages/contracts/src/threads/threads-rpc.ts:106`; web `pages/shell/composer/use-composer-actions.test.tsx`; mobile `lib/api/api.test.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/setPin` | `packages/contracts/src/threads/threads-rpc.ts:128`; web `pages/shell/chat/message-pins.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/skipImage` | `packages/contracts/src/threads/threads-rpc.ts:140`; web `pages/shell/chat/message-hover-actions.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/snooze` | `packages/contracts/src/threads/threads-rpc.ts:258`; web `pages/shell/sidebar/use-chat-snooze.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/stop` | `packages/contracts/src/threads/threads-rpc.ts:143`; web `pages/shell/composer/use-composer-actions.ts` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/stopHelper` | `packages/contracts/src/threads/threads-rpc.ts:147`; web `pages/shell/chat/message-view.tsx` | Implemented — rpc_threads2 (Wave 9 batch 1) | Wave 7 |
| `threads/subscribe` | `packages/contracts/src/threads/threads-rpc.ts:97`; web `lib/calls/call-session.test.ts`; mobile `lib/api/api-live.ts` | Partial — SSE route mounted (threads_stream, in-memory); envelope findings F1–F3 | Integrator now (envelope fix); Wave 7 (Postgres follow) |

### `tickets` (5)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `tickets/comment` | `packages/contracts/src/artifacts/artifacts-rpc.ts:98`; web `pages/space/Board.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `tickets/comments` | `packages/contracts/src/artifacts/artifacts-rpc.ts:99`; web `pages/space/Board.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `tickets/create` | `packages/contracts/src/artifacts/artifacts-rpc.ts:95`; web `pages/space/Board.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `tickets/list` | `packages/contracts/src/artifacts/artifacts-rpc.ts:93`; web `pages/space/Board.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |
| `tickets/update` | `packages/contracts/src/artifacts/artifacts-rpc.ts:96`; web `pages/space/Board.tsx` | Implemented — rpc_mail2 (Wave 9 batch 2) | Wave 7 |

### `trustedLinkSites` (3)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `trustedLinkSites/list` | `packages/contracts/src/integrations/integrations-rpc.ts:399`; web `lib/integrations/trusted-link-sites.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `trustedLinkSites/remove` | `packages/contracts/src/integrations/integrations-rpc.ts:403`; web `lib/integrations/trusted-link-sites.ts`; mobile `lib/settings/trusted-link-sites.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |
| `trustedLinkSites/trust` | `packages/contracts/src/integrations/integrations-rpc.ts:400`; web `lib/integrations/trusted-link-sites.ts`; mobile `lib/settings/trusted-link-sites.ts` | Implemented — rpc_misc2 (Wave 9 batch 2) | Wave 7 |

### `usage` (2)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `usage/limits` | `packages/contracts/src/billing/billing-rpc.ts:143`; web `components/billing/PlanUsage.tsx`; mobile `app/(settings)/account.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |
| `usage/summary` | `packages/contracts/src/billing/billing-rpc.ts:140`; web `lib/query/rpc.test.ts`; mobile `app/(settings)/account.tsx` | Implemented — rpc_billing2 (Wave 9 batch 2) | Wave 7 |

### `vault` (6)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `vault/activity` | `packages/contracts/src/bots/bots-rpc.ts:304`; web `components/vault/VaultItemActivity.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `vault/import` | `packages/contracts/src/bots/bots-rpc.ts:303`; web `components/vault/VaultSettings.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `vault/list` | `packages/contracts/src/bots/bots-rpc.ts:297`; web `components/vault/VaultSettings.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `vault/put` | `packages/contracts/src/bots/bots-rpc.ts:300`; web `components/vault/VaultSettings.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `vault/remove` | `packages/contracts/src/bots/bots-rpc.ts:307`; web `components/vault/VaultSettings.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |
| `vault/reveal` | `packages/contracts/src/bots/bots-rpc.ts:302`; web `components/vault/VaultSettings.tsx`; mobile `app/(settings)/vault.tsx` | Implemented — rpc_vault2 (Wave 9 batch 2) | Wave 7 |

### `voice` (10)

| Procedure | TS source | Rust state | Owner wave |
|---|---|---|---|
| `voice/catalog` | `packages/contracts/src/models/models-rpc.ts:223`; web `pages/settings/VoiceSettingsOverlay.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/connect` | `packages/contracts/src/models/models-rpc.ts:226`; web `pages/settings/VoiceSettingsOverlay.tsx`; mobile `app/(settings)/voice.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/credentials` | `packages/contracts/src/models/models-rpc.ts:225`; web `pages/settings/VoiceSettingsOverlay.test.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/disconnect` | `packages/contracts/src/models/models-rpc.ts:265`; web `pages/settings/VoiceSettingsOverlay.tsx`; mobile `app/(settings)/voice.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/models` | `packages/contracts/src/models/models-rpc.ts:293`; web `pages/settings/VoiceSettingsOverlay.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/prepare` | `packages/contracts/src/models/models-rpc.ts:296`; web `lib/calls/tts.ts`; mobile `lib/voice/voice.ts` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/setSpeechModel` | `packages/contracts/src/models/models-rpc.ts:276`; web `pages/settings/VoiceSettingsOverlay.tsx`; mobile `app/(settings)/voice.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/setVoice` | `packages/contracts/src/models/models-rpc.ts:268`; web `pages/settings/VoiceSettingsOverlay.tsx`; mobile `app/(settings)/voice.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/status` | `packages/contracts/src/models/models-rpc.ts:224`; web `pages/settings/VoiceSettingsOverlay.tsx`; mobile `lib/calls/incoming-calls.ts` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
| `voice/voices` | `packages/contracts/src/models/models-rpc.ts:284`; web `pages/settings/VoiceSettingsOverlay.tsx` | Implemented — rpc_voice2 (Wave 9 batch 2) | Wave 7 (handler; adapters landed Wave 6) |
