# ORG-19 · A bot asks for a login, a key or a code: the tool, the card, the answer

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ORG-16, TOOL-1, TOOL-5, TOOL-8 (`run_secrets.rs`), TOOL-10, TOOL-11, TOOL-14 (ending a stuck run), CON-10 (managed connectors) |
| Grade | **C** (protected input). Before the run Ari or Opus writes `bins/worker/tests/pg_request_secret.rs` and `bins/api/tests/pg_secret_answers.rs`. Deep review after the run |
| Size | 1 tool, 1 branch of `threads/answer`, 1 job; about 1,200 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/request_secret.rs`, `bins/worker/src/run_tools/request_secret/{args,connection}.rs`, `bins/worker/src/run_secrets_expiry.rs`, `crates/db/src/run_input/secret_branch.rs`, `crates/db/src/run_secret_values.rs`; edit `bins/api/src/rpc_threads_answer.rs` or the file TOOL-11 made for `threads/answer` (only: the list of branches) |
| Shared lines | `crates/db/src/lib.rs`: `pub mod run_secret_values;` · `crates/db/src/run_input.rs`: `pub mod secret_branch;` · `bins/worker/src/run_tools/mod.rs`: one `register` line · `bins/worker/src/main.rs`: `mod run_secrets_expiry;` and its registration beside the other PostgreSQL handlers |

TS below `packages/`: **T** = `adapters/src/runs/tools/run-tools-secrets.ts`, **W** = `adapters/src/secrets/run-secret.ts`, **D** = `adapters/src/secrets/bot-secret-destination.ts`, **A** = `db/src/threads/thread-ask.ts`, **L** = `adapters/src/secrets/vault/vault-login-fill.ts`, **G** = `adapters/src/runs/tools/run-tool-gate.ts`, **O** = `adapters/src/secrets/vault/vault-codes.ts`.

## Scope

The tool `request_secret`; the secret card; committing its answer or dismissal (the second `CardBranch` of TOOL-11); values kept for one run only; the job `run.forget-secrets`.

Not in it: the approval that may come before the card (TOOL-5); typing a value into a page (ORG-24, TOOL-19); deleting run values when a run ends (TOOL-8 `run_secrets.rs`, ready); the other vault tools (ORG-27).

## Today in Rust

Nothing of the tool. `rakazo_contracts::bots_secrets` has `login_answer_value`, `login_card_fields`, `normalize_one_time_code`, `OneTimeCodeTarget`, `LOGIN_FIELD_LIMIT`. Block type `ask` with `credential`, `loginFields`, `oneTimeCode`, `replaces`, `sharedBrowser`, `purpose`, `remembered`: check that each field survives a read and write (TOOL-11, "Today").

## Tables

- `secrets`: `id`, `userId` and `spaceId` of the **run**, `kind`, `ciphertext` (always the local seal, `ephemeral: true`, record id = `id`), `createdAt`. Kinds: `run-secret:<run>` an answer that is read once; `run-login:<run>:<name>` a login that was not saved, JSON `{"origin","login"}` where `login` is the encoded login; `run-code:<run>` a code waiting for its page, JSON `{"origin","code"}`; `run-code-spent:<run>` (ORG-24).
- `external_effects` with `kind = 'request_secret'`, `messages.blocks`, `runs`, `tasks.prompt`, `connections` (`status`, `connectorId`, `provider`, `providerRef`), `rakazo_jobs`.

## Behaviour: what the call asks for

| Id | Rule | TS |
|---|---|---|
| Q1 | Name, description and schema of the tool word for word. The description has two forms: with `RAKAZO_SECRETS_ALLOW_PRIVATE_HTTP=1` it names private hosts. | `adapters/src/tools/builtin-conversation.tool-definition.ts:79-144, 188-199` |
| Q2 | Reading the arguments, in this order: `credential` (object, or a text that is a JSON object); else, if any of `name`, `origin`, `auth` is at the top level, these three; else `connectionId` (trimmed; empty, `null`, `undefined` count as none); else `oneTimeCode {origin}`. A destination wins over `connectionId`. Errors: those of ORG-16 D1; `Specify a credential name, HTTPS origin, and auth method.`; `oneTimeCode needs the HTTPS origin of the page that asked for the code.`; for an `http:` origin the text `NOT_HTTPS_CODE` (D:107-108); nothing given: the text at D:153-155. | D:125-158, 199-218 |
| Q3 | Before anything is recorded (`prepare`), the arguments are cut to what is no secret: from a destination only `name`, `origin`, `auth`; a name that is none becomes `Invalid Name`; an origin becomes the site of the URL or `invalid-origin`; an `auth` that does not parse becomes the stand-in of the cited lines; from `oneTimeCode` only the site; from `fields` only labels. Effect row, card, log and approval see this form only. | D:161-312 |
| Q4 | `fields` only for a login: 1 to 8 different labels of at most 64 characters; also `{label, hidden}` objects, of which only the label counts. Error text at D:182-184. | D:170-185; T:146-148 |
| Q5 | The vault is searched as the bot (ORG-16 W3). A hidden name: "That name can't be used. Use another name." | T:152-153 |
| Q6 | The site asked for is in the saved login's `alsoOn` and nothing else differs: from here on the destination is the saved one. | T:156-163 |
| Q7 | This run already holds an unsaved login of this name for the same site: it is "held". | T:166-171 |
| Q8 | The saved item has another destination: not an exchange of a login's HTTPS site → "Remove the existing credential before changing its destination."; `replace` is not `true` and nothing is held → the text at T:181; otherwise the card will carry `replaces {id, origin}`. | T:172-185 |
| Q9 | Same command variable as another item: `Invalid credential destination — name: <name> is already exported as the same variable. Choose another name.` | T:186-191 |
| Q10 | Already known → no card, unless `replace` is `true`. Held: `{saved: false, name, origin, auth, fields: [{label, hidden}]}`. Saved: `{saved: true, …tool view, …hints}`; the tool view is D:90-104, the hints are `alsoOn` (when not empty) and `authenticatorCode: true`. | T:192-217 |
| Q11 | The effect's stored result is `{credentialSaved: <this destination>}` (the person answered): answer Q10's value, also with `replace`; nothing known any more: "The saved credential is no longer available." | T:206-216 |
| Q12 | Nothing known, a login, `replace` not `true`: exactly one usable login is saved for this origin, or, if none is, exactly one has it in `alsoOn` → answer that one as saved. | T:219-229; `vault-items.ts:63-85` |
| Q13 | `replaces` is set and the saved login has `alsoOn` or a key: the text at T:238-241, no card. | T:230-243 |

## Behaviour: the card

| Id | Rule | TS |
|---|---|---|
| C1 | The effect key of `request_secret` always uses the base key (occurrence 0), except for a code: there each request counts (T5-15). An approval before it only allows the card: a claim `executing` goes back to `intended` before the card is shown; no row changed → the uncertain result. | G:523-551; T:244-254 |
| C2 | A waiting answer of this run is looked for first (A1). A call found again without an answer goes by its effect: completed → its result; `executing` → the code may have been used: `{ok: true, submitted: true, connected: false, connectionError: "Connection could not be completed."}` for a connection, else settled as uncertain; otherwise ask. | T:347-398; W:69-85 |
| C3 | With `connectionId`: read the run's connection first. `connected`, or `pending` and the connector says ready (then the row becomes `connected`): result `{ok: true, submitted: true, connected: true}`, no card. A connector error counts as pending. | T:350-377; W:87-119 |
| C4 | Order: renew the lease (lost → stop) → flush the workspace → save the turn (TOOL-10) → settle helpers → pause. | T:399-409 |
| C5 | The block: `kind: "ask"`, `text` (a code: `Code for <host>`; else `label`, else `Code`), `input: "secret"`, `status: "pending"`, `purpose` (a code: `otp`; else the given one if known, else `otp`); and when it applies `detail` (only for a code: the label, 200 characters), `credential`, `oneTimeCode {origin}`, `replaces`, `loginFields`, `sharedBrowser: true` (a login in a space that others belong to). | T:400-438 |
| C6 | With the pause, in its transaction (`extra` of `pause_run_in`): job `run.forget-secrets {runId}` due after the time of E2, replace key `run.forget-secrets:<run>`. | T:418; `adapter-kit/src/background-jobs.ts:582-590` |
| C7 | After the commit as T11-2, and for a run started by another bot's message the wait is reported to that bot (MSG-27, when it is there). Push notice: kind `help`, title `<bot> needs an answer`, body = the card's text as plain text, hidden values removed before and after shortening. Failure to pause after a good renewal: "Could not pause this run for protected input; try sending again." | T:439-450; `run-notifications.ts:393-401` |

## Behaviour: the answer (`threads/answer`)

| Id | Rule | TS |
|---|---|---|
| N1 | Who and which card: T11-6. Only the run's user, so also for a card in a group. | W:181; A:250-286 |
| N2 | What fits the card, else the answer is not taken (409 of T11-9): a code must pass `normalize_one_time_code`; a login needs its fields through `login_answer_value(loginFields, input)`; `fields`, `username`, `remember` belong to a login card only; the answer is at most 16,384 characters, longer 400 `AnswerTooLongError`. | A:306-322; W:168-189 |
| N3 | The value is sealed **before** the transaction; inside it the card is read again and must ask for exactly the same thing, else the whole is tried again (three attempts). | W:121-265 |
| N4 | Where it goes: a credential without `remember: false` → the vault, through ORG-16 `prepare` with `bot_id` = the run's bot and `replaces` = the card's id; its refusals (blocked, full, changed destination) are the answer's 400. A login with `remember: false` → `run-login:<run>:<name>`. A code → `run-code:<run>`. Anything else → `run-secret:<run>`. | W:190-262 |
| N5 | Before storing: a login card deletes this run's `run-login` of that name, whether the new one is saved or not; a code deletes the waiting `run-code`. | W:225-245 |
| N6 | The run's `request_secret` effects that can become `approved` do; with `result = {"credentialSaved": <destination>}` for a credential. The task prompt does not change. | A:536-559 |
| N7 | Dismissal: only a secret card, empty answer, and an `intended` `request_secret` effect of the run exists; else not taken. The effect becomes `completed` with `{"ok": false, "dismissed": true}`, the prompt is extended with "The user dismissed this request." as T11-11 does. | A:168-170, 297-305, 524-535 |
| N8 | The block: `status: answered`, `answer: ""` (never the value; also not its length), `dismissed: true`, `remembered: false` for N4's second case. No `answerMessageId`. | A:579-605 |
| N9 | The card is answered by this call only. A typed message never answers it, and no spoken answer is recorded (T11-12, T11-15). | A:210-215, 439-465 |

## Behaviour: taking the value

| Id | Rule | TS |
|---|---|---|
| A1 | On the resumed call a row `run-secret:<run>` (or `run-code:<run>` for a code) of the run's user and space is read. For a code: unreadable → deleted, "The code could not be read. Ask for it again with request_secret oneTimeCode."; a code while the effect is still `intended` belongs to an earlier card → deleted, ask. | T:256-281 |
| A2 | The value is added to the values this run hides before anything else happens: for a code in the forms of ORG-24 R4, else as it is. | T:282-290 |
| A3 | A code stays stored. Result `{ok: true, submitted: true, note}`; note at T:313. | T:308-316 |
| A4 | Else: claim the effect → delete the row → only then use it. With `connectionId`: the connector's `complete {state: providerRef or provider, code}`, then ready → the row `connected`. Result `{ok: true, submitted: true, connected, connectionError?}`. A connection that is `connected` already is not completed again. Without one: `{ok: true, submitted: true}`, and for `purpose: "password"` the note at T:333. | T:317-343; W:34-50, 267-305 |
| A5 | The result cannot be stored: the uncertain result. A completed effect with a row older than or equal to the effect's `updatedAt`: leftover, delete it and answer the stored result; a newer row is a new answer and is used. | W:56-63; G:734-758 |

## Behaviour: the job `run.forget-secrets`

| Id | Rule | TS |
|---|---|---|
| E1 | Payload `{runId}`. The run is not `waiting_input`: done. Not yet older than E2 since `updatedAt`: the job again for that moment. Holds none of the four kinds: done. Else the run ends as TOOL-14 T14-9 ends a stuck run, with all its notices. | `adapters/src/runs/lifecycle/stuck-work.ts:389-411`; `adapters/src/secrets/run-secrets-expiry.ts:7-21`; `adapters/src/runs/wakeups/background-job-handlers.ts:416-418` |
| E2 | 24 hours, or `STUCK_WORK_EXPIRE_AFTER_MS` if it is between 1 minute and 30 days. | `core/src/runs/stuck-work.ts:10-34` |

## Access

The tool acts with the run's user and space; W3 of ORG-16 limits it to what this bot may use. Readers of a shared chat see the card and its state: site, name and labels, never a value or why an item is hidden.

## Transactions and order

Answer: seal (no transaction) → thread → run → vault locks of ORG-16 (`space settings`, `user` row) → value → effect → message → event. TOOL-11 fixes the first part; the vault locks come after the run, in every path. Nothing calls a connector inside a transaction.

## Build steps

1. `args.rs` (pure): Q2 to Q4 with all stand-ins.
2. `run_secret_values.rs`: encode and decode of logins and codes, `find_run_login`, `waiting(kind)`, `store_in`, `delete_in`.
3. `request_secret.rs`: Q5 to Q13, C1 to C7, A1 to A5. `connection.rs`: C3, A4.
4. `secret_branch.rs`: N2 to N8. TOOL-11's branch has a transaction only; add `async fn prepare(&self, ask, input) -> Result<Prepared, …>` to the trait with a default that returns nothing, if TOOL-11 has not done so.
5. `run_secrets_expiry.rs`.

## Acceptance tests

1. Q2 and Q3 as tables: every input shape of `adapters/src/secrets/bot-secrets.test.ts` for `resolveRequestSecretDestination`; a secret put into each wrong field is in no effect row, card, log or event.
2. Ask, answer, resume: the item is in the vault, the block has an empty answer, the model reads `saved: true`. After a worker restart between each two steps the same. (C4 to C6, N3 to N8, Q11)
3. `remember: false`: `saved: false`, no vault row, row gone when the run ends. (N4, Q10)
4. Each row of Q5 to Q13, with the text.
5. Code: asked twice gives two cards; the second answer replaces the first code; `http` page refused. (C1, N5, A1)
6. Connector code: the worker stops after the row was deleted: `complete` is not called a second time. (A4, C2)
7. Two answers at once: one is taken. The owner blocks the item while the card is open: 400 with `BLOCKED_ITEM_ANSWER`, the card stays open. (N3, N4)
8. Dismiss a secret card, a question card, a secret card whose effect is `executing`. (N7)
9. Another member of the space, the space owner, a former member answer: refused, nothing stored. (N1)
10. The job: too early, held values, no values, answered meanwhile. (E1)
11. A run paused by TS with a secret card is answered and resumed in Rust.

## Traps

- Order in A4: delete first, then use. The other way round a restart sends a single-use code twice.
- `updatedAt` of the effect and `createdAt` of the secret decide A5; both come from the database's clock.
- The card's `credential` is compared after parsing.
- An error value that contains the answer must never be wrapped or logged: refusals are the fixed texts only.

## Open points

- TOOL-11 says "CON-area" writes the secret branch. No connections package has it; it is this one.
