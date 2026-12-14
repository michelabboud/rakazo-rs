# TOOL-33 · Choosing where computers run, for the server and for an account

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-20, TOOL-46 (the sandbox that reads these settings), MOD-3 (saved secrets: `put`, `load`, clean-up records), MOD-18 only for a remote secret store, ORG-1 (administrator check) |
| Grade | C: stores keys and a sign-in. Cases marked † exist before the run; deep review. |
| Size | 6 procedures · about 1,250 new lines without tests |
| Files you may create or edit | new: `crates/computers/src/settings/{mod,descriptor,stored,sign_in,token}.rs`, `crates/db/src/computer_provider_settings.rs`, `bins/api/src/rpc_computer_provider_pg.rs`, `bins/api/tests/pg_computer_provider.rs` |
| Shared lines | allow list: `computerProvider/{get,update}`, `computerProvider/account/{get,update}`, `computerProvider/account/signIn/{begin,complete}`; module lines |

## Scope

The six procedures, the format of the stored settings, the sign-in and the renewal of its token. ACC-3 reads the result for `account.me`.

## Today in Rust

`rpc_computer2.rs` has a memory form with `verify_provider`, `sign_in_url`, `exchange_sign_in` that do not reach a provider. `crates/adapters/src/computer_providers.rs` has 18 descriptors with their fields.

## Tables

`deployment_settings` (`computerProvider`, `computerProviderCipher`), `secrets` (kind `computer-provider`, `spaceId` empty, `userId`), the table of secret clean-ups that MOD-3 uses.

## Behaviour

`G` = `apps/api/src/computers/computer-provider-config.ts`, `R` = `packages/adapters/src/computers/computer-provider-registry.ts`, `F` = `packages/adapters/src/computers/sandbox/configured-sandbox.ts`, `O` = `packages/adapters/src/computers/sign-in/computer-sign-in.ts`, `K` = `computer-sign-in-token.ts` beside it.

| Id | Rule | TS |
|---|---|---|
| T33-1 | Stored text: JSON `{provider, values, connections?, grant?}`, sealed. The deployment's one is bound to the record id `deployment-computer-provider`, an account's to the id of its row. Malformed or for a provider without sign-in: as if there were none. | F:31-124; G:153-170 |
| T33-2 | `get`, `update`: administrators. `account/*`: the person themselves. | G:172-192, 277-295 |
| T33-3 | The view: provider, default provider, values that are not secret, for secrets only whether one is saved, `signedIn` `active`/`expired`/`null`, the descriptors. Switched off: `default` and no descriptors. A value of a secret field is never in an answer. | G:64-90; R:28-58 |
| T33-4 | The server may choose only with `COMPUTER_SETTINGS_ENABLED` and an environment provider other than `desktop` and `fake`; else 400 `This deployment cannot use computer settings`. An account also needs a provider other than `none`; texts from `computerProviderProblems`. Going back to the default is always possible. | G:187-195, 297-300, 350-363, 495-516 |
| T33-5 | Checking: known provider; for an account one that allows it; empty secret field → the saved one, **only if** no address field changed and the field's destination is the same; T33-6; every address is public, resolved and checked; the provider's own test; all within 20 s. Any failure: the one text `verificationFailed`; the log has only the class of the error. | G:96-151 |
| T33-6 | Fields: only known keys; required; at most 4,096 characters; address: `https`, no user name, password or fragment, no internal, metadata or non-public host; a choice must be in its list. | R:71-111 |
| T33-7 | The server's new settings keep the connection that is left, under `connections`, for computers still on it. Only that one. | G:129-137 |
| T33-8 | Saving for the server: seal, then one serializable transaction: read the old cipher, write provider and cipher, note the old one for clean-up. Failed: the new cipher is cleaned up. Then clean up the old one and refresh the running sandbox. `default`: both columns empty, same clean-up. | G:196-264 |
| T33-9 | Saving for an account: one serializable transaction: new row, all other rows of this kind deleted, their clean-ups noted, the sign-ins that end read before they go. After it: clean-up, and each ended sign-in is revoked at the provider (other provider than the new one only). A new sign-in that was not saved is revoked. A secret store that does not answer stops the save. | G:366-492 |
| T33-10 | `signIn.begin`: address with code flow and S256. State: base64url JSON of provider, person, end (10 min), random 16 bytes, and an HMAC; the verifier comes from the state with the same key. No client: 400 `This provider cannot be connected by signing in`. | G:302-323; O:57-100 |
| T33-11 | `signIn.complete`: state of this person and not over, else 400 `This sign-in expired. Start it again.`; exchange; save as T33-9. Requests: form, no redirects, 64 KiB, `invalid_grant` is the same text. | G:326-348; O:102-190 |
| T33-12 | Token for use: valid for more than 2 min → as it is. Else under a lock for this row (across processes): read again; renewed meanwhile → that one; renew; save. `invalid_grant`: an empty grant is saved and the person is told `Sign in to <name> again in Settings to use this computer.` | K:13-100; O:29-39, 193-206 |

## Access

T33-2. Nobody sees another person's provider.

## Transactions and order

Checks and provider calls before the transaction; clean-up and revoke after it. The renewal holds its lock during one request of bounded length, as TypeScript does; use MTG-1's lease, not an open transaction.

## Build steps

1. `stored.rs` with files sealed by TypeScript. 2. `descriptor.rs`: compare all 18 with a dump of TypeScript's descriptors. 3. Server procedures. 4. Account procedures. 5. Sign-in. 6. Token.

## Acceptance tests

Port `apps/api/src/computers/computer-provider-config.test.ts` and `packages/adapters/src/computers/sign-in/*.test.ts`. † No answer, log line or error holds a secret value (search for test values in all output); saved secret with a changed address; member who is not an administrator; state of another person, changed, or over; two saves at once; save while a token is renewed; address that resolves to a private one.

## Traps

- A lease instead of the advisory lock: while TypeScript servers run on the same database take **both** (key of K:45), else two renewals use one refresh token.

## Open points

None.
