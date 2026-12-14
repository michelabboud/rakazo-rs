# MSG-19 · Sending mail, and the bot's four email tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-18, TOOL-1; for saved files of a mail the tools area's "earlier files" (see Open points) |
| Grade | **C** (who may be written to, secrets): cases 1 to 9 are written before the run |
| Size | `mail/send` and four tools; about 1,100 new lines |
| Files you may create or edit | `crates/db/src/bot_mail_send.rs`, `crates/db/src/bot_mail.rs` (two reading functions), `crates/core/src/bot_mail.rs` (subject, addresses, message id), `bins/worker/src/run_tools/email.rs`, `bins/api/src/mail_pg.rs`, `bins/api/tests/pg_mail_send.rs`, `bins/worker/tests/pg_email_tools.rs` |
| Shared lines | one module line each in `crates/db/src/lib.rs`, `crates/core/src/lib.rs`, `bins/worker/src/run_tools/mod.rs` · `pg_procedures.rs`: `mail/send` |

**B** = `packages/adapters/src/providers/mail/bot/bot-mail-provider.ts`, **T** = `packages/adapters/src/runs/tools/run-tools-email.ts`.

## Scope
`mail/send`, `send_email`, `read_email`, `delete_email`, `claim_email_address`. Not in it: mailbox procedures (MSG-18), receiving (MSG-20), product mail (done or account area), the operator's limits per account (`user."botEmail…"`, administration).

## Today in Rust
`crates/adapters/src/mailer.rs`: `TransactionalEmail`, `EmailProvider`, `configured_bot_email_provider`. `crates/contracts/src/bots_email.rs`: `parse_bot_email_name`, `normalize_bot_email_recipient`, `is_reserved_bot_email_name`. `PgBots2Store` claims an address for `bots/claimEmailAddress` (`bins/api/src/rpc_bots2.rs`): move that query into `crates/db` and use it from both places. Domain: `pg_inbound_email_domain` (same file, 1961).

## Tables
`bot_email_messages`, `bot_email_addresses`, `bot_email_sends` (`userId`, `botId`, `sentAt`, `recipientCount`), `"user"` (`email`, `emailVerified`, `deactivatedAt`, `botEmailDailyLimit`, `botEmailRepliesEnabled`, `botEmailAllowedRecipients`).

## What the database does itself
- `bot_email_sends` refers to the person (cascade) and accepts `recipientCount` 1 to 10 only; `"user".botEmailDailyLimit` accepts 0 to 1000. Refuse such input with the messages of this plan before the database does.
- Row security gives `bot_email_sends` only a system policy: open a system context (`crates/db/src/row_security.rs`) with a reason, else the rows are simply not visible.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| S1 | One function `send_bot_email` for the app and the tool. Checks in order, each with its text: provider and domain there (`This server can't send email.`); caller is the bot's creator and in its space (`Only the bot's owner can do that.`); a recipient (`Name at least one recipient.`); to + cc at most 10 (`Send to at most 10 people at once.`); every address valid (`Invalid recipient: <address>`); text 1 to 20,000 characters; the bot has an address (`You don't have an email address yet.`). | B:217-269 |
| S2 | Answered mail: one of this bot's messages, else `No email with that id in your inbox.` | B:271-289 |
| S3 | Subject: given, else the original's, led by `Re: ` unless it starts with `re:` in any case. Secrets removed, line breaks as spaces, 500 characters. Empty: `Give the email a subject.` | B:291-305 |
| S4 | References: the original's plus its message id, the last 20; `In-Reply-To` = its message id, else its last reference. Headers only if there is one. | B:307-310,385-389 |
| S5 | Key `sent:<effect key>`, from the app `sent:mail:<row id>`. A row under the key already: not sent, the "interrupted" text word for word, with its id. | B:312-328 |
| S6 | Who may get mail: the account's own address, the addresses allowed for the account, and, if replies are switched on for it, the sender of the answered mail when that mail is received, verified, at most 30 days old and not from this server's domain. Comparison keeps the case before `@` and ignores it after. | B:330-344, `packages/db/src/bots/bot-email-sends.ts:37-51` |
| S7 | Allowance: lock `bot-email-send:<user>` (`hashtextextended(…, 0)`), user row `FOR NO KEY UPDATE`. Order: account missing, deactivated or limit ≤ 0 → disabled; address not verified; recipient not allowed; more recipients than the limit → too many; rows older than 24 h deleted; sum of recipients + new over the limit → limit; else a row. It stays also when sending fails. Texts B:346-353. Across all spaces and bots of the account. | same file 9-71 |
| S8 | Thread: the original's, else the new id. Message id `<row id@domain>`. Reply-To `<name>+t.<thread>@<domain>` when the id fits `[A-Za-z0-9_-]{1,64}` and the part before `@` is at most 64 bytes, else the plain address. | B:357-360, `bot-mail-threading.ts:13-29` |
| S9 | The row is committed **before** sending: sent, verified, read, text and subject sealed with search tokens. | B:362-383 |
| S10 | Sender `"<bot name without quotes, backslashes, line breaks>" <address>`, plain text. Failure: the row is deleted and `Sending failed (<reason>). It most likely did not go out.` | B:391-411 |
| S11 | `mail/send`: L1 and L2 of MSG-18. Codes: forbidden → FORBIDDEN; unknown original, no address → NOT_FOUND; interrupted → CONFLICT; failed → internal error; the rest BAD_REQUEST. Then the space change `mail`. Cc at most 10, subject at most 500. | B:768-795, `packages/contracts/src/artifacts/mail.ts:121-139` |
| S12 | Offers. "Mailbox": the bot has an address, the run's person is the bot's creator, trigger not `bot_message`, no group, and not a chat where others write. Claiming: the server receives mail, no address yet, the creator's own chat with a run they started. `read_email` and `delete_email` with mailbox or claiming; `send_email` then also needs a provider. | `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts:608-622,860-862`, `packages/adapters/src/runs/tools/run-tool-selection.ts:272-284,351-353` |
| S13 | Definitions word for word; unknown fields are refused. Every tool checks again that the run's person is the bot's creator. | `packages/adapters/src/tools/builtin-memory.tool-definition.ts:92-172`, T:36-52,256-267 |
| S14 | `send_email`: `to` and `cc` may also be one text. An address that contains a secret (both in lower case): `A recipient's address contains a secret. Don't send it.` Text too long after removing secrets: `The email is too long once secrets are removed. Shorten it.` Answer `{sent: true, id, from, to, cc?}`. | T:270-335 |
| S15 | `read_email` by id: secrets removed from the whole body first, then 8,000 characters from `textOffset`, `nextTextOffset` while more is left. Fields as T:94-121: `verified` for received, `sent: true` for sent; files with their path on the computer, or `unavailable`. | T:68-123 |
| S16 | List: 10, at most 20; newest first, with `since` oldest first (after `since`, before `before`). Preview 160 characters. `nextSince` = time of the newest shown, else `since`. | T:125-160,187-209 |
| S17 | Search: condition L8 of MSG-18; when it must be checked, 100 candidates. With `since` the search remembers how far it looked: the last match shown if the list is full, else the last candidate; that is also `nextSince`. | T:139-175 |
| S18 | `waitSeconds` to 120: look, then every 3 s, the last time at the deadline; ends when something is found or the run stops. While waiting, the bot's own mail does not count. | T:125-129,176-186 |
| S19 | Every answer with mail carries `untrusted: true`, and secrets are removed from all its fields. | T:94-122,205-209 |
| S20 | `delete_email`: 1 to 50 ids, received mail of this bot only; `{deleted: n}`; space change if n > 0. | T:212-228, B:427-438 |
| S21 | Claim: `This server doesn't receive email.`; name rules of the contract; the same name again is fine; other name: `You already have an address, and it can't change.` with the address; taken (also in a race): `That address isn't available. Ask for another.` A name stays taken after its bot is deleted. | T:231-254, `packages/db/src/bots/bot-email-address.ts:8-31` |

## Access
Creator of the bot only. The allowance counts per account, read without the space filter but only for this account's id.

## Transactions and order
S7 one short transaction → S9 → request with no transaction open → S10. Never hold S7's lock while sending.

## Build steps
1. Pure functions S3, S4, S8. 2. S7. 3. `send_bot_email`. 4. `mail/send`. 5. Tools.

## Acceptance tests
`pg_mail_send.rs` (local provider):
1. Table of S1. 2. Own address; allowed; foreign; case before and after `@`. (S6)
3. Reply to verified mail of 29 and 31 days, unverified, own domain, replies off. (S6)
4. Limit 10: 9 + 1, 9 + 2, 11 at once, 24 h later; two sends at the same time never pass the limit; a second bot in another space counts. (S7)
5. Provider fails: row gone, allowance used. (S10)
6. Stopped between S9 and the answer: the repeat does not send. (S5)
7. Headers, Reply-To with a long id. (S4, S8)
`pg_email_tools.rs`:
8. Offers table; each tool refuses a run of another person. (S12, S13)
9. Secret in address, subject, text; secret across the page border. (S14, S15)
10. Pages of a 20,000 character mail. (S15)
11. `since` twice without loss; search with false candidates. (S16, S17)
12. Wait: mail arrives; own mail does not end it; stop. (S18)
13. Delete: sent mail stays, another bot's stays. (S20)
14. Claim: race of two bots, second name, reserved. (S21)

## Traps
- The allowance row and the saved mail are different rows; a failed send deletes only the mail.
- `user` is a reserved word in SQL.

## Open points
- Copying a mail's files to the computer needs the tools area. Until then the paths are named as in S15 and the copy is a listed `TODO` in the report; say so.
