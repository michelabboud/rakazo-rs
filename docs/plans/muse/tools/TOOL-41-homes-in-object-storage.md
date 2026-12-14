# TOOL-41 · Stored homes in object storage, and their earlier versions

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-40, TOOL-47 |
| Grade | C (encrypted files of people; a mistake loses their work). Cases 1–12 exist before the run; deep review. |
| Size | about 1,450 new lines |
| Files you may create or edit | new: `crates/computers/src/home/{object,archive,records,versions}.rs`, `crates/computers/tests/{home_archive,pg_object_home}.rs`; edit `crates/computers/src/home/mod.rs` (module lines, `create_home_store`) |
| Shared lines | — |

## Scope

The store for `HOME_STORAGE=object`: the disk copy becomes a cache, every save is one sealed archive per revision, the database names the current revision. The archive format, the kept versions and restoring one. The procedures `homeVersions` and `restoreHomeVersion` are TOOL-31; its sweep job calls `sweep` and `evict_idle`.

## Today in Rust

Nothing. `crates/auth`: `ContentKeyRing`, and after TOOL-47 `artifact_stream.rs` (sealing as a stream).

## Tables

`computers`: `homeStorageId`, `homeStorageKey` (wrapped key), `homeRevision`, `homeRevisionAt`, `homeKey`, `kind`, `state`, `updatedAt`. `computer_home_versions`. Columns: `prisma/schema.prisma:2485-2566`.

## Behaviour

`O` = `packages/adapters/src/storage/home-object-store.ts`, `A` = `packages/adapters/src/storage/home-archive.ts`, `V` = `packages/adapters/src/storage/home-versions.ts`.

| Id | Rule | TS |
|---|---|---|
| T41-1 | `HOME_STORAGE` is `local` (default) or `object`; another value is an error at start, and `object` without object storage or without content keys too. | O:851-897 |
| T41-2 | Object key `homes/<storage id>/<revision>`; sealed with the home's own data key, bound to `home/<storage id>/<revision>`. The data key is wrapped and stored in `computers.homeStorageKey`; its bound location is table `computers`, that column, owner the storage id. Storage id and key are made at the first save and never change. | O:63-70, 719-739, 959-971 |
| T41-3 | Archive: the first bytes `RKZH` and 1, then entries: kind 0 end, 1 folder, 2 file, with the header of the cited lines. Order, sizes and flags byte for byte as TypeScript. Limits: 100 GiB and 2,000,000 entries, a path of 4,096 bytes, a part of 255 bytes. | A:31-62, 64-158, 198-221 |
| T41-4 | Reading an archive: every path is checked (relative, no dot parts, no empty part, no separator of the other system); the file must end exactly after the end entry; a file never follows a link while it is written. An error leaves the old home in place. | A:222-336 |
| T41-5 | A file that vanishes or is a link while packing is skipped, one that shrinks is an error. | A:104-197 |
| T41-6 | Save from a staged folder: pack → seal → upload → move the database from the base revision to the new one. The move is conditional on storage id and base. Refused → delete the upload, `HomeSaveConflict`. An error without a clear answer → read the row again; if it names the new revision the save counts; otherwise the object stays for the sweep. | O:279-288, 431-505 |
| T41-7 | Save of a copy that a machine mounts: refused when the copy is missing or older than the stored revision. Before the move, a marker with version, storage id, base and new revision is written beside the home. | O:263-277, 474-489 |
| T41-8 | Reading the marker after a break: row = new revision → done; row = base → save again with a new revision, never with the old upload; anything else → conflict for a mounted copy, download again for the others. | O:362-403 |
| T41-9 | `hydrate`: copy equals the stored revision → nothing; else download, unpack into staging, swap. `keep_live` with a copy that has a revision → never replaced. A home that was never stored keeps its disk copy. | O:329-360 |
| T41-10 | `forget_missing_cache`: the folder is gone but its marker is there → the marker is emptied. | O:405-416 |
| T41-11 | The move keeps `computers.updatedAt` as it was, so a running claim survives (TOOL-15 T15-1). With a lease in hand, the move also needs the lease and the same `screenGeneration`. | O:670-771 |
| T41-12 | After a save: a version row for the new revision; versions no longer kept are deleted with their objects. Kept: the current one, the newest 2, and the first save of each UTC day for 7 days. | V:1-182; O:507-512 |
| T41-13 | Removing folders from a stored home works on a hydrated copy and saves it; a conflict starts over, three times in all, not for a mounted copy. | O:229-261 |
| T41-14 | Eviction: the disk copy of a home whose kind does not mount it, unused for one hour and not being read, is removed. Long reads renew the mark every 5 minutes. | O:53-57, 202-216, 290-327 |
| T41-15 | Sweep: objects whose storage id no row has, and revisions that are neither current nor kept and older than 24 h. If the database knows none of the found homes, nothing is deleted and `home.storage.sweep_skipped` is logged. | O:59, 559-592 |
| T41-16 | Versions offered: kept ones whose object exists, without the current one, newest first. Restore: the computer is `stopped`, `suspended` or `error`; the checks, their order and the three error texts as cited; the replaced revision stays as a version; `restorePending` is set so that the next start restores. | V:16-60, 184-258; O:514-536 |

## Access

The caller names a home key from a row. Reading another home's archive fails because the key id differs.

## Transactions and order

Upload before the conditional `UPDATE`. Deleting an object only after the commit that stopped naming it. No transaction is open during an upload.

## Build steps

1. `archive.rs` with files made by TypeScript: the executor writes a fixture with `node` from the cited module into the test folder and says so. 2. `records.rs`. 3. `object.rs`. 4. `versions.rs`. 5. `create_home_store`.

## Acceptance tests

`home_archive.rs`: 1. A TypeScript archive unpacks here, and one made here is equal byte for byte. 2. Each refused path. 3. Cut after every entry boundary and in the middle: error, nothing in place. `pg_object_home.rs`: 4. Save, delete the disk copy, read. 5. Two saves from one base: one conflict, its object deleted. 6. The answer of the `UPDATE` is lost. 7. Each case of T41-8. 8. Versions over ten days. 9. Sweep with an empty database. 10. Restore while running: refused. 11. Save does not change `updatedAt`. 12. An archive of home A under the id of home B does not open.
TypeScript cases: `packages/adapters/src/storage/{home-archive,home-object-store,home-versions}.test.ts`, `home-object-store.postgres.test.ts`.

## Traps

- `homeRevision` can be the word `empty`. Treat it as TypeScript's `load` does before you build a key from it.

## Open points

- Moving homes between `local` and `object` is an operator program in TypeScript (O:608-625, `packages/adapters/src/storage/storage-migration.ts`). It is listed as open in the README.
