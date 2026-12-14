# PAG-5 · The render helper: page compile, pictures, plots and readable text

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | **the owner's yes to option A below** (recorded as an ADR before the run). No other package |
| Grade | **B** (a child process, outside input). Deep review after the run |
| Size | 0 procedures; about 900 new Rust lines and 350 new TypeScript lines without tests, plus copied sources |
| Files you may create or edit | create `render-helper/**`, `crates/page-kit/src/{live,icons,client,process,protocol,ops}.rs`, `crates/page-kit/tests/helper.rs`, `docs/adr/00NN-render-helper.md`, `docs/reports/<date>-render-helper-packages.md`; edit `crates/page-kit/src/lib.rs`, `crates/page-kit/Cargo.toml` (only crates that the workspace already uses: `tokio`, `serde_json`, `sha2`, `base64`), `RUNBOOK.md`, `.env.example` |
| Shared lines | none |

**Before the run** the coordinator installs the pinned npm packages (the executor has no network) and writes the vetting report.

## Scope

One library, `rakazo-page-kit`, that gives the API and the worker everything TypeScript does today with JavaScript or native image packages. Later packages call typed functions and do not know that a process is behind them.

Not in it: any route, procedure or tool; the sandboxed viewer (web client); the browser computers.

## The decision

TypeScript compiles a page with `sucrase` 3.35.1 at save time and reads the same parser's tokens for its checks (`packages/page-kit/src/validate.ts:5-9`). The result is stored (`page_versions.code`); **no read compiles**. Pictures go through `sharp` 0.35.5, plots through `@observablehq/plot` 0.6.19 and `sharp`, articles through `jsdom` 30.1.3 and `@mozilla/readability` 0.6.0. The Rust workspace has no crate for any of these.

| Option | For | Against |
|---|---|---|
| **A. Helper process** running the unchanged TypeScript on Node 24, behind a Rust trait | same code, same messages, same bytes; one answer for five jobs; a crash or a memory bomb stays in the child; replaceable one operation at a time | Node stays in the image for the API and the worker; one more process to watch |
| B. JavaScript engine inside Rust (QuickJS, Boa) | no Node | covers only the compile and the plots' SVG; pictures and articles stay open; one or two new crates |
| C. Rust compilers (SWC, Oxc) and Rust image crates | no JavaScript | other tokens, other error texts, other output code; the 476 lines of checks must be written again on another tree; pictures differ in every byte; many new crates |
| D. Port sucrase by hand | no dependency | about 10,000 lines of parser to own |

**Recommendation: A.** The checks and their texts are what a bot repairs its page with, and the plot guide and 30 chart forms are a library of their own. Everything else in this file assumes A. After the switch, single operations can move to Rust (picture scaling first) without touching a caller.

## Operations

Binary data travels as bytes, not as base64.

| Function | Input → output | TypeScript it runs |
|---|---|---|
| `check_page(source)` | `Passed{code, abilities, warnings}` or `Failed{errors}` | `packages/page-kit/src/validate.ts` `checkPageSource` |
| `viewer_code(source)` | text, also for a page that cannot compile (code that throws) | `compile.ts:105-113` `pageViewerCode` |
| `app_icon(id, icon, color, size, shape)` | PNG | `app-icon.ts:26-50`; `packages/adapters/src/pages/page-app-icon.ts:4-18` |
| `page_picture(bytes)` | `{bytes (WebP), hash, width, height}` or a reason text | `packages/adapters/src/pages/page-image.ts:8-47` |
| `mark_up(bytes, marks, max_bytes)` | `{bytes, mime}` or a message for the person | `packages/adapters/src/media/image-markup.ts:71-206` |
| `model_picture(bytes, mime)` | `{bytes, mime}` or none | `packages/adapters/src/media/tool-result-image.ts:9-159` |
| `edit_picture(bytes, mime)` | `{bytes, mime}`, upright; GIF → PNG of the first frame | `packages/adapters/src/runs/tools/run-tools-files.ts:225-249` |
| `site_icon(bytes)` | 64 px PNG or none | `packages/adapters/src/web/favicon.ts:237-257` |
| `plot(spec, data)` | `{svg, png, spec (normalised)}` or an error text | `packages/core/src/plot/plot-spec.ts:323, 451, 569`; `packages/adapters/src/tools/plot-tool.ts:6-13` |
| `plot_catalog(search)` | JSON | `packages/core/src/plot/` `searchChartCatalog` (285) |
| `web_text(bytes, content_type, url)` | `{title, text}`; finds the character set, then the article, else the plain strip | `packages/adapters/src/web/web-ssrf.ts:139-172`; `packages/adapters/src/providers/web/keyless-http/keyless-http-web.ts:198-348` |
| `decode_text(bytes, content_type)` | text | `web-ssrf.ts:139-172` |
| `search_results(bytes, content_type, max)` | list of `{title, url, snippet}` or `Challenge` | `keyless-http-web.ts:152-196` |
| `icon_links(html, page_url)` | addresses in order | `packages/adapters/src/web/favicon.ts:181-227` |
| `registrable_domain(host)` | name or none, official suffixes only | `packages/core/src/primitives/egress.ts:22-47` (package `tldts`) |
| `mail_text(html, omit_selector)` | `{original_text, text, filtered_text}`, for the incoming mail package of another plan | `keyless-http-web.ts:234-278` |

Not operations but files made at build time and compiled into Rust with `include_bytes!`: `page-runtime.js`, `chart-runtime.js` (`runtime-build.ts:9-36`, options unchanged), `mermaid.min.js` with its version, `page-kit-guide.txt` (`PAGE_KIT_GUIDE`), `plot-guide.txt` (`PLOT_TOOL_GUIDE`), `icon-names.json`.

Written in Rust, because requests need them without a process: `live_bindings(source)` (`compile.ts:26-86`, L1 to L5 below) and `is_page_icon(name)` (`icon-names.ts`).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| H1 | `trait Render: Send + Sync` with one async method per operation; `HelperRender` is the real one, `FakeRender` (behind `test-support`) answers fixed values for other packages' tests. | new |
| H2 | Start on first use: `node <RENDER_HELPER_PATH>`, default `render-helper/dist/main.mjs` beside the binary. The executable is `RENDER_HELPER_NODE`, default `node`. The path comes from the environment of the service only. | new |
| H3 | The child gets an **empty environment** except `PATH`, `LANG=C.UTF-8`, `TZ=UTC` and `NODE_ENV=production`. No secret is ever an argument, a variable or part of an input other than the page source or picture itself. | new |
| H4 | stdin and stdout carry frames: 4 bytes length (big endian) of a JSON header, the header, then the payloads whose lengths the header names. Header in: `{"id", "op", "args", "parts":[n…]}`. Header out: `{"id", "ok", "value" or "error", "parts":[n…]}`. A header is at most 1 MiB, a frame at most 64 MiB. Anything else on stdout ends the child. stderr goes to the log, cut to 2,000 characters a minute. | new |
| H5 | One call at a time per child; `RENDER_HELPER_PROCESSES` children, 1 to 8, default 2, started when all are busy. Waiting calls queue first in, first out, at most 64; the 65th gets `Busy`. | new |
| H6 | Limits per call: 10 s for `check_page`, `viewer_code`, `app_icon`, `site_icon`, `icon_links`, `search_results`; 30 s for the others. Past it, or when the caller goes away, the child is killed and replaced. Node runs with `--max-old-space-size=512`. | new |
| H7 | Outcomes: `Ok`, `Rejected(text)` (the input is at fault; the text is TypeScript's own), `Unavailable` (no Node, start failed twice in 30 s, time, crash, `Busy`). A crash is not repeated: the same input would crash again. | new |
| H8 | A child is replaced after 500 calls or when its memory passes 700 MB between calls (`/proc/<pid>/statm`; on other systems only the count). | new |
| H9 | The child does not open files or connections after its start. On Linux it runs with Node's permission flags: read access to its own folder only, no child processes, no workers; native add-ons allowed for the picture library. Check the exact flag names in the documentation of the pinned Node version. | new |
| H10 | Shutdown: close stdin, 2 s, then kill. A dead parent closes stdin, and the child exits by itself. | new |
| H11 | The service starts without the helper. Every call then answers `Unavailable`; one `error` line is logged at the first call and the readiness answer does not change. | new |
| L1 | `live_bindings`: a comment at the very start (optional BOM, white space) `/* page-sources` + line end + JSON + `*/`, not `/**`. No such comment, or JSON that is not an object → none. | compile.ts:26, 32-43 |
| L2 | Invalid JSON → "The page-sources comment at the top of the page is not valid JSON." | compile.ts:38 |
| L3 | An entry counts when it is an object with its own key `live`. Id longer than the limit → `Source id "<first 20>…" is longer than <limit>.`; a wrong shape → `Source "<id>": live must be {"tool": string, "args"?: object, "refreshSeconds"?: whole number of seconds}.`; args over the byte limit → `Source "<id>": live args are over <limit> bytes.` | compile.ts:45-63; packages/contracts/src/artifacts/page-live.ts:1-85 |
| L4 | Too many → `A page declares at most <limit> live sources.` Checked last. | compile.ts:75-77 |
| L5 | Entry order = JavaScript key order: whole-number keys ascending first, then the rest as written. It decides which error is reported first. | compile.ts:71-74 |

## Build steps

1. ADR with the table above, its status "accepted" with the owner's date, and the package report (latest versions, advisories, licences of `sucrase`, `sharp`, `jsdom`, `@mozilla/readability`, `@observablehq/plot`, `d3-dsv`, `react`, `react-dom`, `lucide-react`, `mermaid`, `tldts`, `esbuild`). Versions stay those of the TypeScript lock file.
2. `render-helper/`: `package.json` with exact versions and a lock file; `src/vendor/` with the files named above and what they import, copied unchanged from the TypeScript repository with a `SOURCE.md` (repository, commit, list of paths, licence); `src/main.ts` (frames, dispatch), `src/operations.ts` (one thin function per row); `build.mjs`, which bundles with the pinned `esbuild` and writes `dist/`. `dist/*.js`, guides and `icon-names.json` are committed, so a Rust build needs no Node. The helper bundle itself is built in the image.
3. Golden files: `render-helper/make-golden.mjs` runs the **TypeScript** functions on the inputs of their own tests (`compile.test.ts`, `validate.test.ts`, `packages/core/src/plot/plot-spec.test.ts`, `image-markup.test.ts`, `tool-result-image.test.ts`, `favicon.test.ts`) and writes `crates/page-kit/tests/golden/*.json`.
4. `protocol.rs` (pure, unit tests for split and joined frames), `process.rs`, `client.rs`, `ops.rs`.
5. `live.rs`, `icons.rs` with their golden cases.
6. `RUNBOOK.md`: what the process is, how to see and stop it, what fails without it.

## Acceptance tests

`crates/page-kit/tests/helper.rs`; tests that need Node are skipped with a printed line when `node` or `dist/main.mjs` is missing, and the close-out says so.

1. Every golden case of `check_page`: same code, abilities, warnings, errors in the same order.
2. A page of 262,145 bytes: "The page is 262145 bytes; the limit is 262144. Move data out or split the page."
3. Pictures: rotated JPEG comes out upright; 1,601 px edge scaled; broken file and SVG give their texts. Sizes and types are compared, not bytes.
4. Marks, plots (SVG text equal to the golden one), icons of all five sizes have the right dimensions.
5. `live_bindings`: all texts of L2 to L4, `/**` ignored, BOM, CRLF, whole-number keys.
6. A call that loops: killed at its limit, `Unavailable`; the next call succeeds.
7. `kill -9` of the child between and during calls; only the running call fails.
8. 100 calls at once with two children: all answered in queue order per child, never more than two processes; with a full queue the 65th waiting call gets `Busy`.
9. A frame with a length of 2 GiB, text on stdout, a wrong id: child replaced, no large allocation.
10. The child's environment, read through a test operation, holds only the names of H3, with a marked variable set in the parent.
11. Dropping the parent ends the child within 3 s.
12. No Node at the configured path: `Unavailable` fast, the second call within 30 s does not start anything.

## Traps

- `sharp` shares a thread pool and a cache: keep its defaults from the TypeScript files, since they set limits on purpose.
- Plot pictures contain text. The fonts come from the system; the image needs the same font packages as the TypeScript image, or labels become boxes.
- `jsdom` must be created exactly as in the cited lines, which load no resources and run no scripts.
- Do not parse the helper's text to find out what kind of error it was: use the `ok` flag and the operation's own result type.

## Open points

- `include_bytes!` of the runtimes adds several MB to the API binary. If that is unwanted, read them from `dist/` at start and keep the same ETag rule (PAG-7).
- The Node version of the production image and how the image is built are not visible in the Rust repository.
