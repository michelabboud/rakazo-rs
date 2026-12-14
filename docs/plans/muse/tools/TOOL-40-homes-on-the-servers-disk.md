# TOOL-40 · The stored home of a computer on the server's disk

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-20 |
| Grade | B |
| Size | no procedure · about 1,200 new lines |
| Files you may create or edit | new: `crates/computers/src/home/{mod,local,paths,staging,policy,walk}.rs`, `crates/computers/tests/local_home.rs` |
| Shared lines | `crates/computers/src/lib.rs`: `pub mod home;` |

## Scope

The trait for stored homes, the store on the local disk with exactly the folder layout that TypeScript uses, the rules of what is saved, and safe paths inside a home. Object storage is TOOL-41, a remote disk TOOL-42.

## Today in Rust

Nothing. `DATA_DIR` is read in `bins/api/src/artifact_storage.rs` `from_env`; use the same default. ORG-22 needs `remove_agent_home`; it is built here (T40-10).

## Contract

```rust
#[async_trait] pub trait HomeStore: Send + Sync {
    fn path_for(&self, home_key: &str) -> Result<PathBuf, HomeError>;
    async fn create_staging(&self) -> Result<Staging, HomeError>;                     // touched while in use, removed on drop
    async fn commit(&self, home_key: &str, staged: Staging) -> Result<String, HomeError>; // new revision
    async fn revise(&self, home_key: &str) -> Result<String, HomeError>;
    async fn export(&self, home_key: &str, directory: &str, opts: ExportOptions) -> Result<WorkspaceStream, HomeError>;
    async fn read_file(&self, home_key: &str, path: &str, max_bytes: Option<u64>) -> Result<Vec<u8>, HomeError>;
    async fn write_file(&self, home_key: &str, path: &str, content: &[u8]) -> Result<(), HomeError>;
    async fn list(&self, home_key: &str, dir: &str) -> Result<Vec<ComputerFileEntry>, HomeError>;
    async fn remove_folders(&self, home_key: &str, parent: &str, names: &[String]) -> Result<bool, HomeError>;
    async fn remove(&self, home_key: &str) -> Result<(), HomeError>;
    async fn hydrate(&self, home_key: &str, keep_live: bool) -> Result<(), HomeError> { Ok(()) }
    fn versions(&self) -> Option<&dyn HomeVersions> { None }
}
```

If `async_trait` is not a dependency of the crate, return boxed futures as `crates/adapters` does. Write this down in the report.

## Behaviour

`H` = `packages/adapters/src/storage/home.ts`, `P` = `packages/adapters/src/storage/workspace-save-policy.ts`.

| Id | Rule | TS |
|---|---|---|
| T40-1 | Layout under the data folder: `homes/<key>`, `homes/<key>.previous`, `homes/.<key>.staging-<uuid>`, `staging/rakazo-workspace-*`, `home-revisions/<key…>`, `home-downloads/<key…>`. File names and content of the two marker folders as at the cited lines. Both servers must read each other's folders. | H:37-67, 298-360 |
| T40-2 | A home key is one path part: not empty, not `.` or `..`, no separator. Otherwise `Invalid bot id`. | H:60-65 |
| T40-3 | Writes of one home run one after the other inside the process, in the order they came. Reads wait for a running write. | H:362-384 |
| T40-4 | Commit: fill a staging folder beside the home → remove `.previous` → rename the home to `.previous` → rename staging to the home → remove `.previous`. If the second rename fails the old home is renamed back. A folder made by `create_staging` on the same volume is moved, not copied. | H:81-126 |
| T40-5 | An interrupted commit is repaired at the next access: no home but a `.previous` → rename it back. | H:356-361 |
| T40-6 | A staging folder is touched every 30 s while in use. One that nobody touched for 5 minutes may be removed by the sweep. | H:37-41, 128-155, 668-691 |
| T40-7 | Containment. Every path is resolved and must stay below the home after links are followed. Files are opened without following a final link, and the opened file is checked again. A link as a home or as a parent is refused. Folders are removed by walking without following links; read-only folders are made writable first. | H:199-281, 420-570, 580-645 |
| T40-8 | Export walks in name order, gives regular files with their executable bit, skips what T40-9 excludes, and skips files that vanish meanwhile. | H:180-197, 723-756 |
| T40-9 | Save policy: limits 5 GiB and 1,000,000 files, the first one set by `WORKSPACE_SAVE_MAX_GB` up to 100, an invalid value is an error at start. Excluded folders and names, the cache marker file (`CACHEDIR.TAG`, its first bytes, at most 1,024 bytes read), at most 1,000 pruned folders, and the `find` command that a remote computer runs: copy the lists and the command from the cited lines without a change. | P:1-191 |
| T40-10 | `remove_agent_home(home, key)` removes the previous copy first, then the home, then both markers. `remove_agent_home_folders` removes single folders. Both are the functions that ORG-22 and the machine clean-up call. | H:284-296, 386-415 |
| T40-11 | Revision text: as `newRevision` makes it. | H:416-419 |

## Access

The caller names a home key read from a `computers` row, never from a request.

## Build steps

1. `paths.rs` with tests for links and dots. 2. `policy.rs`. 3. `staging.rs`. 4. `local.rs`. 5. `walk.rs`. Blocking file work goes through `spawn_blocking` in pieces, not one task per file.

## Acceptance tests — `crates/computers/tests/local_home.rs`

Carry over every case of `packages/adapters/src/storage/{home,home-races,workspace-save-policy}.test.ts` by name and list them in the report. Extra: 1. A folder written by a script with the TypeScript layout is read with the same revision. 2. Kill between the two renames: the old home is back. 3. Two commits at once: the later one wins whole. 4. A link to a file outside, as a file, as a parent folder and as the home. 5. A file above `max_bytes` → `FileTooLarge`. 6. Removing a folder that contains a read-only folder.

## Traps

- `rename` works only inside one volume. `staging/` and `homes/` are both below the data folder for this reason; do not use the system's temp folder.
- File names are bytes on Linux. A name that is not UTF-8 is skipped and counted in the log.

## Open points

- None.
