# TOOL-47 · Files in S3-compatible object storage

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-4 (artifact rules and rows; it edits `artifact_storage.rs`) |
| Grade | C (credentials, encrypted files of every space). Cases 1–10 exist before the run; deep review. |
| Size | no procedure · about 1,300 new lines |
| Files you may create or edit | new: `crates/adapters/src/object_storage/{mod,config,sigv4,s3,parts}.rs`, `crates/adapters/tests/s3_object_storage.rs`, `crates/auth/src/artifact_stream.rs`, `bins/api/src/artifact_object_store.rs`; edit `bins/api/src/artifact_storage.rs` (the choice between local and object) |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod object_storage;` · `crates/auth/src/lib.rs`: `pub mod artifact_stream;` · `bins/api/src/lib.rs`: `mod artifact_object_store;` |

## Scope

A client with four actions (put a stream, get a stream, list, delete), the S3 protocol, the settings, and chat files (`artifacts`) stored there. Homes in object storage are TOOL-41, Azure is TOOL-48. Moving existing files between stores is the operator program of the cited migration file and stays with TypeScript's tool (README).

## Today in Rust

- `bins/api/src/artifact_storage.rs` `LocalArtifactStorage` (36): `write_bytes`, `read_bytes`, `remove_bytes`. With `OBJECT_STORAGE_BUCKET` set, files that TypeScript stored (`storageKey` starts with `object:`) cannot be read by Rust.
- `crates/auth/src/content_crypto.rs`: `seal_artifact`, `open_artifact` work on whole slices with 64 KiB segments.
- `rakazo-adapters` has `hmac`, `sha2`, `reqwest`, `futures-util`. Signature version 4 is built from these. No AWS crate.

## Contract

```rust
pub trait ObjectStorage: Send + Sync {
    fn put(&self, key: &str, body: ByteStream) -> BoxFuture<'_, Result<(), StorageError>>;
    fn get(&self, key: &str) -> BoxFuture<'_, Result<ByteStream, StorageError>>;
    fn list(&self, prefix: &str) -> BoxStream<'_, Result<StoredObject, StorageError>>; // key, last_modified
    fn delete(&self, keys: &[String]) -> BoxFuture<'_, Result<(), StorageError>>;
}
pub enum StorageError { Unavailable, NotFound, Refused(String), Source(String) }
pub fn create_object_storage(env: &EnvMap) -> Result<Option<Arc<dyn ObjectStorage>>, ConfigError>;
```

## Behaviour

`C` = `packages/adapters/src/storage/object-storage-common.ts`, `S` = `packages/adapters/src/providers/object-storage/s3/s3-object-storage.ts`, `F` = `packages/adapters/src/storage/artifact-store-factory.ts`.

| Id | Rule | TS |
|---|---|---|
| T47-1 | Settings, all trimmed: `OBJECT_STORAGE_BUCKET` empty → no object storage. `_ENDPOINT` must start with `http://` or `https://`. `_PREFIX` without outer slashes, then one `/`. `_ACCESS_KEY_ID` and `_SECRET_ACCESS_KEY` both needed. `_REGION` default `us-east-1`. `_PATH_STYLE` only `true` or `false`. `_PROTOCOL` `s3` (default) or `azure-blob`. Each error text as in TypeScript; a wrong setting stops the program at start. | C:37-72; S:126-139; `packages/adapters/src/storage/create-object-storage.ts:1-31` |
| T47-2 | An Entra setting (`OBJECT_STORAGE_AUTH` other than `account-key`) together with S3 is an error at start. | `packages/adapters/src/providers/object-storage/azure-blob/azure-entra-credential.ts:37-43` |
| T47-3 | Put: the stream is cut into parts of 16 MiB. One part or none → a single PUT. Else a multipart upload with at most three parts at a time, completed in part order. A failure: no new part, wait for those on the way, abort the upload, return the first error. | C:3-9, 74-144; S:186-250 |
| T47-4 | Get: the body as a stream. Silence of 60 s from the store while the reader waits → `Unavailable`. A slow reader is not silence. | S:15-64, 252-263 |
| T47-5 | List: all pages; keys without the configured prefix are skipped; the prefix is cut off. | S:265-287 |
| T47-6 | Delete in batches; the batch size as the constant at the top of the file. An error list: `Unavailable` only when every entry is one of the passing names. | S:1-14, 289-313 |
| T47-7 | Passing errors: statuses 408, 429, 500, 502, 503, 504; the four names; connection errors. They are tried again up to three times with a growing pause, then become `Unavailable` with the text `File storage is not responding. Try again in a moment.` (code `SERVICE_UNAVAILABLE`). Never repeat a part whose body came from a stream that is used up: keep the 16 MiB in memory until it is acknowledged. | C:19-30; S:85-118 |
| T47-8 | No checksum header that the protocol does not require. Payload hash: the real SHA-256 of each part. | S:163-167 |
| T47-9 | Chat files: id `object:<uuid>`, object key `artifacts/<space id>/<uuid>`, always sealed with the space's current key and the id as bound data. Reading checks that the key belongs to the space. Object storage without content keys is an error at start. | F:30-97, 157-168 |
| T47-10 | Which store: `object:` ids from object storage, meeting transcripts from their row, everything else from the local disk. New files go to object storage when it is configured. An `object:` id without object storage → error, shown as an internal error, not as "not found". | F:99-155 |
| T47-11 | `artifact_stream.rs`: sealing and opening as streams, byte for byte the format of `content_crypto.rs`. The last segment must verify before the reader gets the end of the stream. | `packages/adapters/src/storage/artifacts.ts:78-170` |
| T47-12 | A bounded read stops as soon as the plain size passes the limit. | `packages/adapters/src/storage/artifacts.ts:187-238` |

## Access

The space id comes from the row the caller read under its access rule, never from the object key. Addresses, keys and header values are not logged.

## Transactions and order

Bytes first, row second, as PAG-4 does it; if the row fails, the object is deleted. Deleting: row first, object after the commit.

## Build steps

1. `sigv4.rs` with the test vectors that AWS publishes for signature version 4, written into the test file. 2. `parts.rs`. 3. `s3.rs`; the few XML answers are read with a small scanner that handles the five XML entities; no new dependency. 4. `artifact_stream.rs`. 5. The artifact store and the choice.

## Acceptance tests

A local HTTP server plays S3 and checks every signature by recomputing it.
1. Vectors. 2. Object of 0 bytes, 16 MiB, 16 MiB + 1, 60 MiB with parts finishing out of order. 3. Part 3 fails: abort was called, no part 5. 4. Outage for one request, for all. 5. List with three pages and a foreign prefix. 6. Delete above the batch size; mixed errors. 7. Silence in the body; a slow reader for longer than the limit. 8. A file sealed here opens with `open_artifact`, and the reverse. 9. A changed last segment, a missing last segment: error. 10. Key of another space. 11. Each wrong setting: its text. 12. `download` of PAG-4 streams a 200 MiB object with a small amount of memory.
TypeScript: `packages/adapters/src/storage/{object-storage-common,create-object-storage,artifact-store-factory,artifacts}.test.ts`.

## Traps

- The canonical path for S3 is encoded once, not twice. Keys contain `/`, which stays.
- `Content-Length` must be set on every PUT; chunked bodies are refused by many services.

## Open points

- The worker needs the same artifact store for PAG-16, 17 and 19. If `artifact_storage.rs` is still private to the API when this runs, put `artifact_object_store.rs` into `crates/computers/src/artifact_files.rs` and use it from both; say which one you did.
