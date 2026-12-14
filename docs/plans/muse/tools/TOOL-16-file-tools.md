# TOOL-16 · File tools: list, read, write, attach

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, TOOL-2, TOOL-43; PAG-4 and PAG-19 (a file a run makes becomes an artifact); TOOL-40 |
| Grade | B |
| Size | 4 bot tools · about 1,200 new lines |
| Files you may create or edit | new: `crates/core/src/workspace_paths.rs`, `bins/worker/src/run_tools/files/{mod,list,read,write,attach,stopped,range}.rs`, `bins/worker/tests/pg_file_tools.rs`; edit `bins/worker/src/run_tools/registry.rs` (one line: add the source) |
| Shared lines | `crates/core/src/lib.rs`: `pub mod workspace_paths;` · `bins/worker/src/run_tools/mod.rs`: `pub mod files;` |

## Scope

`list_files`, `read_file`, `write_file`, `attach_file`; the path rules every computer tool uses; reading a file of a computer that is off without starting it; the reader that other areas call to take a file from the bot's computer (connectors, mail, media).

Not here: `show_products` (PAG-20), `save_page` (PAG-14), `shell` (TOOL-17).

## Today in Rust

No tool exists. `SandboxProvider::{list_files, read_file, write_file, list_stopped_files, read_stopped_file}` exist. `crates/contracts/src/threads_attachments.rs` has the size label and limits.

## Contract

```rust
// crates/core/src/workspace_paths.rs, pure
pub enum WorkspaceScope { Own, Team { bot_id: String } }
pub fn normalize(path: &str) -> Result<String, PathError>;
pub fn resolve(scope: &WorkspaceScope, path: &str) -> Result<String, PathError>;      // where it is on the computer
pub fn display(scope: &WorkspaceScope, stored: &str) -> String;                        // what the model sees
pub fn resolve_cwd(scope: &WorkspaceScope, cwd: Option<&str>) -> Result<String, PathError>;
// bins/worker/src/run_tools/files/mod.rs, for other areas
pub async fn read_for_connector(cx: &RunToolContext, path: &str) -> Result<RunFile, ToolError>;  // at most 50 MiB
```

## Behaviour

`F` = `packages/adapters/src/runs/tools/run-tools-files.ts`, `G` = `packages/adapters/src/tools/workspace-file-tools.ts`, `P` = `packages/adapters/src/computers/screens/computer-support.ts`, `S` = `packages/adapters/src/runs/tools/run-stopped-file.ts`, `B` = `packages/adapters/src/tools/builtin-computer.tool-definition.ts`. Descriptions and argument schemas: copy word for word from B: `attach_file` 5-32, `list_files` 217-225, `read_file` 226-239, `write_file` 240-252.

| Id | Rule | TS |
|---|---|---|
| T16-1 | Offered: only when the bot's computer is not switched off (`RunFacts.computer_off`) and a provider exists. `list_files` and `read_file` are read-only, `write_file` and `attach_file` are effects. | TOOL-39 T39-10 |
| T16-2 | Paths: relative to the bot's folder; on a shared computer `shared/…` is the common folder and everything else is below `bots/<bot id>`. Absolute paths below the workspace root are accepted, all others are refused. `..` never leaves the folder. Windows separators as cited. Result paths are shown the way the model writes them. | P:1-227 |
| T16-3 | A path outside the home that the shell can reach gives the cited hint to use `shell`, not a plain error. | P:1-227 |
| T16-4 | `list_files`: direct children, folders and files with size, in the shape and the limit of the cited function. | G:210-233; F:372-379 |
| T16-5 | `read_file`: text with `offset` and `limit` in lines as positive whole numbers; any other value is ignored. The result carries `nextOffset` when more follows. The text is cut so that its JSON form fits the result limit of TOOL-1, never in the middle of a character. | G:67-208 |
| T16-6 | Images are returned as a picture for a model that sees images. Over the limit: the exact text at G:60-65. Other binary files: the cited error. | G:51-65, 235-281 |
| T16-7 | Too large to read: the exact text at G:51-58, with the size label and the shell path. | G:51-58 |
| T16-8 | The computer is off: `list_files` and `read_file` do not start it when the provider or the stored home can answer. Order of the sources, the limits, and when to start anyway: as cited. A file changed after the last save is never answered from an older copy without saying so. | S:1-214 |
| T16-9 | `write_file`: path default `notes/result.txt`; content text; writes through the provider, marks the computer dirty, result `{ok, path}` as cited. Secret placeholders are not replaced in the content. | F:392-412 |
| T16-10 | `attach_file`: reads the file (limit of one attachment), stores it as an artifact of this run through PAG-19's function, posts it as a block of the bot's message. The artifact row, the message and the effect's result commit together. Same call again after a break → the stored result. | F:488-572; `packages/adapters/src/storage/thread-artifacts.ts:44-143` |
| T16-11 | Type from the name; unsupported → `Unsupported attachment type for <name>`; too large → `file exceeds the <size> attachment limit`. Name cut to the limit; an Office file keeps the extension of its type; description cut, empty → null. | `packages/adapters/src/storage/thread-artifacts.ts:67-82, 118-119` |
| T16-12 | For a small text file the result shows its first 1,000 characters. | F:576-595 |
| T16-13 | A file that a connected app gets: at most 50 MiB, path rules as above; saving a file that a connected app returned: F:657-693. | F:628-693 |
| T16-14 | If the home cannot be read, the error says whether the file exists only on the running computer. | F:695-703 |
| T16-15 | Every successful read of a file from a shared folder counts as outside content (it taints the run) exactly where `tool_result_taints_run` says so. Do not add a rule. | `crates/core/src/approvals.rs` |

## Access

The computer is the run's (TOOL-43). An artifact made in a private chat belongs to that member only (`thread-artifacts.ts:145-155`); PAG-19 supplies the function.

## Transactions and order

Bytes to the store → transaction (artifact, message, effect result) → signal `artifacts`. If the transaction fails, the stored bytes are removed.

## Build steps

1. `workspace_paths.rs` with all cases of the TypeScript tests. 2. `range.rs`. 3. The four handlers. 4. `stopped.rs`. 5. Connector reader.

## Acceptance tests — `bins/worker/tests/pg_file_tools.rs`, fake provider

1. A table of 30 paths on an own and a shared computer. 2. `bots/<other bot>` from a shared computer: refused. 3. Reading a long file in pages gives the file back. 4. A cut inside a character of several bytes. 5. An image, for a model with and without image input; one over the limit. 6. Computer off: listing and reading start nothing; `write_file` starts it. 7. A stopped computer whose provider cannot answer: the stored home answers. 8. Attach: artifact, message and event; again with the same effect key: one message. 9. The transaction fails: no bytes left. 10. Unsupported type, too large: exact texts. 11. In a private chat: another member does not see the artifact.
TypeScript cases: the tests beside `F`, `G`, `P`, `S`.

## Traps

- The model often sends a path with a leading `/`. See P before you refuse it.
- `read_file` returns text with replaced characters for invalid UTF-8; it does not fail.

## Open points

- None.
