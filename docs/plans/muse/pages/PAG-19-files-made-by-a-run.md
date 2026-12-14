# PAG-19 · Files made by a run: storage for the worker, attaching a file to a chat (library)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-4 (streams, versions, `rakazo_core::attachments`), TOOL-1 (`RunToolContext`) |
| Grade | **B** |
| Size | no procedure; about 450 new lines, 250 moved |
| Files you may create or edit | create `crates/db/src/artifact_files.rs`, `crates/db/src/run_artifacts.rs`, `crates/db/tests/pg_run_artifacts.rs`; edit `bins/api/src/artifact_storage.rs` (becomes a wrapper), `bins/api/src/artifacts_pg.rs` (uses the moved version code), `bins/worker/src/run_tools/registry.rs` (one field in `ToolDeps`), `bins/worker/src/main.rs` (fills it) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod artifact_files;` `pub mod run_artifacts;` |

## Scope

The encrypted file store moves from the API to `rakazo-db`, so that the worker can use it, and one function saves a file that a run made. Users: PAG-14, PAG-16, PAG-17, PAG-18, and `attach_file` of the computer tools.

Run it before any of them, or after `attach_file` if that package comes first: then use its function and do only what is missing here.

## Today in Rust

`bins/api/src/artifact_storage.rs` `LocalArtifactStorage` with `RpcError`; the worker has no file store. `bins/api/src/artifacts_pg.rs` has the version lock and the retry as PAG-4 left them.

## Contract

```rust
// artifact_files.rs
pub enum FileError { NotFound, BadLocation, KeyUnavailable, TooLarge, Io(std::io::Error), Sealed }
impl ArtifactFiles { pub fn from_env() -> Self; /* write_bytes, read_bytes, write_stream, open_stream, remove */ }
// run_artifacts.rs
pub struct RunFile<'a> { pub space_id, pub user_id, pub bot_id, pub group_id: Option<_>, pub run_id,
    pub path: &'a str, pub name: Option<&'a str>, pub description: Option<&'a str>, pub bytes: &'a [u8] }
pub async fn attach_run_file<F>(deps: &FileDeps, file: RunFile<'_>, also: F) -> Result<Attached, AttachError>;
// `also(&mut tx, &row)` runs in the same transaction; an error there undoes the row and removes the file
pub struct Attached { pub artifact_id: String, pub block: Value }
```

## Behaviour

`T` = `packages/adapters/src/storage/thread-artifacts.ts`.

| Id | Rule | TS |
|---|---|---|
| F1 | Place, format and file rights of the store stay: `<DATA_DIR>/artifacts/<spaceId>/<key>`, mode 0600, sealed for the space when a key is set. API and worker must have the same `DATA_DIR`. | — |
| F2 | The API wrapper gives the same answers to clients as before. | — |
| F3 | File name = last part of the path (`\` counts as `/`). Type from the name; none: `Unsupported attachment type for <name>`. Stored name: given name trimmed, else the file name, at most 255, then M5 of PAG-4. | T 67-77 |
| F4 | More than the upload limit: `file exceeds the <n> MiB attachment limit` (label function of the contract). | T 78-82 |
| F5 | `memberUserId` = the private member of the run: the rule at the cited lines (chat's member, a helper's chat, the message that started it). | T 92, 145-155 |
| F6 | File first, then the transaction with the version lock and versions of PAG-4 S6 to S8, hash SHA-256 in hex, description trimmed, at most the contract's length, empty → null. | T 93-133 |
| F7 | A deadlock or serialization error, a version clash, or a root that was removed meanwhile (PAG-4 S8) repeats the whole transaction, `also` included. Any other error removes the file. | T 95-97, 134-137 |
| F8 | After commit: space signal `artifacts`. Answer: id and the message block (`image` or `file`) as `messageBlockForArtifact` makes it. | T 138-143 |

## Build steps

1. Move the store with its tests; API tests of PAG-4 stay green. 2. Move version lock and retry into `run_artifacts.rs`; `artifacts_pg.rs` calls them. 3. `attach_run_file`. 4. `ToolDeps.files`, `main.rs`.

## Acceptance tests

1. A file written by the worker's store opens through `GET /api/artifacts/{id}` and the reverse (F1).
2. Same name twice, and five times at once: versions 1 to 5 of one root (F6).
3. Private chat, group, helper's run: `memberUserId`, `groupId` (F5).
4. `also` fails: no row, no file (F7). Deadlock forced once: one row, one file.
5. Unknown type, too large, Windows path, Office name (F3, F4).
6. The signal is sent once, after commit (F8).

## Traps

- Do not keep a second copy of the lock text: TypeScript takes the same lock.
- `also` can run more than once; it may only write through its transaction.
