# BIL-16 · Connecting a wallet that bots may ask to pay with

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | example area; MTG-1 (advisory lock, form `Pair`); MOD-3 (`crates/db/src/secrets`: sealed values with a record id, `record_in`, `finish`, `clean_up_unsaved`, `saved_in`); ACC-1 (security events) |
| Grade | **C** holds a credential that can ask for payments. Tests 1–20 exist before the run |
| Size | 3 procedures · about 1,000 new lines |
| Files you may create or edit | new `crates/core/src/payment_wallet.rs` (contract, no dependency); new `crates/adapters/src/payment_wallet/{mod,emulator,factory}.rs`; new `crates/db/src/payment_wallets/{mod,rows,service,refresh}.rs`; new `bins/api/src/payment_wallet_pg.rs`; new `crates/adapters/tests/payment_wallet_conformance.rs`, `bins/api/tests/pg_payment_wallet.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod payment_wallet;` · `crates/adapters/src/lib.rs`: `pub mod payment_wallet;` · `crates/db/src/lib.rs`: `pub mod payment_wallets;` · `bins/api/src/lib.rs`: `pub mod payment_wallet_pg;` · `bins/api/src/app.rs`: one merge line · `pg_procedures.rs`: `paymentWallet/status`, `paymentWallet/connect`, `paymentWallet/disconnect` |

## Scope
The provider contract, the offline provider used in tests and demos, sign-in with a code shown to the person, the stored credential with refresh, disconnect. The function every purchase uses to get a valid credential.

Not here: purchases (BIL-17), the paid HTTP request (BIL-18), the live provider `link` (see Open points). The worker needs `with_wallet_credential` too (BIL-17). `rakazo-db` and `rakazo-adapters` do not depend on each other, so the contract is in `rakazo-core`, the offline provider in `rakazo-adapters`, and the service in `rakazo-db` with the provider passed as `&dyn WalletProvider`.

## Today in Rust
`bins/api/src/rpc_billing2.rs:340-400` has a small synchronous trait and a scripted fake; state is in memory. Keep them for memory mode. `valid_https_url` (:3218) can be reused for W2. DTO: `crates/contracts/src/billing.rs:372`.

## Tables
`payment_wallets`: `id`, `userId` unique, `provider`, `status` (`connecting`, `connected`), `ciphertext` (sealed JSON, record id = the payment wallet record of this user), `verificationUrl`, `userCode`, `expiresAt`, `nextPollAt`, `pollIntervalMs` INTEGER, `refreshAt`, `connectedAt`, timestamps. Sealed content: `{"state": text, "intervalMs": number}` while connecting, `{"secret": text}` when connected. The record id text must be the one TypeScript uses (`packages/adapters/src/secrets/secret-cleanup.ts`, `paymentWalletRecordId`): both programs open the same rows.

## The provider contract
`trait WalletProvider` (object safe; methods return `Pin<Box<dyn Future<…> + Send + '_>>`, because no crate for async traits is in `Cargo.lock` for `rakazo-core`; the caller sets the time limit): `id`, `display_name`, `credentials` (some of `card`, `pay_token`, `http_payment`), `begin_connect`, `poll_connect`, `refresh`, `disconnect`, `create_purchase`, `get_purchase`, `reveal_card`, `reveal_pay_token`, `read_http_payment_challenge`, `authorize_http_payment`. Inputs, outputs and meaning: `packages/adapter-kit/src/payments.ts:7-173`. Two errors have meaning: `Disconnected` (text `The wallet connection was revoked or expired. Connect it again in Settings.`) and `Rejected(message)`, whose message may be shown. All other errors are logged by kind only. Types that hold a secret, a card number or a token implement `Debug` without the value.

## Behaviour
TS: `W` = `packages/adapters/src/payments/payment-wallets.ts`, `E` = `packages/adapters/src/payments/payment-wallet-emulator.ts`, `R` = `apps/api/src/routes/payment-wallet.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| W1 | Provider from `PAYMENT_WALLET_PROVIDER`: trimmed, lower case, `link` or `emulator`; anything else is none. None → `status` and `disconnect` answer `{status: "disconnected"}`, `connect` answers `NOT_FOUND`. | `packages/adapters/src/payments/payment-wallet-factory.ts:7-24`; `R:21-41` |
| W2 | `connect`: the provider starts a sign-in with client name `Rakazo`. The address it returns must be HTTPS, at most 2,048 characters, without user name or password, else `BAD_REQUEST` `Could not open wallet sign-in.` A `Rejected` from the provider is `BAD_REQUEST` with its message. | `W:304-315`; `R:28-37` |
| W3 | Store the sealed state, then in one transaction under the person's lock replace any row: status `connecting`, address, code, expiry, `nextPollAt` = now + at least 1 s, `pollIntervalMs`, `refreshAt` and `connectedAt` NULL. Answer `{status, verificationUrl, userCode, expiresAt}`. | `W:316-351` |
| W4 | What the replaced row held is recorded for deletion in the same transaction; after the commit a connected credential of the same provider is revoked at the provider. A failed revoke is logged and changes nothing. | `W:158-194` |
| W5 | `status`: a row of another provider counts as none. Connected → `{status, connectedAt}`. | `W:122-142` |
| W6 | Connecting: expired, no expiry, or an address that breaks W2 → remove the row, `disconnected`. The next check is not due → answer as stored, no provider call. | `W:203-214` |
| W7 | Due: sealed state unreadable → remove, `disconnected`. Else claim: update `nextPollAt` to now + 35 s where id, sealed value, status and the old `nextPollAt` are unchanged. Not claimed → read and answer the current row. | `W:215-231` |
| W8 | Ask the provider with a limit of 30 s. Error → logged; next check after the interval; answer as stored. `pending` → the same; with `slow down` the interval grows by 5 s and stays. The interval is at least 1 s. | `W:230-243, :296-301` |
| W9 | `denied` or `expired` → remove the row, `disconnected`. | `W:244-247` |
| W10 | `connected`: seal the credential, then under the lock update the row where the sealed value is still the sign-in state: connected, address, code, expiry and next check NULL, `refreshAt`, `connectedAt`. Then the security event `credential.changed` for the payment wallet (ACC-1). | `W:248-292` |
| W11 | The row changed meanwhile, or the save failed: delete the new sealed value, revoke the credential, answer with the current row (or the save error). | `W:278-289` |
| W12 | `disconnect`: delete the row under the lock, W4, answer `disconnected`; also without a row. | `W:354-362` |
| W13 | `with_wallet_credential(user, work)`: no connected row of this provider → `Disconnected`. `refreshAt − 60 s` reached → W14. Sealed value unreadable → remove the row, `Disconnected`. `work` fails with `Disconnected` → remove the row while it still holds this value. | `W:441-471` |
| W14 | Refresh under the person's lock: read the row again; gone or not connected → `Disconnected`. Another process already stored a newer credential, or it is no longer due → use that one, no provider call. Else refresh, seal, update, record the old value for deletion. The provider says `Disconnected` → remove, `Disconnected`. Any other error → unchanged row, error. | `W:380-438` |
| W15 | A row is removed only while it still holds the sealed value that was read. | `W:145-155` |
| W16 | A secret store that cannot be reached is an error, never "unreadable": the row stays. | `W:96-119` |
| E1 | Offline provider: address `https://wallet.emulator.invalid/connect/<uuid>`, code `EMUL-ATOR`, 15 minutes, interval 1 s; the first check connects. Secret `emulator_token_<uuid>`, refresh after 1 hour; a refreshed or disconnected secret is refused in this process. | `E:48-80, :180-196` |
| E2 | Purchase id `emulator_purchase_<amount>_<first 16 hex of sha256(idempotency key)>` plus `_pay_token` or `_http_payment`; status `pending_approval`, address `https://wallet.emulator.invalid/approve/<id>`. First read: above 100,000 `denied`, else `approved`; a card is `visa`, `4242`, 12/2034, address `Test User`, `1 Test Street`, `US`, no postal code. | `E:82-126` |
| E3 | Reveal only for an approved purchase of that kind already read once in this process, else `Rejected` `The purchase is not approved.` Number `4242424242424242`, code `123`; pay token `emulator_pay_token_<16 hex>`. Unknown id → `The purchase was not found.` | `E:128-143, :166-206` |

## Access
Signed-in person, own wallet only; the space does not matter. The sealed value, address state and provider errors never reach the log or an answer.

## Transactions and order
Lock: MTG-1 `Pair("payment-wallet", userId)`. W14 is the one place that calls the provider while the lock is held, as in TS: the provider changes the refresh credential on use, so a second process must wait. Give it its own connection, a 30 s limit, and start no other database work from the same pool inside it. All other provider calls run outside a transaction.

## Build steps
1. Trait, errors, emulator (E) and factory with the conformance tests. `http_payment` of the emulator returns `Rejected` until BIL-18 adds the challenge reader. 2. `rows.rs` (W3, W7, W10, W15). 3. `service.rs`. 4. `refresh.rs`. 5. Routes.

## Acceptance tests
TS cases: `packages/adapters/src/payments/payment-wallets.postgres.test.ts`, `payment-wallets.test.ts`, `payment-wallet-conformance.test.ts`, `payment-wallet-factory.test.ts`, `apps/api/src/billing/payment-wallet-router.test.ts`.
`pg_payment_wallet.rs`: 1. connect, status before due (no provider call), status when due → connected, one security event. 2. Restart between connect and status. 3. Ten `status` at once when due → one provider call. 4. `slow down` → interval 6 s, stored. 5. Provider error → still connecting, checked again later. 6. Expired → row and sealed value gone. 7. disconnect while a check waits for the provider → the late credential is revoked, not stored, answer `disconnected`. 8. connect again while a check waits → the new sign-in survives. 9. Address `http:` or with a user name → the W2 text, no row. 10. Reconnect of a connected wallet → the old credential is revoked once. 11. Eight `with_wallet_credential` at once with a due refresh → one refresh, all get the new credential. 12. Refresh answers `Disconnected` → row gone. 13. Refresh answers 503 → row unchanged. 14. A row of another provider → `disconnected`, not deleted by `status`. 15. The same person in two spaces sees one wallet. 16. Two persons do not share. 17. Signed out → `UNAUTHORIZED`. 18. No provider → W1. 19. Key store not reachable → error, row stays. 20. A row written by TypeScript opens (a fixture sealed with the same record id).
Invariants with concurrency: at most one provider check at a time; a refresh credential is used once; no sealed value stays that no row holds.

## Traps
- `nextPollAt` in the claim must be compared at millisecond precision; bind the value that was read, not a re-formatted one.
- `userCode` NULL is answered as an empty text.
- W10 compares the sealed text, not the id alone: reconnecting keeps the id.

## Open points
- The live provider `link` is built on two npm packages (`@stripe/link-sdk`, `mppx`) that are not in the repository; their wire format could not be read. It needs its own package with first-party documentation and test fixtures. Until then `PAYMENT_WALLET_PROVIDER=link` must log one clear warning at start and behave as none. This is a difference from TypeScript: wallets connected there stay stored and unused.
