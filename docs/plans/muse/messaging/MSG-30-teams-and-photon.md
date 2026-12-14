# MSG-30 · Microsoft Teams and iMessage through Photon

**Do not start before the owner's decision below.** Two platforms that TypeScript runs with vendor libraries. Until then they stay listed and say plainly that they cannot be used.

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | the decision; MSG-1, MSG-4, MSG-5 (send frame), MSG-8 (receive frame) |
| Grade | **C** (verifying signed requests of two more services). Tests are written before the run by Ari or Opus |
| Size | 2 routes; about 900 new lines without tests for Teams and the Photon webhook; the Photon stream is not estimated |
| Files you may create or edit | create `crates/adapters/src/messaging_receive/{teams.rs,photon.rs}`, `crates/adapters/src/messaging_send/{teams.rs,photon.rs}`, `bins/api/tests/teams_photon.rs`; edit `bins/api/src/messaging_webhooks.rs` (two match arms) |
| Shared lines | `crates/adapters/src/messaging_receive/mod.rs`, `crates/adapters/src/messaging_send/mod.rs`: `mod teams; mod photon;` |

**V** = `packages/adapters/src/providers/messaging/`.

## Scope

`/api/v1/messaging/webhook/teams`, `/api/v1/messaging/webhook/photon` and `/api/v1/messaging/webhook/photon-<name>`; sending to both.

Not in it: their settings and places in the list (MSG-1 R1, R2, done there); channels and group chats, which are off on both platforms; formatting (MSG-25).

## Decision needed

1. **Teams** has a public HTTP protocol (Bot Framework): signed requests with RS256 tokens, sending over HTTPS with an application token. `ring` can verify RS256 and `bins/api/src/auth_routes.rs:4631` already does. No new dependency. Recommended: build it, after the protocol facts marked **(open)** below are taken from Microsoft's documentation.
2. **Photon with a webhook secret**: signed webhooks, sending through Photon's service. TypeScript uses `@photon-ai/chat-adapter-imessage` 3.2.0; its wire format is not in the repository and not installed here. Needs Photon's documentation.
3. **Photon without a webhook secret**: a gRPC stream. Needs a gRPC client. Recommended: leave this way out and require the webhook.

## Today in Rust

No code for either. After MSG-1 both appear in the list when configured; a send ends as MSG-4's failure without a retry and the webhook answers 404 as for an unknown provider. Keep that until this package is done.

## Tables

None of its own.

## What the database does itself
- `messaging_installations`, `messaging_identities` and `external_conversations`: foreign keys and unique keys as noted in MSG-2 and MSG-3. `updatedAt` has no default here: every insert and update sets it from the database clock.

## Behaviour

| Id | Rule | TS file:line |
|---|---|---|
| V1 | Teams: settings `TEAMS_APP_ID`, `TEAMS_APP_PASSWORD`, `TEAMS_APP_TENANT_ID`, all required; one tenant; direct messages only; "read" is shown as typing. | V`teams/teams-messaging.ts:9-32` |
| V2 | Teams requests are accepted only with a valid token for this application and this tenant; the address for answers is taken from the verified request and must be one the token names. Keys are fetched over HTTPS and kept for a limited time. **(open: issuer, key address, claims)** | library, not in the repository |
| V3 | Teams incoming text counts against the 8,000 characters of MSG-8 W12 for formatting; beyond it the text is taken as it came. | V`teams/teams-messaging.ts:25-30`; `packages/adapters/src/messaging/chat-sdk-surface.ts:45-69` |
| V4 | Photon: `PHOTON_PROJECT_ID`, `PHOTON_PROJECT_SECRET` required, `PHOTON_WEBHOOK_SECRET` optional. Named projects: `PHOTON_PROJECT_ID_<NAME>` with `<NAME>` of capital letters and digits, secret and webhook secret with the same ending; provider `photon-<name>` in lower case, sorted by name. A project whose id is mounted already is skipped with a warning that names only the provider. | V`photon/photon-messaging.ts:13-86` |
| V5 | Photon: Markdown is sent as it is, not split; direct only; typing. | V`photon/photon-messaging.ts:92-104` |
| V6 | Photon conversation ids: `imessage:<chat guid>`, with `~<line>` when bound to one line. A chat is direct if the guid contains `;-;`. Anything without the prefix or with an empty guid is invalid. These ids are stored: keep them byte-equal. | V`photon/lazy-adapter.ts:30-31, 96-109, 283-285` |
| V7 | With a webhook secret Photon's requests are verified with it. Files in webhooks have a name and a type but no bytes; the message says so through MSG-11's rule for files that cannot be read. **(open: signature format)** | V`photon/lazy-adapter.ts:70-94, 111-117` |
| V8 | Without a webhook secret only the API process reads the stream; it is started again every 60 s if it ended; a failed message is tried again after 5, 30 and 120 s. Not built under decision 3: the status of such a project is "not connected", and the server logs once that `PHOTON_WEBHOOK_SECRET` is needed. | V`photon/lazy-adapter.ts:33-46, 147-229` |

## Access

Verification comes before any lookup or parsing, as MSG-8 W3. A failed one answers 401 `Invalid webhook` and stores nothing.

## Transactions and order

As MSG-4 for sending and MSG-8 for receiving. The application token for Teams is fetched outside any transaction and kept in memory until shortly before it ends.

## Build steps

1. Write down the open facts with their sources in the report; stop if one cannot be confirmed.
2. Teams: verification, decoding to the event type of MSG-8, sending and typing.
3. Photon: settings check, webhook, sending. No stream.

## Acceptance tests

`bins/api/tests/teams_photon.rs`, keys made by the test: 1. Teams token: valid, expired, other application, other tenant, other key, unsigned, changed answer address (V2). 2. group and channel messages are dropped (V1). 3. Photon signature: valid, changed body, missing (V7). 4. ids of V6 both ways. 5. named projects, doubled project (V4). 6. project without webhook secret: no request leaves the server, status and log as V8. 7. sending: accepted, refused for good, try again later, each mapped as MSG-4 expects.

## Traps

- Links of people to a Photon number are per project: never mix `photon` and `photon-<name>`.

## Open points

- All facts marked **(open)**. Nothing of this package may be guessed.
