# MEM-14 · The eight memory tools of a bot

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-3, MEM-4 (and the services of MEM-5, MEM-6 as far as they are merged), MEM-9, TOOL-1 |
| Grade | **B**: a model writes sealed documents, two saves can meet, outside calls |
| Size | 8 tools; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/core/src/memory/edit.rs`, `crates/core/src/memory/archive.rs`, `bins/worker/src/run_tools/memory.rs`, `bins/worker/tests/pg_run_memory_tools.rs` |
| Shared lines | `crates/core/src/memory/mod.rs`: two `pub mod` lines; `bins/worker/src/run_tools/mod.rs`: `mod memory;` and one line between `// areas:start` and `// areas:end` |

## Scope

`remember`, `delete_shared_memory`, `read_memory_archive`, `suggest_team_learning`, `recall_memory`, `reflect_memory`, `save_memory`, `forget_memory`. `search_history` and `read_history` are MEM-15.

## Today in Rust

`crates/adapters/src/semantic_memory_service.rs` and `bins/api` serve a memory over in-memory stores. No tool is registered in the worker. The stamp, the prompt escape and the document repository come from MEM-3.

## Tables

`memory_documents`, `memory_document_revisions` through `MemoryDocuments` (MEM-3); `memory_suggestions` through `create_suggestion` (MEM-3 B28). All content columns are sealed; the repository does it.

## Behaviour

Below `packages/adapters/src/` of the TS repository: T = `runs/tools/run-tools-memory.ts`, P = `runs/tools/run-tools-memory.prompt.ts`, E = `memory/memory-tools.ts`, X = `memory/memory-expiry.ts`, G = `memory/memory-suggestions.prompt.ts`, C = `tools/builtin-conversation.tool-definition.ts`, D = `tools/builtin-memory.tool-definition.ts`, L = `runs/tools/run-tool-selection.ts`.

"Member" = `threads."memberUserId"` of a private chat, else nobody. "Error text" = a normal result `{error: "<text>"}`. Copy descriptions and schemas word for word from the cited definitions.

### Which tools are offered

| Id | Rule | TS |
|---|---|---|
| A1 | None of the eight in a run from a messaging channel, in a run that only made a bot, or in a routine that uses its owner's own computer. | L 320, 370, 376-395 |
| A2 | `suggest_team_learning` only in a private chat. `read_memory_archive` only when MEM-9's load of the run found an archive. | L 343-344, 375 |
| A3 | `save_memory`, `recall_memory` only with a connected memory service; `forget_memory` and `reflect_memory` only when that service has the verb. | E 16-37 |
| A4 | Read only and parallel: `read_memory_archive`, `recall_memory`, `reflect_memory`. All others are sequential effects. | L 55-89 |

### `remember`

| Id | Rule | TS |
|---|---|---|
| R1 | Input C 23-68: `operations` (at least one), `path?`, `shared?`. An operation is `add` (content, until?), `replace` (old_text, content, until?) or `remove` (old_text). Texts of a missing field: C 23-68. | C 23-68, 369-375 |
| R2 | Today = the date in the run user's time zone, UTC when none or unusable. The content of `add` and `replace` is stamped with `stamp_memory_entry(content, today, until)` of MEM-3. | T 218-223 |
| R3 | `shared` in a private chat: only a space owner, else P 1-2. | T 225-231 |
| R4 | Not shared, no member, private bot: the run's user must be the bot's creator or a space owner, else P 4-5. | T 232-239 |
| R5 | Owner of the document: `shared` → the space; member → that member with this bot; else the bot. | T 240-244 |
| R6 | Path = trimmed `path` or `MEMORY.md`. `ARCHIVE.md`: P 10-11. A path that does not exist means `MEMORY.md`: the tool never creates another document. | T 245-257 |
| R7 | All operations apply in order on one text, or none. The first that fails gives `<text> Nothing was saved.`, with `Operation <n>: ` in front only when there is more than one operation, n from 1, and the list of R9. | E 68-102 |
| R8 | `add` uses MEM-3's `append_memory_fact`; a fact already there changes nothing and goes into the list `alreadySaved` (without its saved date, each once, and only if it is still there after the last operation). | E 39-53, 131-154 |
| R9 | `old_text` is unescaped first (MEM-3 `unescape_prompt_data`), then searched in three steps, the first step with a hit decides: a whole line, an exact quote, a normalized quote. Identical copies of one line are all changed. Two different entries: `old_text matches more than one entry. Quote more of the one to change.` None: `No entry matches old_text. Quote the entry as it is written; the closest are listed.` with at most three entries. | E 131-239 |
| R10 | Size: the new text may be over the limit of the bot's memory only when it is not larger than before. Same limit for all three owners (`botMemoryMaxBytes`). Text of E 89 with the bytes over the limit, and `entries` = all entries that are not blank. | E 83-95 |
| R11 | Result: `{ok: true}`; plus `alreadySaved: [facts]` and `note` (P 7-8); plus `dropped` and `droppedNote` (P 13-14) when quoted wording left the document (E 105-129). Both texts are compared after secrets are replaced; a quote with the marker is left out; each quote is escaped. | T 265-286 |
| R12 | Same text as before: no revision is written. | T 287 |
| R13 | Save with the revision that was read. A conflict: read again and apply the operations again, at most three tries, then the call fails. | T 251-303 |
| R14 | Entries in an error text: every stretch a secret covers is replaced, also when it spans lines; a line hidden in the stored text stays hidden after an earlier operation changed it; `\r\n` counts as `\n`. | T 134-209 |

### Documents

| Id | Rule | TS |
|---|---|---|
| D1 | `delete_shared_memory`: no path: `path is required`. Member who is not a space owner: P 1-2. `MEMORY.md` and `ARCHIVE.md`: `<path> cannot be deleted; edit its content instead.` Unknown: `No shared memory document named <path>.` Gone meanwhile: `<path> was already deleted.` Success `{ok: true, path}`. Delete by the id just read. | T 306-325 |
| D2 | `read_memory_archive`: arguments that are null or blank count as not given; `query` at most 500 units. Archives of the member, the bot, the space, in this order. Secrets are replaced in the whole documents before anything is cut. | T 326-354; D 10-12 |
| D3 | Without search words: every archive under `## <label>`, joined by a blank line. With words: lines with all words; if there is none, lines with some, most hits first; grouped by archive and heading. Matching looks at heading and line in lower case. Words: runs of letters and digits; a run in Han, Hiragana or Katakana of more than one character becomes its pairs. | E 251-347 |
| D4 | Cut to 8,000 bytes keeping the start, on a whole character, with `truncated: true`. While the JSON is over 10,000 bytes: again with 6,000, 3,000, 1,500. Labels and notes: `memory/memory-context.prompt.ts:30-41`. | T 355-364 |

### Suggestion

| Id | Rule | TS |
|---|---|---|
| G1 | Order of the checks: private chat (G 24-25), content a non-empty text (`content is required`), at most 1,000 units (G 21-23), no secret in it (G 18-19). | T 370-380 |
| G2 | `create_suggestion` with the member as proposer, the run and the thread. Too many: G 14-15. Duplicate: `{ok: true, note}` with G 11-12. New: `{ok: true, note}` with G 8-9. | T 381-404 |
| G3 | After the commit: space signal `memory`. Then each reviewer of a private bot (creator and space owners, not the proposer) gets a notice `Suggested learning: <content>` of kind completion, in their own chat with the bot, which is created when missing. One failed delivery does not stop the others and never the tool. | T 392-403; `runs/lifecycle/run-notifications.ts:205-254` |

### Memory service

| Id | Rule | TS |
|---|---|---|
| M1 | `recall_memory`: query, scope of the run (MEM-9 R10), bot, the history generation only when the chat was compacted, limit as in MEM-9. Answer `{ok, value}` with the memories as MEM-9 R14 shows them; ids and entities unchanged. A failure is answered as the service classified it and logged as in MEM-9 R13. | T 406-430 |
| M2 | Anything returned by recall or reflect marks the run as having read outside content, before the answer goes to the model. | T 427-428, 444 |
| M3 | `reflect_memory`: without the verb `This memory provider cannot answer questions from memory.`; an empty answer becomes `No relevant memories.` Secrets are replaced before trimming. | T 431-448 |
| M4 | `save_memory`: content, scope, bot, source `durable`. Answer of the service. | T 451-465 |
| M5 | `forget_memory`: without the verb `This memory provider does not support forgetting individual facts.`; `id`, and `entity`, `reason` trimmed and only when not empty. | T 466-490 |

## Access

R3 to R5, D1, D2, G1 are the whole list. The member comes from the run's thread, never from an argument. Space ownership is read at the time of the call, inside the write transaction.

## Transactions and order

- `remember`, `delete_shared_memory`, `suggest_team_learning`: one transaction with `begin_thread_write`, the rights check, the write through `commit_in` / `remove` / `create_suggestion`, and `external_effects::complete_in`. A repeated call answers from the receipt.
- `save_memory` and `forget_memory` are outside effects: TOOL-1's recorded start, the call without a transaction, the result. After a crash between call and result the answer is TOOL-1's unknown result; do not send again.
- Signals and notices after the commit.

## Build steps

1. `edit.rs`: `edit_memory(existing, operations, limit, show) -> Result<Edit, EditError>` and `dropped_quotes`. `show` is a function over lines so secrets stay outside `rakazo-core`.
2. `archive.rs`: `read_archive(docs, query, max_bytes)`.
3. `run_tools/memory.rs`: eight `ToolSpec`s; the document tools take `MemoryDocuments`, the service tools the open provider of the run (MEM-4).
4. G3's notice: call the notice function of TOOL-8 if it is merged. If not, write only the signal, leave `TODO(memory-suggestion-notice)` with this file's id, and say so in the report.

## Acceptance tests

1. Offer matrix over: private, shared, group, channel, routine on the owner's computer, with and without service, service without forget. (A1-A3)
2. All cases of TS `memory/memory-tools.test.ts` as unit tests for `edit.rs` and `archive.rs`. (R7-R11, D3, D4)
3. A batch whose second operation fails leaves the document and its revision unchanged. (R7)
4. Two runs add different facts at once: both facts are there, two revisions. (R13)
5. Private chat of a member: `shared` refused, own memory written with the member scope; another member's run never sees it. Space owner in their private chat: shared allowed. (R3, R5)
6. Private bot in a group: a member who is neither creator nor owner is refused. (R4)
7. `path: "notes.md"` that does not exist writes `MEMORY.md`. (R6)
8. A secret over two lines in a document: the error list shows no part of it, also after an earlier `replace` in the same batch. (R14)
9. Delete: both protected names, unknown, twice at once. (D1)
10. Archive of 40 KB with many quotes: the JSON stays under 10,000 bytes, the cut splits no character. (D4)
11. Suggestion: all texts of G1 and G2; the reviewer's chat is created once; a second call from the same step makes no second row. (G1-G3)
12. Recall with one memory marks the run; with none it does not. (M2)
13. Crash after the commit of `remember`, run again: one revision, same answer.

## Traps

- `until` with an ended date is stored; MEM-9 moves it to the archive at the next run. Do not refuse it.
- R10 compares bytes, G1 compares UTF-16 units.
- `dropped` contains escaped text: the model copies it back and R9 unescapes it.
- The errors of R7 carry the index of the operation from 1.
- The memory block in the running request is not refreshed after a save. TS does the same.

## Open points

None.
