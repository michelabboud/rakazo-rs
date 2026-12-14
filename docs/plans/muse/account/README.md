# Account, settings, devices, export and public web routes

25 packages: 1 × A, 7 × B, 17 × C. Most are C because they decide consent, approvals, device credentials, or what leaves the system; for those Ari or Opus writes the numbered tests before the run, and a deep review follows it. Paths of TS files are relative to `/home/michel/projects/rakazo`. The id ACC-12 is not used. All packages count on the base schema of `00-common.md`, the export of the migrated TypeScript database: foreign keys, checks and triggers are there, and no package writes code for what they do.

## Order

| Package | What it delivers | Grade | New lines | Needs first |
|---|---|---|---|---|
| [ACC-1](ACC-1-call-events-and-mount.md) | Where a successful call writes its events and signals; mount of this area; security log page | B | 800 | T6, ORG-1 |
| [ACC-4](ACC-4-api-keys.md) | API keys: limit, events, settings page | C | 250 | ACC-1 |
| [ACC-5](ACC-5-approval-settings.md) | Approval rules and automatic review: read and save; target and lock of space settings | C | 900 | ACC-1, decision 1 |
| [ACC-3](ACC-3-me-and-preferences.md) | `me`, preferences, time zone | B | 1,200 | ACC-1 |
| [ACC-6](ACC-6-space-settings-and-policy.md) | Own settings of a space, its policy | C | 1,000 | ACC-1, 5 |
| [ACC-2](ACC-2-audit-log.md) | Audit log: page, CSV, retention, forwarding | C | 800 | ORG-1, ACC-1 |
| [ACC-13](ACC-13-paired-computers.md) | Pairing a computer or phone, ending it with the sign-in | C | 1,000 | ACC-1 |
| [ACC-10](ACC-10-sections-and-bot-pictures.md) | Sidebar sections, the picture bot | A | 450 | ACC-1 |
| [ACC-11](ACC-11-search.md) | Search over chats, bots, files | B | 850 | ACC-1 |
| [ACC-7](ACC-7-ai-data-sharing.md) | Consent to send data to AI companies | C | 900 | ACC-1, 5; complete only with the models area, MEM-4, MEM-7, PAG-3 |
| [ACC-8](ACC-8-onboarding-chat.md) | First bot, first chat, focus questions, greeting run | B | 1,200 | ACC-1, 3, CON-2 |
| [ACC-9](ACC-9-checklist-survey-product-events.md) | Getting-started list and its reward, sign-up survey, product events | C | 1,100 | ACC-1, 3, BIL-2 |
| [ACC-20](ACC-20-health-and-public-web-routes.md) | Health, client error reports, CSP reports, app association, mail list for development | B | 900 | PAG-2, ACC-13 (one small file each; the package says what to do without them) |
| [ACC-21](ACC-21-email-layout-and-product-mail.md) | Mail layout and languages, unsubscribe, welcome mail | B | 900 | ACC-1 |
| [ACC-16](ACC-16-phones.md) | What a paired phone may do, its answers, tool `phone_app_usage` | C | 900 | ACC-1, 13; the tool: TOOL-1, 5 |
| [ACC-22](ACC-22-lifecycle-mail.md) | Job `email.lifecycle`, hourly referral mail | C | 700 | ACC-21, 9, BIL-2, BIL-9, ORG-1 |
| [ACC-23](ACC-23-account-tools.md) | Tools for approval suggestions, preferences, feedback | C | 800 | ACC-3, 5, TOOL-1, 2, 5, 36, 39 |
| [ACC-14](ACC-14-computer-connection.md) | Live connection of a computer, forwarding between processes | C | 1,300 | ACC-13, decision 2 |
| [ACC-24](ACC-24-own-computer-tools.md) | Tools that work on the person's own computer | C | 1,000 | ACC-14, TOOL-1, 5, 17, 39; its last step: TOOL-10 |
| [ACC-15](ACC-15-browser-through-a-computer.md) | A bot's browser through a person's computer | C | 1,200 | ACC-13, 14, decision 2 |
| [ACC-17](ACC-17-account-export.md) | Export of an account as ZIP | C | 1,200 | ACC-1, PAG-4, TOOL-40, decision 1 |
| [ACC-18](ACC-18-bot-export.md) | Export of bots | C | 600 | ACC-17 |
| [ACC-26](ACC-26-first-load-of-the-app.md) | `bootstrap`: the first answer every app start waits for | B | 350 | ACC-1, 3, ORG-8, 9, 31, MEM-18 |
| [ACC-25](ACC-25-delete-an-account.md) | Delete an account: sign-in routes, content, operator command | C | 1,200 | MTG-1, 8, ORG-1, 6, 7, 21, 22, BIL-8, 9, 11, OPS-3, MSG-21, 23, ACC-13, TOOL-40, 41 |
| [ACC-19](ACC-19-account-import.md) | Import of an account, two runs | C | 1,500 | ACC-17, ORG-4, ORG-7, PAG-4, PAG-5, TOOL-40, creating a bot on PostgreSQL, decision 3 |

ORG-1 runs first, ACC-1 directly after it. Then four lines can run side by side: settings (4, 5, 3, 6, 7), devices (13, 16, 14, 24, 15), web and mail (10, 11, 20, 21, 9, 22), export (17, 18, 19). ACC-26 runs as soon as its five parts are in main; every start of the app needs it. ACC-19 and ACC-25 wait for many other areas and stay last.

Never at the same time, because they edit the same files: ACC-13, ACC-21 and ORG-20 (`auth_store_pg.rs`); ACC-25 and ORG-20 (`auth_routes.rs`, `admin/args.rs`); ACC-25 and ORG-7 or ORG-21 (`space_deletion.rs`); ACC-16 and ACC-24 (`run_tools/owner_device.rs`); ACC-20 and PAG-2 (`window_counter.rs`); ACC-6 and CON-1 (`space_policy.rs`). Of each pair the second uses what the first made.

## Where everything is

Procedures (paths under `/rpc/`):

| Procedures | Package |
|---|---|
| `me`, `preferences/update`, `preferences/adoptTimezone` | ACC-3 |
| `apiKeys/create`, `list`, `revoke`, `settingsPage` | ACC-4 |
| `approvalRules/effective`, `list`, `set`, `remove`; `autoReview/get`, `set` | ACC-5 |
| `spaceSettings/overrides`, `setOverride`; `spacePolicy/get`, `save` | ACC-6 |
| `aiConsent/status`, `allow`, `decline`, `revoke` | ACC-7 |
| `onboarding/start`, `firstBot`, `choose`, `promptFocus`, `dismissFocus`, `appConnected` | ACC-8 |
| `onboarding/checklist`, `signupSurvey`; `analytics/screen`, `modelSignInStep` | ACC-9 |
| `botSections/create`, `list`, `update`, `remove`; `botAvatars/generation`, `createDesigner` | ACC-10 |
| `search/query` | ACC-11 |
| `bootstrap` | ACC-26 |
| `security/events` | ACC-1 |
| `audit/events` | ACC-2 |
| `devices/grant`, `phone`, `claim`, `result` | ACC-16 |
| `bots/browserEgress`, `clearBrowserEgress` | ACC-15 |
| `export/accountPage`, `accountToken` | ACC-17 |
| `export/bot` | ACC-18 |
| `links/favicon` | handed over: PAG-13 |
| `application` | no procedure: the line `application/json` in the list is a content type |

Routes:

| Route | Package |
|---|---|
| `GET /api/audit-events/export` | ACC-2 |
| Bot picture file | handed over: ORG-8 |
| `POST /api/auth/request-account-deletion`, `POST /api/auth/delete-user`, `GET /api/auth/delete-user/callback` | ACC-25 |
| `POST /api/devices/pair`, `GET /api/devices`, `GET /api/devices/connect` without upgrade, `POST /api/devices/self/session`, `DELETE /api/devices/self`, `DELETE /api/devices/:deviceId` | ACC-13 |
| `GET /api/devices/connect` as WebSocket; `POST /internal/user-devices/request`, `/disconnect` | ACC-14 |
| `GET`, `POST`, `DELETE /api/devices/browser-egress/bots/:botId`; WebSockets `/api/devices/browser-egress`, its `/join`, `/internal/user-devices/browser-egress` | ACC-15 |
| `GET /api/account/export` | ACC-17 |
| `GET`, `POST /api/bots/export` | ACC-18 |
| `POST /api/account/import` | ACC-19 |
| `/health`, `/ready`, `/internal/health`, `/api/monitoring/config`, `/api/monitoring/tunnel`, native error envelope, `/api/csp-report`, two below `/.well-known/`, `/api/dev/emails` | ACC-20 |
| `GET`, `POST /api/v1/email/unsubscribe` | ACC-21 |
| Script assets (diagrams, page and chart runtime) | handed over: PAG-7 |
| `/api/auth/first-account`, `/api/auth/capabilities` | sign-in area, no package here |

Jobs, background work and bot tools:

| Item | Package |
|---|---|
| Job `device.invocation-expire`; tool `phone_app_usage` | ACC-16 |
| Job `email.lifecycle`; hourly run of the referral mail | ACC-22 |
| Retention and forwarding of the audit log | ACC-2 |
| Sender of product events | ACC-9 |
| Welcome mail | ACC-21 |
| Operator command `account delete` | ACC-25 |
| Tools `suggest_approval_rule`, `update_preferences`, `feedback` | ACC-23 |
| Tools `user_computer_list`, `user_computer_shell`, `user_computer_observe`, `user_computer_act` | ACC-24 |

## What works today

- Complete on PostgreSQL: `GET /health`.
- In part: `/ready`, `/api/monitoring/config`, `/api/monitoring/tunnel` (ACC-20); the four `apiKeys` procedures (ACC-4).
- Everything else exists only for the in-memory mode or not at all. The contract types are in `crates/contracts` for nearly all of it.

## Handed over, and what others must know

| Item | Who |
|---|---|
| `integrationSetup`, `mcpConsent`, `mcpClients` | connections area |
| `deployment/*`, updater, local and desktop settings | operations area |
| Calls of the policy helpers of ACC-6 (P10 to P15) | connections, bots and models packages that add or change such things |
| Consent check before each model call (`ai_consent.rs`, ACC-7) | models area, MEM-4, MEM-7, PAG-3, PAG-10, PAG-16, MTG-13 |
| Security events and product events of sign-in; localized sign-in mails (texts come with ACC-21) | sign-in area |
| Audit events of organizations, spaces, vault | ORG packages, with the writer of TOOL-1 and ORG-1 |
| Product events at the place where things happen (bot created, connection made) | the package that writes that place, through `ProductEvents` of ACC-9 |
| Lifecycle mails at the start of a plan | BIL-9 calls the hook `BillingEvents::plan_started` |
| Greeting run after `bots.create` | the bots area calls `introduce_bot` of ACC-8 |
| ACC-25 needs from others: `claim_in` and the final delete with a third case (ORG-7, ORG-21; ACC-25 adds it if it is missing), `depart(AccountDeleted)` (ORG-6), `destroy_bot` (ORG-22), `disconnect_scope` (MTG-8), `cancel_for_deleted_user` (BIL-11), `remove` (MSG-21), `end_all` (MSG-23) | these packages run first |
| Helper for the output of a command (`run_tools/shell/output.rs`), with the rules C1 to C5 of ACC-24 | TOOL-17 alone writes it |
| Invitation and plugin mails | their areas, with the layout of ACC-21 |
| Route of a run's browser | TOOL-43 calls `route_for_run` of ACC-15 |
| Hourly retention of saved homes, with its mails (`apps/api/src/computers/home-retention.ts:101`) | tools area, with the layout of ACC-21 |
| Rows that hang on a session without a foreign key (page apps, push and call devices, live cards, paired devices): one place, `session_end.rs` | ACC-13 E6; PAG-9, MSG-21, MTG-15, MSG-23 and OPS-4 use it |
| `notifications/subscribe`, which carries the signals to the clients | MSG-24 |

## Decisions for the coordinator

1. Path dependency `rakazo-contracts` in `crates/db/Cargo.toml`. ACC-5, ACC-17 and ORG-16 need it. Recommended: yes, it adds no outside code.
2. WebSockets: the `ws` feature of axum and a client (`tokio-tungstenite` with rustls). Blocks ACC-14, 15, 24 and MTG-17. Recommended: one check of both, before any of them.
3. A crate that unpacks deflate. Blocks ACC-19 and compressed error envelopes in ACC-20 (without it they are refused with a clear status). With one that also packs, the export can compress. Recommended: `flate2` with its Rust backend, after the usual check.
4. Pictures: solved, PAG-5 and PAG-13 bring the picture code.
5. Bytes of the script assets: solved, PAG-7.
6. Lists of names in mails ("a, b and c") in every language: solved without a crate by the table in ACC-21.
7. Events after a successful call: ACC-1 puts them into one layer around the calls, ORG-1 leaves the place open. Handlers must not write the same event again.
8. ACC-5 owns the six procedures for rules and review, TOOL-36 the decision, TOOL-5 the cards, ACC-23 the suggestion tool. If another plan claims one of these, this line decides.
9. The index `messages_searchTokens_idx`: solved by the new base schema, it is GIN there.
10. Stored homes of computers: TOOL-40 and 41 build them. ACC-17 to 19 wait for TOOL-40.
