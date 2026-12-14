# MEM-5 · Live memory services: Honcho and Hindsight

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-4 |
| Grade | **B** |
| Size | a library, no procedure; about 1,400 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/memory/honcho.rs`, `crates/adapters/src/memory/hindsight.rs`, `crates/adapters/src/memory/hindsight_banks.rs`; edit `crates/adapters/src/memory/mod.rs` (two variants and their dispatch) |
| Shared lines | none |

## Scope

The two providers behind the trait `SemanticMemoryProvider`: check a connection, recall, save, forget (Honcho), purge, and for Hindsight keeping finished conversation turns and the reflect answer.

## Today in Rust

`crates/adapters/src/memory_providers.rs` has the request builders `honcho_*_shape`, `hindsight_*_shape`, `honcho_resource_id`, `honcho_workspace_id`, `honcho_bot_peer_id`, `honcho_recall_observers`, `parse_recall_banks`, the descriptors and constants. Check every builder against the lines below before you use it; TS wins. Nothing is sent. MEM-4 gives `ServiceHost`, `memory_request`, `LiveMemoryProvider`.

## Tables

None.

## Behaviour

Files are in `/home/michel/projects/rakazo/packages/adapters/src/providers/memory/`. OC/OP = `honcho/honcho-client.ts` / `honcho-memory-provider.ts`, NC/NP = `hindsight/hindsight-client.ts` / `hindsight-memory-provider.ts`.

### Honcho

| Id | Rule | TS |
|---|---|---|
| O1 | Settings: `mode` absent means cloud, exact values only; key 8 to 4,096 characters ("apiKey must contain 8–4096 characters"); `reasoningLevel` one of minimal, low, medium, high, max, default low; `workspaceId` and `userPeerId` 1-512 of letters, digits, `_`, `-`; a user peer must not be `rakazo-shared` or start with `bot-` and needs a workspace. Texts as at the lines. | OP 81-135 |
| O2 | Check: with a workspace, create-or-get it; without, list workspaces with size 1, and a failure gets `. A key scoped to one workspace needs that workspace entered.` appended. | OP 137-179 |
| O3 | Saved settings: local mode and base URL, trust, `reasoningLevel`, and the two ids when given. Cloud saves no `mode`. | OP 169-178 |
| O4 | Timeout 15 s; peer chat 60 s. Errors: `Honcho request failed: <status>`, "Honcho returned an unreadable response.", "Honcho is unreachable or the request timed out." | OC 8-10, 53-92 |
| O5 | Workspace of a space: the configured one, else `rakazo-<space>`, with every other character replaced by `_`, cut to 512. Peers: `rakazo-shared` and `bot-<bot>`. They are created before the first recall or save, once per provider object and set of peers; callers share one creation; a failed one is forgotten. | OP 64-70, 256-282; OC 99-132 |
| O6 | Recall asks each observer (shared first, then the bot; isolated only the bot) and, when set, the user peer, all at once: one peer chat and, for observers only, one search of stored conclusions with `topK = limit`. | OP 284-338 |
| O7 | The chat question is the fixed text at lines 202-210; an answer that contains `NO_RELEVANT_MEMORY` or is empty counts as none. All chats failed: the errors joined by `; `. | OP 47, 202-210, 339-348 |
| O8 | Result order: the chat answers (without those equal to a cited fact), then cited facts of the observers with a relevant answer, taking turns between observers; duplicates by text with white space reduced, lowercase; cut to the limit. Cited ones carry id, entity, provenance `honcho`, score 1. | OP 349-386 |
| O9 | Save: history is success without a request; blank "Honcho save skipped: memory content is empty."; over 8,192 bytes "Honcho save skipped: memory content is longer than 8192 bytes. Save a shorter fact."; one conclusion by the bot about the shared peer, and when shared a second by the shared peer, in one request. | OP 388-419 |
| O10 | Forget: the id must be 1-512 of the O1 characters. Fetch it; it must be about the shared peer and by one of the allowed observers (and by the named entity), else "No memory with that id was found in this bot's memory." | OP 421-448 |
| O11 | Then search copies (100 per observer), delete those with equal text, at most 200 deletions with the cited one counted, until none are left; over the cap "Honcho forget reached its deletion limit. Retry this id." The cited one is deleted last. 404 on delete is success. | OP 449-506; OC 224-240 |
| O12 | Purge does nothing. Conclusions with a missing or unsafe id fail the search: "Honcho returned invalid conclusions." Search text is cut to 8,192 bytes, chat text to 10,000 characters. | OP 508-514; OC 155-197, 242-267 |

### Hindsight

| Id | Rule | TS |
|---|---|---|
| N1 | Settings: `mode` as O1; a self-hosted server may have no key, else 8 to 4,096; `recallBudget` low, mid, high; `recallFacts` true or false; `retainConversations` and `autoRecall` are on unless `"false"`; `skipUnrelated` only with `"true"`. | NP 170-213 |
| N2 | `recallBanks`: separated by commas, distinct, at most 10, no white space, `/ ? # % \`, not `.` or `..`, not starting with `rakazo-` in any case. Texts as at the lines. | NP 52-55, 147-168 |
| N3 | Check within 10 s in all: list banks with limit 1; every configured bank must exist: `Hindsight bank "<b>" was not found.` / `could not be verified: <error>`. Saved settings hold only what differs from the defaults. | NP 215-262; NC 106-131 |
| N4 | Banks: team `rakazo-<sha256 hex of space>`, own `<team>-<sha256 hex of bot>`. Written: own; when shared, own then team. | NP 278-291 |
| N5 | Time limits: recall 15 s, extra banks 12 s of it, write 30 s, status and purge 10 s, reflect 120 s. A deadline covers the host check and all requests of one call. | NC 7-18; NP 57-59, 450-453, 544, 592, 669, 688 |
| N6 | 401, 402 and 403 mark the failure `account_refused`. | NC 32-33, 83-88 |
| N7 | Recall: blank query → nothing. Body: query cut to 800 characters, budget, `max_tokens` 4096, `types` observation, with `recallFacts` also world and experience; with `skipUnrelated` `min_scores: {reranker: 0.25}`. A bank that answers 404 has nothing. Extra banks are asked unless `include_external` is false. | NP 444-485; NC 188-213 |
| N8 | Results of extra banks are `external: true`, provenance `another app via hindsight`; others `hindsight`. Rank all by score, own bank first on ties, then drop equal trimmed texts, then cut to the limit. | NP 486-528 |
| N9 | Own bank failed and there is no result: return its error. Otherwise failures are only logged; `account_refused` with event `memory.account_refused`. An extra bank that fails is not asked for five minutes; the state is per connection and bank, in the process. | NP 68-97, 506-516; `memory/memory-failures.ts:9-15` |
| N10 | Save: history is success. Limit 32,768 bytes, texts like O9 with "Hindsight". Synchronous, own bank first; a failure ends it. `operation_id` is the UUID of N11 over `rakazo-save:<bank>:<operation id of the call>:<sha256 of the content>`, so a repeated call stores nothing twice. | NP 530-577 |
| N11 | UUID from text: SHA-256 hex `h`: `h[0..8]-h[8..12]-4h[13..16]-<variant>h[17..20]-h[20..32]`, variant = (h[16] & 3) \| 8 in hex. | NP 298-303 |
| N12 | Keeping a turn (only with `retainConversations`): turns with text; none → success without pending. One item: JSON list of `{role, content: "<speaker or User/Assistant>: <text cut to 32,768 bytes>", timestamp}`, context text of lines 106-123, tag `session:rakazo-<thread>-<generation>-<bot>`, `observation_scopes: "shared"`, `document_id` = the session, `update_mode: "append"`, `async: true`, operation id over `rakazo-turn:<run>:<bank>`. | NP 585-632 |
| N13 | A bank that answers 400 to the append gets the turn as document `rakazo-turn-<run>` with operation `rakazo-turn-document:<run>:<bank>`; only when that works the bank is remembered as one without append. | NP 610-633 |
| N14 | Own bank first; any failure fails the call with `account_refused` if set. Success returns `pending`: JSON list of `{bank, operationId, team?: true}`. | NP 634-656 |
| N15 | Settled: the list must be valid and name only banks of this space, else "Hindsight got an invalid pending turn." Each operation is asked once. `completed`, `failed`, `cancelled`, `not_found` are done (all but the first with a warning); `pending`, `processing`, unknown ones and a failed question are not. | NP 315-378, 663-678 |
| N16 | Purge: for each distinct generation and both banks (also when isolated): delete the session document, then list documents by tag (100 a page, `tags_match=all_strict`) and delete them 10 at a time until the list is empty; at most 1,000 pages, then "Hindsight still lists documents of this conversation." 404 is success. Errors joined by `; `. | NP 684-725; NC 234-276 |
| N17 | Reflect: query cut to 800; all written banks; texts joined by a blank line; no text and the own bank failed: its error. | NP 727-757 |
| N18 | Capabilities: `purges_by_thread` true; `recall_each_run` with `autoRecall`, else `recall_on_request_only`. Identity as MEM-4 R6. No forget. | NP 420-437 |

## Access

None here. N15 checks the pending text because it comes back from a job row.

## Transactions and order

No database. O11 and N16 order their deletions so that a failed call can be repeated with the same input.

## Build steps

1. `honcho.rs`. 2. `hindsight_banks.rs` (names, N2, N11, pending list, cooldown and append state behind one mutex, never held over an await). 3. `hindsight.rs`. 4. Variants in `mod.rs`.

## Acceptance tests

Unit tests against a TCP server in the test process, taken from the TS tests of the same name.

1. Every settings text of O1, N1, N2; saved settings for cloud, local public, local private.
2. Honcho check with and without workspace.
3. Honcho recall: both observers, user peer, `NO_RELEVANT_MEMORY`, one chat failing, equal facts, turn-taking under a limit of 3.
4. Peers: two first calls create once; a failure is tried again; a caller that gives up does not fail the other.
5. Honcho save and forget: limits, shared pair, foreign observer, copies over two rounds, the cap, the cited one last (a failing copy leaves it).
6. Hindsight recall: ranking, ties, duplicates with different scores, 404, own bank down with and without other results, extra bank skipped for five minutes (test clock) and asked again after it.
7. Save: the same call twice sends the same operation id; another content another id. Compare N11 with a value computed by hand from a known SHA-256.
8. Turn: append, 400 then own document, the next turn goes directly there, 400 for both sticks to nothing; team bank failing.
9. Settled: every status, a foreign bank, a changed JSON, a status request that fails.
10. Purge: both banks, two generations, three pages, a failing deletion, the page cap with a small constant in the test.
11. Deadline: a slow server ends recall after 15 s of test time and the host check counts into it.

## Traps

- Open the cited TS lines while you write each method: the order of the steps there is the rule.
- `sort_by` with `partial_cmp` on scores: a missing score is 0, never NaN. Use a stable sort.
- The cooldown must not start when the caller gave up (NP 482).
- The stored base URL keeps its spelling, trailing slash included: queued purges hash it into their identity (NP 177).

## Open points

None.
