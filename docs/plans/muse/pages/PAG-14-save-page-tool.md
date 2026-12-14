# PAG-14 · Tool `save_page`: a bot writes, reads and changes pages

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1 (repository, signals), PAG-2 (page images, reader state), PAG-5 (`check_page`, `page_picture`, `live_bindings`), PAG-12 (`fetch_web`), PAG-19 (files in the worker), MEM-1 (pins, their lock, `space_changes`), TOOL-1, TOOL-2, TOOL-5 (card, replay, `RunTrust`), TOOL-36 (`sites`), CON-7 (list of connected tools, rule W8) |
| Grade | **C** (shared pages are public at once; approvals; secrets). Deep review after the run |
| Size | 1 tool; about 1,350 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/pages/{mod,list,shared,save,images,diff}.rs`, `crates/core/src/text_edits.rs`, `crates/db/src/pages/bot_saves.rs`, `bins/worker/tests/pg_run_tool_save_page.rs`; edit `crates/db/src/pages/mod.rs` (module line) |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `pub mod pages;` and the registration line · `crates/core/src/lib.rs`: `pub mod text_edits;` |

**Before the run**, Ari or Opus writes acceptance tests 5 to 12 and 15 to 17.

## Scope

The tool `save_page` in all its forms: guide, list, read, icon and pin only, new page, change, pictures, and the approval of a change to a shared page.

Not in it: what a person does with pages (PAG-1 to PAG-3); a revision from a comment (PAG-8).

## Today in Rust

Nothing for the tool. Reuse: `rakazo_core::approvals` names; `pages::signals` of PAG-1; `page-kit-guide.txt` of PAG-5; `rakazo_core::secret_values` (TOOL-1).

## Tables

`pages` (`id, spaceId, userId, botId, groupId, memberUserId, title, icon, iconColor, pinnedAt, visibility, currentVersion, updatedAt`), `page_versions` (unique `(pageId, version)`; `images` jsonb name → image id, `abilities` text[]), `page_images` (unique `(pageId, hash)`; `mimeType, width, height, size, storageKey, spaceId`), `sidebar_pins`, `artifacts`, `external_effects`. Title and source are plain text (PAG-2). `pages.botId`, `groupId`, `spaceId` and `userId` are foreign keys; a deleted bot leaves the page with `botId` null, a deleted group deletes it.

## Behaviour

`S` = `packages/adapters/src/runs/tools/run-tools-pages.ts`, `I` = `packages/adapters/src/runs/tools/run-tools-page-images.ts`, `G` = `packages/adapters/src/pages/page-image.ts`, `E` = `packages/adapters/src/tools/text-edits.ts`.

### Reach and simple forms

| Id | Rule | TS |
|---|---|---|
| R1 | Name, description and schema exactly as defined; effect tool, `Sequential`. A bot reaches pages of the run's space and user that are its own (no group) or of its group, with the same `memberUserId` as the run's private member (both null counts as the same). Another page answers "No page with that pageId belongs to this bot or chat." | S 63-83; packages/adapters/src/tools/builtin-conversation.tool-definition.ts:270-321 |
| R2 | `help: true` → `{"guide": …}`. | S 312 |
| R3 | `list: true`: `query` trimmed, 200 characters at most, part of the title without regard to case, `%`, `_` and `\` escaped. Order `updatedAt` desc, `id` desc. At most 60; a page that would push the JSON, with room for `nextCursor`, above the tool text limit ends the list. `nextCursor {pageId, updatedAt}` when more exist. A cursor that cannot be read: "Pass nextCursor from the previous page list." Item: `{pageId, title, updatedAt, sharedByLink?: true, sharedWithPeople?: true}`. | S 85-133 |
| R4 | `source` and `edits` together: "Send either source or edits, not both." | S 318 |
| R5 | Title by the contract: trimmed, 1 to 200, else "title must be 1 to 200 characters." `icon` not in the list: "icon must be one of the page kit's icon names."; `iconColor`: `iconColor must be one of <list joined with ", ">.` | S 321-328, 654-669 |
| R6 | Only icon, colour or pin with a `pageId`: one transaction, `pinnedAt` and the pin row together, page signal, with a pin change also `pins`; no new version, no approval, no card. Answer `{pageId, icon…, pinned}`. | S 352-404 |
| R7 | Only `pageId`: `{pageId, version, title, sharedByLink or sharedWithPeople, source, readerState, images}`; `images` is the list of names; `readerState` and `images` are left out when empty. Source and values count as outside content. | S 405-422 |
| R8 | `edits` without `pageId`: "edits need the pageId of the page to change."; new page without source: "A new page needs source."; without title: "A new page needs a title." | S 423-425 |
| R9 | Edits (`text_edits.rs`, shared with other tools): not a list or empty → `edits must be a non-empty list.`; above 50 → "Send at most 50 edits at once."; `Edit <n>: needs find and replace strings.`, `Edit <n>: find is empty.`, `Edit <n>: find text was not found in the page.`, `Edit <n>: find text occurs more than once; include more surrounding text.` Each edit works on the result of the one before; all or none. An overlapping second place counts. | E 1-47 |

### Change of a shared page: the card (`prepare`)

| Id | Rule | TS |
|---|---|---|
| H1 | `approvedVersion` and `approvedVisibility` sent by the model are removed, from the call and the stored request. Only the replay of an approved card has them. | S 212-222 |
| H2 | No card for: help, list, no `pageId`, nothing that changes title, source or pictures; both source and edits; a person who set "never ask"; a page that is private or out of reach; a save that would fail at title, edits, picture sources, page check or secret check (it then fails as usual). | S 222-254 |
| H3 | Card title `Update shared page “<title>”?` with the card's characters escaped. Lines: `Title: <new>`, `Sidebar: pin page` or `Sidebar: unpin page`, the change, and per picture that the source shows `+ Image <name>: <source>` (`chat file <file name>` for an id; control characters become one space). | S 255-276; I 72-88 |
| H4 | The change: equal lines at the start and end are left out; in the rest the common beginning and end are cut to 40 characters, marked with `…`; old lines get `- `, new lines `+ `. | S 156-200 |
| H5 | Lines after hiding secrets longer than the card's limit: refused with "This page is shared, and this change is too long to show the user for approval. Save it as several smaller edits." Nothing is cut off silently. | S 262-267 |
| H6 | The request stored with the card gets `approvedVersion` = the present version and `approvedVisibility` = `link` or `people`; `held_for_approval = true`. The replay is held as well, so it uses up its approval. | S 212-215, 268-276 |

### Saving

| Id | Rule | TS |
|---|---|---|
| W1 | A replay whose page is no longer at `approvedVersion`: `{error: "The page changed while saving; read it again and retry.", unchanged: true}`. | S 427-429 |
| W2 | `check_page` fails: `{error: "The page has problems; nothing was saved.", problems: […]}`. | S 439-443 |
| W3 | Source, code or a picture source holds a secret of the run: `{error: "The page contains a secret value; nothing was saved. Remove it and save again.", unchanged: true}`. The title is stored with secrets hidden, 200 at most; an old title too. | S 444-450, 572-577 |
| W4 | A live binding names a connected tool that can change data: `The page reads live from <tool>, which can change data. A live source may only use a read-only tool; nothing was saved.` The tool list cannot be read, or the tool is not offered: the save goes on, reading checks again (PAG-11). | S 285-307, 452-458 |
| W5 | Pictures after the change = old and new ones that the source names. More than 24: `A page shows at most 24 images.` (`PAGE_IMAGES_MAX`). Then P1 to P6. | S 460-474; I 156-162 |
| W6 | One transaction. New page: page, version 1, pin, pictures. Change: the page row is updated only where `currentVersion` is the one read and, without an approval or "never ask", `visibility = 'private'`; with an approval `private` or the approved one (a card without `approvedVisibility` counts as `link`). No row → W1's answer. New title only when given, else the present one, also after a rename. `updatedAt` = now. Version + 1 with source, code, abilities, images. A clash on `(pageId, version)` → W1's answer. | S 430-436, 476-606 |
| W7 | Pin: lock and rules of MEM-1; new position = highest + 1,024; an existing one stays. | S 484-511 |
| W8 | After commit: changed page: signal to all who can see it; new page: to its owner; with `pin` also `pins`. A signal that fails changes nothing. | S 607-615 |
| W9 | Chat card `{kind:"page", pageId, version, title}`. A routine's run posts it for a new page only. Posting fails: the page stays, the answer is the saved data with the error text at the cited lines. | S 616-630 |
| W10 | Answer `{pageId, version, title, sharedByLink?, mention: "Mention it in your reply as [<title>](page:<id>)", warnings?}`; `\`, `[` and `]` in the title are escaped. Warnings: those of the check; `Image <name> was not saved: the source never shows image:<name>.`; `image:<name> is not one of this page's images, so it is left out.` | S 617, 631-651 |

### Pictures

| Id | Rule | TS |
|---|---|---|
| P1 | `images` is an object name → source: the four texts at the cited lines. Only pictures that the source shows are fetched, one after the other. | I 23-37, 134-154 |
| P2 | Web address: "not a valid web address"; more than 2,048 characters: "the address must be at most 2048 characters"; the bot has no `web_fetch`: "this bot cannot fetch web addresses". | I 96-103 |
| P3 | The address must have been given: the rules allow `web_fetch` for the site, **and** it came from a search of this run, or its site is trusted in this run, or always allowed, or this run has passed a `web_fetch` of exactly this address. Else `<site> needs approval first; open the address with web_fetch, then save again`. Use `ctx.trust()` of TOOL-5. | I 39-56, 104-105 |
| P4 | Fetch: 15 s, 5 redirects, 10 MB, ports 80 and 443, the accept header at the cited line. Its error text is the reason. | G 49-66 |
| P5 | An id of a file the bot can reach (R1 with `artifacts`): at most 10 MB. Else a path on the computer, when the bot has `read_file`; else "no chat file with that artifactId"; cannot be read: "could not read a chat file with that artifactId or a computer file at that path". | I 108-131 |
| P6 | Then `page_picture`: "the picture is larger than 10 MB", "only PNG, JPEG, GIF or WebP pictures can be shown", "the picture could not be read". All reasons together: `{error: "Some images could not be added; nothing was saved.", problems: ["Image <name>: <reason>."], unchanged: true}`. | I 145-148; S 465-472; G 20-47 |
| P7 | Files are stored before the transaction, once per hash, not when the page already has the hash; files the transaction did not use are removed afterwards, also after an error. A picture that went missing in between is an error of the save. | I 176-256 |

## Transactions and order

Grants and accounts for the signals of W8 are visible only with the system settings (PAG-1 `signals.rs`). W6: page row first (update or insert), then the pin lock, then images, then the version. The run's lease is checked through `begin_write`. The picture downloads, the check and the files happen before it.

## Build steps

1. `text_edits.rs`, `diff.rs` with unit tests. 2. `list.rs`, read, R6. 3. `bot_saves.rs` (W6, W7). 4. `images.rs`. 5. `save.rs`. 6. `shared.rs` as `prepare`. 7. Registration.

## Acceptance tests

1. List: search with `%`, order with equal times, cursor, end by text length (R3).
2. Reach: page of another bot, of a group, of a private member from another chat: not found, not listed (R1).
3. All texts of R4, R5, R8, R9; overlapping `aa` in `aaa` is twice.
4. New page: rows, one card, pin, signal to the owner only (W6 to W9).
5. Private page changed: version 2, same title after a rename made in between (W6).
6. Link page, mode ask: run waits, one card, lines as expected, nothing saved (H3, H4).
7. Approved: saved once with the shown version; a second replay saves nothing (H6).
8. Approved, but a version was saved meanwhile, or sharing changed from people to link: W1 (W6).
9. Model sends `approvedVersion`: ignored, a card appears (H1).
10. Page becomes shared between the check and the save of an unapproved change: not saved (W6).
11. Change too long for a card: text of H5, no card.
12. "Never ask": a shared page is saved without a card.
13. Two saves at once: one version 2, one W1.
14. Routine: first save posts a card, the second none (W9).
15. Secret in source, in a picture address, in the title (W3); no secret in card, row or log.
16. Live binding to a tool that writes, to a read tool, with no list (W4).
17. Picture from an address never opened, from a search result, after an approved `web_fetch`, with a site block (P3).
18. Picture: file of another chat, too large, not a picture; two names with one hash; file removed after W1 (P5 to P7).

## Traps

- The visibility is part of the `WHERE` of the update. Reading it before is not enough: sharing does not change the version.
- `pageId` given as an empty string counts as not given (`argumentGiven`).

## Open points

- Reading a picture from the bot's computer needs the file read of the computer tools. Until it is in main, a path gives P5's last text.
