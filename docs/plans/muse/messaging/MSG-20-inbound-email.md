# MSG-20 · Email to a bot: the route, saving, and what it starts

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MSG-11 (attachment save), MSG-12 (`inbound_routines.rs`), MSG-18 |
| Grade | **C** (mail that starts a bot): cases 1 to 12 are written before the run |
| Size | one route; about 1,100 new lines |
| Files you may create or edit | `crates/core/src/inbound_email.rs` (types, sender rules, thread choice), `crates/db/src/inbound_mail.rs`, `bins/api/src/email_inbound.rs`, `bins/api/tests/pg_email_inbound.rs` |
| Shared lines | `crates/core/src/lib.rs`, `crates/db/src/lib.rs`, `bins/api/src/lib.rs`: one module line each · `app.rs`: merge the router |

**E** = `apps/api/src/email/email-inbound.ts`, **H** = `packages/adapters/src/providers/mail/bot/bot-mail-threading.ts`.

## Scope
`POST /api/v1/email/inbound`: who it is for, saving, files, thread, routines and the owner's own mail. Not in it: reading and checking the raw message (MSG-29, behind the trait of N3), sending (MSG-19).

## Today in Rust
No route. `pg_inbound_email_domain` (`rpc_bots2.rs:1961`) knows the domain. Bearer comparison: the constant-time helper used by the existing webhooks. MSG-12's `deliver` starts routines or the agent once per key.

## Tables
`bot_email_addresses` (`unverifiedNoticeAt`), `bot_email_messages` (unique `botId` + `key`), `routines` (`emailSenders`, `eventFilters`, `active`, `memberUserId`), `artifacts`, `messages`, `events`.

## What the database does itself
- A trigger on `runs` refuses an insert for a paused space with SQLSTATE `RKZ01` (`This space is paused`). Keep the lock and the check of MSG-10 T2; map `RKZ01` to N5's 503, never to an internal error or a retry.
- Insert order: thread → message → task → `runs` → `public.rakazo_runs` → rows that point at the run. `steering_messages.runId`, `external_messages.runId` and similar keys point at `runs`, not at `rakazo_runs`.
- The unique key (`botId`, `key`) decides between two deliveries of one mail. Mail, artifacts, message and run need their bot, space and thread: insert these first in tests.

## Behaviour
| Id | Rule | TS file:line |
|---|---|---|
| N1 | Settings `INBOUND_EMAIL_DOMAIN` (lower case, the cited pattern) and `INBOUND_EMAIL_SECRET` (at least 32 characters) only together; otherwise the start fails with the cited texts. Neither: no route. | `apps/api/src/env.ts:525-542` |
| N2 | Bearer token wrong: 401 `{"error":"Unauthorized"}`, body not read. Over 25 MiB: 413 `Payload too large`. Recipient from `?to=`. Try again: 503 `Try again later`. All else 200: `{ok, ignored}`, `{ok, saved, skipped}` or MSG-12's answer. | E:87-100 |
| N3 | Trait `InboundEmailReader { async fn read(&self, raw) -> Result<InboundEmail, Unreadable> }`, fields as the TS type. Until MSG-29 is there the route answers 503 to every authorized request, so the relay keeps the mail. | `packages/adapters/src/email/inbound-email.ts:19-63` |
| N4 | Name of an address on this domain: before `@`, lower case, up to the first `+` or space. | E:594-606 |
| N5 | Order: other domain → ignored `not this server's domain`; no bot, archived or without chat → `no such bot`; space paused → 503; owner deactivated → `owner deactivated`; unreadable → `unreadable`; no sender → `no sender`; not authenticated only because of a temporary failure → 503. Before saving the pause is asked again. | E:102-164,247 |
| N6 | Chat: for a bot with private chats the owner's own chat. | E:136-137 |
| N7 | "Addressed": the bot's name is in To or Cc. | E:168-170 |
| N8 | Nothing may start if, first match: automated; sender not authenticated; sender on this server's domain (`from a bot`); not addressed (`not addressed to this bot`). | E:174-183 |
| N9 | Routines: active, of this bot, allowed by MSG-12's owner rule, with `emailSenders` `owner` or `domain` if the sender is the owner's address, `domain` if only the domain is equal. Newest first, then the condition (N10), then MSG-12's maximum. | E:189-228 |
| N10 | Condition fields: `from` (address and domain), `subject`, `reply` (has references), `authenticated`, `attachments` (one that is not inline). Text: `<name> <address>`, subject, body in lines. | E:65-79 |
| N11 | Candidates but none matched: nothing starts, also not N12. | E:229-231 |
| N12 | Without candidates the owner's own mail starts the bot: N8 clear, not auto-generated, fully authenticated, sender = the owner's address, which is verified, and the bot is in To. | E:184-188,232-240 |
| N13 | Saved always. `verified` = authenticated and addressed. Files and whole text are kept if it starts something or is verified; else the short text and only the names of files that are not inline. Mail that starts nothing: at most 500 received per bot in 24 h, else ignored `inbox full`. | E:248-258,414-460 |
| N14 | Stored: sender, name 500, To and Cc 100 entries each, subject 500, references, key, thread. | E:427-460 |
| N15 | Known key: the saved row. If this copy keeps files and the saved text is the short or the earlier form, the whole text replaces it (the four sealed fields and tokens together). Files are added only if the row has none and its list is readable and empty, or only names; and only if at least one was stored. A race ends the same way. | E:374-413,463-467 |
| N16 | Files: explicit ones before inline ones, with nonce `email-attachment:<bot>:<base64url sha-256 of key>:<original index>`; only kept files count toward the limit; refused: name only (inline: nothing). A storage failure fails the request. `standalone` (never a new version of a file of the owner) unless it starts something, is authenticated and not auto-generated. Inline: always. | E:252-257,470-523 |
| N17 | Thread: tag `+t.<id>` in the recipient, To, Cc (first 16 ids) that this bot has; else the newest reference known as message id (last 32); else a message that refers to this one (earliest of the 64 newest); else its own id. | H:32-170 |
| N18 | Space change `mail` for a new row. | E:259-264 |
| N19 | Nothing started: skipped reason = `no routine words`, else N8 or N12's reason, else `sender not allowed`. | E:265-286 |
| N20 | Note in the chat when the owner's address could not be confirmed: not N11, not authenticated, sender = owner, addressed. Once per 24 h: claim on the address row, system message (`meta` block, unread) `An email from your address couldn't be verified, so it wasn't acted on.` and event in one transaction; notify after. Chat hidden meanwhile: nothing, the day stays free. | E:266-274,525-580 |
| N21 | Prompt data: saved id, from, to and cc (50 entries, then `[n more]`), subject, date, the cleaned text, stored files, `unavailable` names cleaned as labels. Routine: `[Email]` as untrusted data; owner: the cited text. | E:288-310, `apps/api/src/messaging/inbound-delivery.prompt.ts:30-40` |
| N22 | Start through MSG-12: source `email`, key = the mail's key, files as blocks, the owner's person, `ownerChat`. Space being deleted: ignored `space being deleted`. | E:312-336 |
| N23 | Log lines: reason, bot id, sender's domain. Never addresses or content. | E:103-114,278-284 |

## Access
Bearer secret. The bot comes from the recipient's name only. Whose words count as instructions is decided by N8, N9 and N12 alone.

## Transactions and order
Files → row with thread → start. N20 is one transaction. No transaction during storage.

## Build steps
1. Pure functions N4, N8 to N12, N17 with tables. 2. Saving. 3. Files. 4. Route with a fixed reader in tests. 5. Note.

## Acceptance tests
`bins/api/tests/pg_email_inbound.rs` with a fixed reader:
1. Settings alone, short secret; token wrong; 25 MiB + 1; no reader: 503. (N1 to N3)
2. Each answer of N5, also the pause that comes during reading.
3. Owner, colleague of the same domain, stranger, with `owner` and `domain` routines. (N9)
4. Condition fields one by one; candidates without match start nothing. (N10, N11)
5. Owner without routine: starts; copied only, unverified account address, auto-generated, unsigned recipients: do not. (N12)
6. Automated, own domain, not named in To or Cc: saved, nothing starts. (N8, N13)
7. Same mail twice and at the same time: one row, one start. (N15, N22)
8. Copy without the bot's name first, then a proper one: files and text are added. (N15)
9. 500 saved: stranger's mail ignored, the owner's still starts. (N13)
10. Files: order, limit, refused type, storage failure → 500 and a repeat without doubles. (N16)
11. Note once for two mails at once; not for a copy that does not name the bot. (N20)
12. Routine prompt marks the mail as untrusted; secrets or addresses do not occur in logs. (N21, N23)
13. Thread by tag, reference, late arrival, foreign bot's id. (N17)

## Traps
- 200 with `ignored` is intended: any error status makes the relay send again or bounce.

## Open points
None.
