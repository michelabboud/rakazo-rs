# ORG-26 · Password managers in a run: fill, code, save a new login

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-29, ORG-24 (hook H1), ORG-27 (hook G5, `list_secrets`), TOOL-1, BIL-18 (the check for a purchase), TOOL-19 (the page browser that calls the hooks) |
| Grade | **C** (plain values pass through). Before the run Ari or Opus writes `bins/worker/tests/pg_provider_use.rs` with the fake server of ORG-29. Deep review after the run |
| Size | no procedure, no tool of its own; about 550 new lines without tests |
| Files you may create or edit | create `crates/db/src/vault/providers/{run_use,save_new}.rs`, `crates/core/src/provider_texts.rs`, `bins/worker/src/run_tools/provider_logins.rs`; edit `bins/worker/src/run_tools/vault_use.rs` (ORG-24: pass the hook), the file of ORG-27 that has `list_secrets` and `generate_secret` (one call each) |
| Shared lines | module lines in `crates/core/src/lib.rs`, `crates/db/src/vault/providers/mod.rs`, `bins/worker/src/run_tools/mod.rs` |

Below `packages/adapters/src/`: **U** = `credential-providers/external-login-use.ts`, **E** = `credential-providers/external-login-value.ts`, **T** = `credential-providers/external-login.prompt.ts`, **N** = `credential-providers/provider-login-save.ts`, **Z** = `runs/tools/run-tools-secrets.ts`, **Q** = `runs/tools/run-tool-request.ts`.

## Scope

The check before a `browser_act` call that uses a provider login; getting its fields or its code for one call; a bot's new login goes to the password manager; what `list_secrets` shows.

Not in it: typing, and the rule that a page gets a value only on the login's site (TOOL-19, ORG-24); asking a person first: a provider login has no card of its own.

## Today in Rust

Nothing. ORG-25 to ORG-29 give client, rows, `origins_for`, `find_provider_login`.

## Tables

None of its own. Reads `secrets` and `vault_credentials`; writes a new login through ORG-16 `store`. Events and refused calls go to `security_events` and `audit_events` as TOOL-1 writes them.

## Behaviour: before the call

| Id | Rule | TS |
|---|---|---|
| A1 | Only for `browser_act`, and only if `origins_for(person)` is not empty. Place: after the card and the "asks first" login of ORG-24, before the check for a purchase is made for the gate. | U:170-180; Q:716-722 |
| A2 | Names: the steps `fill_secret` and `fill_code` with a non-empty trimmed `secret`, each name once in order; a name counts as code when one of its steps is `fill_code`. | U:155-164 |
| A3 | A name that this run holds as an unsaved login (ORG-19) is not a provider login. A name that is no valid name, is hidden from the bot, or has another kind: not one either. | U:124-149 |
| A4 | None found: the call goes on. Else the **first** found login is checked in this order, and the first rule that fits ends the call with its text: more than one found → `several_logins`, T:19; its reference is invalid → `invalid`, T:4; a code is asked and the reference has no `code` → `no_code`, T:11; the call types a card → `with_card`, T:21; the call carries or would make a purchase → `with_purchase`, T:14; then A5. | U:181-205 |
| A5 | Connection not there, without key, or its origin not allowed → `not_connected`, T:4. Call of a helper → `helper`, T:17. | U:99-115 |

Copy the texts of T exactly into `provider_texts.rs`.

## Behaviour: getting the value

| Id | Rule | TS |
|---|---|---|
| G1 | The order at the fill: the call now carries an approved purchase → `with_purchase`; A5 again; ask the server; check the answer; A5 **again**; record; hand over. | U:264-329 |
| G2 | Request: POST `/v1/fill` or `/v1/code`, body `{requestId, userId, botId, runId, itemId, origin}`, `requestId` = 16 random bytes base64url, `origin` = the site chosen by ORG-24 F3. Value kind `fill` or `code` with item and origin. Cancelled together with the run. | U:293-312 |
| G3 | Fill answer: 1 to 8 fields `{label, value ≤ 4,096, hidden}` without other keys, `itemId`, `origin`, `requestId` equal to the request; the set of label and `hidden` exactly that of the saved reference, upper and lower case included; no empty value. | U:233-243, 331-353 |
| G4 | Code answer: 6 to 8 digits, `validUntil` a whole number of milliseconds later than now, the same three echoes. | U:245-251, 359-371 |
| G5 | Error of the client: text T:4, reason = its class (`refused`, `unavailable`, `invalid`, `not_allowed`). An answer against G3 or G4: T:4, reason `mismatch`. If the run was cancelled, the cancellation is passed on. | U:313-321 |
| G6 | In one tool call the same name at the same origin asks the server once for fields; a second step gets the same answer. Codes are asked each time. | U:207-231, 359 |
| G7 | Choosing the field, and no such field: ORG-24 F5. The text names the labels of the **reference**. | E:63-75 |
| G8 | Values to hide from then on: the forms ORG-24 R2 gives for a filled login with all answered fields, and for every hidden field also the forms of a password. Code: ORG-24 R4. Nothing is stored; a later run does not know them. | E:76-90, 109-116 |
| G9 | `validUntil` is the end of the code's time that ORG-24 K1 checks right before typing. The count of codes (ORG-24 K2 to K7) applies to provider logins too. | E:110-116; `runs/tools/run-tools-computer.ts:404-420` |
| G10 | No hook given, or the reference is invalid: T:4. Never fall back to another login. | E:60-62, 100-103 |

## Behaviour: records

| Id | Rule | TS |
|---|---|---|
| W1 | Handed over: event `credential.revealed`, person and space of the run, metadata `{procedure: "browser_act", kind: "credential_provider_fill" or "credential_provider_code", stage: "fill", runId, botId, connectionId, site, result: "provided"}`. | U:76-90 |
| W2 | Refused: an audit row for a denied `browser_act` call with `{reason: "credential_provider_<reason>", stage: "prepare" or "fill", code: true (only for codes), connectionId or null, site}`. | U:69-75 |
| W3 | Neither has a label, a name of a field or a value. | U:51-55 |

## Behaviour: a new login

| Id | Rule | TS |
|---|---|---|
| S1 | `generate_secret` with `type: "login"`, without `command`, not in a helper: the first connection of the person (order of `list_connections`) with key, allowed origin and a stored list with `saves`. None: the vault as before. | Z:88-103; N:30-46 |
| S2 | POST `/v1/save`. Body: `{botId, login, origin, requestId, runId, userId}`; `login` = JSON `{fields, title}` sealed as ORG-25 X6 with the nonce of this request. Value kind `save`, item empty, origin = the site. | N:47-69 |
| S3 | Answer `{itemId, requestId, code?: true}`, `requestId` equal, else `Invalid`. The vault value is a reference with this item, the labels and `hidden` of the new fields, `code` as answered, no `auto`. | N:20-24, 70-80 |
| S4 | Saved in the vault with ORG-29 V1 `provider`. Any failure of S2 or S3: the tool ends with T:8 and nothing is saved. | `secrets/vault/vault-save.ts:430-480` |

## Behaviour: `list_secrets`

| Id | Rule | TS |
|---|---|---|
| I1 | Before listing: ORG-29 `refresh` for the run's person and space; failure logged only. | Z:57-67 |
| I2 | A provider login shows `source: "provider"`, `fields` = its labels (empty when the reference is invalid), and `authenticatorCode: true` when it has `code`. A value that cannot be read adds nothing, with one warning. | E:153-185 |

## Access

The connection must belong to the person of the run. Which bot may use the login: ORG-16 W3, through `find_provider_login`.

## Transactions and order

No transaction is open while the server is asked. W1 is written before the value is given to the page browser; if it cannot be written, nothing is typed.

## Build steps

1. `provider_texts.rs`. 2. `run_use.rs`: pure `choose(found, call) -> Result<(), Refusal>` for A4; `check_connection` for A5; `ask`. 3. `provider_logins.rs`: implements ORG-24's `ExternalLogin` (one value per tool call, so G6 lives in it), the check of A1 for the request step of TOOL-1. 4. `save_new.rs` behind ORG-27's `save_login`. 5. The refresh and I2.

## Acceptance tests

1. Fill of both fields: one request at the server, two steps typed, event W1, the values are in the hide list, in no row, log or event. (G1 to G3, G6, G8)
2. A4 as a table: every reason with its text and one denied row; the server saw no request.
3. Wrong answers: other item, origin or request id; a label in other case; `hidden` turned round; one field more; an empty value; 4,097 characters: nothing typed, `mismatch` or `invalid`. (G3, G5)
4. The connection is removed while the server answers: nothing typed, `not_connected`. (G1)
5. Code: typed; expired in the answer; expired between answer and typing; the fourth in a row is refused by ORG-24 K3. (G4, G9)
6. A helper's call: T:17. (A5)
7. An unsaved login of the run with the same name is used. (A3)
8. The run is cancelled during the request: the request ends, no second event. (G5)
9. New login: with and without `saves`; server down → T:8 and no row; with `command` → the vault. (S1 to S4)
10. `list_secrets` shows an item added at the server since. (I1, I2)

## Traps

- T:4 for a missing connection and for a failed server is the same text on purpose.
- G3 compares whole lists: two equal labels cannot occur, so sorting both sides is enough.
- The clock for `validUntil` is the worker's, because the value came from outside and is compared at once.

## Open points

- None: ORG-24 H1 hands over the fields or the code; the contract with the page browser is in ORG-24.
