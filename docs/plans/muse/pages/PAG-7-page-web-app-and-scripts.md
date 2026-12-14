# PAG-7 · Page as a web app: manifest and icons; the viewer's scripts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-1 (`pages_pg`, `owned`), PAG-2 (`WindowCounter`), PAG-5 (icons, runtimes) |
| Grade | **B** |
| Size | 5 HTTP routes; about 400 new lines without tests |
| Files you may create or edit | create `bins/api/src/pages_pg/web_app.rs`, `bins/api/src/script_assets.rs`, `bins/api/src/conditional_request.rs`, `bins/api/tests/pg_page_web_app.rs`, `bins/api/tests/script_assets.rs`; edit `bins/api/src/pages_pg/mod.rs` (module and route lines) |
| Shared lines | `bins/api/src/lib.rs`: `mod script_assets;`, `mod conditional_request;` · `bins/api/src/app.rs`: merge the script router (also in memory mode) |

## Scope

`GET /api/v1/pages/{pageId}/app.webmanifest`, `GET /api/v1/pages/{pageId}/app-icon/{file}`, `GET /api/v1/assets/mermaid.js`, `GET` of the two viewer runtimes.

Not in it: the installed page app with its token (PAG-9); the pages `/page/{id}` and `/page/{id}/print` (web client).

## Today in Rust

None of the five routes exists (search `webmanifest` and `mermaid` in `bins/` and `crates/`). PAG-4 writes an `if-none-match` check; if PAG-4 is in main, move it to `conditional_request.rs` and use it from both.

## Tables

`pages`: `id, spaceId, userId, title, icon, iconColor`. Read only.

## Behaviour

`W` = `apps/api/src/content/page-web-app.ts`, `P` = `packages/contracts/src/artifacts/page-apps.ts`, `S` = `apps/api/src/http/script-assets.ts`.

| Id | Rule | TS |
|---|---|---|
| W1 | The caller is the signed-in person of the request's session, in the space named by the query `space`; without it in the session's own space. A space the person is not an active member of: as signed out. | W 41-42 |
| W2 | Not signed in: 401 `{"error":"Unauthorized"}`. | W 42 |
| W3 | The page must be the caller's own in that space: otherwise 404 `{"error":"Not found"}`. A reader with a grant gets 404 too. | W 43-50 |
| W4 | W2, W3 and every refusal carry `cache-control: no-store` and `referrer-policy: no-referrer`. A served manifest or icon has `cache-control: private, max-age=300` and the same referrer rule. | W 19-21 |
| W5 | Manifest, keys in this order: `id`, `name`, `short_name`, `start_url`, `scope`, `display`, `background_color`, `theme_color`, `icons`. `id` and `scope` = `/page/<id>`, `name` and `short_name` = the title, `start_url` = `/page/<id>?space=<space>`, `display` = `standalone`, both colours `#0A0A0A`. Type `application/manifest+json; charset=utf-8`. | W 62-81; P 41-54; packages/ui-tokens/src/index.ts `webDarkOverrides.background` |
| W6 | Icons in the manifest: `192` (any), `512` (any), `maskable-192` (maskable), `maskable-512` (maskable), each `{src, sizes: "NxN", type: "image/png", purpose}`; `src` = `/api/v1/pages/<id>/app-icon/<name>.png?space=<space>`. | W 56-76; P 66-81 |
| W7 | Page id and space are escaped as `encodeURIComponent` does. | P 41-81 |
| I1 | Order: caller, page, file name, limit, drawing. A name that does not end in `.png` or is not `180`, `192`, `512`, `maskable-192`, `maskable-512`: 404. | W 85-90 |
| I2 | More than 120 icon requests of one person in a minute, over all pages: 429 `{"error":"Too many requests"}`, `retry-after: 60`. The requests that are refused count as well. | W 91-95 |
| I3 | `180` and the two `maskable` names are drawn with the shape `full`, the others with `plate`. | P 66-72; W 96 |
| I4 | Icon unknown or null → the helper draws `sparkles`; no colour → the fixed colour of the page id. Both are decided in the helper. | packages/page-kit/src/app-icon.ts:18-38 |
| I5 | The helper is unavailable: 503 `{"error":"The icon could not be drawn."}`, `no-store`, `retry-after: 5`. | new |
| S1 | `/api/v1/assets/mermaid.js`: ETag `"mermaid-<version>"`, `cache-control: public, max-age=86400`. | S 13, 30-38 |
| S2 | The runtimes at `PAGE_RUNTIME_PATH` and `CHART_RUNTIME_PATH` (`/api/v1/assets/page-runtime.js`, `/api/v1/assets/chart-runtime.js`): ETag `"page-runtime-<h>"`, `"chart-runtime-<h>"`, h = the first 22 characters of the base64url SHA-256 of the bytes; `cache-control: public, no-cache`. | S 43-60; packages/core/src/computers/artifact-sandbox.ts:38-39 |
| S3 | All three: no session needed, same bytes for everyone, `x-content-type-options: nosniff`, `content-type: text/javascript; charset=utf-8`. `if-none-match` that fits: 304 with the headers but without the type and the body. | S 63-76 |

## Access

| Route | Who |
|---|---|
| manifest, icons | the page's owner, signed in, in the page's space |
| scripts | everyone, also signed out |

A cookie session is meant here: the browser itself asks for the manifest. A bearer token of a signed-in client works in the same way. A public API key or a page app token does not.

## Transactions and order

One short read transaction with the tenant context. It is closed before an icon is drawn.

## Build steps

1. `conditional_request.rs`: `matches_if_none_match(header, etag)` (`apps/api/src/http/conditional-request.ts:2-8`): `*`, weak tags, lists, commas inside quotes. Unit tests.
2. `script_assets.rs`: the bytes from PAG-5, ETags computed once (`OnceLock`).
3. `web_app.rs`. The manifest is a struct with fields in the order of W5.

## Acceptance tests

1. Manifest of a page named `A "quoted" title` in full, compared as text. (W5, W6)
2. A person with two spaces: with `space` of the page's space 200; without it, from the other space's session, 404; a space they left: 401. (W1-W3)
3. Reader with a grant, member of the same space, signed out: 404, 404, 401, each with the headers of W4.
4. Five icon names with the size the fake helper was asked for and the shape; `192`, `192.jpg`, `64.png`, `constructor.png`: 404 without a helper call. (I1, I3)
5. The 121st request in a minute: 429; another person still 200; the next minute 200. Use the test clock of `WindowCounter`. (I2)
6. Helper unavailable: I5; the manifest still works.
7. Scripts: first answer, 304 with `"x", W/"<tag>"`, 200 after another tag; the bytes hash to the ETag; signed out; memory mode. (S1-S3)
8. Deleted page, other space's page id: 404.

## Traps

- The route has `{file}` with a dot; match the whole segment and check the ending by hand.
- `Cache-Control: private` is only for served answers. A cached 404 would hide the icon after the page got its owner's session back.
- The API's general security headers may already set `referrer-policy` or `x-content-type-options`: there must be one value, not two.

## Open points

None.
