# TOOL-25 · Small tools: items a routine has seen, feedback, a new space

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, 8 (its parameter `routine_items`), 10, 14, 39 (`RunFacts.routine_items`); MEM-18 (column `rememberItems`); ORG-4 (creating a space) |
| Grade | B |
| Size | 3 bot tools, 1 sweep · about 850 new lines without tests |
| Files you may create or edit | new: `crates/db/src/routine_items.rs`, `crates/db/src/feedback_reports.rs`, `bins/worker/src/run_tools/{routine_items,feedback,create_space}.rs`, `bins/worker/src/sweeps/routine_items.rs`, `bins/worker/tests/pg_small_tools.rs`; edit: in TOOL-8's end function only the place where `routine_items` is taken |
| Shared lines | three lines in the areas block of `run_tools/mod.rs`, one in that of `sweeps/mod.rs`, module lines in db |

## Scope

`routine_items`, `feedback`, `create_space`, and the pass that removes old items.

## Today in Rust

None. The key ring of a space is in `crates/core`/`crates/db` (`ContentKeyRing`).

## Tables

`routine_items` (`id`, `routineId`, `spaceId`, `userId`, `itemKey` sealed, `decision`, `decidedAt`), `routines` (`rememberItems`, `computerPromptHash`), `feedback_reports`, `messages`, `spaces`, `space_members`, `audit_events`.

## Behaviour

`I` = `packages/db/src/runs/routine-items.ts`, `D` = `packages/adapters/src/routines/items/routine-items.tool-definition.ts`, `R` = `routine-items.ts` beside it, `PR` = `routine-items.prompt.ts` beside it, `FB` = `packages/adapters/src/runs/tools/run-tools-feedback.ts`, `RF` = `packages/adapters/src/runs/tools/run-tools-fleet.ts`.

### `routine_items`

| Id | Rule | TS |
|---|---|---|
| T25-1 | Offered only when the run has `RunFacts.routine_items`. Otherwise, or from a helper: `Item tracking is unavailable in this run.` Description and schema: D:48-63. Read only: no effect row. | D:48-63; R:8-18 |
| T25-2 | Key: 1–256 characters of the cited form; if it contains `://` it must be `http` or `https` without user name, query and fragment; not the form of a sealed value. Excerpt: 1–256 characters, not a placeholder text, not the silent-answer word. At most 50 in a call. Not valid: `Provide valid routine item keys.` A secret inside: `Use item keys and excerpts without secrets.` | D:8-46; R:18-31 |
| T25-3 | `check`: for these keys the decisions of the last 30 days, newest first. | R:32-41; I:45-73 |
| T25-4 | `record`: kept only in the state of the attempt, one for each key, the last wins, at most 50: `This run has reached its item recording limit.` Answer `{staged}`. TOOL-10 saves and restores the state (`routineItemNotes`); a saved state without the routine's right is not resumed. | R:42-48; `runs/assembly/run-context.ts:609-610, 660, 734-735` |
| T25-5 | A receipt of an approved replay puts the notes into the state again. | R:50-64 |
| T25-6 | Id of a row: HMAC-SHA-256 with the index key over `routineId`, a zero byte, the key; hex. Index key: HKDF-SHA-256 of the space's **first** content key, empty salt, info `rakazo/routine-items/v1`, 32 bytes. Looking up without a key ring answers empty; recording makes the first key if there is none. | I:23-40 |
| T25-7 | Commit, inside TOOL-8's end transaction, only for a **completed** run: lock the routine before the thread, with owner, bot, `rememberItems` and no computer approval. A `reported` note counts only if its excerpt is in a text block of the reply. Delete expired rows of these ids; change `skipped` to `reported`; insert the rest, existing ones keep their time. | I:91-171; `runs/lifecycle/run-complete.ts:194-196` |
| T25-8 | The key cannot be had: log, finish the run without the notes. | I:75-89 |
| T25-9 | Text for the instructions (TOOL-12 calls it): newest 10, as lines of JSON, at most 2,048 bytes, sentences of PR. | PR:4-19 |
| T25-10 | The pass: delete rows older than 30 days, 500 at a time, rows locked by others skipped, until a batch is not full. | I:173-190 |

### `feedback`

| Id | Rule | TS |
|---|---|---|
| T25-20 | Strict arguments; errors joined as cited. At most 5 reports of this person in an hour: `Too many reports in the last hour. Try again later.` | FB:10-34 |
| T25-21 | One transaction, repeated on a conflict: row with the redacted text; except in background runs, a card `feedback_receipt` in the chat with the lease checked. Answer `{sent: true, id}`. Definition: `packages/adapters/src/tools/builtin-fleet.tool-definition.ts:529-546`. | FB:35-81 |

### `create_space`

| Id | Rule | TS |
|---|---|---|
| T25-30 | ORG-4's function that creates a space for a member, with the run's person and the current space. Its two refusals (limit, name) are the error. Audit `space.created` with actor bot, run and thread. Then the signal that the person's list of spaces changed. Answer `{ok, spaceId, name}`. Definition: the same file 140-156. | RF:158-192 |

## Access

Items only for the routine's owner and bot. Feedback is read by nobody through this package.

## Transactions and order

Routine → thread → run in T25-7; this is the order of MEM-19.

## Build steps

1. Keys and ids with fixed values computed from TypeScript's test. 2. Repository. 3. Tools. 4. Join with TOOL-8 and TOOL-10. 5. Pass.

## Acceptance tests

1. Port `packages/adapters/src/routines/items/routine-items.test.ts`. 2. Id equal to the one TypeScript writes for the same key material (fixed test vector in both directions). 3. Run fails: nothing stored. 4. Excerpt not in the reply: not stored. 5. Key rotated: old items still found. 6. Two runs of one routine end together. 7. Sixth report. 8. Space limit reached. 9. Worker continues a saved turn with staged notes.

## Traps

- The id uses the first key of the space, the sealed column uses the current one.

## Open points

None.
