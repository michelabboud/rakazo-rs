# MOD-8 · Keeping a subscription sign-in usable

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-2, MOD-4, MTG-1 (`leases::with_lease`) |
| Before the run (coordinator) | Create the empty library crate `crates/model-access` (`rakazo-model-access`) with edges to `rakazo-contracts`, `rakazo-core`, `rakazo-auth`, `rakazo-db`, `rakazo-adapters` and the workspace crates they use; add it to `bins/api` and `bins/worker`; commit the lock change. Reason: `crates/db` does not know `crates/adapters`, and the API needs the same functions as the worker |
| Grade | **C** rotating tokens: a mistake loses the member's sign-in. Tests by Ari or Opus before the run |
| Size | 0 procedures · about 780 new lines |
| Files you may create or edit | new `crates/adapters/src/models/token_refresh.rs`; new `crates/model-access/src/{tokens,linked_key}.rs`; new `crates/model-access/tests/pg_model_tokens.rs`, `crates/adapters/tests/model_token_refresh.rs` |
| Shared lines | `crates/adapters/src/models/mod.rs`: `pub mod token_refresh;` · `crates/model-access/src/lib.rs`: `pub mod tokens;` `pub mod linked_key;` |

## Scope

`usable_auth`: from a connection's secret to the key or token a call is made with, refreshed when it is about to end; retiring a sign-in the provider has ended; the background refresh; and `linked_model_key`, the key of a person's model connection for another service of the same provider. Callers: MOD-5 (background), MOD-10 and MOD-12 (runs), MOD-13, BIL-5 (limits), MTG-12 and MTG-13 (voice).

## Today in Rust

Nothing. The sign-in kinds of MOD-4 exist.

## Tables

`secrets` (`ciphertext`), `user_model_credentials` (`id`, `secretId`), `leases` through MTG-1 (its `expiresAt` has a time zone). `expires` inside a sign-in is a number of milliseconds from the provider, compared with the process clock (T3); it is no database time. `secrets` rows of a model connection are visible to `app.user_id` = their owner: set the tenant context of the person, also in the worker.

## Behaviour

`V` = `packages/adapters/src/runtime/pi/models/model-auth-resolution.ts`, `F` = `packages/adapters/src/models/model-credential-refresh.ts`, `D` = `packages/db/src/encryption/credential-secrets.ts`.

| Id | Rule | TS |
|---|---|---|
| T1 | API key: the key. Compatible server: its key or empty. CLI: empty. | `V:295-302` |
| T2 | A sign-in waiting for renewal → error "retired" with `This code expired. Start again.` (`MODEL_SIGN_IN_EXPIRED_ERROR`). No refresh known for the provider → `No OAuth handler for {provider}. Sign in again from onboarding.` | `V:303-309` |
| T3 | Refresh only when `expires` − now < 5 minutes. One clock reading for the whole operation. | `V:14, 310-313`, `F:155-166, 190-195` |
| T4 | Refresh under the lease of this secret. After taking it read the row **again** and decide again from the stored copy: if another process refreshed it, use that and make no request. Row gone → `Connect that model provider again.` | `F:196-218` |
| T5 | The new token is stored before it is used, with the kept settings. If storing fails the operation fails. | `V:346-353`, `F:219-222` |
| T6 | New token for another account than the stored one (account id of both known and different): do not store; retire; text `The ChatGPT account changed during sign-in refresh. Connect the provider again.` | `V:332-345, 126-166` |
| T7 | The failure is final only if the error or one of its causes (at most 10) has one of the words `invalid_grant`, `refresh_token_expired`, `refresh_token_reused`, `refresh_token_invalidated` as a whole word **and** the status of the token endpoint was 400, 401 or 403 **and** no layer had a 5xx. Then retire and answer T2's text. Everything else: the failure as it is, the sign-in stays. | `V:16-109, 316-331` |
| T8 | In Rust the status and the body are separate values: decide T7 from them, do not build and search a text. Look for the word in the body only (first 64 KiB). | – |
| T9 | Retire: replace the stored text by `{kind:"oauth", reconnectRequired:true}` + kept settings, only if the stored copy still has exactly the access, refresh and `expires` that failed. A settings save in between: repeat with the new settings, at most 3 times. A newer token in between: nothing is retired and the failure is returned as it was. Connection, name, model choices stay. | `F:67-153`, `V:225-249`, `D:37-124` |
| T10 | Retiring itself fails: log, return the original failure. | `V:181-194`, `F:237-253` |
| T11 | Background refresh (`kick`): one at a time for each secret in this process, 30 s at most, errors ignored, does nothing for other kinds. | `F:395-457` |
| T12 | A run that refreshed while it was running stores through the same function; a stored token that ends later, or is the same, is kept. | `F:256-303, 368-393` |

**A linked connection** (`E` = `packages/adapters/src/voice/voice-model-connection.ts`)

| Id | Rule | TS |
|---|---|---|
| L1 | `linked_model_key(deps, user, provider, connection_id: Option<&str>, signal)`. First the allow list (MOD-1): refused → `NotAllowed` with `This model provider is not allowed on this server.`; nothing is read or opened. | `E:77-80` |
| L2 | With an id: this person's connection with this id **and** this provider. Without: their preferred connection of the provider (MOD-4 H1 without a model). None, its secret row is gone, the sign-in is retired, or the key is empty → `Missing`. | `E:86-95, 107, 117` |
| L3 | Then T1 to T9. | `E:96-106` |
| L4 | An API key saved with zero data retention → `RetentionProtected`. Checked after the key was opened. | `E:108-114` |
| L5 | Which providers may be linked, the marker text in the voice secret, and the texts for the person belong to the voice area. | `E:24-55, 81-85, 118` |
| L6 | Which error: MOD-3 `SecretError::Unavailable`, on reading the stored key or on saving a renewed one → `KeyStoreUnavailable`. A database error → `Database`. Everything else that is not L1, L2 or L4 → `Temporary`: a damaged or unreadable secret, `SecretError::NotFound`, 5xx, no answer, a failed lease, a row that goes away during the refresh (T4). T6 and T7: `Missing` when this call retired the sign-in, `Temporary` when nothing was retired. `usable_auth` keeps the first two apart as well (`AuthError::KeyStoreUnavailable`, `AuthError::Database`). The text inside `Temporary` is for the log, never for the person. | `apps/api/src/calls/voice.ts:476-497` |

**Requests** (redirects off, body ≤ 64 KiB, 15 s in all)

| Id | Provider | Request |
|---|---|---|
| A1 | `openai-codex` | form `grant_type=refresh_token, refresh_token, client_id` (id of MOD-7 P4) to `https://auth.openai.com/oauth/token`; needs access, refresh, `expires_in`; `expires` = now + `expires_in`; `accountId` from the token |
| A2 | `anthropic` | JSON `{grant_type, client_id, refresh_token}` to `https://platform.claude.com/v1/oauth/token`; − 5 min |
| A3 | `github-copilot` | `GET https://api.github.com/copilot_internal/v2/token`, `Authorization: Bearer {refresh}`, the four Copilot headers `User-Agent: GitHubCopilotChat/0.35.0`, `Editor-Version: vscode/1.107.0`, `Editor-Plugin-Version: copilot-chat/0.35.0`, `Copilot-Integration-Id: vscode-chat`; `token`, `expires_at` (seconds) − 5 min; `refresh` stays; then `GET {base}/models` (plus `X-GitHub-Api-Version: 2026-06-01`) for `availableModelIds` (selectable and not disabled; on the individual host without any selectable one: those `enabled`) and `availableClassifierModelIds` (type `decisions`, not disabled); models with `tool_calls: false` are out. With `enterpriseUrl` in the sign-in: `api.{it}` |
| A4 | `xai` | form `grant_type=refresh_token, client_id, refresh_token` to the token address; a missing `refresh_token` keeps the old; life 3,600 s if absent; − 5 min |
| A5 | Copilot's API address | `proxy-ep=` in the token with `proxy.` replaced by `api.`; else `https://copilot-api.{enterprise}`; else `https://api.individual.githubcopilot.com`. The host must end in `.githubcopilot.com` or be the enterprise one |

## Access

No procedure. Every read has the owner's `userId` in the statement. The result type holds a token: no `Debug`, no `Serialize`.

## Transactions and order

TS holds a database transaction during the request. Here:
1. `with_lease("model-credential:{secretId}", 45 s)`: read row → decide → request → seal → `UPDATE secrets SET ciphertext = new WHERE id AND "userId" AND ciphertext = old`.
2. No row changed: read again. Stored sign-in with later `expires`: use it. Same sign-in, other settings: merge the new token into the new settings and repeat (at most 5). Row gone: the new token is dropped, T4's text.
3. A lost lease does not stop step 1 after the request was sent: the provider may have spent the old token, so the new one must be stored. The conditional update keeps it safe.
4. Retire after the lease is released.
The operation runs in its own task. A caller that gives up does not cancel it after the request started.

## Build steps

1. `token_refresh.rs`: `trait RefreshProvider { async fn refresh(&self, &OAuthCredential) -> Result<OAuthCredential, RefreshFailure> }`, `struct RefreshFailure { status: Option<u16>, body_word: Option<TerminalWord>, unavailable: bool }`, `terminal(&RefreshFailure)`. 2. `tokens.rs`: `usable_auth(deps, user, Connection, provider, now) -> Result<UsableAuth, AuthError>`, `retire`, `kick`, `store_refreshed`. 3. `linked_key.rs`:

```rust
pub struct LinkedKey(String);               // `expose(&self) -> &str`; no Debug, no Serialize
pub enum LinkedKeyError { NotAllowed(String), Missing, RetentionProtected, KeyStoreUnavailable, Database(DbError), Temporary(String) }
pub async fn linked_model_key(
    deps: &ModelAccess, user_id: &str, provider: &str, connection_id: Option<&str>, signal: &AbortSignal,
) -> Result<LinkedKey, LinkedKeyError>;
```

`ModelAccess` holds pool, `SecretStore`, catalog, allow list, `ModelHttp` and the refresh providers; MOD-10 and MOD-13 add to it.

## Acceptance tests

`crates/adapters/tests/model_token_refresh.rs`: A1 to A5 with recorded answers; T7 as a table: 400 with each word, 400 without, 500 with the word, `not_invalid_grant`, 429, broken JSON, no connection.

`crates/model-access/tests/pg_model_tokens.rs` (a counting fake provider):
1. 5 min 1 s left: no request; 4 min 59 s: one, new text stored, settings kept.
2. Twenty callers at once on two pools: one request, all get the new token.
3. A settings save during the request: both the token and the settings are stored.
4. The caller is dropped during the request: the new token is stored.
5. `invalid_grant` 400: marker stored, connection and roles untouched, next call T2's text without a request. The old tokens are nowhere in the row.
6. Final failure, but the member signed in again meanwhile: nothing retired.
7. Another account in the answer: not stored, T6's text.
8. 503: the sign-in stays and the next call works.
9. Connection removed during the request: no row is created.
10. No log has a token; `AuthError` texts have no provider text.
11. `linked_model_key`: own key; sign-in near its end → one refresh, the new token; another person's id, an id of another provider, removed secret, retired sign-in → `Missing`; zero data retention → `RetentionProtected`; provider outside the list → `NotAllowed` and the store was not read; key store does not answer (fake remote store) → `KeyStoreUnavailable`, on reading and on saving a renewed token; damaged sealed text → `Temporary`; provider 503 during the refresh → `Temporary`; pool closed → `Database`.

## Traps

- Codex and Anthropic replace the refresh token on every use. Two requests with the same one can end the sign-in.
- Copilot's `refresh` is the long-lived GitHub token.
- Codex stores `expires` without the 5 minutes; with T3 it still refreshes in time.

## Open points

- A TS process uses the advisory lock `model-credential` instead of this lease. While both servers run work for the same members at the same time, the same sign-in could be refreshed twice. Switch the worker in one step, or have the coordinator decide that step 1 also takes the TS lock for a moment before the request (not enough to exclude the race).
