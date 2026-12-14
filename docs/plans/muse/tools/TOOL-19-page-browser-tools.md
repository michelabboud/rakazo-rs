# TOOL-19 · Page browser tools: open, read and use a web page

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-18, TOOL-16, ACC-15 (route through a person's computer); ORG-24 and BIL-17 fill `FillValues`, and BIL-18 fills pay clicks (none needed before TOOL-19; tests use a fake resolver) |
| Grade | C (fills passwords and cards). Cases 1–14 exist before the run; deep review. |
| Size | 3 bot tools · about 1,500 new lines |
| Files you may create or edit | new: `crates/adapters/src/page_browser.rs`, `bins/worker/src/run_tools/browser/{mod,navigate,snapshot,act,fill,upload,downloads}.rs`, `bins/worker/tests/pg_browser_tools.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod page_browser;` · `bins/worker/src/run_tools/mod.rs`: `pub mod browser;` · `registry.rs`: one line |

## Scope

`browser_navigate`, `browser_snapshot`, `browser_act` on the live browser of the run's computer.

## Today in Rust

`SandboxProvider::page_browser(PageBrowserCommand) -> PageBrowserResult` exists as a trait method; the Docker provider forwards it to the supervisor. The supervisor answers it with `POST /computers/{id}/browser` (`bins/supervisor/src/routes.rs:464-760, 1169`), including the check of every step.

## Behaviour

`C` = `packages/adapters/src/runs/tools/run-tools-computer.ts`, `B` = `packages/adapters/src/browser/browser-tools.ts`, `P` = `packages/adapters/src/browser/page-browser-session.ts`. Descriptions and schemas: `packages/adapters/src/tools/builtin-computer.tool-definition.ts:136-147` (navigate), `148-159` (snapshot), `160-216` (act).

| Id | Rule | TS |
|---|---|---|
| T19-1 | Offered when `RunFacts.page_browser_allowed()` and the provider has a page browser. | TOOL-39 |
| T19-2 | `browser_navigate`: addresses `http` and `https` only; the text result is the snapshot. No user name or password in the address: `An HTTP(S) URL without embedded credentials is required`. A refused input returns `{ok:false, uncertain:false, error}` and touches nothing. | B:31-32, 110-143 |
| T19-3 | `browser_snapshot`: `query` at most 200 characters. The model sees the result without the `elements` list. Page content is marked as outside content and cut to the cited limit. | B:145-167, 511-528 |
| T19-4 | `browser_act`: a list of steps with a kind and an element reference of the last snapshot. Kinds 34-60; parse, limits and refused combinations 404-496. A reference of an older page is refused with the cited text. | B:34-60, 404-496 |
| T19-4a | Follow J1 to J6 below: all saved values of the whole batch are resolved before the first step runs (`resolve` adds values to `cx.secrets` before returning); one that cannot be resolved stops the batch before anything was typed. At most one `fill_code` per batch. An approved purchase is counted, then `claim` of the one code; a refused/failed claim releases the purchase. `typed` is called for every value the page may have typed; `restore` only if the outcome is certain and the code's step was not completed. | J1–J6; B:169-402; C:459-484 |
| T19-4b | Every saved value is taken out of the returned text, also in the form it has inside a JSON string. | B:498-509 |
| T19-4c | Paths of files are shown as the bot's own paths; the notes for a browser without page tools are copied. | B:530-574 |
| T19-5 | Placeholders. A field may be filled with a reference to a saved secret, a one-time code, a card field or a payment token. The value is looked up at the moment of filling, never enters the arguments, the effect row, an event, the log, or the result. | C:237-496 |
| T19-6 | A saved value is filled only on a page whose origin belongs to it. The check uses the address that the browser reports immediately before filling, of the frame that holds the field. If the login page moved to another site, the cited note is added and nothing is filled. | C:237-496 |
| T19-7 | Every filled value joins the run's list of hidden values before it is sent to the browser. | TOOL-1 `RunSecrets` |
| T19-8 | Upload: files only from the bot's folder and the shared folder, after the path rules of TOOL-16. | C:237-496 |
| T19-9 | Downloads go to the cited folder; a new file is named in the result. | C:237-496 |
| T19-10 | The address of the open page is kept for the run and used for the approval card and BIL-18. Its query is shown only as TypeScript shows it. | C:237-496 |
| T19-11 | A click that may pay: BIL-18 in `prepare` and again just before the click. | C:201-235 |
| T19-12 | Person has control, or a recording runs: as TOOL-18 T18-2. | C:160-199 |
| T19-13 | Browser gone or not answering: one new session, then the error `BrowserStillRunning` or the cited text. Errors of the page itself are results, not failures of the call. | P |
| T19-14 | Sequential; navigate and act are effects; an `executing` act is uncertain after a break. | TOOL-1 |

## Contract with the page browser

Declared once here in `bins/worker/src/run_tools/browser/fill.rs`. ORG-24 implements it for saved logins, their codes, codes the person gave and saved cards; BIL-17 (F1 to F5) for wallet cards and pay tokens; ORG-26 only through ORG-24's hook.

```rust
pub enum FillReference {
    Login { secret: String, field: Option<String> }, LoginCode { secret: String }, GivenCode,
    Card { card: String, field: CardField, site: String },
    PurchaseCard { purchase: String, field: CardField }, PayToken { purchase: String },
}
pub struct FillCall<'a> {                       // what the server knows about this call, never the model
    pub index: usize,                           // place of the step in the batch
    pub page_url: Option<&'a str>,              // as last reported by the browser
    pub login_approval: Option<&'a Value>, pub card_approval: Option<&'a Value>, pub purchase_approved: bool,
}
pub struct Fill {                               // no Debug, no Serialize
    pub text: SecretText,
    pub origin: Url,                            // the browser types only while the page is on it
    pub hidden: bool,                           // false: a visible login field ("username")
    pub sites: Vec<Url>,                        // all sites of a login; empty otherwise
    pub merchant_account_id: Option<String>,    // pay token only
    pub guard: Option<Box<dyn FillGuard>>,
}
pub enum FillRefusal { Text(String), Unreadable }   // Text: for the model as it is. Unreadable: "could not be loaded" below
#[async_trait]
pub trait FillValues: Send + Sync {
    fn claims(&self, reference: &FillReference) -> bool;
    async fn resolve(&self, cx: &RunToolContext, reference: &FillReference, call: &FillCall<'_>) -> Result<Fill, FillRefusal>;
}
#[async_trait]
pub trait FillGuard: Send + Sync {
    async fn claim(&self) -> Result<Option<String>, ToolError> { Ok(None) }  // Some(text): refused, nothing was typed
    async fn restore(&self) -> Result<(), ToolError> { Ok(()) }
    async fn typed(&self) {}                                                // records the use; logs its own failure
}
```

| Id | Order, kept by TOOL-19 | TS (`browser/browser-tools.ts`) |
|---|---|---|
| J1 | All steps of the batch are resolved first; the first refusal ends the call, nothing typed. `resolve` adds the values to hide to `cx.secrets` before it returns. | 203-330 |
| J2 | Then an approved purchase is counted; then `claim` of the one code. A refused or failed claim releases the purchase; the page was not asked. | 349-368 |
| J3 | The page is asked once, for the whole batch, with the origin of each value. The browser itself compares it with the address of the frame directly before typing. | 369-374 |
| J4 | Afterwards `typed` for every value that the page may have typed: the outcome is uncertain, or more steps were completed than its `index`. The page gave no answer at all: `typed` for all. | 375-377, 400-401 |
| J5 | `restore` only if the outcome is certain and the code's step was not completed; a failure is logged. Any doubt: the code stays spent. | 386-394 |
| J6 | A login's value was surely refused because the page is now on another one of its `sites`, and the page gave no note of its own: the note "The page moved to another of this login's sites. Call browser_act again to fill it there." | `run-tools-computer.ts:459-484` |

Texts, exact (B:169-402):

| Kind | No resolver for this run | Resolver failed |
|---|---|---|
| saved login | `Saved logins are unavailable here.` | `This saved login could not be loaded.` |
| card | `Card fills are unavailable here.` | `This card could not be loaded.` |
| one-time code | `Codes are unavailable here.` | `This code could not be loaded.` |
| pay token | `Pay tokens are unavailable here.` | `This pay token could not be loaded.` |

Until an area registers its resolver, the second column applies.

## Access

A resolver checks the bot's right to the value and the origin. This package never sees who owns it.

## Transactions and order

J1 (`resolve` all + hide in `cx.secrets`) → J2 (count purchase, `claim` code) → J3 (single browser batch; browser checks frame origin against `Fill.origin` right before typing, T19-6) → J4 (`typed`) / J5 (`restore`). Nothing else may happen between the origin check and typing.

## Build steps

1. `page_browser.rs`: types and the parse of results. 2. Navigate and snapshot. 3. Act without placeholders. 4. Placeholders with a fake resolver. 5. Upload and downloads. 6. Errors.

## Acceptance tests — `bins/worker/tests/pg_browser_tools.rs`, a scripted page browser

1. Refused addresses. 2. Snapshot cut. 3. Old reference. 4. A value is filled on the right origin; a list of wrong ones: other host, other port, `http` for `https`, a sub-domain that does not belong, a frame of another site. 5. The page changes between snapshot and filling. 6. After filling: search the database, the events and the captured log for the value. 7. The page echoes the value: hidden in the next snapshot. 8. Upload outside the roots. 9. Download named. 10. Payment: card, then changed total. 11. Person takes control in the middle of the steps: the rest is not done and the result says which steps were done. 12. Session lost. 13. Worker dies in act: not repeated. 14. A resolver that is not there.

## Traps

- "Belongs to the site" is decided by the resolver's rule (public suffix list), not by comparing the end of a string.
- The result of `browser_act` after a fill contains the page. Redact it like everything else.

## Open points

- Only the Docker provider has a page browser until the provider packages run; elsewhere the tools are not offered.
