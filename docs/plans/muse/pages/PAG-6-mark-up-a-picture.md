# PAG-6 · Draw marks on a picture

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-4 (storing, names, limits), PAG-5 (`mark_up`) |
| Grade | **B** |
| Size | 1 procedure; about 250 new lines without tests |
| Files you may create or edit | create `bins/api/src/artifact_markup.rs`, `bins/api/tests/pg_artifact_markup.rs`; edit `bins/api/src/artifacts_pg.rs` (`mark_up`, `validate_marks`, the constructor) |
| Shared lines | `bins/api/src/lib.rs`: `mod artifact_markup;` · `bins/api/src/app.rs`: the shared `Arc<dyn Render>` given to the files service |

## Scope

`artifacts/markUp`: a copy of a picture with the person's marks drawn on it, as a new file in the same chat. The original stays.

## Today in Rust

`bins/api/src/artifacts_pg.rs` `mark_up` (791-864) does all checks and stores a **copy without the marks**, and refuses GIF. `validate_marks` exists in the same file: compare it with M1 to M3. Everything after the checks is `stage_and_insert(…, standalone = true)` from PAG-4.

## Tables

`artifacts` as in PAG-4. The copy has `standalone` = true: it takes no part in versions.

## Behaviour

`K` = `apps/api/src/content/artifact-markup.ts`.

| Id | Rule | TS |
|---|---|---|
| M1 | 1 to 20 marks. All positions are fractions from 0 to 1 of the picture as it is shown (after its rotation flag). Unknown keys are refused. | packages/contracts/src/artifacts/image-markup.ts |
| M2 | Kinds: a free line with 2 to 500 points; a box with `from` and `to`; a pin with `at`. | the same file |
| M3 | Invalid input: the generic validation answer. | the same file |
| O1 | Order: chat found and `expectedThreadId` compared → replay of the nonce → O2 → original found → O3 → O4 → slot → picture read → drawn → stored. | apps/api/src/routes/content.ts:111-125; K 80-126 |
| O2 | With `MAX_ATTACHMENTS_PER_MESSAGE` below 2: 400 "This deployment allows one attachment per message." | K 85-87 |
| O3 | The original is a visible, not hidden file of this bot (no group) or group: otherwise 404. If it belongs to a private chat whose member is not the chat's present private member: 409 chat-moved (PAG-4 S2). | K 88-95 |
| O4 | Original not JPEG, PNG, WebP or GIF: 400 "Only a picture can be marked up." **A still GIF is allowed.** | K 96-97 |
| O5 | At most 4 drawings at once in the process; the others wait in order. A waiting call holds no picture in memory and leaves the queue when its caller goes away. | K 21-55, 98-110 |
| O6 | Picture errors are 400 with the helper's text: "An animated picture can't be marked up.", "This picture can't be marked up.", "This picture is too large to mark up." | K 110-113; packages/adapters/src/media/image-markup.ts:153-206 |
| O7 | Size limit of the result = the upload limit (PAG-4 M6). PNG and WebP keep their type up to 25 million pixels and the limit; everything else becomes JPEG. The type of the answer comes from the helper. | image-markup.ts:12-17, 175-206 |
| O8 | Name: original without its last extension, or "picture" when nothing is left, + `-marked` + the extension of the **new** type, cut to 255 in total. `.png` alone gives `picture-marked.png`. | K 114-119 |
| O9 | Type checks of PAG-4 do not run again; `description` is null; the nonce is stored. | K 116-126 |
| O10 | The helper is unavailable: 503 `SERVICE_UNAVAILABLE` "The picture could not be marked up. Try again." Nothing is stored, so a retry with the same nonce works. | new |

## Access

As `artifacts/create`: members who can see the chat. Others 404.

## Transactions and order

The drawing happens outside any transaction. The private member is checked again inside the saving transaction (PAG-4 S3), so a chat that changed while the picture was drawn gets 409 and no file.

## Build steps

1. `artifact_markup.rs`: `MarkupSlots` (a `tokio::sync::Semaphore` with 4 permits is fair) and `marked_name(original, mime)`.
2. Change `mark_up`; remove the copy without marks and the GIF refusal.
3. Pass `Arc<dyn Render>` from `app.rs`. In memory mode keep today's behaviour.

## Acceptance tests

With `FakeRender`, except case 1.

1. With the real helper: the marked picture has another hash, the same size, and the pixel under a box line has changed; the original's bytes are the same. (skipped without Node)
2. Order O1: wrong thread before replay; replay after the original was removed still answers; limit 1 refuses.
3. Each text of O2, O4, O6, O10; after each no row and no file.
4. GIF: still passes, `name.gif` becomes `name-marked.jpg` when the helper answers JPEG. (O4, O8)
5. Names: no extension, only an extension, 255 characters, a character of two UTF-16 units at the cut. (O8)
6. Ten calls, four drawings at once at most; a waiting caller that goes away leaves the queue. (O5)
7. Two equal calls at once: one file. (PAG-4 S2)
8. The private member changes while the fake helper waits: 409, no file left.
9. 0, 1, 20, 21 marks; 1, 2, 500, 501 points; −0.01 and 1.01; an unknown kind. (M1, M2)
10. Other member's private picture, other space, file of another bot: 404.

## Traps

- The picture must be read after the slot is held, not before: four large pictures are the memory budget.
- `rsplit_once('.')` is not the TypeScript rule for a name that ends in a dot: `\.[^.]+$` needs at least one character after the dot.

## Open points

None.
