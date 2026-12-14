# ORG-24 · Vault values in a run: logins, cards, codes, shell variables, and what to hide

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-16, ORG-17 (`record_item_use`), ORG-19 (`run_secret_values.rs`), ORG-27 (`vault/redaction.rs`); TOOL-19 for build step 6 (it declares the contract below) |
| Used by | TOOL-19 (page browser: fills), the shell tool and MEM-20 (variables), TOOL-39 T39-20 (values to hide), TOOL-5 (the two approval cards) |
| Grade | **C** (plain values reach a page or a command). Before the run Ari or Opus writes `crates/db/tests/pg_vault_use.rs`. Deep review after the run |
| Size | a library, no procedure; about 1,150 new lines without tests |
| Files you may create or edit | create `crates/core/src/totp.rs`, `crates/db/src/vault/{login_fill,card_fill,codes,commands,hide}.rs`, `crates/core/src/vault_use.rs`, `bins/worker/src/run_tools/vault_use.rs` |
| Before the run (coordinator) | `hmac`, `sha1`, `sha2` as direct dependencies of `crates/core` (all in `Cargo.lock`); if that is not wanted, `totp.rs` goes to `crates/auth`, where they are |
| Shared lines | module lines in `crates/core/src/lib.rs`, `crates/db/src/vault/mod.rs`, `bins/worker/src/run_tools/mod.rs` |

TS below `packages/adapters/src/secrets/vault/`: **F** = `vault-login-fill.ts`, **K** = `vault-codes.ts`, **U** = `vault-card-use.ts`, **E** = `vault-commands.ts`, **R** = `vault-redaction.ts`. **Q** = `packages/adapters/src/runs/tools/run-tool-request.ts`.

## Scope

Functions that give one value for one purpose, decide whether it may be used there, record the use, and collect what a run hides. The approval data for logins that ask first and for saved cards.

Not in it: the tool `browser_act` and typing on the page (TOOL-19); wallet cards and pay tokens (BIL-17), pay clicks (BIL-18); values that live in a password manager (ORG-26, hook H1); the tools of ORG-19 and ORG-27.

## Today in Rust

`rakazo_contracts::bots_secrets::authenticator_key` reads a saved key; nothing computes a code. `RunSecrets` (TOOL-1) holds the values to hide.

## Tables

`vault_credentials`, `vault_credential_limits`, `vault_credential_bots` (ORG-16); `secrets` with the kinds of ORG-19 and `run-code-spent:<run>`: a code a page took. It is kept until the run ends (TOOL-8), only to be hidden.

## Contract with the page browser

Declared once, in `bins/worker/src/run_tools/browser/fill.rs` (TOOL-19). This package implements it for saved logins, their codes, codes the person gave and saved cards; BIL-17 (F1 to F5) for wallet cards and pay tokens; ORG-26 only through H1.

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
pub enum FillRefusal { Text(String), Unreadable }   // Text: for the model as it is. Unreadable: TOOL-19's "could not be loaded"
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

## Behaviour: one login field or code — `resolve_login_fill`

| Id | Rule | TS |
|---|---|---|
| F1 | Input: name, field or "code", the approval carried by the call, the page's URL as last reported. First this run's unsaved login of the name, else the usable saved item. None: "Login is unavailable. Use request_secret to save it first." | F:125-181 |
| F2 | Not a login: card "This is a saved card. Type it with browser_act fill_card, passing card."; contact "A contact is not secret: read it with list_secrets and type it with browser_act fill."; command "Credential cannot be used with this authentication method. Command variables are only available to shell commands."; other kinds "This credential is not a website login." The stored site must be HTTPS: "Website logins can only be filled on an HTTPS origin." | F:117, 182-212 |
| F3 | The origin for the page: the page's own one if it is in `alsoOn`, else the login's. The answer always names one origin; the page browser types only while the page is on it. With an approval, its site is used while it is still one of the login's. | F:213-226 |
| F4 | `policy = ask`: the approval must name this login, this origin and this field (a code: the text `Authenticator code ` **with** its blank at the end), else "The user has not approved signing in with this login here."; its `savedAt` must be `updatedAt` in milliseconds, else the text at F:236-239. A run's unsaved login needs none. | F:227-241; U:69 |
| F5 | Field: by label (`same_login_field_label`), else `username` = first visible, `password` = first hidden field. None: `This login has no field named "<field>". Its fields: <labels joined with ", ">.` (the name as JSON text). | F:51-58, 273-279 |
| F6 | Code: no key "This login has no authenticator key. Use request_secret with oneTimeCode."; `codesStoppedAt` set: the text of K6. | F:264-268 |
| F7 | Answer: text, `hidden`, origin, all sites, forms to hide (R2, or R4 for a code, plus R3 when there is a key), the item for the record (not for an unsaved login), and for a code the login's id, its sealed text and the end of the code's time. | F:280-298 |
| F8 | Authenticator code: RFC 6238 over the key's algorithm (SHA-1, 256, 512), digits and period; base32 without padding; its end = start of the next period. | `totp.ts:6-25` |
| H1 | Hook: if the opened value is a password manager's reference, hand over to `trait ExternalLogin`. Without one: the text `PROVIDER_FILL_FAILED` (`packages/adapters/src/credential-providers/external-login.prompt.ts`). The check whether it is one comes before decoding. | F:243-262 |

## Behaviour: taking a login's code — `LoginCodeClaim`

| Id | Rule | TS |
|---|---|---|
| K1 | `claim` runs directly before the page is asked to type. If the code's time is over: `LOGIN_CODE_CHANGED`, nothing is counted. | K:116-117; `run-tools-computer.ts:414-419` |
| K2 | Under the login's row lock: login gone → `LOGIN_REMOVED`; its sealed text changed → `LOGIN_VALUE_CHANGED`; stopped → K6; this run took this code of this value before → `CODE_ALREADY_TYPED`. Texts K:116-123. | K:228-242 |
| K3 | Else count: this code plus this run's earlier codes of the same saved value, going back while each was taken at most 5 minutes before the one after it. More than 3: K6. | K:130-136, 195-206, 243-245 |
| K4 | Write a row in `secrets`: kind `run-code-spent:<run>`, value as a run code, id `run-totp-<16>-<32>`: HMAC-SHA-256 with the server's encryption key over `rakazo:vault-code-claim:v1` + NUL + text, lower-case hex, cut to the length; text 1 `<run>:<login id>:<sealed text>`, text 2 text 1 + `:<code>`. `createdAt` = the time used in K3. | K:176-190, 246-261 |
| K5 | With the third: `codesStoppedAt` = that time, only if the sealed text is still the same, and `updatedAt` stays. | K:262-270 |
| K6 | `LOGIN_CODES_USED_UP` (K:136). It holds for every run until the owner saves the value again (ORG-16 P11). | K:124-136 |
| K7 | `restore`, when the page surely typed nothing: delete the row of K4; if the login was stopped by this claim or by another code of this run and value, and fewer than 3 remain in the window back from that time, clear the stop, `updatedAt` stays. | K:282-304 |
| K8 | A duplicate key on K4's id means `CODE_ALREADY_TYPED`. | K:273-281 |

## Behaviour: a code the person gave — `resolve_code_fill`

| Id | Rule | TS |
|---|---|---|
| C1 | Row `run-code:<run>`; none: "No code is waiting. Use request_secret with oneTimeCode to ask the user for it first."; unreadable: "This code could not be loaded."; its site not HTTPS: `NOT_HTTPS_CODE`. | K:60-61, 84-97 |
| C2 | `claim` turns the kind into `run-code-spent:<run>` with one conditional update; no row: the first text of C1. `restore` turns it back. | K:98-113 |

## Behaviour: a saved card — `resolve_card_fill`

| Id | Rule | TS |
|---|---|---|
| D1 | Only with the approval of the same call for this card and site: "The user has not approved typing this card here." Site not an HTTPS origin: "site must be the checkout page's HTTPS origin." Not a usable card: "No card is saved under this name. Check list_secrets." Saved again since: the text at F:317-321. | F:293-322; `run-tools-computer.ts:341-355` |
| D2 | `number`; `expiry` as `card_expiry`; `cvc`, else "This card has no security code saved."; `postal_code` from the contact the card names in `billing`. A named contact that this bot cannot use: "This card has no billing address this bot can use."; no postal code: the text at F:347-350. | F:323-352 |
| D3 | Hidden from then on: the number in its forms (R5), not the security code. | F:325, 331-333 |

## Behaviour: asking first — `vault_use.rs`

| Id | Rule | TS |
|---|---|---|
| P1 | `asking_login_use(actions, replay, given)`: for every login that `fill_secret` (with field) and `fill_code` steps name, its fields in order, each once. Unsaved run logins and items that are not `ask` logins are skipped. Two logins that ask in one call: "Sign in with one saved login that asks first per browser_act call." | U:72-88; Q:372-417 |
| P2 | Result `{kind: "login", login, site, title, fields, savedAt}`, `site` as F3. On the replay of an approved call the stored one must be for the same login and the same list of fields, else the two texts at Q:421-432. | Q:418-434 |
| P3 | `requested_card_use(actions)`: the `fill_card` steps that name a card: `{card, site}`; site not HTTPS or different ones in one call: U:127, U:130. Result with `title` and `savedAt`; on replay the same card and site, else refusal `card_not_approved` with the text at Q:700-703; unknown card `card_not_found`. | U:118-137; Q:687-711 |
| P4 | These objects are written into the call by the server only: `loginApproval`, `cardApproval` given by the model are dropped. | Q:676-686 |
| P5 | Cards: title `Sign in to <host> with <title>?`, with a code the line "This types the login's authenticator code."; `Pay with <title> on <host>?`. Both allow only once, never "always". | U:97-106, 140-149 |
| P6 | Not together in one call: card and login; login and purchase. Texts Q:719-722, 751-754. | Q:716-754 |

## Behaviour: shell variables — `commands.rs`

| Id | Rule | TS |
|---|---|---|
| E1 | `shell_environment()` before **each** command: the usable items of kind `command` whose variable is allowed, opened at most 8 at once. Empty values and values with NUL are not set. An unreadable one is in `unset`, so that the command does not see an older value. | E:32-76, 138-155 |
| E2 | Values to hide: those of **all** command items of the vault, also blocked ones and ones for other bots; they are registered before the command starts. An item that changed between the two reads is never exported with its new value. | E:78-131 |
| E3 | Which items were used is recorded after the command was sent, without a site. | `run-tools-computer.ts:585-587` |
| E4 | Key manager does not answer: at the start of a run an error that stops the start; before a command the variable is unset. | E:60-66; `run-tools-computer.ts:573-574` |

## Behaviour: what to hide — `hide.rs`

| Id | Rule | TS |
|---|---|---|
| R1 | `values_to_hide(scope, run)` for TOOL-39: E2 + every login's hidden fields and key, every card number and API key of the vault, whether or not this bot may use it + the run's unsaved logins + its waiting and spent codes. | `assembly/run-assembly-records.ts:318-322`; R:120-188 |
| R2 | Password: value, base64, percent form, form encoding. At the start only hidden fields of at least 6 characters. When a login was filled: all its hidden fields and its visible ones of at least 6, as they are and percent-encoded. | R:19-40, 121, 203-213 |
| R3 | Authenticator key: as saved, the secret in its link, plain, in groups of four with blanks and dashes, each also in lower case, from 6 characters, in the forms of a password. | R:42-58 |
| R4 | Code: the forms of R:190-201. | R:190-201 |
| R5 | Card: R:84-93. API key: ORG-27 R1, from 6 characters. | R:84-93 |
| R6 | An unreadable item is skipped with one warning that has only its id. A key that the key manager does not give is an error: the run does not start and is tried again. | R:95-118, 141-187 |

## Access

Person, space and bot of the run; ORG-16 W3 for use, all items of the vault for hiding. Uses go to `record_item_use` once per item and site in one attempt; if writing fails, the next use tries again (`run-context.ts:453-474`).

## Transactions and order

K2 to K7: one transaction each with the login row `FOR UPDATE`, three attempts. `claim` is a commit of its own **before** the page types; `restore` follows only when the page refused. Nothing else locks.

## Build steps

1. `totp.rs` with the RFC 6238 vectors. 2. `vault_use.rs` (core, pure): P1 to P3, P5. 3. `login_fill.rs`, `card_fill.rs`. 4. `codes.rs`. 5. `commands.rs`, `hide.rs`. 6. `run_tools/vault_use.rs`: the glue that implements the contract: gives every function the run's context, adds the hidden values first, has `claim` and `restore` of K and C2 in a `FillGuard`, and records the use in `typed` (not for an unsaved login or a given code).

## Acceptance tests

1. F1 to F7 as a table with one row per text; unsaved login before a saved one of the same name.
2. Login with `alsoOn`: page on it, page elsewhere, approval for it and the entry removed since. (F3, F4)
3. `ask`: no approval, other field, saved again, only the title changed (that changes `updatedAt` too: not approved). (F4)
4. RFC 6238 vectors for three algorithms, 6 and 8 digits, period 60. (F8)
5. Codes: three in a row stop the login, the owner's save starts it again, a bot's save does not; two at once; two runs at once; restore of the third clears the stop, restore of one of four old ones does not. (K2 to K7; take the cases of `bot-secrets.test.ts`)
6. Two fills of a given code at once: one gets it; after restore the other can. (C2)
7. Cards: every field, a blocked billing contact, approval for another site. (D1, D2)
8. Variables: blocked item not exported but hidden; changed between two commands; invalid name. (E1, E2)
9. Hiding: key manager off → error; one damaged item → the rest is hidden. (R6)
10. A row of K4 written by TS counts. (K3, K4)

## Traps

- `updatedAt` must not move in K5 and K7, or an approval just given is void.
- Times of K3 come from one clock: use the database's.
- The blank at the end of `Authenticator code ` is on purpose: labels are trimmed, so no field can be it.
- Nothing here returns a value together with an error text.

## Open points

- The key of K4 is the same setting that seals stored values; read it as TS does (`resolveEncryptionKey`), as text bytes, or the ids of the two servers differ.
