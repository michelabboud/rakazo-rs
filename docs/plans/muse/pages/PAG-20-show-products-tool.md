# PAG-20 · Tool `show_products`

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 (`RunSecrets`), TOOL-2 (`post_blocks`) |
| Grade | **B** (text and links of a model shown to people; run secrets) |
| Size | 1 tool; about 300 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/products.rs`, `crates/core/src/product_text.rs`, `bins/worker/tests/run_tool_products.rs`; edit `bins/worker/src/run_context/blocks.rs` (`products_text` calls the new module, same results) |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `pub mod products;` and the registration line · `crates/core/src/lib.rs`: `pub mod product_text;` |

## Scope

Product cards in the chat. Not in it: whether a call with links needs a review (TOOL-36 P18), restock watches (routines), the cards in the apps (done).

## Today in Rust

- `rakazo_contracts` `threads_message_blocks.rs`: `ProductItem` (187), `MAX_PRODUCTS` (222), `ProductsInput` (224), the `Products` block (634). Compare the limits with the contract before use: title 1 to 200 after trimming; `href` and each image at most 2,048; 1 to 5 images; price, badge 80; store 120; rating 0 to 5; reviews a whole number from 0; variant 1 to 120 after trimming; no other keys (`packages/contracts/src/threads/message-blocks.ts:52-71`).
- `bins/worker/src/run_context/blocks.rs` `products_text` (178): the line form. `rakazo_contracts::threads::message_reply_preview` (1152).

## Behaviour

`F` = `packages/adapters/src/runs/tools/run-tools-files.ts`, `X` = `packages/core/src/messages/product-text.ts`.

| Id | Rule | TS |
|---|---|---|
| S1 | Name, description and schema as defined; effect tool. Input that breaks the contract: `{error: <text naming the field and the rule>}`; nothing is shown. | `packages/adapters/src/tools/builtin-conversation.tool-definition.ts:264-269`; F 422-423 |
| S2 | Text fields (title, price, badge, store, variant): hide secrets → drop directional controls, turn white space and control characters into one space, trim → hide secrets again. Empty, or only invisible characters: the field is missing. | F 426-430; X 10-15; `packages/core/src/messages/text-safety.ts:7-12` |
| S3 | Links and pictures: https, no user or password, at most 2,048 characters in normal form. No secret in the address as written, in its normal form, host, path, query or fragment, each also after up to three rounds of percent-decoding (a broken escape stays, the valid ones beside it are decoded). Otherwise the link is left out. The normal form is stored; equal pictures once. | F 349-365, 432-442, 451-452 |
| S4 | `rating` and `reviews` are left out when their text holds a secret. `inStock` stays. | F 443-444 |
| S5 | After cleaning, an item that breaks the contract (no title, no picture) or whose line (S8) holds a secret is dropped. None left: "No product can be shown: each needs a title and a photo at an https address." | F 459-474 |
| S6 | The text of the whole block (all lines, joined by a line break) or its reply preview holds a secret: "These products together contain a secret. Don't show them." | F 475-484 |
| S7 | Post `{kind:"products", items}`; answer `{shown: <number of items>}`, 0 when the run posts nothing (background run). | F 485-486 |
| S8 | Line: `<title>[ (<variant>)][: <price>[, out of stock]][ (<store>)][ (<href>)]`; without a price, `: out of stock`. | X 21-37 |

## Build steps

1. `product_text.rs`: `flat`, `lines(items, links)`; `blocks.rs` uses it, its tests stay green. 2. `products.rs`: cleaning as a pure function `clean(items, secrets) -> Result<Vec<ProductItem>, String>`. 3. Registration.

## Acceptance tests

Port the cases of `describe("show_products")` in `packages/adapters/src/runs/tools/run-tools-files.test.ts:199` and add:

1. Good list: block as sent, `{shown:n}`, one message.
2. `http:`, user part, `data:`, 2,049 characters: link left out; with no picture left the item goes (S3, S5).
3. Secret: in a title; split by a directional mark; in a query percent-encoded once, twice and three times; in a number; in an item's line; only across two items (S2 to S6). Nothing posted contains it.
4. Title of zero-width characters only (S2).
5. 0 and 11 items, 6 pictures, an unknown key (S1).
6. Background run: `{shown:0}`, no message (S7).

## Traps

- Hide secrets before **and** after flattening: flattening can join a secret again.
- The pictures are not fetched here.
