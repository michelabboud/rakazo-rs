# MEM-27 · Reading a product page: is it in stock again?

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-20 for the registration (the library needs nothing) |
| Grade | **B**: parses pages of strangers with fixed limits |
| Size | 1 watch kind; about 1,250 new lines without tests |
| Files you may create or edit | create `crates/core/src/routines/restock/{mod,bounded_json,json_ld,json_product,html,microdata,tags,offers,compare}.rs`, `crates/core/tests/restock_page.rs`, `bins/worker/src/watches/restock.rs`; edit `bins/worker/src/watches/mod.rs` (registration) |
| Shared lines | `crates/core/src/routines/mod.rs`: `pub mod restock;` |

## Scope

Kind `restock` behind MEM-20's `WatchKind`: the request, the reader (pure), the comparison (pure), the view for a model.

## Today in Rust

Nothing. There is no HTML parser in the workspace and none may be added; TS scans the text by hand as well.

## Tables

None. The state is part of `routines."watchState"`, field `restock`.

## Behaviour

P = `/home/michel/projects/rakazo/packages/adapters/src/routines/routine-restock-page.ts` (962 lines), RW = `routine-restock-watch.ts` beside it, PT = `routine-restock-page.test.ts`, WT = `routine-restock-watch.test.ts`.

### Request

| Id | Rule | TS |
|---|---|---|
| Q1 | Public `GET`, port 443, 15 s, 2,000,000 bytes (more is cut off, not refused), at most 5 redirects, each only over HTTPS and within the same registrable site as the watched address (the same `urlSite` function as elsewhere; find it with `grep -rn "fn url_site\|registrable"` before writing one). Header `accept: text/html,application/xhtml+xml,application/json;q=0.9`. `safe_http` refuses redirects: follow them here, one checked request each, within the one time limit. | RW 17-38 |
| Q2 | 408, 429, 5xx → retry `Product page check returned status N.`; other non-2xx → pause with it. Address refused → pause `Could not check the product page.`; other transport error → retry with the same text. Address never in text or log. | RW 39-53 |
| Q3 | Decode by the charset of the content type, the HTML's `meta` as in the cited helper, else UTF-8. The reader gets both the watched and the final address. | RW 54-60; `decodeWebText` in `packages/adapters/src/web/web-ssrf.ts` |

### Reader

Port function by function, same names in snake case, same order of checks. The table says which functions belong to which file and what must not change.

| Id | Rule | TS |
|---|---|---|
| R1 | Limits as constants: 30 JSON-LD blocks, depth 32, 5,000 nodes, 500 offers, 50,000 offer steps, 50 JSON products, 1,000 item scopes, 256 characters and 4 fields of item text. Reaching one means "not known", never an error and never "available". | P 26-36 |
| R2 | Availability words: the table of the cited lines, compared after `localName`. Unknown words are ignored. | P 38-52, 278-296 |
| R3 | `read_restock_page(body, content_type, variant, urls)`: order of sources JSON-LD → JSON product → microdata → `meta` tags; the first that gives a definite answer for the watched item wins. | P 97-146 |
| R4 | Which product of the page is meant: by address without query, then by query, then the only one, then the name; several that differ → unknown. | P 147-232 |
| R5 | `bounded_json.rs`: refuse by depth and node count **while** parsing, not afterwards. | P 233-262 |
| R6 | `json_ld.rs`: references by `@id`, product groups with variants, offers and aggregate offers; related products do not count. | P 264-517 |
| R7 | `json_product.rs`. | P 518-581 |
| R8 | `html.rs`: one pass over the text, quotes in attributes, comments, `script` and `style` skipped, tags without end. Linear in the length of the page. | P 621-740, 801-875 |
| R9 | `microdata.rs`, `tags.rs`. | P 582-620, 740-800 |
| R10 | `offers.rs`: a watched variant matches an exact label first, then all its words; nothing matches → unknown. One available offer is enough. | P 876-950 |
| R11 | Output texts are cut to name 200, variant limit of the contract, price 80, seller 120, control characters removed. | P 952-962 |

### Comparison

| Id | Rule | TS |
|---|---|---|
| K1 | A run only when this check says available and the last **definite** answer was unavailable. Unknown keeps the last definite answer. | RW 61-101 |
| K2 | While no check ever gave a definite answer: count; the third in a row pauses with `Could not read product availability from this page.` A pause starts the count again, a retry does not. | RW 58-84 |
| K3 | First reading: `baseline`. Fingerprint = hash of the restock object (MEM-20 R5). Detail on a change: MEM-20 N1 `restockDetail`. | RW 85-101; `routine-watch.prompt.ts:43-49` |
| K4 | `model_safe_state`: for tools that show a state to a model (MEM-25) only availability, last definite availability, outcome, times, fingerprint; the detail only when failed. | RW 102-117 |

## Access

As MEM-20.

## Transactions and order

None.

## Build steps

1. Copy every case of PT as a Rust table first: 649 lines, they are the specification. 2. `bounded_json.rs`, `html.rs`. 3. Sources one by one. 4. `offers.rs`, `mod.rs`. 5. `compare.rs` with WT. 6. Request and registration.

## Acceptance tests

1. All cases of PT and WT. 2. A page of 2 MB of `<` and one of 2 MB of open attributes: under 200 ms in a release build. 3. JSON-LD of depth 33 and with 5,001 nodes: unknown. 4. `@id` references in a circle end. 5. Page cut in the middle of a JSON block: unknown, no panic at a character boundary. 6. Redirect to another site, to `http`, to a private address, 6 redirects: Q1, Q2. 7. unavailable, unknown, available: run. available, unknown, available: none. 8. Three unknown: paused; resumed: three more tries. 9. Variant `Blue / M` with offers in other word order; `M` does not match `Medium`. 10. Model view has no name, price or seller.

## Traps

- JavaScript cuts by UTF-16 units; Rust slices by bytes. Use the shared truncation helper.
- `byCodeUnit` sorting is by UTF-16 units, not by `char`.
- A product without any offer is unknown, not unavailable.

## Open points

None.
