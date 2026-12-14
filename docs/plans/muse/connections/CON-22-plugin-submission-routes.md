# CON-22 · Public web routes for plugin submissions and page claims

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-16 (`plugin_submissions.rs`, `remote_details.rs`, `plugin_mail.rs`), CON-14 (`GitHubSource` without a token, preview) |
| Grade | C — open to the public, sends mail, confirms an address |
| Size | about 1,000 new lines without tests |
| Files you may create or edit | `bins/api/src/plugin_submission_routes.rs`, `bins/api/src/plugin_submission_input.rs`, `bins/api/src/window_counter.rs`, `crates/db/src/plugin_submissions.rs`, `bins/api/tests/plugin_submission_routes.rs` |
| Shared lines | `bins/api/src/lib.rs`: three modules · `bins/api/src/app.rs`: merge the router before the limits for API bodies, and the CORS exception W1 |

## Scope

`POST /api/v1/plugin-submissions/preview`, `POST /api/v1/plugin-submissions`, `GET /api/v1/integration-claims/confirm`, `GET /api/v1/integration-claims`, `GET /api/v1/plugin-submissions/approved`, `GET /api/v1/plugin-submissions/{id}/share`.

Not here: `GET …/{id}/share.jpg` (CON-28).

## Today in Rust

The paths and wire types exist in `crates/contracts/src/integrations.rs` (1055–1150); no route does. `bins/api/src/client_ip.rs` gives the caller's address (`ClientIp`). `auth_rate_limit.rs` counts for sign-in with its own keys; do not use it here.

## Tables

`plugin_submissions` as in CON-16. `confirmToken` holds the hex SHA-256 of the token, never the token.

## Behaviour

`S` = apps/api/src/integrations/plugin-submissions.ts, `P` = packages/contracts/src/integrations/plugins.ts, `N` = apps/api/src/http/window-counter.ts.

### Web

| Id | Rule | TS |
|---|---|---|
| W1 | The two POST paths answer every origin with `access-control-allow-origin: *`, also for the preflight. All other routes keep the normal rule. No route here reads a cookie. | S:77-80; apps/api/src/app.ts:766-777 |
| W2 | Errors are JSON `{"error": text}`, for W/C rows with another form as stated. | S:397-551 |

### Counters

| Id | Rule | TS |
|---|---|---|
| N1 | `WindowCounter(window)`: the first call of a key opens a window; the result is the number of calls in it, this one included. Windows are fixed, not sliding. The memory is per process. | N:12-39 |
| N2 | At most 10,000 keys. When full, a new key counts in a second table of at most 10,000 under its wider network (IPv6 /48, IPv4 first three numbers), and if that is full, or the key is no address, under one common key. Expired windows leave from the oldest on. | N:3-49 |
| N3 | Key of a caller: `ip:<address>`; IPv6 by its first 64 bits in lower-case hex without leading zeros; no address → `ip:unknown`. | N:52-62 |
| N4 | Limits, refused when the count is **greater**: preview 10 per caller and hour, and 15 per hour for all repository previews together; submissions 10 per caller and hour; confirmation mails 3 per address and day; receipt mails 3 per address and day; notices 20 per administrator and day. | S:61-75 |

### Input

| Id | Rule | TS |
|---|---|---|
| I1 | Web address: trimmed; without `scheme://` it gets `https://`; at most 2,048 characters; a valid address; https, else `Use an https:// URL`. | P:130-140 |
| I2 | Submission: `email` trimmed, at most 254, an address; `name` 1–80; `website?`, `logo?`, `source` as I1; `description` 1–2000; `testing?` at most 4000; `tested?` only `true`; `claimPage?` at most 100 of `a-z0-9-`, else `Use the page's URL slug`; `claimPageName?` 1–80. Texts are trimmed before the length check. Claim: `claim`, `email`, `name`, `website`, all needed. A body with a key `claim` is a claim. | P:142-178; S:248-252 |
| I3 | Every problem is one entry `{"field": path joined by ".", "message"}`, all of them, in the order of the fields in the schema. Texts for the general checks are the ones zod gives; take them from the fixture file you make from the TS tests, do not invent them. | S:239-245 |
| I4 | A claim's address must belong to the website: domain of the address equals the host (without `www.`), or one is a subdomain of the other. Else field `email`, `Use an email at your website's domain`. | S:184-192, 253-255 |
| I5 | `claimPage` without `website` → field `website`, `Enter your website to claim the page`; then I4. The claim's name is `claimPageName`, else `name`. | S:264-278 |
| I6 | Source on host `github.com`: repository, saved as `<git url>[@ref][#subdir]`. Anything else: an https MCP address, else `Use a GitHub repository or an https MCP server URL`; an address that carries a credential is refused with the text of CON-3's endpoint check. These land on field `source`. | S:101-122, 279-300 |
| I7 | `email` is saved in lower case, `testing` empty → null. | S:284, 495-497 |

### Preview

| Id | Rule | TS |
|---|---|---|
| V1 | Order: caller limit → 429 `Too many previews. Try again later.` with `retry-after: 3600`; body over 4 KiB → 413 `Request is too large`; no JSON → 400 `Send the repository URL as JSON`; bad input → 400 `Enter a GitHub repository or MCP server URL`. | S:397-414 |
| V2 | MCP address: `read_remote_details` without tools, 8 s in all. Name cut to 80 characters, else the host; description cut to 2,000, else null; website and logo only if they pass I1. `NotAnMcpServer` → 400 with its text; any other failure → 400 `Could not load details from this URL`. | S:416-450 |
| V3 | Repository: the common limit, then the preview of CON-14 with a source **without** the deployment's token, 8 s. Answer `{name, description, website}`, name as `plugin_display_name`. Failure → 400 `Could not load plugin details from this repository`. | S:451-474 |

### Submission

| Id | Rule | TS |
|---|---|---|
| C1 | Order: caller limit → 429 `Too many submissions. Try again later.`, `retry-after: 3600`; body over 32 KiB → 413 `Submission is too large`; no JSON → 400 `Send the submission as JSON`; I1–I6 → 400 `{"error":"Invalid submission","issues":[…]}`. | S:477-494 |
| C2 | *Kept claim*: the same person's waiting plugin for the same source or endpoint is linked to a claim with the same page, address and website that is `pending` or `approved`. Then this claim stays linked and needs no new confirmation. | S:357-374, 498-500 |
| C3 | A request that needs a confirmation counts against confirmations; past the limit → 429 `Too many confirmation emails. Try again later.`, `retry-after: 86400`, nothing saved. Any other request counts against receipts; past the limit only the mail is left out. | S:500-507, 532 |
| C4 | *Save*: if the same address has a row for the same source, endpoint or page in a waiting status, it is updated with a condition on that status; if the condition fails meanwhile, or there is none, a new row. Waiting: plugin `pending`; claim alone `unconfirmed` or `pending`; claim sent with a plugin only `unconfirmed`. | S:305-330, 515-529 |
| C5 | A claim: status `unconfirmed`, token of 32 random bytes in base64url, its hash saved, valid 24 h; description empty; source, logo and testing null. An updated claim gets a new token; the old link ends. | S:332-354 |
| C6 | Plugin with claim: both in one transaction, the plugin points to the claim's row. A plugin without a claim has `pageSubmissionId` null, also when updated. | S:508-530 |
| C7 | Mail after the commit: new token → confirm mail with `<web origin>/api/v1/integration-claims/confirm?token=…`; else for a plugin the receipt. Administrators are told only about a **new** plugin row. | S:531-542 |
| C8 | Answer `{"id","status"}` of the plugin, or of the claim if it came alone; with both also `claimStatus`. 201 for a new row, 200 for an updated one. | S:543-550 |
| C9 | The notice goes to each administrator address of the deployment, with the link `<web origin>/admin/plugins`. | S:389-395 |

### Confirm and public lists

| Id | Rule | TS |
|---|---|---|
| G1 | No token, unknown token, no claim, or status not `unconfirmed` → 404 plain text `This link was already used or is invalid.` | S:554-563 |
| G2 | Expired → 303 to `https://rakazo.com/integrations/<page>/claim/?expired`. | S:564-566 |
| G3 | Else UPDATE to `pending` with token and expiry null, on the condition of status and token hash; notice to administrators only if a row changed; 303 to `…/claim/?confirmed` in both cases. | S:567-573 |
| G4 | `GET /api/v1/integration-claims` → `{"claims":[{slug, website}]}`: approved claims with a website, newest first, one per page. `cache-control: public, max-age=300`. | S:617-621, 983-995 |
| G5 | `GET …/approved` → `{"plugins":[…]}`: as CON-16 M5, then one per slug, without an empty slug; `actions` unreadable or null → empty. Same header. | S:623-627, 941-980 |
| G6 | `GET …/{id}/share`: only if `PLUGIN_SHARE_CARDS_URL` is set and the row is approved with `pinnedSource`, else 404. HTML exactly as in the cited lines, every value escaped (`& < > "`), `cache-control: public, max-age=3600`. | S:575-614, 194-195 |

## Access

All routes are public. The answers never contain an address, a token, a reason or a row that is not approved, except the id and status of C8.

## Transactions and order

C2 is read before the transaction, the writes of C6 are in it. Mail is queued after the commit and never waited for.

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- `plugin_submissions` has no row security. `updatedAt` has no default. `confirmToken` is unique. The claim row is inserted before the row that points at it with `pageSubmissionId`. Expiry is compared in SQL with `statement_timestamp()`.

## Build steps

1. `window_counter.rs` with the clock as a parameter. 2. `plugin_submission_input.rs` as pure functions. 3. Save functions in `plugin_submissions.rs`. 4. Router, CORS exception, mount. 5. Tests.

## Acceptance tests

**Must exist before the run:** tests 3, 6, 8 and 9, written by the coordinator from the TS file `apps/api/src/integrations/plugin-submissions.test.ts`.

1. N1–N3: window end, 10,001st key, IPv6 with `::`, mapped and zone forms.
2. I1, I2: each limit at the edge; a bare domain; two problems at once give two entries in order.
3. I4: same domain, `www.`, subdomain both ways, another domain.
4. I6: repository with ref and folder, MCP address, http address, address with a credential.
5. V1–V3 with each text and header; the repository preview sends no authorization header.
6. C4: the same author sends again → same id, 200, one row; another address → a second row; a row approved meanwhile stays as it is and a new one appears.
7. C5, C7: the mail has the token, the table its hash; a second request makes the first link invalid.
8. C2, C6: plugin with claim, confirmed, sent again → no new confirmation; another website → a new one.
9. G1–G3: used, unknown, expired, valid; two confirmations at once → one notice.
10. C3: the fourth confirmation in a day → 429 and nothing saved; the fourth receipt → 201 without mail.
11. C9: the 21st notice is not sent, the submission is saved.
12. G4–G6: rejected, pending and unconfirmed rows appear nowhere; names with `<` and `"` are escaped.
13. W1: preflight and answer for both POST paths; another path keeps the normal origin rule.

## Traps

- Count before reading the body.
- The limit compares with `>`: ten submissions pass, the eleventh does not.
- `retry-after` is a whole window, not the rest of it.
- `claim` in the body with the value `null` is still a claim (key present) and fails with entries.

## Open points

- The counters are per process, as in TS. With several API processes each one counts for itself.
- Language of the mails: TS takes it from the request; Rust mails are English until the mail package has translations.
