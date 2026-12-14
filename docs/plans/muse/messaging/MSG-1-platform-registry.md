# MSG-1 · Connected chat platforms: which exist, with which credentials

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area only |
| Grade | **C** (opens stored credentials). Cases 4, 5, 6, 9 and 10 below are written by Ari or Opus before the run |
| Size | no procedure; 1 shared component used by MSG-2 to MSG-17; about 900 new lines |
| Files you may create or edit | `crates/core/src/messaging_connections.rs`, `crates/db/src/messaging_connections.rs`, `crates/adapters/src/messaging_registry.rs`, `crates/adapters/src/messaging_settings.rs`, `crates/db/tests/messaging_connections_postgres.rs`, `crates/adapters/tests/messaging_registry.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod messaging_connections;` · `crates/db/src/lib.rs`: `pub mod messaging_connections;` · `crates/adapters/src/lib.rs`: `pub mod messaging_registry;` and `pub mod messaging_settings;` |

Paths in the table are short: **P** = `packages/adapters/src/messaging/`, **V** = `packages/adapters/src/providers/messaging/`.

## Scope
One answer, for the API and the worker alike, to "which chat platforms are connected now, what can each do, under which address, and with which credentials". It combines three sources: environment variables, encrypted connections in `integration_provider_configs`, and Slack workspace installations in `messaging_installations`.

Not in it: creating installations (MSG-2), sending (MSG-5, MSG-6), webhooks (MSG-8, MSG-9), the operator commands that write `integration_provider_configs` (README, "handed over").

## Today in Rust
- `crates/adapters/src/messaging_rest.rs`: reuse `MessagingEnvironment::{from_source,from_map}`, `messaging_platforms_from_env`, `MessagingMountOptions`, `MountedPlatform`, `PlatformConfig`, `MessagingCapabilities`, `OutboundSpec`, `PLATFORM_DESCRIPTORS`, `normalize_e164`, `normalize_whatsapp_e164`, `parse_whatsapp_allowed_markets`, `parse_whatsapp_allowed_recipients`, `decode_standard_webhook_secret`, `is_whatsapp_recipient_eligible`, `telegram_link_address`, `is_messaging_surface_enabled`. They are correct and connected to nothing.
- `bins/worker/src/messaging_delivery.rs` `EnvProviderCredentials` reads a few variables by hand. MSG-5 replaces it with this registry; do not edit it here.
- `rakazo-adapters` depends on neither `rakazo-db` nor `rakazo-auth`; both `rakazo-db` and `rakazo-adapters` depend on `rakazo-core`. Hence the trait in step 1.
- `crates/auth/src/secret_seal.rs` `open_secret(encryption_key, ref, record_id)` opens the inline sealed form.

## Tables
`integration_provider_configs`: `id` text primary key, `ciphertext` text. Row ids are `messaging-linq` and `messaging-linq-whatsapp`. The secret record id is `integration-provider:messaging-<provider>`.
`messaging_installations`: `id`, `provider`, `workspaceId`, `workspaceName`, `spaceId`, `userId`, `botId`, `ciphertext`, `ownerAddress` nullable; unique (`provider`, `workspaceId`). The secret record id is the installation `id`.
`bots`: `id`, `spaceId`, `userId`, `archivedAt`. `space_members`: `spaceId`, `userId`.

## What the database does itself
- `messaging_installations` points at bot, space and person with cascade; the test needs all three. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| R1 | Platforms in mount order: sendblue, slack, teams, whatsapp, telegram, lark, linq, linq-whatsapp, photon. One mounts when every required variable is set; values are trimmed, blank is unset. | P`messaging-platforms.ts:24-34,76-78,90-109` |
| R2 | Named extras `telegram-<name>` and `photon-<name>` mount whether or not the default one did; one that reuses a token or project already mounted is skipped with a warning naming only the provider. | V`telegram/telegram-messaging.ts:46-65`, V`photon/photon-messaging.ts:33-50` |
| R3 | `TELEGRAM_GROUPS` blank, on, true, 1 → groups; off, false, 0 → none; anything else stops the start with `TELEGRAM_GROUPS must be on or off`. `LARK_DOMAIN` likewise: `LARK_DOMAIN must be feishu or lark`. | V`telegram/telegram-messaging.ts:106-111`, V`lark/lark-messaging.ts:8-13` |
| R4 | Two providers can be configured in the database: `linq` and `linq-whatsapp`. No row → absent. Row with `enabled:false` → paused. Otherwise enabled. | P`deployment-messaging-codecs.ts:6-9`, P`deployment-messaging-settings.ts:115-183` |
| R5 | `linq` JSON: `provider` literal, `enabled` default true, `apiKey` and `signingSecret` trimmed 1..16384, `phoneNumber` normalised to E.164, `baseUrl` optional https URL. | V`linq/linq-messaging.ts:34-58` |
| R6 | `linq-whatsapp` JSON: the same plus `previousSigningSecret` optional; both signing secrets must decode as Standard Webhooks secrets; `allowedMarkets` string or list; `allowedRecipients` optional string or list; `baseUrl` optional https URL. | V`linq-whatsapp/linq-whatsapp-messaging.ts:35-101` |
| R7 | A row that opens but does not parse, or names another provider, counts as absent and logs a warning with provider and error kind only. | P`deployment-messaging-settings.ts:158-171` |
| R8 | When all are loaded together, a row that cannot be opened counts as absent and logs a warning; when one provider is loaded for a send or webhook, the error is returned. | P`deployment-messaging-settings.ts:185-200,151-156` |
| R9 | The decoded config is cached per provider and reused only while the row's ciphertext is unchanged; the row itself is read every time, so a pause or a new key reaches both processes without a restart. | P`deployment-messaging-settings.ts:119-145,172` |
| R10 | An enabled or paused database connection replaces the environment mount of the same provider. A paused one is not listed, has no address, and is reported as `paused` to callers that ask for it by name. Absent → the environment mount, if any. | P`deployment-messaging-surface.ts:64-97,99-114,248-307` |
| R11 | Slack workspace mode is on when `SLACK_CLIENT_ID`, `SLACK_CLIENT_SECRET`, `SLACK_SIGNING_SECRET` and `API_URL` are all set. If the id or the secret is set and any of the four is missing, the process does not start: `Slack workspace installs require client ID, client secret, signing secret and API_URL`. | P`messaging-composition.ts:20-47` |
| R12 | In workspace mode the list is the other platforms followed by `slack` with Slack's capabilities, even without a bot token; `slack` has no address there. | P`installed-messaging-surface.ts:43-57,71-78` |
| R13 | An installation is active only while its bot still belongs to the installation's space and user and is not archived, and that user is still a member of the space. An inactive one resolves to nothing. | P`messaging-installations.ts:399-423` |
| R14 | A stored Slack thread id is `slack~<installationId>:<rest>`; the platform's own is `slack:<rest>`. In workspace mode an id starting `slack:` is refused: `Workspace-scoped messaging thread required`; `slack~` without an id: `Invalid messaging thread`. | P`installed-messaging-surface.ts:213-230,306-310` |
| R15 | Resolving an installation for a caller with a space id requires the same space; otherwise the answer is the permanent failure `Messaging workspace unavailable`. | P`installed-messaging-surface.ts:233-243` |
| R16 | Provider of a thread id: the text before the first `:`, then before the first `~`. | P`chat-sdk-surface.ts:819-822` |
| R17 | A named mount's thread ids carry its provider (`telegram-work:42`), its platform's own do not (`telegram:42`); ids without the expected prefix pass unchanged. | P`chat-sdk-surface.ts:824-840` |
| R18 | Addresses: sendblue, linq and linq-whatsapp their line number; telegram `@username` from `getMe`; others none. A provider without an address is left out of the map. | P`chat-sdk-surface.ts:26-33,313-323` |
| R19 | Telegram's username is valid when it matches `^[a-zA-Z][a-zA-Z0-9_]{4,31}$`; looked up at most every 300 s after a success, every 30 s after a failure; one lookup at a time, 10 s limit. A failure keeps no old address and answers `Messaging link address unavailable`, never the request address. | V`telegram/telegram-messaging.ts:142-150,202-219,229-255` |
| R20 | `canSendDirect(provider, address, lastInboundAt)`: true except linq-whatsapp, which needs an eligible market and, when configured, an allowed recipient. Paused → true (the send itself is held). | P`deployment-messaging-surface.ts:223-231`, V`linq-whatsapp/linq-whatsapp-messaging.ts:228-234` |
| R21 | With open sign-up on, the surface is enabled only when a deployment model is configured; with it off, whenever a platform is mounted. | P`messaging-platforms.ts:122-128` |

## Access
No caller-facing call. Reads run under `DbContext::system` with the reason in the TS call (`resolve verified messaging installation`). The result type must not implement `Debug` or `Serialize` for any credential field (write a redacting `Debug`).

## Transactions and order
Reads only, no lock. Network: only Telegram's `getMe`, outside any transaction.

## Build steps
1. `crates/core/src/messaging_connections.rs`: trait `MessagingConnections` (boxed futures, as `MessagingTransport` in the worker does) with `provider_config(provider)`, `installation_by_id`, `installation_by_workspace`. It returns opened text plus a digest of the ciphertext for the R9 cache. `crates/db/src/messaging_connections.rs`: `PgMessagingConnections { pool, encryption_key }` implements it; each installation lookup is one SQL statement with the R13 conditions as joins, and opening uses the record ids above.
2. `messaging_settings.rs`: the two JSON shapes with R5/R6 validation, and `load(provider) -> Absent | Paused(MountedPlatform) | Enabled(MountedPlatform)` with the R9 cache.
3. `messaging_registry.rs`: `MessagingRegistry::{new, platforms, platform(provider) -> Mounted|Paused|Unknown, resolve_thread(thread_id, space_id) -> (MountedPlatform, native_thread_id), addresses, can_send_direct, slack_workspaces()}`. `MountedPlatform` for a Slack installation is built with `PlatformConfig::Slack` from its opened token.
4. Export constants for R11's callback path.

Done when the API and the worker can both construct it from a `PgMessagingConnections` and the environment map.

## Acceptance tests
`crates/adapters/tests/messaging_registry.rs` (no database):
1. Each platform with exactly its required variables mounts; with one blank it does not. (R1)
2. Two named Telegram bots, one with the default's token: one extra provider. (R2)
3. Wrong `TELEGRAM_GROUPS` and `LARK_DOMAIN` give the exact messages. (R3)
4. The debug output of every mounted platform holds none of the values given. (Access)
5. Workspace mode: all 4 settings → on; each incomplete combination with id or secret → the exact error; only the signing secret → off. (R11)
6. Thread ids: `slack:C1` refused in workspace mode, `slack~i1:C1` → `slack:C1`, `slack~:C1` refused, `telegram-work:42` ↔ `telegram:42`. (R14, R16, R17)
7. Telegram username: second call within 300 s makes no request; after a failure no address for 30 s; invalid username → none. Use an injected clock and a loopback server. (R19)

`crates/db/tests/messaging_connections_postgres.rs`:
8. Database `linq` row enabled next to `LINQ_*` variables: address is the row's. Set `enabled:false`: not listed, by name `Paused`. Delete it: the variable's line again. All without rebuilding the registry. (R4, R9, R10)
9. Rotated ciphertext is used on the next call; an unreadable row: list omits it, by name an error. (R7, R8, R9)
10. Installation resolves; then in turn bot archived, bot moved to another user, member removed, other space id given: no result or R15's failure each time. (R13, R15)

## Traps
- `MessagingEnvironment` expects option names, not variable names; use `from_source`/`from_map`, which know the mapping.
- A cache keyed by provider only, without comparing the ciphertext, keeps an old key alive after a rotation.
- A reference to a remote secret store (TS `SecretStore.isRemote`) cannot be opened by `open_secret`. Return an error that names no value; do not treat the reference as plaintext.

## Open points
- Remote secret stores are not supported in Rust yet. Decision: sealed inline values only; a remote reference makes the connection unavailable with a warning. The area that owns the secret store must later replace the one function that opens values.
- Teams and Photon appear in the list when configured, because TS lists them, but have no working transport until MSG-30.
