# BIL-18 · Paying an API request, and the question before a click that pays

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | BIL-15, BIL-17, TOOL-1, TOOL-5 (approval gate), the page browser package of the tools area (for part 2) |
| Grade | **C** money, an address from the model, text from a web page. Tests 1–26 exist before the run |
| Size | 1 tool · 1 check used by two tools · about 1,150 new lines |
| Files you may create or edit | new `crates/db/src/purchases/paid_request.rs`; new `crates/core/src/purchase_gate/{mod,probe,approval,card}.rs`; new `bins/worker/src/run_tools/{paid_request,pay_click}.rs`; `crates/adapters/src/safe_http.rs` (only: response headers, step 1); new `bins/worker/tests/pg_paid_request.rs`, `crates/core/tests/purchase_gate.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod purchase_gate;` · `crates/db/src/purchases/mod.rs`: one module line · `bins/worker/src/run_tools/mod.rs`: `paid_request::register(…)`; the two page tools call `pay_click::prepare`, `count` and `release` |

## Scope
Part 1: tool `paid_request`: an HTTPS request to a server that may answer 402 and ask for a payment.
Part 2: for `browser_act` and `computer_act`: find out whether a click or key would complete a purchase, the approval card that shows it, counting against the limit just before the press.

Not here: `fill_card` and `fill_pay_token` values (BIL-17); using a saved card or saved login and their cards (secrets and tools areas); the page browser and the detection inside the page (the computer's helper answers `purchase_check`).

## Today in Rust
- `crates/adapters/src/safe_http.rs`: `fetch_safe_http_request` checks and pins the address and follows no redirect, but `SafeHttpResponse` has no headers.
- The supervisor knows the command `purchase_check` (`bins/supervisor/src/routes.rs:652`); nothing in the worker calls it.
- `crates/contracts/src/billing.rs:436` has `PaidRequestInput`.

## Tables
`purchases`, `payments` (BIL-17, BIL-15), `external_effects` (through TOOL-1, TOOL-5).

## Behaviour, part 1
TS: `Q` = `packages/adapters/src/payments/paid-request.ts`, `Z` = `packages/contracts/src/billing/payments.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| Q1 | Input: either `{purchase}` (1–100) alone, or `url` (HTTPS, ≤ 2,048, no user name or password), `method` GET, POST, PUT, PATCH, DELETE (default GET, any case), `headers`, `body` ≤ 65,536 characters and never with GET (`A GET request has no body`), `reason` 100–1,000. Unknown fields refused. | `Z:95-119` |
| Q2 | `headers`: at most 20 (`At most 20 headers`); names `^[A-Za-z0-9-]{1,64}$` (`Use plain header names`); values ≤ 2,048 on one line (`Header values are one line`); in any case none of `authorization`, `proxy-authorization`, `cookie`, `host`, `content-length`, `connection`, `keep-alive`, `transfer-encoding`, `upgrade`, `te`, `trailer` (`Credentials, cookies and connection headers can't be sent`). | `Z:62-93` |
| Q3 | No provider → `No wallet is available.`; the wallet cannot do `http_payment` → `The user's wallet can't pay HTTP requests.` Offered as in BIL-17 B2. | `Q:52-57` |
| Q4 | Every send goes through `safe_http`: port 443 only, 30 s, at most 262,144 bytes read, no redirect followed. | `Q:236-253` |
| Q5 | New request with an operation key that has a purchase → answer that purchase, send nothing. | `Q:67-70` |
| Q6 | Send without payment. Failure → `{"error": <message>}`. Status not 402 → the response (Q12). | `Q:71-77` |
| Q7 | 402: the provider reads `WWW-Authenticate`. No payable request in it, or more than 100,000,000 → the response plus `error` = `The user's wallet can't pay what this request asks for.` Amount and currency always come from the server, never from the model. | `Q:78-85` |
| Q8 | Seal the request (address, method, headers, body) with record id `purchase-request:<operation key>`, then BIL-17's create with kind `http_payment`, the serialized payment request, `merchantName` = host name, `merchantUrl` = origin + path without query. A sealed copy that no purchase holds afterwards is cleaned up (MOD-3). Sealing fails → the wallet is not asked. | `Q:86-116` |
| Q9 | `{purchase}`: same owner rule as BIL-17 S1. Not a paid request → `This purchase is not for a paid request. Check purchase_status.` `completed` or `failed` → `This purchase was already used. To pay again, call paid_request with the request, which asks the user again.` Not approved → read the wallet, store it (BIL-17 S3); still not approved → the purchase's answer. | `Q:118-145` |
| Q10 | Open the sealed request and send it again without payment. Not 402 or no header → the response plus `note` = `The server did not ask for payment.`, and the purchase stays approved. Else the provider makes the payment header; it refuses when the server now asks for anything else than what was approved. | `Q:146-176` |
| Q11 | Seal the token and header values on the purchase (BIL-17 F5). Then claim: `approved` → `completed`, `wokenStatus` `completed`, no next poll. Not claimed → `This purchase was already used.` Only the claimant sends. Send with the payment header: no answer → `{id, status: "completed", error: "The paid request did not finish, so it is unknown whether the payment went through. Ask the user before paying again."}`. 2xx → `completed`. Any other status → the purchase becomes `failed`, with `note` = `The payment token is spent. To try again, call paid_request with the request, which asks the user again.` The count of the limit stays in all three cases. | `Q:177-234` |
| Q12 | Response for the model: `status`, `contentType`, `location` for 3xx, `body` at most 50,000 characters, `truncated`. Known secrets are replaced first, then the text is cut; when the body was cut at the byte limit, an ending that is the beginning (4 characters or more) of a secret is removed too. Outside text: it marks the run as `web_fetch` does. | `Q:283-310` |
| Q13 | The effect row stores a digest instead of headers and body: `sealed` = sha256 of the stable JSON `{headers, body}`. A call resumed after an approval runs only when the live headers and body have the same digest, else `The request changed after approval. Call paid_request again.` | `Q:256-281` |
| Q14 | A new request follows the site rules of TOOL-5 T5-4 and TOOL-36 P5; a call with only `purchase` does not name a site. | `packages/adapters/src/runs/tools/run-tool-gate.ts:214-234` |

## Behaviour, part 2
TS: `A` = `packages/adapters/src/payments/purchase-gate.ts`, `G` = `packages/adapters/src/billing/spending-gate.ts`, `R` = `packages/adapters/src/runs/tools/run-tool-request.ts`, `H` = `packages/adapters/src/runs/tools/run-tools-computer.ts`, `B` = `packages/adapters/src/browser/browser-tools.ts`.

| Id | Rule | TS file:line |
|---|---|---|
| A1 | What to ask: for `browser_act` the list of steps with kind and ref when at least one is `click`; for `computer_act` the points of left clicks, presses and releases, and whether a key or typed text submits. Port `purchaseProbe` exactly, with its counting of presses, "unplaced" after the page may have changed, and "opened" after a focus that opens an address. | `A:132-217` |
| A2 | No check possible (no page browser, or the person holds the screen, or no computer) → nothing found. | `A:241-256` |
| A3 | The call opens a page first → `opened`. The check fails → `unreadable`. A dialog is open: an `alert` or `beforeunload` allows exactly one press and nothing else in the call, else `dialog-batch`; any other dialog → `dialog`. None of these four asks the person; each gives its refusal with code and text. | `A:219-274`; `R:805-829` |
| A4 | Found → `{steps, site, label ≤ 80, amount ≤ 40, amountSource button or page, total ≤ 40, items ≤ 30 {name ≤ 80, amount ≤ 40}}`. Text from the page: secrets of the run replaced first (over the first 1,000 characters), invisible and direction characters removed, spaces joined, cut by whole characters. An item named like one of the card's own lines is left out. | `A:28-62, :276-289` |
| A5 | A value `purchaseApproval` sent by the model is always removed. Only an approval stored by the gate is used, and only when it is whole (A4 types, steps 0–23, site pattern). | `A:64-89`; `R:676-689` |
| A6 | Card: once only (no "Always"), title `Pay on <site>?` or `Complete a payment on this page?`, receipt with at most 8 lines (7 and the rest counted), and the closing sentence that the bot has not checked the page's words. Port texts and order. | `A:91-130` |
| A7 | An approval for something else never covers a payment: refusal `purchase_not_approved`. | `R:756-761` |
| A8 | `computer_act` with an approval: check the page again right before; site, label, amount or total changed, or an amount is `?` → refusal `purchase_page_changed`, nothing pressed. | `R:723-741` |
| A9 | A press on a site into which this run typed a wallet purchase's card or token needs no second card, once. A call that also uses a saved card always asks. | `R:762-772`; `H:379, :456` |
| G1 | Payment of a click: `site` = host; `amount` = the larger of button amount and page total when both can be read (BIL-15 P1) in the same currency, else unknown. No site → unknown. | `G:20-41` |
| G2 | A call that types a wallet card or a pay token and no saved card is not counted again. | `G:43-58` |
| G3 | Before the card: `check_payment`; refused → its text, code `spending_limit`, no card. A resumed call skips this. | `G:60-68`; `packages/adapters/src/runs/tools/run-tool-gate.ts:493-510` |
| G4 | Just before the page is asked to press: `record_payment` with the effect key. Refused → nothing is pressed. The limit cannot be read → `The user's spending limit couldn't be checked, so nothing was paid. Try again.` | `G:70-79`; `H:200-225`; `B:339-342` |
| G5 | Release the count when the page surely did not press: the call stopped before the page was asked, or the page answered certainly and completed no more steps than lie before the first approved one. Any doubt keeps the count. | `B:343-372` |
| G6 | The approved steps carry site, label, amount and total to the page helper, which presses only while the page still shows them. | `B:323-338` |

## Registration (contract of TOOL-1)
- `paid_request`: `Effect`. `prepare` sets `effect_request` to the form of Q13 and no payment card: the person approves in the wallet. A new destination is asked by TOOL-5 as for `web_fetch` (`packages/core/src/runs/action-approval.ts:530`). No `recover`.
- `browser_act` and `computer_act` belong to the tools area. Their `prepare` calls `pay_click::prepare`. Only when it finds a payment it sets `mandatory = true` and the card of A6 with its receipt. This is the only `mandatory` of the billing area.

## Access
Purchases as BIL-17. The address comes from the model: only `safe_http`. Text of a page or a server is data: it is never a rule, an amount for the limit only through BIL-15 P1.

## Transactions and order
Part 1: purchase claimed and token sealed before the paid send; nothing open during a send. Part 2: check → card → pause → check again → count → press → release if certain.

## Build steps
1. `SafeHttpResponse.headers` (additive; existing callers unchanged). 2. `paid_request.rs` (Q) with a fake payment-request reader; the offline wallet's `http_payment` uses the same reader. 3. `probe.rs`, `approval.rs`, `card.rs` (A) as pure functions. 4. `pay_click.rs` (A2, A3, G). If the page browser package is not in main, stop after step 3 and report.

## Acceptance tests
TS cases: `packages/adapters/src/payments/purchase-service.test.ts:545-780`, `purchase-gate.test.ts`, `packages/adapters/src/billing/spending-gate.test.ts`.
`pg_paid_request.rs`: 1. 200 → answered, no purchase. 2. 402 → purchase with the server's amount, request sealed, no header or body in the effect row. 3. Approved → sent once with payment, `completed`. 4. Four calls with the same purchase at once → one paid send. 5. Repeat after a restart between claim and send → "already used", no second send. 6. Server asks for another amount after approval → not paid, still approved. 7. 500 after payment → `failed`, count stays. 8. Connection lost → the Q11 text, `completed`. 9. The server repeats the token in its body, also cut in half → hidden. 10. Private address, port 8443, `http:` → nothing sent. 11. Redirect → reported. 12. Each refused header, 21 headers, body with GET. 13. Digest changed after approval. 14. Over the limit → wallet not asked, sealed copy removed. 15. Another bot's purchase → `Unknown purchase.` 16. Limit exceeded by two requests at once → one.
`purchase_gate.rs`: 17. The probe cases of the TS file. 18. A4 bounds, invisible characters, an emoji at the cut. 19. A5 broken approvals. 20. A6 with 0, 8, 9 and 30 items.
With the page tools and a fake browser: 21. Buy button → card, limit checked first. 22. Approved → counted, pressed once; the repeat after a restart does not press again without TOOL-1's rule. 23. Page changed → nothing pressed, count released. 24. Uncertain answer → count stays. 25. Dialog, opened page, unreadable page → refusals, no card. 26. Wallet card typed, then the click → no second count.
Invariants: one paid send per approval; a payment is counted before it can happen; two presses at once cannot pass the limit together.

## Traps
- The release rule G5 compares "completed steps" with the smallest approved step index, not with the number of steps.
- A header name may come back in any case; `WWW-Authenticate` may occur twice: join with `, `.
- The digest must be byte-equal to TypeScript's stable JSON, because approvals of both programs can be open at the change-over.

## Open points
- The format of the payment request in `WWW-Authenticate` is read in TypeScript by the npm package `mppx` (`packages/adapters/src/providers/payment-wallet/link/mpp-stripe.ts`). Known are only the checks after decoding (method `stripe`, intent `charge`, amount, currency, network id). Without a documented format Q7 has no reader: until the provider `link` is planned, the offline wallet uses a private test format and the live answer is always the Q7 text.
