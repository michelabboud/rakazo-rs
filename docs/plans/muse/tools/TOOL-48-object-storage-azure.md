# TOOL-48 · Files in Azure Blob storage

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-47 |
| Grade | C (credentials). Cases 1–6 exist before the run. |
| Size | about 950 new lines |
| Files you may create or edit | new: `crates/adapters/src/object_storage/{azure,shared_key,entra}.rs`, `crates/adapters/tests/azure_object_storage.rs`; edit `crates/adapters/src/object_storage/mod.rs` (module lines, the choice by protocol) |
| Shared lines | — |

## Scope

The second backend of the trait of TOOL-47, with the account key and the four kinds of sign-in to Entra ID.

## Today in Rust

Nothing. RSA signing for the certificate kind: look in `crates/auth/src` and `Cargo.lock` for a library already used for RS256 (`aws-lc-rs` or `ring`). If `rakazo-adapters` cannot reach one without a manifest change, stop before step 4, report it, and leave that kind with the start error `OBJECT_STORAGE_AUTH=client-certificate is not supported by this server`.

## Behaviour

`Z` = `packages/adapters/src/providers/object-storage/azure-blob/azure-blob-object-storage.ts`, `E` = `packages/adapters/src/providers/object-storage/azure-blob/azure-entra-credential.ts`.

| Id | Rule | TS |
|---|---|---|
| T48-1 | Settings: bucket = container, access key id = account name in every kind, secret = account key, or the client secret for `client-secret`. The error texts as cited. With Entra the endpoint must be https. | Z:37-80 |
| T48-2 | Address: the endpoint, else `https://<account>.blob.core.windows.net`. | Z:104-117 |
| T48-3 | Put: up to 16 MiB in one request; more as blocks, one after the other, ids `base64(<uuid>-<8 digits>)`, then the block list. A failed upload needs no clean-up. | Z:123-155 |
| T48-4 | Get, list, delete: idle limit, prefix handling as in TOOL-47; delete 16 at a time with their snapshots; a missing blob is fine. | Z:16, 157-210 |
| T48-5 | `OBJECT_STORAGE_AUTH`: empty or `account-key`; `client-secret`; `client-certificate`; `federated-identity`; `managed-identity`. Needed settings per kind and the error texts as cited. Anything else → error naming the five kinds. | E:28-29, 84-158 |
| T48-6 | Certificate: PEM text or a path; `\n` written as two characters is decoded; certificate and private key must parse and belong together. Checked at start. No error contains the value. | E:45-82 |
| T48-7 | Federated token: the file must be readable at start and is read again for each token request. | E:130-152 |
| T48-8 | Tokens: scope `https://storage.azure.com/.default`. Kept in memory until five minutes before they end; one request at a time refreshes. The token address is `https://login.microsoftonline.com/<tenant>/oauth2/v2.0/token`; the managed identity asks the platform's metadata address. | E:160-190 |
| T48-9 | Errors: the same passing statuses as TOOL-47 → `Unavailable`. A refused sign-in → `Refused` without the answer's body. | — |

## Access

No secret, token, certificate or signed header in a log or an error text.

## Build steps

1. Shared Key signature (canonical headers in order, the `x-ms-version` that the code uses is a constant). 2. Blob calls. 3. Settings. 4. Entra kinds. 5. The choice in `create_object_storage`.

## Acceptance tests

A local server plays the service and the token address (injected base addresses, test only). 1. Signature recomputed for each call type. 2. 0 bytes, 16 MiB, 40 MiB. 3. Every wrong setting and its text. 4. Each Entra kind gets and renews a token; two uploads at once ask once. 5. Certificate with a key of another certificate. 6. Outage, refused sign-in. 7. List with a continuation marker.

## Traps

- The metadata address of the platform is a private address; `safe_http` refuses it. Use a plain client for exactly this constant address and no other.

## Open points

- Entra in other clouds (a different token host) is not supported by the TypeScript settings either.
