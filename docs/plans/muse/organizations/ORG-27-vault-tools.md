# ORG-27 · Vault tools: list, generate, forget, authenticated request

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-16, ORG-17 (`record_item_use`), ORG-19 (`run_secret_values.rs`), TOOL-1, CON-3 (`guarded_http`) |
| Grade | **C** (a key leaves for a site). Before the run Ari or Opus writes `bins/worker/tests/pg_vault_tools.rs`. Deep review after the run |
| Size | 4 tools; about 900 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/vault.rs`, `bins/worker/src/run_tools/vault/{generate,request,paging}.rs`, `crates/db/src/vault/redaction.rs`, `crates/core/src/generated_secret.rs` |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: one `register` line · `crates/db/src/vault/mod.rs`: `pub mod redaction;` · `crates/core/src/lib.rs`: `pub mod generated_secret;` |

TS below `packages/adapters/src/`: **T** = `runs/tools/run-tools-secrets.ts`, **H** = `secrets/bot-secret-request.ts`, **S** = `secrets/vault/vault-save.ts`, **I** = `secrets/vault/vault-items.ts`, **R** = `secrets/vault/vault-redaction.ts`, **C** = `tools/builtin-conversation.tool-definition.ts`.

## Scope

Tools `list_secrets`, `generate_secret`, `forget_secret`, `secret_request`; and the one place that knows in which written forms a value must be hidden.

Not in it: `request_secret` (ORG-19); filling pages, shell variables, the values hidden from the start of a run (ORG-24); refreshing a connected password manager before `list_secrets` and saving a generated login there (ORG-26 adds both through the hook of G5).

## Today in Rust

Nothing. `GenerateSecretInput`, `GeneratedSecretRules`, `login_command_name`, `SecretHttpRequest` and their checks are in `rakazo_contracts::bots_secrets`. `RunSecrets::{add, redact}` is in TOOL-1. `safe_http.rs` returns no headers and reaches public addresses only; use CON-3's `guarded_http`.

## Tables

As ORG-16 and ORG-19.

## Behaviour

| Id | Rule | TS |
|---|---|---|
| L1 | Names, descriptions, schemas word for word. `list_secrets` is `ReadOnly`; the others make an effect row. | C:200-223; `runs/tools/run-tool-selection.ts:86` |
| L2 | `list_secrets`: the items this bot may use (ORG-16 W3), by name: `{name, origin, auth}` or for a command variable `{name, auth, variable}` (with a reserved or invalid variable `{name, auth, error}`, text at `bot-secret-destination.ts:95-103`); `alsoOn` when not empty; `authenticatorCode: true` with a key; `title`, `note` when not empty; a card as `card` with brand, last four, expiry text, `expired: true`; a contact in full as `contact`. Never a user name, a number or a value. | I:91-147 |
| F1 | `forget_secret {name}`: an invalid name "A valid credential name is required."; first this run's unsaved login of the name: `{removed: true}`; else ORG-16 `remove` as the bot: an item hidden from it gives `{removed: false}` like an unknown one. | T:69-80; I:397-407 |
| G1 | `generate_secret`: the run holds an unsaved login of this name: "This run holds a login under this name that wasn't saved. Use another name." | T:81-97 |
| G2 | Invalid input: `Invalid secret — <path>: <message>; …`, path `input` when empty. The origin goes through ORG-19 Q2, so a page URL gives its site. | S:391-404 |
| G3 | A name that is taken is never replaced: hidden → "That name can't be used. Use another name."; same destination → the texts at S:417-420 with the tool view; another → "A credential with this name already exists. Use another name.". With `command: true` the name `login_command_name(name)` is checked the same way: `A credential named <name> already exists. Use another name for the login.` | S:405-437 |
| G4 | The value: one character of every allowed kind, filled up from all, then shuffled; every choice from the system's random source without bias. Default rules from the contract. | `secrets/secret-generator.ts:6-26` |
| G5 | Login with user name: fields `Username` (visible) and `Password` (hidden); without: the value alone, which decodes as a password. Hook `save_login: Option<…>` for a login without `command` and not inside a helper; its failure: ends with the text `PROVIDER_SAVE_FAILED`, nothing saved. | S:438-469; T:98-108 |
| G6 | Saved with `create_only`. Login and command variable are saved in **one** transaction or not at all. Result `{saved: true, …tool view, command?: tool view}`; the forms of the value are hidden in this run from now on. A refusal is the tool's error with its fixed text. | S:356-374, 470-486; T:109-113 |
| H1 | `secret_request`: input of the contract; invalid: "Invalid authenticated request." Every unexpected error gives the same text. | T:115-134; H:218 |
| H2 | In this order: not usable → "Credential is unavailable. Use request_secret to save it first."; login → "Website logins can only be filled into their site with browser_act."; command → `Credential cannot be used with this authentication method. Command variables are only available to shell commands, as $<VARIABLE>.`; card or contact → H1. The URL must have exactly the saved origin and no user name, password or fragment: "This credential cannot be sent to that destination." | H:219-238 |
| H3 | Headers: `accept: application/json`, `content-type` from the input, and the header of ORG-16 `credential_header`, set last. 30 seconds in all, the run's stop ends it. Redirects are not followed. At most 1,000,000 bytes are read. | H:239-242, 296-311 |
| H4 | Where it may go: public addresses only, or also private ones when the deployment allows private endpoints (the setting CON-3 reads). An `http:` origin on a private host, with `RAKAZO_SECRETS_ALLOW_PRIVATE_HTTP=1`, goes the opposite way: every resolved address must be private, metadata addresses never. In all cases the checked address is the one dialled. | H:262-293 |
| H5 | Refused before sending: the text at H:322-323. Every other failure: "Authenticated request failed. Check the destination and credential." | H:320-326 |
| H6 | The use is recorded once (ORG-17 T1, tool name, kind, origin): after an answer, or when the request was sent and then cut off, redirected, timed out or cancelled. Not when it was refused. | H:246-260, 312-319 |
| H7 | Answer `{status, links?, headers?, body, truncated}`. The body is parsed as JSON if it is JSON, then every hidden form is replaced in keys and values, then it is cut to 20,000 characters of its JSON text. Order matters: replace, then cut. | H:303-318 |
| H8 | `links` from the `Link` header by relation (registered names in lower case, the first one counts), resolved against the request URL, http(s) only; `headers` = the paging headers of the cited list. A value over 2,000 characters, or one that contains any form of the secret (any case, also after up to three rounds of percent decoding and with `+` as a blank), is left out. Together at most 6,000 characters: the next link first, then the headers, then other links. | H:20-203 |
| R1 | Hidden forms of an API key: the value and what the header makes of it, with the encodings of the cited function. Values shorter than 6 characters are not searched for. Put all form functions of R:19-213 here; ORG-24 uses the rest. | R:19-213 |

## Access

The run's user, space and bot. A helper has the same rights as its run, except G5.

## Transactions and order

`generate_secret`: the save of ORG-16, with two prepared items in one transaction when `command` is set: login first, then the variable. `secret_request`: no transaction while the request runs.

## Build steps

1. `redaction.rs` with table tests taken from `secrets/vault/` and `secrets/bot-secrets*.test.ts`. 2. `generated_secret.rs`. 3. `paging.rs` (pure). 4. `request.rs`. 5. `generate.rs`, `vault.rs`.

## Acceptance tests

1. `list_secrets` of a vault with every kind, one blocked, one limited to another bot, one limited in another space. No user name, number or value in the result. (L2)
2. Forget: own unsaved login first, then the saved one; a hidden item stays and looks unknown. (F1)
3. Generate with each rule set, 2,000 values: kinds present, length right, only allowed symbols; login with command saves two rows; the second one refused → none. (G3 to G6)
4. `secret_request` against a local server through the test connection: header right for bearer, header, basic; redirect not followed; body that repeats the key in plain, base64 and percent form is clean; a cut exactly inside the key shows no part of it. (H3, H7, R1)
5. Origins: other port, other scheme, user name in the URL, fragment, a name that resolves to a private address with the setting off and on. (H2, H4, H5)
6. Uses: one audit row for an answer, one for a time-out after sending, none for a refusal. (H6)
7. Paging: the cases of `bot-secrets.test.ts` for `responsePaging` and `linkHeaderEntries`. (H8)
8. The effect rows of all four tools hold no value.

## Traps

- TS compares URL origins: `https://example.com:443` equals `https://example.com`.
- A header name can be in the saved `auth`; it must not replace `host`, and the contract check already refuses the reserved ones. Run that check again on the stored row.
- `truncated` is true also when only the replaced text is longer than 20,000.

## Open points

None.
