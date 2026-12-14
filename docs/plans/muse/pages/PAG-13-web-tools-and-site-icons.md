# PAG-13 · Tools `web_search` and `web_fetch`; icons of linked sites

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-12, PAG-5 (`model_picture`, `site_icon`, `icon_links`, `registrable_domain`), TOOL-1, TOOL-36 (`rakazo_core::sites`) |
| Grade | **B** |
| Size | 2 tools, 1 procedure; about 600 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/web.rs`, `crates/adapters/src/model_picture.rs`, `crates/adapters/src/web/favicon.rs`, `bins/api/src/rpc_links.rs`, `bins/worker/tests/run_tool_web.rs`, `bins/api/tests/links_favicon.rs`; edit `bins/worker/src/run_tools/context.rs` (one field, see A3) |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `pub mod web;` and the registration line · `crates/adapters/src/lib.rs`: `pub mod model_picture;` · `crates/adapters/src/web/mod.rs`: `pub mod favicon;` · `bins/api/src/lib.rs`: `mod rpc_links;` · `app.rs`: merge its router · `pg_procedures.rs`: `links/favicon` |

## Scope

The two read-only web tools of a bot's run, the function that turns a picture into what a model can see (also used by `read_file` of the computer tools and by attachments), and `/rpc/links/favicon`.

Not in it: `service_call`; the browser of a computer.

## Today in Rust

No web tool. `links/favicon` is in memory in `bins/api/src/rpc_misc2.rs` (route list near 2122, domain rule 164-230 with a fixed list of suffixes). `crates/adapters/src/agent_runtime.rs` has the tool result with pictures; `ToolReply.images` is in TOOL-1.

## Behaviour

`D` = `packages/adapters/src/tools/builtin-services.tool-definition.ts`, `X` = `packages/adapters/src/web/web-tools.ts`, `I` = `packages/adapters/src/media/tool-result-image.ts`, `F` = `packages/adapters/src/web/favicon.ts`.

### Tools

| Id | Rule | TS |
|---|---|---|
| A1 | Names, descriptions and argument schemas exactly as defined; both `ReadOnly`, `Parallel`, always offered. The maximum of `offset` is 5,242,880. | D 8-46 |
| A2 | `web_search`: query trimmed, empty → `{"error":"query is required"}`; else `{"results":[{url,title,snippet}]}`. An error of the library → `{"error":"<its text>"}`, the run goes on. | X 5-25 |
| A3 | Every result address, in the form of `rakazo_core::sites::normalized_http_url` (TOOL-36), is remembered in the run as "came from the search index". TOOL-1's `RunToolState` gets `search_result_urls: BTreeSet<String>` for it, unless TOOL-5 has already made that field: then fill the one it reads. | packages/adapters/src/runs/tools/run-tools-integrations.ts:178-190 |
| A4 | `web_fetch`: address trimmed, empty → `{"error":"url is required"}`; else `{url, title, text, truncated}`. A picture → A5. Errors as A2. | X 28-52 |
| A5 | Picture result, `details = {url}`: not a known picture → `{…details, error: "This image is corrupt or in a format that cannot be read."}`; the run's model takes text only → `{…details, mimeType, error: "This is an image, and this bot's model cannot see images. Pick a vision-capable model to look at it."}`; cannot be decoded → the first text with `mimeType`. | I 41-50; packages/adapters/src/media/tool-result-image.prompt.ts |
| A6 | Good picture: text part = JSON of `{url, mimeType, width, height, scaledTo?: "<w>x<h>"}` (the **original** type and size; `scaledTo` only when it was made smaller), then the picture. Only the text part is stored. | I 51-65 |
| A7 | Both results count as outside content for the run (TOOL-1 T1-18), also when they failed. | packages/adapters/src/runs/tools/run-tools.ts:376-405 |
| A8 | The time limit and the stop of the run end the download. | X 17, 42 |

### `model_picture.rs`

| Id | Rule | TS |
|---|---|---|
| M1 | `detect_image(bytes)`: PNG, JPEG, GIF, WebP by their first bytes. | packages/adapters/src/media/image-mime-type.ts |
| M2 | `picture_for_tool(bytes)` → helper `model_picture`: longest edge 1,568, at most 50 million pixels, first frame, upright; PNG up to 1,500,000 bytes when the source is a PNG or has transparency, else JPEG 85, 70, 55, 40 on white until it is at most 3,932,160 bytes. | I 9-29, 94-159 |
| M3 | `picture_for_turn(bytes, declared)`: up to 3,932,160 bytes unchanged with the type found in the bytes, else the declared one; bigger: M2; bigger and unknown or not decodable: left out with one log line without the file name. | I 68-92 |

### `links/favicon {origin}` → `{icon, retry?}`

| Id | Rule | TS |
|---|---|---|
| V1 | `origin` must be an http(s) address with nothing but scheme and host, default port. Else `{icon: null}`. | F 119-135 |
| V2 | Asked is `<scheme>://<registrable domain>`: official suffixes only, not shared-host ones. An IP address stays itself. None → `{icon: null}`. The subdomain is never sent anywhere. | F 56-62, 133-134; packages/core/src/primitives/egress.ts:17-47 |
| V3 | Cache: 2,000 sites and 16 MiB of icon text, the least recently used go first; found 7 days, not found 1 day. A hit makes the entry new in the order, not in time. | F 18-25, 76-99 |
| V4 | Two calls for one site share one look-up. At most 4 look-ups at once; up to 32 wait, 2 s each; the rest, and those whose wait ran out, get `{icon: null, retry: true}`, which is not remembered. | F 13-15, 100-114, 416-450 |
| V5 | A look-up has 6 s in all. Page `/` first: 2.5 s, first 256 KiB, 3 redirects, ports 80 and 443. Its icon links in order (PAG-5 `icon_links`), then `/favicon.ico` of the origin where the page ended. At most 3 icons are fetched, 256 KiB each, `accept: image/png,image/x-icon,image/*;q=0.8`. | F 6-17, 137-178 |
| V6 | The first one that decodes: `data:image/png;base64,…`, 64 px. The declared type does not count. | F 170-176, 237-273 |
| V7 | Every failure is "not found", never an error to the caller. | F 104-110 |

## Access

`links/favicon`: every signed-in person; signed out 401. It needs no database and no space rows. The tools: the run only.

## Build steps

1. `model_picture.rs` with unit tests for M1 and the size limits.
2. `web.rs`: `register(registrar, deps)`; the provider is made once by `web::factory::from_env`.
3. `favicon.rs`: `FaviconResolver { favicon(origin) }` with clock, fetch and decode as parameters.
4. `rpc_links.rs`, connected in both modes; take the route out of the memory list of `rpc_misc2.rs` only if the coordinator agrees (T6 edits that file); otherwise mount before it.

## Acceptance tests

1. Both tools are offered with exactly the TypeScript schema (compare JSON with a fixture).
2. Search: results, empty query, service error; the normal form of two addresses is in the run state (A2, A3).
3. Fetch: text with offset; picture with a seeing model, with a text-only model, broken (A4-A6). The stored result has no picture data.
4. Run stopped during a download: the tool ends (A8). The run is marked as tainted after a failed fetch (A7).
5. Favicon: `https://a.b.example.co.uk` asks `https://example.co.uk`; `https://x.github.io` asks `https://github.io`; port, path, user part, `ftp:` → null without any request (V1, V2).
6. Cache: hit, expiry of found and not found, order of removal by count and by size (V3).
7. Forty calls for forty sites with a blocked fetch: 4 running, 32 waiting, 4 `retry`; after the block the waiting ones are served; nothing with `retry` is in the cache (V4).
8. Order of candidates; redirect to another host uses its `/favicon.ico`; a private address as icon link is skipped (V5).
9. Signed out: 401.

## Traps

- `retry` is left out when it is not true; do not send `false` or `null`.
- The picture limit of M3 is the raw size whose base64 form fits into 5 MiB.

## Open points

- Whether the run's model can see pictures: the context needs one boolean from the model choice. Take the name that TOOL-3 uses for it.
