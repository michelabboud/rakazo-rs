# OPS-12 · Changing keys, vault items and saved keys in the same program, and the export

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | OPS-11, OPS-10 (`mcp_args::run`), ORG-16 (vault values, K1 to K5 there), MOD-3 (`SecretStore`), MOD-18 only for remote references. OPS-13 may come before or after |
| Grade | **C**: keys and all saved secrets. Tests 1–15 exist before the run; deep review |
| Size | 3 commands, 3 parts of two others · about 1,150 new lines |
| Files you may create or edit | new `bins/api/src/content_admin/{credentials,vault,export}.rs`, `crates/db/src/{vault_migration,key_rotation,content_export}.rs`, `bins/api/tests/{pg_content_keys,pg_content_export}.rs`; edit `bins/api/src/content_admin/mod.rs`, `crates/db/src/space_keys.rs` (one function) |
| Shared lines | `crates/db/src/lib.rs`: three module lines |

## Scope

`rakazo_content rotate [--reencrypt]`, `reencrypt`, `export`; and in `migrate`, `decrypt`, `status` the lines about saved keys, vault items and MCP arguments.

Not here: moving secrets to another store (MOD-18 remote secret store).

## Today in Rust

`crates/db/src/space_keys.rs`: `ensure_current_key` (47) makes version 1, with the id `key_<space>_<version>`; nothing makes a second version. `crates/auth/src/secret_seal.rs`: `seal_secret` (58), `open_secret` (84). `wrap_space_key` (132), `unwrap_space_key` (156) in `crates/auth/src/content_rows.rs`.

## Tables

`space_keys`, `spaces`, `vault_credentials`, all rows that hold a `SecretStore` text (list: MOD-3 `holders.rs`), `mcp_servers`, `threads`, `messages`, `memory_documents`, `memory_revisions`.

## Behaviour

**L** = `apps/api/src/cli/content-encryption.ts`, **G** = `packages/db/src/encryption/content-migration.ts`, **V** = `packages/adapters/src/secrets/vault/vault-values.ts`, **S** = `packages/adapters/src/secrets/secret-migration.ts`, **X** = `packages/db/src/history/content-export.ts`.

### Keys

| Id | Rule | TS |
|---|---|---|
| K1 | `rotate`: every row of `space_keys` by id, 200 at a time. Already under the active master key → current. Else open it, wrap it anew with the same space id and version, open the new wrap and compare; unequal: `Re-wrapped space key did not round-trip`, stop. Write only if master key id and wrap are still as read. `space keys: <n> re-wrapped, <n> already current`. | G:415-457; L:265-270 |
| K2 | With `--reencrypt` and without `--dry-run`, then in this order: new data key version for every space → `data keys: <n> spaces rotated`; new version for every vault key (K4) → `vault keys: <n> rotated, <n> owner gone, <n> failed`; content `reencrypt`; vault `reencrypt`. | L:271-289 |
| K3 | A new version: highest version + 1, fresh 32 bytes, insert; if another process made the same version meanwhile, use that one. Older versions stay: they open what is not moved yet. | `packages/db/src/encryption/content-keys.ts:442-460` |
| K4 | Vault keys: the distinct scopes in `space_keys` that begin with `user:` or `vault:`. The person or space is gone → `vault key <scope>: owner gone`. Failure → `vault key <scope>: failed (<reason>)`, go on, exit 1 at the end. | V:343-385; L:274-284 |
| K5 | `reencrypt`: content rows and files with another key than the newest of their space (OPS-11's rewrite with this test), then vault `reencrypt`. | G:290-306; L:290-292; F as in OPS-11 |
| K6 | A running server keeps the keys it read. It must read the newest version again at the latest 10 minutes later: give `ContentKeyRing` an age per space. Values sealed with the older version meanwhile are right and are moved by the next `reencrypt`. | `content-keys.ts:340-360` |

### Saved keys (`migrate` only)

| Id | Rule | TS |
|---|---|---|
| S1 | Every holder of a secret text. Skipped as current: `v2:`, a reference to the remote store, `rkz1:`. Else open with `ENCRYPTION_KEY`, seal as `v2:` bound to its record id, open again and compare, write only if the old text is still there. `credential <label> <id>: <status>`. | S:40-82; L:164-175 |
| S2 | `credentials: <n> upgraded, <n> planned, <n> current, <n> changed concurrently, <n> failed`; a failure → exit 1 at the end. | L:176-180 |

### Vault items

| Id | Rule | TS |
|---|---|---|
| V1 | `vault_credentials` by id, 200 at a time. Key scope `vault:<space id>`, for a personal item `user:<user id>`; the place in the seal as ORG-16. References to the remote store stay in every mode. | V:21-27, 171-194 |
| V2 | `migrate`: the older form → under the newest key of its scope, which is made if none exists; this is the only command that makes a first vault key. `reencrypt`: only items under an older version; the older form is counted as `not under a vault key`. `decrypt`: back into the form of `SecretStore::put` with the item's id. | V:135-144, 196-234 |
| V3 | An item already under the right key is opened, so that a damaged one is found. | V:208-214 |
| V4 | Write: open the new value again and compare; `Rewritten vault value did not round-trip` otherwise; then `UPDATE … WHERE ciphertext and "updatedAt" are as read`, and keep `"updatedAt"`. No row → changed concurrently. Failure, but the item is gone → also concurrent. | V:235-268 |
| V5 | `vault item <id>: <status>`, on a failure with `(<step>: <kind>)`; step is `read`, `write`, `check` or `save`. The message of an error is printed only when it is our own fixed decryption text. | V:122-133; L:196-200 |
| V6 | `vault items: <n> rewritten, <n> planned, <n> current, <n> changed concurrently, <n> failed` and, if any, `, <n> not under a vault key (run migrate)`. | L:201-207 |
| V7 | In `status`: `vault_credentials: <w> of <rows> not yet under the content keys` · `vault items under an older vault key version: <n> (reencrypt moves them)` · if any, `vault items naming no key of their vault: <n> (damaged; no command moves them)`. | V:278-335; L:232-243 |

### MCP arguments, order, export

| Id | Rule | TS |
|---|---|---|
| M1 | `migrate` ends with OPS-10 R2: `mcp server arguments: <n> encrypted, <n> planned, <n> changed concurrently, <n> failed`. | L:209-224 |
| M2 | Order of `migrate`: content, files, saved keys, vault, MCP. Of `decrypt`: content, files, vault. | L:258-299 |
| X1 | `export [--space] [--thread] [--bot] [--output <file>]`: one JSON object per line. Threads by id; after each its messages by `seq`; then, not with `--thread`, memory documents by id, each followed by its revisions. 200 rows a page. Field names and their order as X:11-56. Dates ISO, UTC. | X:58-186 |
| X2 | With `--bot`: the bot's own chat whole; other chats in which it wrote with only its messages and `historyCompactionSummary: null`; only its memory. | X:75, 94-103, 140 |
| X3 | `text` of a message: `history_message_text` of `crates/auth/src/content_rows.rs`. | X:126 |
| X4 | `--output`: the file must not exist; mode 0600; `export: <n> records written to <file>`. Without it: lines on stdout, `export: <n> records` on stderr. | L:108-130 |

## Access

As OPS-11. The export holds open content: no file is ever overwritten, and nothing of it is logged.

## Transactions and order

Each row is one conditional statement. No transaction spans a call to a key manager.

## Build steps

1. `key_rotation.rs`. 2. `vault_migration.rs`. 3. Saved keys. 4. Export. 5. Commands. Split the run after step 2 if needed: 1–2 and 3–5 can be tested alone.

## Acceptance tests

TS cases: `packages/db/src/encryption/content-keys.test.ts`, `content-encryption.postgres.test.ts`, `packages/adapters/src/secrets/vault/vault-values{,.postgres}.test.ts`, `packages/adapters/src/secrets/secret-migration.test.ts`.
1. New first master key; `rotate`; then remove the old one from the settings: everything opens. (K1) 2. Dry run writes nothing. 3. `rotate --reencrypt`: no row under an old version is left; `status` says 0. (K2, K5) 4. Two `rotate --reencrypt` at once: one extra version at most per space, all readable. (K3) 5. A server with the old version in memory seals; its value opens; next `reencrypt` moves it. (K6) 6. Saved keys in the oldest form, `v2:`, remote. (S1) 7. A key is changed in the app meanwhile. (S1, V4) 8. Vault: personal and space item, three modes there and back. (V2) 9. Damaged item: named without its value. (V3, V5) 10. Space deleted meanwhile: owner gone, concurrent. (K4, V4) 11. `status` lines. (V7) 12. Export of a space, a chat, a bot in a group. (X1–X3) 13. Existing output file: refused, unchanged; full disk: exit 1. (X4) 14. `| head -1`: ends quietly. 15. The text of every error in tests 7 to 10 contains none of the secret values.

## Traps

- Content keys and vault keys live in the same table and differ only by the form of `"spaceId"`. K2's first step takes the ids from `spaces`, not from `space_keys`.
- `"updatedAt"` of a vault item is shown to people as its last change. Keep it.
- Ids `key_<space>_<version>` are Rust's, others TypeScript's. Never read the version out of the id.

## Open points

None.
