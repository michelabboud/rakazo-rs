# PAG-12 · Reading the public web: safe client, search services, fallbacks (library)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-5 (`web_text`, `decode_text`, `search_results`), CON-3 (`PinnedDns`, `is_public`, `is_blocked_hostname` as `pub(crate)`; the MCP session for two services) |
| Grade | **B** (addresses chosen by a model or a web page). Deep review after the run |
| Size | 0 procedures; about 1,200 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/web/{mod,safe_fetch,limits,provider,json_search,keyless,parallel,keenable,fallback,factory,fake}.rs`, `crates/adapters/tests/web.rs`; edit `.env.example` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod web;` |

## Scope

A GET client for addresses that a person, a bot or a page chose; seven search and reading services behind one trait; the order in which they stand in for each other. Nothing is connected to a tool yet (PAG-13, PAG-14).

Not in it: `safe_http.rs` for webhooks and paid services, which stays as it is; the MCP client (CON-3).

## Today in Rust

- `crates/adapters/src/safe_http.rs`: one request, HTTPS only, no redirect, no headers in the answer. Reuse its address checks, its resolver trait `ResolveHostname` and the pinned DNS.
- `crates/adapters` has no web service. `rakazo_core` retry helpers: search `parse_retry_after` before writing one.
- `scraper`, `encoding_rs`, `psl` are not in `Cargo.lock` and are not needed: PAG-5 does that work.

## Configuration (names only)

`WEB_PROVIDER` (comma list), `WEB_SEARCH_API_KEY`, `WEB_SEARCH_URL`, `PARALLEL_API_KEY`, `KEENABLE_API_KEY`. Keys go into a type whose `Debug` prints nothing of them.

## Behaviour

`W` = `packages/adapters/src/web/web-ssrf.ts`, `K` = `packages/adapters/src/providers/web/keyless-http/keyless-http-web.ts`, `F` = `packages/adapters/src/web/web-fetch-fallback.ts`, `T` = `packages/adapters/src/web/web-provider-factory.ts`, `J` = `packages/adapters/src/web/json-web-search.ts`, `M` = `packages/adapters/src/web/web-limits.ts`.

### The client `fetch_web(url, options)`

| Id | Rule | TS |
|---|---|---|
| C1 | Checks of an address, in this order, each with its text: cannot be read → "URL is invalid"; other scheme → "Only http: and https: URLs are allowed"; user or password → "URL must not contain credentials"; `allowed_ports` given and the port not in it → "URL port is not allowed"; internal name → "URL targets a private or internal host"; no address or **any** address that is not public → "URL resolves to a private address". | W 70-118, 440-444 |
| C2 | The connection uses the checked addresses only (pinned). The check runs again for **every** redirect hop. | W 238-259, 303-322 |
| C3 | GET, headers: `user-agent` (default `Rakazo/0.1 (+https://github.com/elie222/rakazo)`), `accept: text/html,application/xhtml+xml,application/xml;q=0.9,text/plain;q=0.8,*/*;q=0.5`, then the caller's. No cookies, no referrer. | W 25, 324-337 |
| C4 | Status 300 to 399: at most `max_redirects` (default 5), else "Too many redirects"; no `location` → "Redirect missing Location header"; the next address is read relative to the present one; the caller's own headers go along only to the same origin. | W 339-363 |
| C5 | `allow_redirect(next)` says no → refused like C1, "Redirect leaves the allowed site". The text never contains the address. | W 349-354 |
| C6 | Any other status outside 200 to 299: "Request failed: HTTP <n>", with the status and the waiting time of `retry-after` (seconds or a date, 0 to 5 minutes). | W 365-368; packages/core/src/primitives/retry-policy.ts:24-32 |
| C7 | `max_bytes` (default 5 MiB): declared or real length above it → "Response is too large". With `truncate` the first `max_bytes` are the answer. | W 370-378, 397-438 |
| C8 | One limit (default 15 s) for all hops, the body and the closing. The caller's own stop signal ends it as well. Both must be told apart: time up is `Timeout`, the caller's stop is not an error of the site. | W 261-301, 446-455 |
| C9 | Answer: final address, status, bytes, `content-type`. | W 380-386 |
| C10 | A refused address is a security event `egress.refused` with the host name (253 characters at most) and the reason; offer it as a callback, like CON-3 A9. | packages/adapters/src/network/network-address.ts:111-119 |

### Limits

| Id | Rule | TS |
|---|---|---|
| L1 | Numbers may come as number or as text. Results: default 5, 1 to 10, rounded down. Characters: default 8,000, 100 to 50,000. Not a number → the default. | M 1-21, 56-60 |
| L2 | Offset: not a number or ≤ 0 → 0; above 5,242,880 → "web_fetch can skip at most 5242880 characters." | M 23-31 |
| L3 | Window: text longer than `max` is cut to `max` UTF-16 units, never inside a character, and gets two line breaks and `[Content truncated; continue with offset <n>]`, or `[Content truncated; stopped at the read limit]` when the next offset is above the allowed one or nothing fitted. `truncated: true`. | M 33-54 |

### Own reading ("keyless-http", the default)

| Id | Rule | TS |
|---|---|---|
| K1 | Search: empty query → "query is required". GET `https://html.duckduckgo.com/html/?q=…`, 15 s, 1 MiB, agent text `Rakazo/0.1 (+https://github.com/elie222/rakazo; web tools)`. Status other than 200, or a challenge page without results → busy, "The web search service is unavailable. Try again later." | K 31-32, 98-114, 152-196 |
| K2 | Fetch, after the download with 15 s and 5 MiB: bytes that are PNG, JPEG, GIF or WebP → the picture itself, empty title and text. | K 116-130 |
| K3 | Another `image/…` type, not SVG → `<url> is an image in a format that cannot be read (<type>).`; bytes that start with `%PDF-` → `<url> is a PDF, which cannot be read as text.`; only white space → `Failed to fetch content from <url>`. | K 131-136 |
| K4 | `text/plain`, `text/markdown`, `application/json`, `…+json`: the decoded text, title "Untitled". Everything else: `web_text` of PAG-5. Then offset and L3. | K 137-148 |

### Search services with a key

| Id | Rule | TS |
|---|---|---|
| J1 | One request, 15 s, no redirect, 1 MiB: "Web search response is too large"; no JSON → "Invalid web search response"; busy status (408, 429, 5xx) → F1; other status → "Web search returned HTTP <n>". | J 47-80 |
| J2 | Results without a usable public http(s) address, with credentials or with an internal name are dropped. Title trimmed, empty → the address, at most 1,000; snippet at most 8,000. Then the first `max`. | J 81-100 |
| J3 | Brave: POST `https://api.search.brave.com/res/v1/llm/context`, header `X-Subscription-Token`, body `{"q","maximum_number_of_urls"}`; `grounding.generic[]` with `url, title, snippets[]` joined by an empty line. No key: "Brave web search needs WEB_SEARCH_API_KEY"; wrong form: "Invalid Brave search response". | packages/adapters/src/providers/web/brave/brave-web.ts |
| J4 | Exa: POST `https://api.exa.ai/search`, `X-API-Key`, `{"query","type":"auto","numResults","contents":{"highlights":true}}`; `results[].highlights` joined. Texts as J3 with "Exa". | packages/adapters/src/providers/web/exa/exa-web.ts |
| J5 | Octen: POST `https://api.octen.ai/search`, `X-API-Key`, `{"query","count"}`; `code` must be 0, `data.results[].highlight`. Texts with "Octen". | packages/adapters/src/providers/web/octen/octen-web.ts |
| J6 | SearXNG: GET `WEB_SEARCH_URL` with `q` and `format=json`; the address must be http(s) without user, query or fragment: "SearXNG web search needs a valid WEB_SEARCH_URL"; `results[].content`; "Invalid SearXNG search response". The operator's own address may be private. | packages/adapters/src/providers/web/searxng/searxng-web.ts |
| J7 | These four read pages with K2 to K4. | J 39-40; T 60-67 |

### Two services over MCP

| Id | Rule | TS |
|---|---|---|
| P1 | Parallel, `https://mcp.parallel.ai/mcp`, 30 s, bearer `PARALLEL_API_KEY` when set. Search tool `web_search {objective, search_queries:[q]}`, with a key also the header `X-Parallel-Mcp-Config` as at the cited lines. Fetch tool `web_fetch {urls:[url], full_content:true}`. | packages/adapters/src/providers/web/parallel/parallel-web.ts:23-187 |
| P2 | Parallel's texts: "Invalid Parallel MCP response", `Parallel: <text, 1,000 at most, or "tool request failed">`, `Parallel page fetch failed: <kind or "no content">`, "Parallel returned an invalid page URL", "Parallel returned empty page content". | the same, 97-110, 138-215 |
| P3 | Keenable, `https://api.keenable.ai/mcp`, 30 s, header `X-API-Key` when set and `X-Keenable-Title: rakazo`. Tools `search_web_pages {query, max_results, output_format:"json"}`, `fetch_page_content {url, max_chars, output_format:"json"}`. It cannot skip: offset from 100,000 on → "Keenable can read the first 100000 characters of a page." | packages/adapters/src/providers/web/keenable/keenable-web.ts:24-128 |
| P4 | Keenable's texts like P2 with its name. An error text with `Retry after: <n>s` is busy for that time. | keenable-web.ts:120-184 |
| P5 | A page address is checked by C1 **before** it is sent to either service. Addresses in their answers must be http(s) without credentials. | parallel-web.ts:87-88; keenable-web.ts:111-112 |

### Choice and fallback

| Id | Rule | TS |
|---|---|---|
| T1 | `WEB_PROVIDER`: trimmed, lower case; empty, `keyless` → `keyless-http`. A comma list: first = main, the rest stand in, repeats once. Unknown: `Unknown web provider "<name>"`. More than one of Brave, Exa, Octen in a list: "Choose only one of Brave, Exa, or Octen per WEB_SEARCH_API_KEY". Both stop the start of the worker. | T 23-113 |
| T2 | One name only: Parallel and Keenable read a page directly (K) when they are busy; the others have no stand-in. | T 45-49, 82-110; F 34-47 |
| T3 | Several names: search tries them in order; reading tries their readers in order, the direct reader last, each once. | T 51-61; F 49-68 |
| F1 | Busy = 408, 429, 5xx. Text for 429 "The web service is rate limited. Try again later.", else "The web service is unavailable. Try again later." | F 10-22; retry-policy.ts:17-21 |
| F2 | A busy service is left out until its own waiting time, else 30 s, 5 minutes at most. With several names a "busy" answer counts for search and reading; a time limit only for the operation that had it. | F 88-132 |
| F3 | With several names a time limit also moves on to the next; with one name it does not. Any other error ends the attempt. | F 111-121 |
| F4 | The direct reader is never left out: a slow site says nothing about the next one. | F 122-123 |
| F5 | All left out: "All configured web providers are temporarily unavailable.", with the shortest waiting time. All tried: the last error. | F 143-149 |
| F6 | The log of a change has service id, kind and waiting time, never the query or address. | F 133-140 |

## Build steps

1. `safe_fetch.rs` (C1 to C10) on the CON-3 parts; tests against a local server through the test connection that `safe_http.rs` already has.
2. `provider.rs`: `trait WebProvider { id(); search(query, max, signal); fetch(url, max_chars, offset, signal) }`, `WebError::{Busy{text, retry_after}, Http{status, retry_after}, Timeout, Refused(text), Failed(text)}`.
3. `limits.rs`, `keyless.rs`, `json_search.rs` with the four services, `parallel.rs`, `keenable.rs`.
4. `fallback.rs` with a given clock; `factory.rs`; `fake.rs` behind `test-support`.

## Acceptance tests

1. Each text of C1, for the first address and for a redirect target; a name with one public and one private address is refused.
2. Five redirects pass, six do not; relative `location`; own headers dropped at another origin; `allow_redirect`.
3. Body: declared too long, too long in pieces, `truncate`, a body that never ends (C7, C8).
4. Stop by the caller in the middle of the body: ends at once, no busy state (C8).
5. L1 to L3 with `"7"`, `2.9`, `"x"`, an emoji at the cut.
6. Each row of K2 to K4; the search page cases come from the TypeScript test's own HTML.
7. Each service: request compared in full (method, address, headers without the key value, body), a good answer, a wrong form, no key.
8. MCP services through a fake session: normal, error text, retry text, offset limits; the page address is checked before any call is made.
9. `fallback.rs`: port the cases of `web-fetch-fallback.test.ts`.
10. `factory.rs`: every name, lists, repeats, the two start errors.
11. No key value in `Debug`, in an error or in a log line.

## Traps

- `http:` pages are allowed here; `safe_http.rs` refuses them. Do not loosen that file.
- `reqwest` follows redirects and uses the system's proxy by default: switch both off.
- The limits count UTF-16 units; "continue with offset" must match what the next call skips.

## Open points

- TypeScript can send its traffic through a proxy that checks addresses (`packages/adapters/src/network/proxy-dispatcher.ts`). `safe_http.rs` does not support it. Report it; do not add it here.
