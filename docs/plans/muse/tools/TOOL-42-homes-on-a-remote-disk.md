# TOOL-42 · Stored homes on a remote disk that the computer mounts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-40; TOOL-44 and at least one provider that can mount (TOOL-50, 51, 52, 53 or 54) |
| Grade | C (one credential per mount; a mistake loses files). Cases 1–8 exist before the run. |
| Size | about 1,500 new lines in two runs: 42a provider and store, 42b the provider wrapper |
| Files you may create or edit | 42a: `crates/adapters/src/remote_disk/{mod,archil}.rs`, `crates/computers/src/home/{remote,remote_records}.rs`, `crates/computers/tests/pg_remote_home.rs` · 42b: `crates/computers/src/remote_disk_sandbox.rs`, `crates/computers/tests/remote_disk_sandbox.rs` · both: `crates/computers/src/home/mod.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod remote_disk;` · `crates/computers/src/lib.rs`: `pub mod remote_disk_sandbox;` |

## Scope

`REMOTE_DISK_PROVIDER=archil`: one disk per home; machines that can mount it work directly on it; others get their files through its object interface.

## Today in Rust

Nothing. The TypeScript code uses the npm package `disk`. Rust talks to the same HTTP interface with `reqwest`. Read the addresses, headers and bodies from `/home/michel/projects/rakazo/node_modules` (package `disk`) and write them as constants with a comment. If its object interface needs signature version 4, use `object_storage/sigv4.rs`. If the package cannot be read, stop and report.

## Tables

`computers`: the columns for remote disk provider, disk id, mount token id and its time (`prisma/schema.prisma:2485-2553`; names as in the `select` of the records class).

## Behaviour

`R` = `packages/adapters/src/storage/home-remote-disk.ts`, `D` = `packages/adapters/src/providers/remote-disk/archil/archil-remote-disk.ts`, `W` = `packages/adapters/src/computers/sandbox/remote-disk-sandbox.ts`.

| Id | Rule | TS |
|---|---|---|
| T42-1 | Settings `REMOTE_DISK_API_KEY`, `_REGION` (default `aws-us-east-1`), `_PREFIX`, `_ENDPOINT`, `_OBJECT_ENDPOINT` with the checks and texts as cited. `REMOTE_DISK_PROVIDER` is `none` or `archil`. | D:32-41, 82-98, 579-605; `packages/adapters/src/storage/create-remote-disk.ts:1-20` |
| T42-2 | Disk name: prefix and 16 random hex digits; owner 1000:1000, mode 755. The first token of a new disk is revoked at once. A disk that is ready only after the caller gave up is deleted. | D:148-183 |
| T42-3 | Mount: hand back orphaned claims on the disk (best effort), make one token per session, return the token as `ARCHIL_MOUNT_TOKEN` and the script. The token is never part of a script or a log line. | D:185-230 |
| T42-4 | The scripts are copied word for word. | D:492-577 |
| T42-5 | Files through the object interface: keys without `..`; at most 10,000 entries in a listing; export rules with the cache marker and the limits of TOOL-40; a file above 128 MiB stops the export unless the caller gave a limit. | D:268-465, 607-663 |
| T42-6 | A computer has at most one live mount token. It is written to the row before the mount runs, without changing `updatedAt`. | R:79-200, 368-402 |
| T42-7 | Creating the disk for a home: attach is a conditional write; the loser deletes its disk. | R:143-151, 268-303 |
| T42-8 | First use of an existing home: its files are copied from the local or object store to the disk once, 8 at a time, then the disk is the truth. | R:304-367, 714-749 |
| T42-9 | Filling the server's copy keeps 256 MiB free, checked every 16 MiB, 4,096 bytes counted per file. | R:41-43, 304-367 |
| T42-10 | Sweep: disks with our prefix that no row names and that are older than 24 h are deleted; tokens of computers that do not run are revoked after 5 minutes; 60 s per call, 10 minutes in all, 500 rows per look-up. | R:38-47, 674-713 |
| T42-11 | Wrapper, `prepare`: inner prepare → mounted with a known token: done; not fresh, not mounted, and files in the workspace: do not mount (T42-12); mounted without a token: unmount first, or fail; then mount and prepare again. Only a fresh machine or one without a disk may go on without a mount. | W:226-260 |
| T42-12 | An unmounted machine with files keeps working on its own disk until it is replaced; its saves go to the remote disk as files. | W:29-39, 236-241 |
| T42-13 | Stop and destroy: unmount cleanly first (browser profiles closed, remaining processes ended, 90 s), only when the machine is awake. Then stop, then revoke the token. If the stop is refused, mount again. A machine that is gone: revoke the token and pass the error on. | W:26-145, 399-560 |
| T42-14 | Files of a stopped computer come from the disk as soon as one is attached, never from an older snapshot of the provider. | W:330-369 |
| T42-15 | All other methods pass through; a method the inner provider does not have stays absent. | W:153-225 |

## Access

The disk id and token id come from the row of the computer. `ARCHIL_MOUNT_TOKEN` is passed as an environment variable of one command.

## Transactions and order

Token row → mount. Stop → revoke. After a crash between them the sweep revokes.

## Build steps

42a: 1. settings; 2. HTTP client; 3. records; 4. store. 42b: 5. wrapper; 6. the choice in `create_home_store` and in the place that builds the provider.

## Acceptance tests

Fake disk service over local HTTP; the fake provider runs the scripts against a folder. 1. Two creations at once: one disk. 2. Crash after the token row: swept. 3. Machine with files and no mount: not hidden. 4. Stale mount without token: unmounted, or an error. 5. Refused stop: mounted again. 6. Gone machine: token revoked. 7. Stopped listing after a deletion: the file is not there. 8. Sweep leaves disks with a foreign name. 9. First copy breaks halfway: the old store stays the truth.
TypeScript cases: `packages/adapters/src/storage/home-remote-disk.test.ts`.

## Traps

- Never `umount` or force: buffered writes are lost (D:564).

## Open points

- The HTTP interface of the service is known only through the npm package. Record its version in the code comment.
