# CON-28 · The picture an approved plugin's makers can share

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-22 (share page, lookup of the row), PAG-5 (helper process, needs the owner's yes) |
| Grade | A |
| Size | about 350 new lines without tests |
| Files you may create or edit | `crates/adapters/src/plugin_share.rs`, `crates/page-kit/…` and `render-helper/…` for one operation, `bins/api/src/plugin_submission_routes.rs` (one route), `bins/api/tests/plugin_share.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod plugin_share;` |

## Scope

`GET /api/v1/plugin-submissions/{id}/share.jpg`, only for deployments with `PLUGIN_SHARE_CARDS_URL`.

## Today in Rust

Nothing. No image library is in the workspace, and none is added: the picture is made in the helper of PAG-5, which already carries `sharp`.

## Contract

New helper operation, in the form of PAG-5's table: `share_card({background, font, fontName, name, x, y, width, height, color}) -> JPEG bytes`; background and font are bytes.

## Behaviour

`I` = apps/api/src/integrations/plugin-share-image.ts.

| Id | Rule | TS |
|---|---|---|
| P1 | The route exists only if the variable is set; the row must be approved with `pinnedSource`; else 404. | apps/api/src/integrations/plugin-submissions.ts:575-587 |
| P2 | The variable points to JSON: `font` (address), `fontName` (not empty), `cards` (at least one: `background`, whole numbers ≥ 0 `x`, `y`, `width`, `height`, `color` `#rrggbb`), `badges` (`image`, `link`, `alt`; default empty). | I:13-31 |
| P3 | JSON, font and all backgrounds are loaded once per process, 15 s each, at the first request; callers at the same time share the load. A failed load is not kept. | I:36-77 |
| P4 | Card number = first byte of SHA-256 of the row id, modulo the number of cards. The same plugin always gets the same card. | I:88-90 |
| P5 | Name escaped (`& < >`), drawn in `color` with the font, fitted into `width`×`height`, wrapped at words; placed at `x`, and vertically centred in the box: `y + round((height − text height) / 2)`. JPEG quality 88. | I:83-115 |
| P6 | Finished pictures are kept, at most 200, the oldest goes first; callers at the same time share one drawing; a failure is not kept. Key: address, id, name. | I:118-132 |
| P7 | Answer 200, `content-type: image/jpeg`, `cache-control: public, max-age=86400`. | plugin-submissions.ts:588-592 |
| P8 | Helper unavailable or load failed → 503 `{"error":"Try again in a moment."}`, `cache-control: no-store`. TS answers 500 there. | new |

The addresses in P2 come from the deployment's operator, not from users; the normal HTTP client is right, with a limit of 10 MiB per file.

## Build steps

1. Helper operation with the cited code, unchanged. 2. `plugin_share.rs` with loader and cache, generic over the renderer trait. 3. Route.

## Acceptance tests

1. P4 for three ids against values from TS. 2. P3: failed load, then a good one. 3. P6: 201 names; ten callers at once draw once. 4. P1 without the variable, for a rejected row, for an unknown id. 5. With Node present: a picture of the size of the background, JPEG signature. 6. P8 with a renderer that is unavailable.

## Traps

- The text renderer reads its font from a file: the helper may read only its own folder (PAG-5 H9). Let the operation write the font into a folder it is allowed to use, or pass it through the library's memory interface; decide with PAG-5's permission list and say which in the close-out.

## Open points

- Without the owner's yes to PAG-5 this package waits. Nothing else depends on it.
