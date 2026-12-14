# ACC-21 · Mail layout in the reader's language, the welcome mail, and unsubscribing

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | ACC-1 |
| Grade | **B** (outside call; a signed link that changes one setting). Acceptance tests 1 to 5 exist before the run |
| Size | 2 HTTP routes, 1 sign-in hook, 3 mail templates; about 900 new lines without tests and without the copied language files |
| Files you may create or edit | create `crates/adapters/src/email/{mod,locale,layout,copy,templates}.rs`, `crates/adapters/src/email/locales/<locale>.json` (18 files), `crates/db/src/product_emails.rs`, `bins/api/src/product_mail.rs`, `bins/api/tests/pg_product_mail.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod email;` · `crates/db/src/lib.rs`: `pub mod product_emails;` · `bins/api/src/lib.rs`: `mod product_mail;` · `bins/api/src/app.rs`: the route · `bins/api/src/auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: the path, reason "Signed link from a mail" · `bins/api/src/auth_mail.rs`: `submit_product` (step 6) · `bins/api/src/auth_store_pg_registration.rs`, `auth_store_pg_social.rs`, `auth_store_pg.rs`: one call after the commit of each new session (step 6) |

## Scope

The building blocks for every mail of the product: language, layout, deployment copy. `GET` and `POST /api/v1/email/unsubscribe`. The welcome mail. The templates `model-credit` and `agent-import`, which ACC-22 sends.

Not in it: the job `email.lifecycle` (ACC-22); the referral mail (ACC-22); invitation (organizations) and plugin mails (connections), which use this layout; the sign-in mails, which stay English plain text.

## Today in Rust

- `crates/adapters/src/mailer.rs`: `TransactionalEmail` (74) has `html` and `headers`; Resend, SMTP and the emulator send both. `EmailProvider` (179), `configured_email_provider` (233).
- `bins/api/src/auth_mail.rs` `AuthMailQueue`: a bounded queue that is emptied at shutdown.
- `crates/auth/src/social.rs`: `display_name` (761). Nothing for languages, HTML, deployment copy.
- ACC-3 writes `marketingEmailOptOutAt` from the settings.

## Tables

- `email_sends`: key (`userId`, `kind`), `sentAt` default now.
- `user`: `id`, `email`, `name`, `locale`, `createdAt`, `marketingEmailOptOutAt`.

## Behaviour

TS: **E** = `packages/auth/src/email.tsx`, **D** = `packages/auth/src/email-copy/deployment-copy.ts`, **K** = `packages/auth/src/email-copy/email-keys.ts`, **V** = `packages/auth/src/email-copy/validate.ts`, **M** = `apps/api/src/email/marketing-email.ts`.

**Language**

| Id | Rule | TS |
|---|---|---|
| L1 | Languages: `en` and the 18 of the cited list. A saved language is matched with L2; a saved one that does not match gives `en`, the headers are then not asked. | E:67-68; K:53-73 |
| L2 | Match: trim, lower case, `_` → `-`; `pt…` → `pt-BR`; `es…` → `es`; `iw…` → `he`; `in…` → `id`; `zh` with `hant`, `tw`, `hk` or `mo` as second part → `zh-TW`, other `zh` → `zh-CN`; else the part before the first `-`. Not in the list → `en`. | `packages/core/src/locale/ui-locale.ts:33-67` |
| L3 | Nothing saved: `accept-language`. Split at `,`; a part that does not fit the pattern is skipped; quality 1 without `q`; a part counts only if its quality is higher than the best so far (so the first wins a tie, and 0 never counts) and its language is supported, where `en` counts only when it was really asked for. Else `en`. | E:69-89 |
| L4 | Sentence of the catalog, else the English sentence itself; `{name}` is replaced by the value, an unknown placeholder stays. | `packages/core/src/locale/translate.ts:5-16` |
| L5 | Greeting: `Hi {name},` with the display name, `Hi there,` when that is empty. | E:105-108 |

**Layout**

| Id | Rule | TS |
|---|---|---|
| Y1 | One HTML page with `lang` and `dir` (`rtl` for `ar` and `he`), the two colour-scheme metas, and the style block for dark mode. Card 520 px wide, radius 12, inner space `24px 32px`, Arial. Classes `email-body`, `email-card` (exactly once), `email-button`, `email-muted`. | E:118-188 |
| Y2 | Colours, light: page `#F2F2F2`, card `#FFFFFF`, text and button `#1C1C1C`, text on the button `#FCFCFC`, border `#1C1C1C1F`, small print `#1C1C1CAD`. Dark: page `#0A0A0A`, card `#161616`, text and button `#F5F5F5`, on the button `#121212`, border `#F5F5F51A`, small print `#F5F5F5A8`. | `packages/ui-tokens/src/index.ts:129-153, 193-275` |
| Y3 | Top: the word `rakazo` as text, 22 px, or a picture over the full width. A picture only where the template names one; the layout itself loads nothing. | E:152-173 |
| Y4 | With an unsubscribe link: a line, then the link `Unsubscribe` (translated) as small print, and the headers `List-Unsubscribe: <url>` and `List-Unsubscribe-Post: List-Unsubscribe=One-Click`. | E:175-201 |
| Y5 | Every text and every attribute is HTML-escaped. A link node stands where the sentence has its `{key}`. | E:260-268 |
| Y6 | Plain text beside it, built from the same blocks and not from the HTML: blocks separated by an empty line; a link is `words address`, or only the address when both are the same; pictures are left out. | E:194 (there made by a library; the wording of Y6 is ours) |

**Deployment copy**

| Id | Rule | TS |
|---|---|---|
| D1 | `EMAIL_COPY_DIR` holds `<email>.json`: language → key → text. Each file is read once per process. | D:37-97 |
| D2 | A text counts when it is not blank, its key belongs to the mail, and its placeholders (`{word}`, sorted, with repetitions) are exactly those of the key. Keys and placeholders of `welcome`, `model-credit`, `agent-import`, `referral`, `plugin-approved`: the cited table, all five. | K:5-50; V:8-58 |
| D3 | The mail is on only when English has every key. Another language's missing text is taken from English. | V:59-63; D:79-81 |
| D4 | Logged once per mail: no directory or file → info `email is off: the deployment supplies no copy for it`; unreadable or English incomplete → warning `email is off: its copy has no valid English for every key`; other problems → warning `email copy falls back to the file's English`. With the names of the problems, never the text. | D:14-30, 47-69 |

**Templates** (each: greeting first; copy of D)

| Id | Rule | TS |
|---|---|---|
| T1 | `welcome`: picture `https://rakazo.com/email/welcome.jpg`, alternative text `Rakazo`; `intro`; bold `1. <appsTitle>`, `apps` with the list of links; bold `2. <communityTitle>`, `community` with the link `Discord`; bold `3. <starTitle>`, `star` with the link `starLink`; `closing`; `signature`. Addresses as cited. | `packages/auth/src/welcome-email.tsx:8-80` |
| T2 | `model-credit`: `intro`; button `button` → `<web>/app`; link `connect` → `<web>/sign-in?next=%2Fonboarding%2Fmodel`. | `packages/auth/src/model-connection-email.tsx:8-38` |
| T3 | `agent-import`: `intro` with `{assistants}`; `other`; button `button` → `<web>/sign-in?next=%2Fapp%3Fimport`. | `packages/auth/src/agent-import-email.tsx:9-36` |
| T4 | Lists. Between items: `, `; `ja`, `zh-CN`, `zh-TW`: `、`; `ar`: every item after the first is joined with ` و` or ` أو `. Before the last item the text of the table below. | Output of `Intl.ListFormat` |

| | and | or | | and | or |
|---|---|---|---|---|---|
| en | `, and ` | `, or ` | ja | `、` | `、または` |
| ar | ` و` | ` أو ` | ko | ` 및 ` | ` 또는 ` |
| de | ` und ` | ` oder ` | nl | ` en ` | ` of ` |
| es | ` y ` | ` u ` (the last name begins with O) | pl | ` i ` | ` lub ` |
| fr | ` et ` | ` ou ` | pt-BR | ` e ` | ` ou ` |
| he | ` ו-` | ` או ` | ru | ` и ` | ` или ` |
| hi | `, और ` | ` या ` | tr | ` ve ` | ` veya ` |
| id | `, dan ` | `, atau ` | uk | ` і ` | ` або ` |
| it | ` e ` | ` o ` | zh-CN, zh-TW | `和` | `或` |

The lists are fixed: iPhone, Android, Mac, Windows, Linux (and) · Grok Bot, Hermes, OpenClaw (or), `packages/core/src/agent-import/assistants.ts:5-9`.

**Unsubscribing**

| Id | Rule | TS |
|---|---|---|
| U1 | Link: `<AUTH origin>/api/v1/email/unsubscribe?user=<id>&token=<t>`, `t` = base64url without padding of HMAC-SHA256(auth secret, `marketing-unsubscribe:<user id>`). Compared in constant time after the length. | M:8-25 |
| U2 | `GET` only shows a page and changes nothing: mail scanners open every link. Valid: a form with method `post` and the button `Unsubscribe from Rakazo emails`. Else 400 and `This link is not valid.` | M:65-79 |
| U3 | `POST` (the body is not read): sets `marketingEmailOptOutAt` to now where it is null; page `You're unsubscribed.`, also the second time and when the account is gone. Invalid: as U2. | M:80-90 |
| U4 | The page: the cited HTML, word for word; `cache-control: no-store`, `content-type: text/html; charset=utf-8`. | M:94-102 |

**Welcome**

| Id | Rule | TS |
|---|---|---|
| W1 | After each new session, when a mail provider is configured and the copy `welcome` is on. The account is at most 24 h old (database clock). Then insert into `email_sends (userId, kind 'welcome')`, doing nothing on conflict; only the one that inserted sends. | M:28-52; `packages/auth/src/index.ts:897-898`; `apps/api/src/app.ts:494-508` |
| W2 | Language: saved one, else the headers of the sign-in. | M:53-57 |
| W3 | The sign-in never waits for the mail and never fails because of it. The claim is made before sending; a mail that fails is not sent again. Log `welcome email delivery failed`: a refused address as a warning, the rest as an error, without the address. | M:58-62; `apps/api/src/email/email.ts:26-32` |

## Access

The signed link names exactly one account and can do exactly one thing: set the opt-out. It gives no session. Turning mail on again needs the settings (ACC-3).

## Transactions and order

Single statements. W1's insert is committed before the mail is handed over.

## Build steps

1. `locale.rs`. The 18 catalogs: copy `packages/auth/src/locales/*.ts` as JSON, all keys, unchanged (later mails need them), read with `include_str!`. A test checks that every file has the same keys.
2. `layout.rs`: blocks as data, `enum Block { Text(Vec<Inline>), Strong(..), Button{..}, FinePrint(..), Code(..) }`, and `render(to, locale, subject, blocks, unsubscribe, image) -> TransactionalEmail`, HTML and text from the same blocks.
3. `copy.rs`: `EmailCopy::from_dir(Option<PathBuf>)`, `available(id)`, `text(id, locale, key, values)`.
4. `templates.rs`. 5. `product_emails.rs`: `welcome_candidate`, `claim_welcome`, `opt_out`.
6. `product_mail.rs`: the route and `WelcomeMail { sent_for(user_id, headers) }`. `AuthMailQueue` gets `submit_product(message)` on its general queue; a full queue drops the mail with W3's log line. List in the report every place that calls `insert_session_on` and that each has the hook.

## Acceptance tests

1. A token made by this formula with a fixed secret and id equals the value from the cited TS function (compute it once with Node and write it down as a constant). (U1)
2. `GET` with a good link: 200 and the database is unchanged; `POST`: set; a second `POST`: the first time stays; a token of another person, one character less, no token: 400, unchanged. (U2, U3)
3. Two sign-ins of a new account at once: one mail. Account of 25 h: none. No provider, or no copy: no row in `email_sends`. (W1)
4. A provider that hangs: the sign-in answers at once; one that fails: the sign-in succeeds, one log line without the address. (W3)
5. Headers of Y4 in the Resend request and in the SMTP message.
6. L2 and L3 as a table: `de-DE`, `zh-Hans-TW`, `es-419`, `iw`, `xx, fr;q=0.5`, `*`, `en;q=0, de;q=0.1`, a broken part.
7. Copy file: missing placeholder, unknown key, blank text, English incomplete, not JSON, language missing. (D2-D4)
8. All three templates in all 19 languages: no `{…}` left, one `email-card`, `rtl` for two, the name `<b>x</b>` escaped in HTML and literal in text, each link in both.

## Traps

- `url.searchParams.set` writes a space as `+` and escapes `/` and `?`; T2 and T3 show the finished form.
- Copy texts come from the operator's file: escape them like any other text.

## Open points

- Sign-in, reset and invitation mails exist in TypeScript in all 19 languages and with this layout. Moving the Rust sign-in mails to it belongs to the sign-in area; the catalogs of step 1 already hold their sentences.
