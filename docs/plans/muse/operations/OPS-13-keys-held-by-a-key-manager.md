# OPS-13 · Master key in AWS KMS, and settings that are stored wrapped

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-47 (`object_storage/sigv4.rs`), OPS-11 (one place that makes the key ring). Before OPS-12 is used with a key manager |
| Grade | **C**: the key of all keys. Tests 1–13 exist before the run; deep review |
| Size | 1 provider, 1 command · about 1,000 new lines |
| Files you may create or edit | new `crates/auth/src/key_provider.rs`, `crates/adapters/src/key_manager/{mod,aws_kms}.rs`, `crates/adapters/src/wrapped_env.rs`, `bins/api/src/bin/rakazo_wrap_env.rs`, `crates/adapters/tests/key_manager.rs`; edit `crates/auth/src/content_rows.rs` (ring takes a provider), `crates/db/src/space_keys.rs`, `bins/api/src/store_pg.rs` (its `load_space_keys` and `ensure_current_key` call `space_keys.rs`), `bins/api/src/auth_home_pg.rs` (near 280–302), the start of `bins/{api,worker}/src/main.rs` and of the operator programs |
| Shared lines | module lines of the crates named |

## Scope

`MASTER_KEY_PROVIDER=aws-kms`; values `wrapped:v1:…` in any setting; the program `rakazo_wrap_env`.

Not here: moving keys to the new master key: `rakazo_content rotate` (OPS-12). Other key managers: TS has only this one.

## Today in Rust

The ring unwraps inside `register_record` with keys held in memory (`crates/auth/src/content_rows.rs:156-262`), without waiting. Three copies of the code that loads and makes space keys: `crates/db/src/space_keys.rs`, `bins/api/src/store_pg.rs:1015-1080`, `bins/api/src/auth_home_pg.rs:280-302`.

## Tables

`space_keys` (`"masterKeyId"`, `"wrappedKey"`).

## Behaviour

**F** = `packages/adapters/src/secrets/key-provider-factory.ts`, **A** = `packages/adapters/src/providers/key/aws-kms/aws-kms-key-provider.ts`, **W** = `packages/adapters/src/secrets/wrapped-env.ts`.

### Provider

| Id | Rule | TS |
|---|---|---|
| P1 | `MASTER_KEY_PROVIDER` empty or `local`: as today. `aws-kms`: A. Else: `Unsupported MASTER_KEY_PROVIDER`, the program does not start. | F:24-29 |
| P2 | With a key manager new space keys are wrapped by it; keys wrapped by a local master key still open with the local ones. `ENCRYPTION_KEY` stays required. | F:31-44 |
| P3 | Trait: `active_key_id()`, `async wrap(key: &[u8; 32], scope: &str, version: i64) -> Wrapped { master_key_id, wrapped_key }`, `async unwrap(&Wrapped, scope, version) -> [u8; 32]`. The local provider is the first one; its bytes stay exactly as today. | A:101-150 |
| P4 | Opened keys stay in memory 10 minutes, at most 20,000. Two requests for the same key at once make one call to the manager. | `packages/db/src/encryption/content-keys.ts` (caches; search `ttlMs`) |

### AWS KMS

| Id | Rule | TS |
|---|---|---|
| A1 | `AWS_KMS_KEY_ARN` must match `^arn:aws[a-z-]*:kms:([a-z0-9-]+):\d{12}:key\/([A-Za-z0-9-]+)$`; else `AWS_KMS_KEY_ARN must be a KMS key ARN (arn:aws:kms:<region>:<account>:key/<id>)`. Region and key id come from it. Master key id in the database: `aws-kms:<key id>`. | A:18, 47-58 |
| A2 | Either `AWS_KMS_ACCESS_KEY_ID` and `AWS_KMS_SECRET_ACCESS_KEY`, or `AWS_KMS_PROFILE`; else `AWS KMS needs either AWS_KMS_ACCESS_KEY_ID and AWS_KMS_SECRET_ACCESS_KEY, or AWS_KMS_PROFILE`. No other `AWS_*` variable is used. | A:25-35 |
| A3 | A profile: see "Open points". Until decided: `AWS_KMS_PROFILE is not supported by this server; use AWS_KMS_ACCESS_KEY_ID and AWS_KMS_SECRET_ACCESS_KEY`, at the start. | new |
| A4 | `POST https://kms.<region>.amazonaws.com/` (`.amazonaws.com.cn` for `arn:aws-cn:`), `content-type: application/x-amz-json-1.1`, `x-amz-target: TrentService.Encrypt` or `TrentService.Decrypt`, signature version 4 with service `kms`. | AWS KMS API |
| A5 | Encrypt `{KeyId: <ARN>, Plaintext, EncryptionContext}`; `CiphertextBlob` is stored as base64url without padding. Missing: `AWS KMS returned no ciphertext`. | A:105-120 |
| A6 | Context, always: `rakazo:purpose` = `space-key/v1`, `rakazo:space` = the scope, `rakazo:version` = the version as text. | A:153-159 |
| A7 | Decrypt: another prefix than `aws-kms:` → `Master key <id> is not configured`. `KeyId` is sent only when the stored id is the active one. Failure: `Space key could not be unwrapped with master key <id>`. The answer's `KeyId` must end in `:key/<id of the stored row>`, else `AWS KMS unwrapped a space key with a key other than <id>`. Not 32 bytes: `AWS KMS returned a malformed space key`. | A:127-150 |
| A8 | Connect 3 s, one try 10 s, 3 tries with growing pauses, the whole call 40 s. Try again on a connection error, 5xx, `ThrottlingException`; not on other 4xx. | A:10-17, 78-86 |

### Wrapped settings

| Id | Rule | TS |
|---|---|---|
| W1 | Form: `wrapped:v1:<base64url of the master key id>.<wrapped key>.<base64url of 12 byte IV, ciphertext, 16 byte tag>`: AES-256-GCM, fresh 32 byte key, additional data = the name of the variable. The fresh key is wrapped with scope `env:<NAME>`, version 1. | W:4-35 |
| W2 | Before any setting is read, every program replaces all such values, side by side. Errors stop the start: `Key manager settings cannot be wrapped: <names>` (for the five settings of P1, A1, A2); `Wrapped values need MASTER_KEY_PROVIDER to unwrap them: <names>`; `<NAME> is not a valid wrapped value`; `<NAME> could not be unwrapped`. | W:37-77; F:15-21, 46-55 |
| W3 | Changing the process environment is `unsafe` in Rust 2024 and wrong once threads run. Do it in `main` before the runtime of `tokio` starts, with a runtime of one thread for the calls that is dropped first. Only `main` does this; say so in a `// SAFETY:` line. | new |
| W4 | `rakazo_wrap_env <NAME>` reads the value from stdin, one final line end removed, prints the wrapped value and one line end. Name `^[A-Z][A-Z0-9_]*$`. Texts: `Usage: rakazo_wrap_env NAME < value`, `Key manager settings cannot be wrapped: <name>`, `Set MASTER_KEY_PROVIDER to a key manager to wrap values`, `No value for <name> on stdin`. Any of them: stderr, exit 1. | `apps/api/src/cli/wrap-env.ts:7-17` |

## Access

Programs on the server only. No value, key or request body reaches a log; errors from AWS are logged by their code.

## Transactions and order

`space_keys.rs` must not call the manager inside a transaction: read rows → unwrap → register. A new key: wrap → insert → on conflict read the winner's row and unwrap it. Code that today calls `register_record` inside a transaction (`auth_home_pg.rs`) loads before it begins one.

## Build steps

1. Trait and local provider; one loader for all three places; everything green with the old bytes. 2. KMS against a local test server. 3. Wrapped settings. 4. Program.

## Acceptance tests

TS cases: `packages/adapters/src/secrets/wrapped-env.test.ts`, `key-provider-conformance.test.ts`, the test beside A.
1. Keys stored before this package open. (P3) 2. A request captured by the test server equals a fixture signed by the AWS SDK for the same time and key. (A4–A6) 3. Every refusal of A1, A2, P1. 4. Wrong key in the answer; 31 bytes; no ciphertext. (A7) 5. 503 twice, then success; 400 once, no second try; a server that sends headers and then stops: ended after 10 s. (A8) 6. Local key opens while KMS is active; new ones name `aws-kms:`. (P2) 7. 50 requests for a space at once: one call. (P4) 8. A wrapped value made by TS opens. (W1) 9. The same value under another name: refused. (W1) 10. Wrapped key manager setting; no provider. (W2) 11. `rakazo_wrap_env` there and back, with a value that ends in two line ends. (W4) 12. KMS unreachable at the start: the program ends with the variable's name, without its value. 13. No test output and no log line holds a plain key.

## Traps

- The five key manager settings themselves come from the plain environment.
- TypeScript and Rust read the same rows during the switch: not one byte of W1, A5 and A6 may differ.

## Open points

- **`AWS_KMS_PROFILE`.** The AWS SDK reads profile files, single sign-on tokens and login caches. Writing that by hand is not worth it. Recommended: A3, documented, because servers use keys. The other way is the dependency `aws-config`, which the owner would have to accept.
