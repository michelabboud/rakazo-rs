# Changelog

## checkpoint/0.2.89 — Account export archive (ACC-17), built but not mounted

- **The archive:** `manifest.json` (format `rakazo-account-export`, exportedAt, user name/email/timezone, spaces by id/name/createdAt), then per space `records.jsonl`, artifact bytes under `spaces/{id}/artifacts/`, and home files under `spaces/{id}/homes/{botId}/` with `executables.json` listing the executable paths. Records are exactly the TS yields (bot_section, bot, chat_group with unowned members filtered out, page, page_version, thread, message, artifact, memory_document, memory_revision, member_memory_document, member_memory_revision, routine, scratchpad_item, agent_skill, board, ticket, ticket_comment); sealed columns (message blocks and reply quotes, thread compaction summary, memory document and revision contents) open with their space keys, unreadable reply quotes are left out with one warning, and any other unreadable sealed column fails the download. The `memory_notes` stream yields nothing because no such table exists in the Rust schema or the TS schema/client (documented divergence).
- **The ZIP writer:** stored (uncompressed) entries with data descriptors and ZIP64 end records, TS limits enforced (single file at most 0xFFFFFFFE bytes, total at most 2^32−64 MiB, 100,000 entries, 16 MiB central directory). Stored entries replace TS deflate — valid ZIP, larger output (noted divergence). Home files over 8 MiB are skipped through the oversized callback; unsupported paths (absolute, `..`, `.` or empty segments, drive-letter forms) are warned and dropped; a missing artifact object is skipped with its record kept, an unreadable one warned and skipped, and storage unavailable ends the body with an error.
- **The link:** `issue_account_token` requires a recent identity confirmation (403 `IDENTITY_CONFIRMATION_REQUIRED`, "Confirm it's you") and mints a one-time 60-second token under the single TS prefix `account-export-`. The download reads the token, prepares the manifest source, spends the token, then streams; unknown, spent, expired, wrong-owner and deactivated-user tokens all answer 410 `Export link expired`, and every answer is no-store. The channel to the client is bounded, so a client that stops reading stops the producer before any further artifact reads.
- **Not mounted yet:** TOOL-40 (HomeStore) is not in main, so per plan step 5 the download route and the `export/accountToken` procedure are built and acceptance-tested through fakes but not dispatched in production.
- **Verified:** nine new live acceptance tests (manifest shape; the records fixture including sealed opens, dropped quotes and the ownership filter; artifact bytes present and missing; token lifecycle with spent/expired/deactivated 410s; unavailable storage and sealed-break stream failures; a 65,537-file ZIP64 archive validated by `unzip -t`; home path rules and executables.json; client-stop halting reads); ACC-15 (11) and ACC-16 (8) suites green again; registry_completeness 8/8; unit tests (496 API, 160 core, 113 db); Clippy clean, ratchet green.

## checkpoint/0.2.88 — Paired phones and device invocations (ACC-16 steps 1-4)

- **The phone's procedures:** `devices/phone|grant|claim|result` on Postgres. The phone is named by its credential (SHA-256 lookup) and counts only as a live mobile of the signed-in person tied to exactly that session — a credential from another sign-in of the same person proves nothing. A refused phone gets an answer, not an error: not paired reads `{paired: false, grants: []}`, empty work, `accepted: false`. Granting is platform-checked (`app_usage.today` is android-only), share-locks the device row in its transaction, and writes one `device.granted`/`device.grant_revoked` security event per real change.
- **The work cycle:** `claim` takes at most 8 queued rows under `FOR UPDATE … SKIP LOCKED` (device and grant rows `FOR SHARE`), re-reads the clock after locking, and hands out only rows whose action, version and input still validate. `result` accepts only a claimed row inside its deadline with a grant still present and a strictly-shaped answer (the one action, version 1: `ok` with offset instants, at most 20 apps; `permission_required`; `unavailable`; any other key refused), completes the run's effect with the bot-facing text in the same transaction, removes the backup job, and signals `deviceWork`. The run side is recorded by `start`: lease-checked, one invocation per effect even under a concurrent race, deadline 90 s, backup job at deadline + 30 s.
- **Expiry:** `device.invocation-expire` settles unanswered work (`expired`/`did not pick up` unclaimed, `uncertain`/`did not answer` claimed), retries at the deadline when fired early, acks settled or missing rows, and is not held back by a paused space. The bot tool `phone_app_usage` and the waiting run side land with TOOL-1/TOOL-5 (plan step 5), so acceptance tests 10-11 wait for that framework.
- **Verified:** eight new live acceptance tests (grant/claim/answer with literal effect result, job removal, signal and grant across a restart; wrong-session refusal; concurrent claims never double-delivering and nine-rows-claim-eight; grant revoked mid-flight; late/second/extra-key/21-app answers; both expiry texts; grant-twice-one-event and iOS-platform nothing; one invocation per effect sequential and concurrent) and one worker handler test (retry-at-deadline, settle, settled-ack, missing-ack, paused-space settlement); the stale session-exemption inventory in registry_completeness refreshed to the ACC-13/14/15 device routes and green again; unit tests (495 API, 80 contracts); Clippy clean, ratchet green.

## checkpoint/0.2.87 — Browser through a paired computer (ACC-15)

- **Consent on the device:** `GET|POST|DELETE /api/devices/browser-egress/bots/{botId}` needs the device bearer and the same person's session cookie (one missing 401, different persons 403). POST asks the computer over its live connection (`browserEgressStatus`, 3 s) before one transaction share-locks the pairing, re-reads the bot in scope (own, dedicated computer, sole-member space, unarchived) and CAS-writes the approval with a fresh revision; a replayed activation answers 204 with no second question, a moved revision 409, an unconfirmed desktop 403, and success signals `browserRouting`. DELETE fences with a bare revision for the exact consent, otherwise keeps a foreign route under a new `activationRevision`; it always answers 204. Hosts follow the TS rule (public DNS names only, no IPs in any spelling, no localhost/local/internal, at most 20; empty list means every public https host), normalized to lowercase. Availability needs paired computers on and an https web origin (`bots/browserEgress` P1; `bots/clearBrowserEgress` P2 keeps the 403 owner text).
- **Tickets and the relay:** two-stage HMAC tickets (`browser` grants with setting, person, space, bot, run and fence; `desktop` invitations expiring in 12 s). The three WebSocket paths refuse 401 (no/bad/expired ticket), 403 (wrong kind, unlisted `x-rakazo-egress-host`, no run permission), 410 (used invitation), 429 (33rd tunnel of a run) and 404 (internal path at the wrong process), all bodyless. Permission is re-read from Postgres per L3 and rechecked 10 s before the 60 s cap from each check, immediately on `runs`/`browserRouting`/roster signals through one shared listener per process; bytes are bridged both ways and never logged. `route_for_run` (T1) mints the browser route for `user`/`routine`/follow-up runs after the desktop's own confirmation; nothing sets `runs.browserEgressRoute` yet (TOOL-43).
- **Verified:** thirteen new live acceptance tests over real WebSockets (consent lifecycle across a restart with its signal, quiet replay, revision race 204+409, desktop no/short/silent/offline, the four scope breaks, unpair mid-write, the four DELETE cases, host spellings, ticket refusals, tunnel bytes with reuse 410 and the 33rd-tunnel 429, six tunnel-ending triggers incl. the injected-clock 60 s cap, two-process join forwarding, non-owner clear 403 and the http-origin refusals); ACC-14's 13 and ACC-13's 14 green again; unit tests (495 API, 309 adapters, 113 db, 76 contracts); Clippy clean, ratchet green.

## checkpoint/0.2.86 — The live connection of a paired computer (ACC-14)

- **The socket hub:** `GET /api/devices/connect` upgrades a paired computer's bearer credential (refusals: 401 empty, with `x-rakazo-device-revoked: session-ended` when the sign-in ended; a plain GET still answers the 426; any other upgrade path is 404 from the guard, as TS's upgrade listener does). A new connection replaces the old (4000 `Replaced`); the record write is serialized per device and only while current; after it, a device revoked meanwhile is closed with the revoked message and 4001. Every 25 s live sockets are pinged, a missed ping ends the connection at the next beat, and heartbeats refresh the rows (database clock) and close gone, revoked, or signed-out devices. Oversize or malformed input ends only that connection. Shutdown closes with 1001 and deletes the rows before returning.
- **The wire protocol:** one request per method with the TS field limits (12 MiB content, 8 MiB file reads, 1,024 arguments, 4,096-char paths, egress hosts validated as public DNS names), frames classified error/heartbeat/done/value in TS order, deadlines from the command timeout rules (execute + 30 s, screens 2 min, others 10 min, `browserEgress` none).
- **Finding and forwarding:** `PairedComputers` (API with hub, worker without) routes by first-paired computer with a heartbeat younger than 75 s; a named device never falls back. Requests go direct when this process holds the socket, else over the internal routes (`/internal/user-devices/request|disconnect`, HMAC-derived bearer secret, 13 MiB / 1 KiB caps, NDJSON streaming, 409 when not held). The process address follows the forward-origin env (http(s) origin without credentials, else startup refuses with TS's message), then bind, then the database-route address and interface fallbacks. ACC-13's empty `LiveDevices` is replaced by the real client, so owner revoke, sign-out endings, and account hooks now close live sockets.
- **Verified:** thirteen new live acceptance tests over real WebSockets (connect/row/list/close, refusal matrix incl. the session-ended header, replacement keeping the new row, revoke mid-request, two in-process API processes forwarding with no retry, worker client and stale heartbeat, cancel direct and forwarded, another person's device unreachable, the internal routes' secret/size/shape/409/204, first-paired routing, oversize/garbage/too-large frames, missed ping with a 60 ms injected interval, shutdown 1001) and 14 new unit tests (protocol fixtures per method, hub fakes for replace/revoke/cancel/heartbeat/C6/shutdown, address and origin rules); ACC-13's suite green again on the hub harness; unit tests (495 API, 306 adapters); Clippy clean, ratchet green.


## checkpoint/0.2.85 — Paired computers and session-end device revocation (ACC-13)

- **Pairing:** `userDevices/pair` on Postgres (flag `USER_DEVICES_ENABLED`) — a browser session pairs this computer (kind `computer`, browser scope) or a mobile session pairs a phone (kind `mobile`, app scope), keyed by an HMAC pairing token derived from [userId, pairingKey] under the auth secret. A dead session or a revoked key is refused; a live key re-pairing on the same session reuses the device, on another session it answers 409 `PAIRING_KEY_TAKEN` (mobile) or 401 (computer); at most 10 live devices per kind. `userDevices/list` answers the caller's devices (live first, then revoked, newest first within each) with the bind state from the session space it was tied to. `userDevices/tie` binds a device to the calling session's space once, idempotently; a device tied to another space or a dead session is refused.
- **Session end:** `session_end` collects the devices a session change will kill inside the account transaction (`RevokeOn` rows), then after commit closes their live sockets through the `LiveDevices` seam (a no-op until ACC-14's socket hub) and writes the `userDevice` security event with the revoking caller. Sign-out revokes only that session's devices; deleting all sessions revokes everything; replacement moves devices (and page apps) to the new session. Wired at `deleteSession`, `deleteUserSessions` and in `prove_mailbox` (password reset and mailbox proof now revoke per-device with the right `revokedBy` and event instead of a blanket update).
- **Verified:** fourteen new live HTTP acceptance tests (pair/list/tie, key taken, revoked key, device limit, sign-out and all-session revocation, tie-once, flag off, no-store headers) and three live library tests for the session-end collector (ended/replaced/all-ended); the pairing token matches the Node fixture in a unit test; unit tests (495 API); Clippy clean, ratchet green.


## checkpoint/0.2.84 — Search in a space (ACC-11)

- **One query, five row kinds:** `search/query` on Postgres answers conversations, files, routines, messages and links under one 25-hit budget, conversations first. Bots (name or description, not archived, at most 5) and openable groups (not archived, at least 2 active members, name match, at most 5) lead; the remaining budget is spent in step order on bot files, group files, routines, bot-chat messages and group-chat messages, skipping later steps as soon as it fills. Everything is scoped to the session's space in one read-only snapshot; a private bot's shared thread gives nothing, and another member's private chats, files and routines never surface — not even a title.
- **Files and routines** need a naming message in the chat the caller sees (the newest one gives `messageId` and `seq`); hidden types (the MCP app HTML and kept step screenshots) never hit. Bot files are shared or the caller's own; routines follow the actor-visibility rule (own private, shared-mode shared, caller-created shared, group-chat shared) with the bot not archived.
- **Messages:** candidates match by search tokens per key version (`"searchTokens" @> $n::int[]`, the GIN-served form), by Han-pair tokens as a second predicate unioned over the same 500-row window, or by escaped plaintext ILIKE over the JSONB text (unindexed rows in token mode; the only mode without keys; indexed-or-plaintext for queries too short to tokenize). Pages run newest first (100 × 5 in token mode, 200 unindexed, 25 plain), deliveries never count, every candidate is opened and checked in memory — a row that cannot be opened fails the whole search with a 500 and one log line naming the message. Text blocks hit as messages, matching links as link hits (each link once per text), and blocks matching only as JSON fall back to one message hit carrying the query.
- **Text rules** (new `search_text` in core, with the TS unit cases): LIKE wildcards escaped, full-Unicode case-insensitive matching, link extraction with balanced brackets, trailing punctuation, the bold/code/quote rules and dedupe, and 120-unit snippets that open at the next word and never split a surrogate pair, with `"İ"`-style lowercase expansions mapped back to original offsets.
- **Replaced, left in place:** the old `pg_search_query` / `search_thread_messages` path no longer answers `/rpc/search/query` in Postgres mode (the account area now owns it); both functions remain for the in-memory router and have no Postgres caller any more.
- **Verified:** twelve new live HTTP acceptance tests (six literal hits in step order across a restart, both key versions plus plain, one-letter and mid-run Han-pair queries, literal `% _ \ "`, the phrase past page one of 120 token-sharing messages, private-bot two-member isolation, archived/thin groups giving nothing, unnamed and hidden files, the 25-cap with conversations first, link dedupe and bold/bracket unwrapping, `İ` and emoji snippet cuts, 201-char refusal, blanks, signed-out 401, another space's content) and 41 new core unit tests for the text helpers; unit tests (493 API); Clippy clean, ratchet green.

## checkpoint/0.2.83 — Bot list sections and the picture bot (ACC-10)

- **Sections:** `botSections/list`, `create`, `update` and `remove` on Postgres. Sections belong to the space: every member lists, creates, renames and removes all of them, ordered by position, creation, then id, with no space field in the answer. Create checks the target first (a bot or group of this space, not archived, else 404), then takes the space's content-creation lock (`pg_advisory_xact_lock(hashtextextended(<spaceId>, 0))`), membership, and the paused/deleting refusals, then the name: an existing section of the name is filed into when a bot or group is given (lowest position, then oldest) and is a 409 `Section name already used` without one; a new section takes the highest position plus one. The bot's or group's `sectionId` is set in the same transaction (with `updatedAt`). Names are trimmed, 1 to 60 chars, case-sensitive; giving both ids is refused before any write, and a unique-key collision from a writer outside the lock maps to the same 409.
- **Rename and remove:** rename reads the row first (unknown in this space 404), answers the row unchanged for the same name (no lock, `updatedAt` untouched, even while the space is being deleted), and only a differing name takes the lock, the taken-name check and the write. Remove locks the row `FOR UPDATE`, counts bots and groups (archived included), deletes the row, and lets the foreign keys empty the chats' sections; the answer carries both counts.
- **The picture bot:** `botAvatars/createDesigner` creates the `Avatar designer` bot (empty description and instructions, `notifyOnFinish`) under the same refusals as `bots/create` — the space lock and state, the shared policy lock, and the owner's rule on who creates bots — and answers it as `bots/create` does, with its chat and no greeting run. `botAvatars/generation` answers `{available}` from a picture-source seam that defaults to false until the models area supplies the real source check.
- **Verified:** eight new live HTTP acceptance tests (create/list-after-restart/rename/remove releasing two bots including an archived one and a group, second member's 409 and filing into the first member's section, concurrent creates settling 200/409 with one row, case-sensitivity and the 61-char/both-ids/archived refusals, foreign-space 404s, same-name rename keeping `updatedAt` and the taken-name 409, deleting and paused refusals, the designer bot with a barred member refused and generation false); unit tests (493 API); Clippy clean, ratchet green.

## checkpoint/0.2.82 — Onboarding progress: checklist, survey, product events (ACC-9)

- **Checklist:** `onboarding/checklist` on Postgres answers the four steps (first message, connect app, create routine, second bot) with credits enabled only for an active or trialing billing row that is not cancelling. Eligibility is the creator's default space inside the 30-day window; anything else is ineligible with no steps. Completed acts are granted at most once per step under account and billing-row locks (exclusive source `grant:onboarding:<user>:<step>`, 200 cents): the entry, the balance growth and one lot per grant land together, a repeat or concurrent read carries the grant over, and a failed grant keeps the step earned and is logged without failing the read. The grant mirrors the TS minimal credit path; lot preparation and balance sync stay with BIL-2.
- **Survey:** `onboarding/signupSurvey` trims and replaces all four fields under one row per person — a second save overwrites everything and keeps the original `createdAt`. `teamSize` is stored only for work answers. The UTF-16 limits (reason 2000, source 500) refuse over-long texts before any write, and the row saves even with billing off (billing gates only the analytics events). Analytics texts redact emails (V4) and stay within the same limits; person properties carry the same fields.
- **Me fields:** `billingEnabled`, `needsSignupSurvey`, `signupSurveyBeforePayment` and `onboardingWalkthrough` follow billing configuration, the answered-survey row, the trial stamp, the signup surface and the experiment variants. Billing configuration is a complete Stripe env pair (trimmed) or the loopback emulator outside production; partial configuration reads as off (BIL-6 owns the startup refusal).
- **Experiments and events:** the deterministic hash-based assignment (odd sha256 first bytes) and the product-events client (PostHog batching, visitor aliasing, person properties, flush on shutdown with a timeout) live in the adapters crate; the API converts typed events to name-plus-fields. Bad analytics settings start disabled and are logged. The sign-in step facts and the N1 opener captures (model sign-in, walkthrough credit) are wired into the account handlers with a pending-sign-ins seam the models area fills.
- **Not connected yet, and logged:** no Rust Pi catalog exists yet, so the walkthrough's provider inclusion follows the canonical id alone (included unless empty or `openai-compatible`). BIL-2 replaces the minimal grant (prepared lots, balance sync); BIL-6 owns partial-Stripe refusal and the emulator loopback guard.
- **Verified:** six live HTTP acceptance tests (eligibility and billing matrix, grants once including concurrent reads, survey storage/replacement/limits, 29-vs-31-day timing, me experiment fields, screen validation) and six live library tests (failing grant keeps the step, survey redaction and the billing gate, pseudonym fixtures, collector failures never block, bad settings start off, screen/N1/sign-in steps); unit tests (493 API, adapters experiments against the python-oracle fixture); Clippy clean, ratchet green.

## checkpoint/0.2.81 — Onboarding chat (ACC-8)

- **First bot:** `onboarding/firstBot` on Postgres — the space's not-archived Chief (spawn key first, then the oldest named Chief) is found, or created for a person with no chat history (any bot, chat group or bot deletion in this space or an own created space still joined; archived counts), unless the owner's policy bars member creation (null with 200). Chief is created with empty description and instructions, `notify_on_finish`, the orange hex and the `onboarding:first` spawn key; a concurrent creation settles on one bot (the lock check is advisory; the account transaction settles the race).
- **Greeting:** with a usable model (env summary until the models area lands; scripted runtime skips), a queued `created` run carries the word-for-word intro prompt — ask_user or prose greeting by disabled tools, display name, team-space name, and signup-survey lines only for the first bot in the creator's default space — sealed at `tasks.prompt` and mirrored. With no model, the focus card posts instead; a live intro run blocks the card. Both posts in `firstBot` are best-effort (intro, then card), each logged on failure.
- **Focus card:** `promptFocus` posts the four-option choice in one thread-locked transaction unless a user message, any `choice`/`ask` block, or a live intro run already asks; the card never makes the chat unread. `choose` answers every choice block (unknown option is the 404 before any read), posts the Got-it (read), then the cards (matched by slug/name, featured fallback) or the no-cards question, with literal texts including the curated descriptions and the 200-unit well-formed cut. `dismissFocus` marks `_dismissed` and posts nothing.
- **App connected:** `appConnected` resolves the bot's chat (a named other thread must be visible and a group chat containing the bot), then the preset path (fixed-URL preset connected for the person or organization — credential saved unless the preset needs none) or the catalog path (managed connector required; a shared organization connection by id/connector/provider, else a connected catalog entry). One serializable transaction flips matching open cards across the bounded reads (unknown entries preserved), starts at most one follow-up per requesting bot behind a confirmed request (`follow_up`, nonce `app-connected:<messageId>`, source message kept when it is the caller's own user message), then notifies and wakes after commit. Concurrent authorizations on one message both land through the thread lock.
- **Not connected yet, and logged:** no plan delivers the managed providers' catalogs, so the default catalogs answer empty with no managed connector — `choose` falls back to the no-cards question (15 s budget, timeouts and failures left out) and `appConnected` writes nothing; a connections package replaces the empty implementation. The model question stays env-only.
- **Verified:** eight new live HTTP acceptance tests (concurrent firstBot with one intro run and sealed prompt, no-model card, history/lock matrix, survey prompts by space kind, concurrent promptFocus and `start`, unknown-option 404/dismiss/C5 texts and events, preset flip with unknown entries preserved, private-thread 404 and signed-out 401) and four live library tests with fake catalogs (three/one-app choose texts and the slow-catalog C5, follow-up nonce/source/prompt with idempotent second call, two cards flipped concurrently, shared-vs-own cards, group chat, cancelled run); unit tests (493 API, 116 core, 113 db); Clippy clean, ratchet green.


## checkpoint/0.2.80 — AI data-sharing consent (ACC-7)

- **Status:** `aiConsent/status` on Postgres gathers recipients source by source — each bot's selected model (pinned credential, then the member's main model, then the deployment fallback), active routines, connected preferences and role-choice fallbacks (optional), the team-chat judge, voice connections (the default for a narrowed ask, all preferences otherwise, plus the deployment voice when no default is chosen and its allowance affords), and the effective memory provider (the space's, else the owner's account provider). A named bot or group resolves like a conversation (unknown, archived or thread-less is 404); a named routine counts even paused, and only the caller's own routines ever appear. A recipient needed anywhere is required; optional only when every mention is optional, with `declined` meaningful only then.
- **Keys and names:** the moved `ai_recipient` (now in the adapters crate, origin by `reqwest::Url`) keys on SHA-256 of `[use, provider, full address]` as before — stored consents keep matching — while the shown name carries only the address's origin, so no credentials, path or query leak. `scripted` is no recipient; `local` uses the local runtime's address. The in-memory account handlers now delegate to the same code.
- **Writes:** allow and decline recompute the list first and refuse with 409 "AI data sharing changed. Review it again." when the scope, version or keys no longer match (decline additionally requires every key optional), writing nothing; allow upserts consents and clears declines, decline upserts declines and leaves consents. Revoke deletes one key's rows or, for null, all of them in this space, then answers a fresh status. All of it is per person and per space at disclosure version 2026-11-12; older-version rows count as neither.
- **Not connected yet, and logged:** cloud agents, the image connection and page revisions contribute no recipients (a page-scoped status answers an empty list under the page scope), the Pi catalog's provider display names stand in as provider ids, and credit-funded deployment models and the speech allowance await the billing area (hosted models are not runnable here; the allowance reads as unlimited). Incomplete is visible in the log, never silent.
- **Verified:** eleven new live acceptance tests (per-person/per-space isolation surviving a restart, the three allow conflicts writing nothing, required-vs-optional decline, optional merging by target, revoke one/all scoped to one space, stale-version rows, custom-server origin naming with distinct per-address keys, paused and foreign routines, archived/thread-less/foreign bots as 404, key-list validation and signed-out 401, the scripted runtime and the default voice); the full API live library suite (80), ACC-6 settings (14) and ACC-5 approvals (11) re-run green; unit tests (493 API, adapters vectors against TS-computed hashes); Clippy clean, ratchet green.

## checkpoint/0.2.79 — Audit log read, export, retention and forwarding (ACC-2)

- **Read:** `audit/events` on Postgres — the organization comes from the actor's space; owners and admins read everyone's events, other members only their own (an asked-for `actorId` is replaced, not refused), guests get 403. Filters are equalities with `from` inclusive and `to` exclusive, newest first by (`createdAt`, `id`), cursor paging that neither skips nor repeats events sharing a timestamp, and an empty page for an unknown or foreign cursor. Unknown actor types answer as `system`, unknown outcomes as `success`, and non-scalar metadata values are dropped with one warning per row.
- **Export:** `GET /api/audit-events/export` streams the log as JSON Lines (pages of 500, one system read per page) with `cache-control: no-store`, content-disposition dated in UTC, and an `audit_log.exported` event recorded before the first line with the scoped filter as metadata. Cross-site cookie requests (untrusted Origin, Fetch Metadata without Origin, or no space header) are refused 403 before the session is read and record nothing; signed-out is 401, no access 403, bad filter 400 — all plain text. The route is a named session-guard exemption and resolves its actor through the guard's resolver.
- **Retention:** the worker prunes `audit_events` (365 days) and `security_events` (90 days) at startup and at most hourly, in 5,000-row slices. Both settings are validated at start (blank is the default; digits only, 1 to 36500, else the worker refuses to start naming the setting).
- **Forwarding:** with `AUDIT_LOG_WEBHOOK_URL` set (https, or http to loopback only, else startup fails), the worker posts settled (>60 s old) events oldest-first in batches of 500, at most 10 per pass, under the session advisory lock `audit-log-reconciler` so only one worker forwards. Success advances the cursor; failure keeps it, backs off 30 s × 2^(failures−1) capped at an hour, and logs the count and reason (status or error class, never a body). Pruning and forwarding fail independently. Redirects are not followed.
- **Verified:** six new live API acceptance tests (access matrix incl. guest 403 and former-member 401, pagination over shared timestamps with foreign cursors, date borders and every validation refusal, DTO fallbacks and metadata filtering, the 1,201-line bearer export with headers and its own export event, member-only export, and all five export refusals with no event recorded) and three worker tests (prune cutoffs with the hourly gate and bad-setting refusals, 500/500/200 forwarding with settle window, backoff and redirect failure, concurrent ticks delivering each event once); the full API live library suite (80) and unit tests (493); Clippy clean, ratchet green.

## checkpoint/0.2.78 — Space settings overrides and space policy on Postgres (ACC-6)

- **Overrides:** `spaceSettings/setOverride` and `listOverrides` run on Postgres — starting an override copies the account copy (confirmations rules and auto-review mode, model role choices, voice preference), except credentials, whose space vault starts empty; ending one drops the space copy, credentials deleted. Repeating the wanted state writes nothing, so space-copy changes survive. The write runs in a serializable transaction under the member-row lock, retrying serialization failures.
- **Policy:** `spacePolicy/get`, `save` and `delete` on Postgres. Members see the policy without tools; only the owner saves (403 `FORBIDDEN` otherwise, nothing written, no audit row). Saving canonicalizes and sorts the allowed tools, refuses disconnecting a locked model and tools the saver does not own, writes nothing when unchanged, deletes the row at "no limits", and records the `space.policy.changed` audit event in the same transaction before signalling capabilities. Saves serialize on the TS advisory lock text `space-policy:<space>`; tool-slot locks (the same texts `allowConnectedTool` uses) serialize a save against a tool append.
- **Tools:** the listing follows the TS order — connected apps by creation (first name wins), then MCP servers by name (including all-spaces and available-in), then non-skill capability installs (a plugin only with a connector), then allowed-but-disconnected apps last; each key once.
- **Shared policy helpers** for the areas that follow: own-tools and in-space tool keys, `may_create_bots`, `refuse_locked_model_change`, `assert_tool_allowed`, `allow_connected_tool`, `assert_owns_spaces_allowing`, `connection_allowed`, `sharing_organization_id`.
- **Deadlock fix:** the approval writers and the override write shared-locked the member row at transaction start, then upgraded it `FOR UPDATE` — two concurrent writers deadlocked. They now begin with the lock-free membership check (`Tenant::begin_write`) and take the member row once `FOR UPDATE`, exactly as TS `lockSpaceSettings` does.
- **Verified:** fourteen new live acceptance tests (`pg_space_settings_acceptance`: every copy path incl. credentials and voice, repeated-enable, override-vs-approval-write races, list order with an unknown stored name, policy save keys and canonicalization, unchanged/no-limits/delete, member view and refused save, model lock, tools listing, save-next-to-append races, the TS lock texts and slots against the database, restart persistence, signed-out 401s), the full API live library suite (80) and unit tests (493), ACC-5 approval (11), ACC-3 me (12) and ACC-4 API keys (8) suites re-run green; Clippy clean, ratchet green.

## checkpoint/0.2.77 — Me, preferences and the time-zone move on Postgres (ACC-3)

- **`me`:** the full account answer from Postgres — labs resolved against the deployment labs, upload and attachment limits from the environment (bad values refuse the start with the TS texts), nav links parsed and validated (reserved app routes refused however a proxy would route them), administrator from the verified email, sandbox provider and host computer from the deployment settings, and the model fields from an env-only summary the models area will replace.
- **Preferences:** one update saves locale, avatar set, chat preferences, labs and time zone together (validation writes nothing; a routine-write failure injected mid-transaction rolls the whole save back). A labs toggle locks the user row, so concurrent toggles both land and unknown stored names survive. Every committed write publishes the preferences signal, and the answer is the freshly re-read `me`.
- **Time zone:** changing the zone moves the person's routines in the old account zone in one system transaction — active repeating routines keep their wall clock (uneven intervals keep their instant, several crons carry or search, clock-change days land at the gap's end), inactive, watch, one-shot and ended routines keep their instant and only the zone label moves, and endsAt keeps its wall clock and milliseconds. Fenced updates cannot clobber a racing change; moved spaces are signalled and retimed routines woken after the commit. `adoptTimezone` sets the zone only while none is saved.
- **Restyle:** saving a bot avatar set restyles the person's unpinned bots in every space inside their own transactions (locked threads, one `bot.updated` event each, followers notified); a racing second save ends with every bot carrying its set.
- **Verified:** twelve new live acceptance tests (the full `me` field set before and after a restart, the deployment board lab, concurrent toggles, every validation refusal, combined atomicity with an injected failure, the zone-move routine matrix incl. Tokyo and the London changeover day, a two-space move with signals and wake-ups, null-zone moves, the restyle pass with pinned/other/threadless bots and racing saves, adopt-twice, signed-out 401s, bad-env start refusals) plus eight core unit tests for the move math; the full API live library suite (80) and unit tests (493); Clippy clean, ratchet green.

## checkpoint/0.2.76 — Approval rules and auto-review mode on Postgres (ACC-5)

- **Two copies:** approval rules and the auto-review mode now run on Postgres in both copies — the account's and the member's own space copy, chosen by scope or by the `confirmations` override — with the shared settings-scope repository (`settings_target`, `lock_space_settings`) ACC-6 will reuse.
- **One rule per match:** a save drops every other row of the same target (other effect or other spelling; connection tools compare by connection and case-kept path, everything else Unicode-lowercased) under the member lock and the per-match advisory lock with the exact TS lock text, so racing saves leave one row. Values are stored repaired (NUL becomes U+FFFD), and always-allow for a tool that requires approval each time is refused before any lock.
- **Expected targets:** a stale `expectedTarget` (or a scope disagreeing with it) conflicts with 409 `APPROVAL_RULES_CHANGED` and writes nothing; removing an unknown or another person's id stays `{ok:true}` unless an expected target was given. `save_standing` for every site refuses over a rule that asks or blocks every site.
- **Mode:** `autoReview/get` and `set` follow the TS mapping (product defaults enabled/auto when no row exists, `mode` wins over flags, first save fills the rest from defaults); `checkerAvailable` answers from the server's own environment configuration until the models area lands. Every committed write publishes the preferences signal.
- **Verified:** eleven new live acceptance tests (visibility across members, spaces and former membership; case and underscore matching; connection-tool identity; the tool gate for every refused tool plus resume forms; all three expected-target conflicts; 20 rounds of racing saves; a save waiting on the member lock landing in the new space copy; save_standing refusal and save; the full mode flow; validation and a legacy category row; signals and signed-out 401s; effective snapshot isolation), the full API live library suite (80), unit tests (490); Clippy clean, ratchet green.

## checkpoint/0.2.75 — Personal API keys on Postgres (ACC-4)

- **Identity gate:** `apiKeys/create` now requires a recent identity confirmation of this session (403 `IDENTITY_CONFIRMATION_REQUIRED`, "Confirm it's you") for every account, however it was created; the confirmation is read on the pool before the transaction, and the name check still comes first.
- **Limit:** `MAX_API_KEYS_PER_ACCOUNT` (blank = 50, else 1 to 2147483647) is read once into the account settings at startup and a bad value refuses the start; at the limit a create answers 409 `CONFLICT`. The count and insert stay under the locked user row, so racing creates cannot pass the limit together.
- **Signals and page:** a create and a revoke each publish the account's preferences signal after the commit; `settingsPage` resolves `/account/api-keys` against the configured web origin. The middleware-owned security events are unchanged (ACC-1 harness moved to `vault/remove`).
- **Verified:** eight live tests in `pg_api_keys.rs` (confirmation gate incl. another session, expired proof, another person's proof and a directly inserted account; limit 2 with a racing pair; other-person revoke still authenticates; signal exactly once per create and revoke; settings page URL; list order and secrecy; signed-out 401s; bad limit refuses the build) plus the full API live library suite (80) and unit tests (490); Clippy clean, ratchet green.

## checkpoint/0.2.74 — Call-events middleware and the account area on Postgres (ACC-1)

- **After-success effects:** one middleware now runs the credential and security-setting audit table (all 49 TypeScript entries), the roster signals and the space-change signals after a successful procedure call, in the TypeScript order, with the security write awaited before the answer goes out. Handlers no longer record these effects themselves; webhook rotation keeps exactly one audit row, written by the middleware.
- **Auth audit:** failed sign-ins, failed sign-ups and rate-limited auth answers are recorded in Postgres mode with the answer bytes unchanged.
- **Account area:** the account router mounts on Postgres with the call-events layers inside the session guard, resolving the actor from the stored session.
- **Verified:** three new live call-events tests (byte-identical audited call, roster signal, auth failure audit), the webhook scope tests updated to the middleware contract, the full API live library suite (80), unit tests (488); Clippy clean, ratchet green.

## checkpoint/0.2.73 — Scratchpad and trusted link sites on Postgres (T6)

- **Example area:** `scratchpad.*` (list, create, update, remove) and `trustedLinkSites.*` (list, trust, remove) now run over Postgres when a pool is wired, with the TypeScript semantics: shared items for shared bots, member-scoped items for private bots, status filters with done hidden by default, the locked-bot edit assert for shared rows (creator or Space owner), the chat-moved conflict on a stale conversation mode, and trust naming only the web site of a URL.
- **Verified:** two new live tests pass (seeded-family visibility, locked-bot forbidden edit, chat-moved conflict, trusted-site dedup and removal, plus the same paths as the runtime login); API library tests 488, Clippy clean, ratchet green (baseline tightened after the example-area TODO comment went away with its implementation).

## checkpoint/0.2.72 — Computer procedures run as the runtime login (T2)

- **Stop guard:** stopping a bot computer now claims the stop like the TypeScript handler (state/provider/kind still name the snapshot, no maintenance, no other bot's unexpired execution lease), refuses while another bot has an active run on the same computer with the claim reverted, expires the stopping bot's execution leases, and settles a gone sandbox with the gone end reason. Quarantined computers only stop the sandbox, never becoming auto-startable again.
- **Runtime login:** every computer-store transaction (status, boot, stop, takeover, release, heartbeat, quota reservation and the delegation mirror) runs in a system transaction, and boot resolves bot existence and space inside one, so PostgreSQL mode no longer silently delegates real bots to the seeded store. Reset, recover and update still ride the delegation mirror; their full replace semantics remain a later package.
- **Verified:** the existing computer lifecycle test plus a new runtime-login test (boot as the runtime login, stop refused while another bot's canonical run is active, stop proceeds once it settles) pass live; API library tests and Clippy clean, ratchet green.

## checkpoint/0.2.71 — Finished runs recorded in the main run table (T5)

- **Canonical settlement:** worker completion and failure now record the terminal outcome in the main `runs` table (status, error, completed time, lease cleared) together with its attempts and task rows, in the same transaction as the run mirror and under the same fence, so a superseded worker never settles a foreign lease. Mirror-only legacy runs keep working.
- **Sweep isolation:** the failed-run sweep settles one run per savepoint, so one poison row (for example a paused space) rolls back only itself instead of blocking the batch.
- **System transactions:** bot completion persistence, the failure sweep, ineligible-run cancellation, the repeatable-read context load and messaging delivery recording now run in system transactions, since a bare transaction as the runtime login sees nothing on the access-controlled tables.
- **Verified:** worker live suite 19/19 including a terminal-transition canonical settle test, a runtime-login canonical settle test (own-space settles, foreign space sees nothing, second settle is a no-op), the full db suites; Clippy clean, ratchet green.

## checkpoint/0.2.70 — The migrate program and Rust-owned schema steps

- **Adoption:** a database the TypeScript migrations made is adopted by recording the base step without running it, after comparing finished migration names and checksums and warning on schema differences; empty databases are created from the base, and foreign or mismatched databases are refused unchanged. The TypeScript migration table is never written.
- **Own steps:** migrations 0010 (the Rust queue, run mirror, effect receipts and queue-owner tables with their row-level security) and 0011 (the two queue trigger functions write to the queue their owner row names) ship in the runner; a step waits five seconds for locks and retries lock conflicts, and the queue policy is re-applied by every runtime-role provision so fresh databases are covered.
- **Program and startup gate:** `rakazo_migrate` (with `--check`) adopts, applies steps, provisions the runtime login and registers its key; the API and worker refuse to start on an outdated database, naming the missing steps, and only warn on steps from a newer release. Runtime schema creation is gone from both starts.
- **Reader audit:** the routine claim, the worker run store, effect receipts and public task reads run in system transactions, since the new tables carry row-level security and those paths have no tenant context; context-less reads now see nothing, as intended.
- **Verified:** nine new live adopt tests (empty and TS-made databases, four refusals, lock retry, queue triggers, departed-member disconnect), the program run end-to-end, plus the full db, worker (18) and API (77 + integration) live suites; Clippy clean, ratchet green.

## checkpoint/0.2.69 — Runtime login provisioning

- **Runtime role:** creating or updating the login named in the runtime database address, the `rakazo_app` group grants (including no updates to the audit tables and the queue policy), a SCRAM verifier instead of the plaintext password, and registering the login's bypass-key digest. A superuser or bypass-RLS login is reported and left alone; a password change takes effect on the next provision and rotates the stored digest.
- **Verified:** five live tests pass (audit tables refuse updates, rotation, pre-created member login, superuser warning, missing login), plus the verifier's known-answer unit test; Clippy clean, ratchet green.

## checkpoint/0.2.68 — Tenant transactions, paused-space refusal, audit switch

- **Tenant transactions:** the shared tenant entry point — a read-only snapshot transaction for pure reads and a locking transaction at the caller's isolation level, with distinct refusals for non-members, paused spaces and deleting spaces.
- **Paused-space refusal:** the shared SQLSTATE check for the database trigger that refuses runs in paused spaces; routine claiming wraps each firing in a savepoint so a refusal rolls the schedule advance back and the routine stays due.
- **Audit recording inside tenant transactions:** recording an audit event now switches the transaction to the system context with an explicit bypass key for the insert and restores the tenant settings afterwards.
- **Verified:** five new tenant tests plus the organization (19) and routine-order suites pass live; library tests and Clippy clean, ratchet green.

## checkpoint/0.2.67 — Template test databases and a legacy digest fix

- **Template databases:** every PostgreSQL API test now runs against its own database copied from a shared template built once from the real base schema, instead of a throwaway schema in a shared database. Seed rows insert the parent rows the real foreign keys and check constraints require, and test queries read the real `timestamp(3)` columns as timezone-less values.
- **Legacy import digest fixed:** replaying an import written by the earlier implementation compared against a digest serialized with sorted keys; a later formatting change silently altered the computed digest, so legitimate replays were refused as conflicts. The legacy digest now sorts keys explicitly again.
- **Verified:** the full API live suite passes on the real base (77 library tests plus every `pg_*` integration target), Clippy clean, ratchet check green.

## checkpoint/0.2.66 — Base schema acceptance tests

- **Seven acceptance tests:** the embedded base applies to an empty database with exactly the counted objects (183 tables, 211 policies, 32 triggers, 32 functions, 301 foreign keys) and the leases sequence; a second database applies cleanly while the runtime role exists; unqualified names resolve on the same connection afterwards; the schema comparison against a TypeScript-migrated database is empty apart from migration-history tables; the comparison finds a dropped index, a changed default, a missing policy and a changed function body; deleting a bot cascades its threads and a message without a thread is refused; and the baked-in migration list matches the TypeScript folder checksum for checksum.
- **Verified:** all seven pass live, Clippy clean, ratchet check green.

## checkpoint/0.2.65 — Live tests run on the real base schema

- **Fresh database per test:** the PostgreSQL suites that apply the base schema now each create and drop their own database instead of a throwaway schema, because the real dump names its schemas explicitly. Seed rows now insert the parent rows the real foreign keys require.
- **Schema comparison fixed:** describing a database with sequences no longer fails on the sequence data type.
- **Verified:** the full live suite passes on the real base — organization foundation 19, row decoding 6, routine order, migration, schema comparison, queues and realtime — plus 95 library tests; Clippy clean.

## checkpoint/0.2.64 — Real TypeScript base schema

- **Full base dump:** the embedded base schema is now a schema-only dump of a database migrated by all 422 TypeScript migrations, replacing the 182-table model sketch. It carries every constraint, index, trigger, function and policy TypeScript leaves behind: 183 tables, 211 policies, 32 triggers, 32 functions and 301 foreign keys. The head records the last migration and a fingerprint over all finished migrations, and creates the restricted runtime role.
- **Verified:** the dump applies verbatim to a fresh database and reproduces those counts exactly; the database library tests pass (95 passed, 3 ignored) and Clippy is clean.

## checkpoint/0.2.63 — Schema export script replaced

- **Export from a migrated database:** `scripts/export-schema.sh` replaces the old Python exporter. It dumps a TypeScript-migrated database, writes the base head with the last migration, its fingerprint and the object counts, and refreshes the matching constants block. It refuses to run without finished migration rows, and on any failure the previous files stay untouched.

## checkpoint/0.2.62 — Ratchet baselines reconciled

- **Checks green again:** the line-count and comment ratchets pass on the current tree. Seven files that grew past 1,000 lines since the baselines were frozen are now listed, and five comment allowances that no longer match the files are lowered or removed. No code changed.

## checkpoint/0.2.61 — Schema comparison and the empty model-access crate

- **Comparing schemas:** the database crate can now describe a database's tables, columns, indexes, constraints, triggers, functions, policies, row-security switches and sequences as sorted lines, and show what differs between two databases. Migration-history tables are left out. This is the tool the schema landing uses to prove a Rust-made database matches a TypeScript-made one (OPS-1 B7).
- **Empty crate:** `crates/model-access` exists as an empty library, created by the foundation before any package runs. MOD-8 fills it later; until then no package can grow model access in the wrong layer.

## checkpoint/0.2.60 — Organization change signals, security log and audit foundation

- **Change signals:** organization, space, page, vault and preference changes publish the same signals TypeScript publishes, in the same order, with the same text limits.
- **Security and audit logs:** the writers store the same events TypeScript stores, and a system transaction proves the server's own access still works before it begins.
- **Verified gates:** database library 89 passed, 3 ignored; PostgreSQL 18 suite 19 passed and 2 API tests passed, each on its own throwaway schema; Clippy with `-D warnings` clean. An independent dual review (Ari) found defects that were fixed before this checkpoint.

## checkpoint/0.2.58 — Archive, restore, copy and import bots on PostgreSQL

- **Bots, groups and templates:** with PostgreSQL, opening, archiving, restoring, duplicating and importing bots, importing groups, sharing and reviewing templates, webhook keys, bot email addresses and browser routing settings use the stored rows and the caller's rights of that moment. Something the caller may not see answers as if it did not exist.
- **Duplicates** keep the model choice and the caller's own tool connections, as in TypeScript.
- **Imports:** repeating an import returns the bot it created the first time. The fingerprint is now the one TypeScript uses; imports made by earlier Rust versions are still recognised.
- **Webhook keys** are stored encrypted, and making, changing or showing one is recorded with the action itself.
- **One damaged bot or template** no longer fails a whole list. A bot without a chat is left out of the lists.
- **File list:** a file that was just saved always shows, also when the database's clock is ahead of the API's.
- **Check before upgrading:** with `RAKAZO_STORE=postgres` the API now starts only with `ENCRYPTION_KEY` and `BETTER_AUTH_SECRET`. `NODE_ENV=development`, `NODE_ENV=test` or `RAKAZO_ALLOW_DEV_SECRETS=1` lifts this on a development machine. Use the key of the existing installation: another one cannot read what is stored. An invalid `ENCRYPTION_MASTER_KEYS` stops the start as well.
- **Still from sample data:** `bots.templates`, `bots.templateSharing`, sidebar sections, and the settings of spaces and tool servers.
- **Verified gates:** clean build of all 14 crates at `350185c`: 1533 passed, 0 failed, 145 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 144 passed, 0 failed, 1 not run (the backup drill needs its own database URL).
- **Review:** independent deep review (Claude Opus 5.5) of `89c00ec`, then of the corrections in `84af3a7`, `29bf9e8` and `350185c`: nothing blocks.

## checkpoint/0.2.57 — Members see only the conversations that are theirs

- **Who sees what:** with PostgreSQL, bots, messages, pins, search, read marks, files, routines, the live stream and public tasks check that the caller is a member of the space now, and which chat is theirs. A shared bot has one common chat; a private bot has one chat per member. Something the caller may not see gets the same answer as something that does not exist. The signed-in memory mode follows the same rules.
- **Sending** to a private bot uses the caller's own chat and creates it when needed. A message written for a chat that has moved answers `CHAT_MOVED`.
- **Live stream:** the conversation is rechecked while the stream is open, and the stream closes when access is lost. A damaged event is skipped. When storage or an encryption key is unavailable, the client is told to retry.
- **Routines:** only the owner changes a routine's configuration, and only the bot's creator adds a webhook, GitHub or email trigger. Every member who sees a routine can switch it on or off.
- **Stopping a routine run** settles the run, its attempts and its task together with the event, also when the worker holds it. A run that has already finished keeps its result.
- **Bot settings:** every member changes a shared bot. A private bot, and the choice between shared and private, belong to the creator or a space owner.
- **Pins:** one damaged message no longer fails the list, and a pinned message whose key is unavailable keeps its place.
- **Known gap, fixed next:** the worker records a finished run only in its own table, so the main run table still shows it as waiting.
- **Verified gates:** clean build of all 14 crates at `c161dd8`: 1519 passed, 0 failed, 130 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 129 passed, 0 failed, 1 not run (the backup drill needs its own database URL). One earlier run failed `unix_signals_close_listener_and_bound_stream_drain`; 60 repeats and all later runs passed, and the cause is not known.
- **Review:** independent deep review (Claude Opus 5.5) of `8cc0807`, then of the corrections in `53ddb38` and `c161dd8`: nothing blocks.

## checkpoint/0.2.56 — Stored rows are read correctly or reported as unreadable

- **Timestamps:** API keys, routines, messaging, public tasks and the worker conversation now read both column types: the zone-less UTC columns of a database created by the TypeScript app and the `timestamptz` columns of the schema exported here. One decoder in `crates/db` serves the API, the worker and the database crate. API key expiry is enforced on both.
- **No silent defaults:** in `crates/db`, a missing column, a wrong type or an unexpected NULL is an error instead of an empty value.
- **One bad row does not stop the others:** due routines, routine lists and outgoing messages skip an unreadable row, log its id and leave it unchanged. Opening that row directly returns an error.
- **Content encryption migration:** it stops at a row it cannot read, naming table and id but never content, and resumes after the repair. It pages by primary key. Re-encryption loads the newest key first. A typed prompt that only starts like encrypted text is treated as text.
- **Check before migrating content:** a message whose thread no longer exists stops the migration. Delete it or restore its thread, then run the migration again.
- **Tool actions:** when the record of an earlier action cannot be read, the action is not repeated.
- **Routine email senders** are stored in the form the TypeScript app uses; the earlier form is still read.
- **Verified gates:** clean build of all 14 crates at `f7de22e`: 1,514 passed, 0 failed, 116 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 115 passed, 0 failed, 1 not run (the backup drill needs its own database URL).
- **Review:** independent deep review (Claude Opus 5.5) of `6e92200`: nothing blocks. `f7de22e` fixes its four main findings and two minor ones and was checked by the coordinator only.

## checkpoint/0.2.55 — Sign-in, sign-up and mail requests are limited

- **Per client ([ADR 0002](docs/adr/0002-request-limits-on-sign-in.md)):** the sign-in, sign-up, code, reset and passkey routes have the limits of the TypeScript server, and completing a password reset has one too. A test walks the mounted routes, so a new changing route needs a limit or a written exemption.
- **Per email address:** 20 wrong passwords and five mails of each kind in 15 minutes, the same answer whether or not the account exists. A browser that signed in before keeps its own allowance, so strangers cannot use it up; an address has at most nine allowances.
- **Shared counters:** in PostgreSQL mode all API instances count together in the existing `"rateLimit"` table. Refused requests answer 429 with `Retry-After`; an unavailable store answers 503.
- **Password hashing** runs outside the async threads, at most one per logical CPU. A request that waits three seconds for a free one gets 503 with `Retry-After`, which is not counted as a wrong password.
- **Client addresses:** forwarding headers count only when they come from a trusted proxy. Proxy host names are resolved in the background.
- **Storage errors** in the sign-in store use fixed messages.
- **Check before upgrading:**
  - `BETTER_AUTH_SECRET` is now required with `RAKAZO_STORE=postgres`, the same on every instance. Without it the server does not start, unless `AUTH_RATE_LIMIT_ENABLED=false`.
  - Behind a reverse proxy, set `TRUSTED_PROXIES`; otherwise all visitors can count as one client. With the API port published directly from a container, set `TRUSTED_PROXIES=none`.
  - Limits are on in every environment, not only in production as in TypeScript.
- **Verified gates:** clean build of all 14 crates at `ee70b2e`: 1,510 passed, 0 failed, 105 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 104 passed, 0 failed, 1 not run (the backup drill needs its own database URL). `25aae00` changes only `rakazo-api` and the ADR (browser allowance on servers without mail); `rakazo-api` then passed from a clean build with 552 tests, 66 on PostgreSQL and Clippy clean.
- **Review:** three independent deep reviews (Claude Opus 5.5), the last of `ee70b2e`: nothing blocks. `25aae00` carries out its one request and was checked by the coordinator only.

## checkpoint/0.2.54 — Bots know their conversation and their instructions

- **Instructions (`bins/worker/src/run_context/`):** a run in PostgreSQL mode gives the model the bot's identity, its owner's instructions, and the time, speaker and trust rules, in the wording of the TypeScript server.
- **Conversation:** the model gets the earlier messages of the thread, with speaker labels, quoted replies, partial replies and the saved summary of a long conversation, up to the model's window. Before, a bot saw only the newest message.
- **Boundaries:** space, bot, member, conversation mode and external chat are checked in the query that loads the messages. The API and the worker share one reader for sealed content; content that cannot be opened fails the run.
- **Output limits:** a reply cut at the model's output limit is continued instead of being stored as complete. Saved model limits are applied per provider.
- **Failures:** provider errors are stored as fixed messages with the HTTP status. Losing a run's lease no longer stores "stopped" as the bot's reply. A run cancelled by the worker shows in the chat.
- **Routines:** an occurrence and its job are committed together, so a crash in between no longer loses it.
- **Check before upgrading:** a routine occurrence created just before the upgrade, whose job was not yet written, is failed after about 5 minutes.
- **Not included yet:** memory recall, scratchpad, tickets, images, computer and browser context, and writing new summaries.
- **Verified gates:** clean build of all 14 crates at `c132f51`: 1,460 passed, 0 failed, 99 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 97 passed, 1 failed, 1 not run (the backup drill needs its own database URL). The failure, `enqueue_claim_ack_and_lease_reclaim`, waited 1.3 seconds for a 1-second lease while this host's clock steps back by 0.65 seconds every 32 seconds. `55731cc` changes only that test, which now ages the lease in the database; it then passed 71 of 71 runs over two minutes. The whole gate was not repeated.
- **Review:** independent deep reviews (Claude Opus 5.5) up to `ba3b336`; their last request is fixed in `936942b`, and no blocking finding is open.

## checkpoint/0.2.53 — Public API tasks are stored in PostgreSQL and survive restarts

- **Public tasks (`crates/db/src/public_tasks.rs`, `bins/api/src/public_api.rs`):** in PostgreSQL mode a task sent to `/api/v1` is written together with its run and its job, and the worker carries it out. Reading, waiting, streaming and follow-ups work from any API instance and after a restart.
- **Access:** every read checks the key, its owner, the space membership and whether the space is paused. The public API lists and runs shared bots only; private and archived bots answer 404.
- **Other work is left alone:** a public send cancels nothing. An app send cancels only the same member's own queued runs in that space.
- **Follow-ups:** a later turn of a task waits until the earlier one has ended.
- **Streams:** a healthy stream has no time limit. The deadline starts at the first storage failure. One key, and one user, may hold 20 open streams.
- **Outages:** a database failure during the key check or a send answers 503 instead of trying the keys held in memory.
- **Stuck runs (`bins/worker/src/run_failure.rs`):** a run whose job is gone is failed after 5 minutes, so its task ends and later turns proceed.
- **Check before upgrading:** after the first start, the worker fails old runs left active without a job, up to 100 every 30 seconds.
- **Known limit:** a worker crash at the moment a routine is started can still lose that occurrence. The fix comes with the worker conversation.
- **Verified gates:** clean build of all 14 crates at `4144080`: 1,423 passed, 0 failed, 83 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 82 passed, 0 failed, 1 not run (the backup drill needs its own database URL).
- **Review:** independent deep review (Claude Opus 5.5) of every round up to `22491b7`; no blocking finding is open. The merge with the home space was checked by the coordinator and the gate, not by a separate review.

## checkpoint/0.2.52 — Every account has a home space; sessions pick a space

- **Home space (`bins/api/src/auth_home_pg.rs`):** password, emailed-code, social, single sign-on and directory sign-up create the account together with its personal organization, space, membership, memory page and notification settings, in one transaction, with the same ids and names as TypeScript.
- **Existing accounts:** before it listens, the server creates missing homes. An account that cannot get one is logged and skipped; lock timeouts and lost connections are retried within bounds.
- **Active space (`auth_session_space_pg.rs`):** a session keeps its organization and chooses its space as TypeScript does. A request reaches only spaces the person is a member of.
- **Public API:** lists and runs bots in every space the key's owner belongs to, and refuses keys of deactivated owners.
- **Directory accounts:** the account's own empty home does not count as use, so the first single sign-on still works; a bot in it does count.
- **Timestamps (`pg_timestamp.rs`):** the API reads timestamp columns with and without a time zone, so it can read a database created by the TypeScript app. One-time codes are consumed only when their row could be read. `crates/db` follows in its own change.
- **Check before upgrading:**
  - In PostgreSQL mode the server no longer starts while the database is unreachable or not migrated, or while `ENCRYPTION_KEY` or `ENCRYPTION_MASTER_KEYS` is invalid.
  - During a rolling upgrade an old server can still create accounts without a home. Restart one upgraded instance afterwards.
  - Look for `skipped personal space backfill` in the first start-up log; `RUNBOOK.md` says what to do.
- **Verified gates:** clean build of all 14 crates at `d538480`: 1,409 passed, 0 failed, 76 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 75 passed, 0 failed, 1 not run (the backup drill needs its own database URL). The end-to-end test with the real server, worker and command-line program passes for the first time.
- **Review:** independent deep review (Claude Opus 5.5) of `c003b93` and a follow-up of its fixes; no blocking finding is open.

## checkpoint/0.2.51 — One sign-up policy on every path that creates an account; mailbox proof

- **Sign-up policy (`bins/api/src/auth_*registration*.rs`):** `SIGNUPS_ENABLED`, `SIGNUP_ALLOWLIST` and `AUTH_PASSWORD_ENABLED` now apply to password, emailed-code, social, single sign-on (OIDC) and directory (SCIM) sign-up. A server with an allowlist gives a session only to a verified address; an open server signs people in at once, as TypeScript does.
- **Mailbox proof ([ADR 0001](docs/adr/0001-mailbox-proof-and-existing-credentials.md)):** on an account whose address was never verified, the first emailed code or password reset removes what was added before it: passkeys, linked providers, API keys and other sessions, and the password as well when a code is used. A verification link keeps the password only in the browser that signed up; elsewhere the person signs in with an emailed code.
- **Reset and verification mail:** links go only to configured web origins. Mail leaves through one bounded queue with a limit on waiting messages.
- **API keys:** creation locks the account, rechecks the session, counts and inserts in one transaction.
- **Sessions and passkeys:** refresh, rename and registration recheck the session under the account lock.
- **Check before upgrading:**
  - Set `WEB_ORIGIN`. With only `BETTER_AUTH_URL`, mail links return to `http://127.0.0.1:5173`.
  - `AUTH_PASSWORD_ENABLED=false` also turns off emailed codes and passkeys, and needs a complete OIDC configuration to start.
  - A nonempty `SIGNUP_ALLOWLIST` requires verified addresses: people who never verified theirs must do so before they can sign in.
  - Use the same `BETTER_AUTH_SECRET` on every API instance, and allow 25 seconds for shutdown.
  - `RAKAZO_FIRST_ACCOUNT_SETUP=true` has no effect; `RUNBOOK.md` describes how to create the first account on a closed server.
- **Different from TypeScript:** a directory-created account whose owner sets a password before the first single sign-on must link the provider from account settings.
- **Verified gates:** clean build of all 14 crates at `c10d6c1`: 1,406 passed, 0 failed, 62 ignored; Clippy with `-D warnings` clean. PostgreSQL 18, each test on its own fresh database: 60 passed, 1 failed, 1 not run (the backup drill needs its own database URL). The failure is the known `real_binaries_pg_api_worker_cli_fake_model_lifecycle`, see `BACKLOG.md`. `c31528c` adds three PostgreSQL tests and one in-memory test and changes no product code; `rakazo-api` then passed completely from a clean build, with 28 sign-in tests on PostgreSQL, 0 failed.
- **Review:** four independent deep reviews (Claude Opus 5.5), the last of `23fe57b`; no blocking finding is open.

## checkpoint/0.2.50 — One sign-in guard over every served product route; clock-tolerant tests

- **Sign-in (`bins/api/src/{app,auth_guard}.rs`):** every served product route now requires a signed-in member by default. The guard wraps the assembled router once, and the exempt routes are listed and pinned by a test, so a new route is protected unless it is exempted on purpose.
- **Browser origins (`auth_guard/origins.rs`):** requests that carry the session cookie are accepted only from configured origins, with the same rules as TypeScript. An invalid `WEB_ORIGIN`, `RAKAZO_WEB_ORIGIN` or `BETTER_AUTH_URL` stops startup; a blank or malformed `API_URL` is ignored. The settings are in `RUNBOOK.md`. **Check `WEB_ORIGIN` before upgrading: a browser on an origin that is not configured is refused.**
- **Storage outages:** session and subscribe lookups answer 503 with `Retry-After` when the database is unreachable and 500 for a permanent error. A request waits at most 10 seconds for a connection, as in TypeScript.
- **Tests:** five tests relied on margins of a second or less against the system clock and failed when the host stepped it back; they now tolerate it.
- **Verified gates:** clean build of all 14 crates at `ba2b0d0`: 1,365 passed, 1 failed, 41 ignored; Clippy with `-D warnings` clean. The failure was a new test that captured log output; it was rewritten in `d4d4bce`, which touches only `rakazo-api`, and that crate then passed completely (451 passed, 0 failed), Clippy included. PostgreSQL 18, each test on its own fresh database: 39 passed, 1 failed, 1 not run (the backup drill needs its own database URL). The failure is the known `real_binaries_pg_api_worker_cli_fake_model_lifecycle`, see `BACKLOG.md`. The two queue tests passed 15 repeats each.
- **Review:** independent deep reviews (Claude Opus 5.5) of `5b51345`, `5b04de5` and `8ed5311`; no blocking finding is open. `9d9c752` and `d4d4bce` follow from the last review and the test run and were checked by the coordinator.

## checkpoint/0.2.49 — Batch C, task C1: named queues, successor enqueue, safe outbound HTTP, callback signing

- **Named queues (`crates/db/src/{queue,memory_queue}.rs`):** a claim without a queue selector now also takes jobs that carry a queue name, with at most one live claim per name. PostgreSQL serializes a name with a transaction advisory lock and rechecks live leases before granting one; a blocked name does not hold back other due jobs, and an expired lease frees its name.
- **Successor enqueue:** `enqueue_after_claim` (and `enqueue_after_claim_in` for a caller's transaction) lets a handler re-queue its own key. The claimed row loses its key and its remaining retries but keeps its lease, so one key never has two retry chains. Plain `enqueue` is unchanged.
- **Safe outbound HTTP (`crates/adapters/src/safe_http.rs`):** HTTPS only, allowed ports, no credentials in the URL, one lookup, refusal if any answer is not public, connection pinned to the checked addresses, no redirects or environment proxies, one deadline, capped response.
- **Callback signing (`crates/auth/src/task_callback.rs`):** root key, secret, signature and header names match the TypeScript server, proven by vectors generated with Node.
- **Verified gates:** `cargo test --workspace --locked`: 1,329 passed, 0 failed, 38 ignored. Clippy with `-D warnings`: clean. PostgreSQL 18, each test on its own fresh database: 36 passed, 1 failed, 1 not run (the backup drill needs its own database URL). The failure is `real_binaries_pg_api_worker_cli_fake_model_lifecycle`, which uses a seeded bot that has no thread row; it does not involve this change and is listed in `BACKLOG.md`.
- **Not tested:** refusal of an untrusted certificate in `safe_http`; a fixture needs a new test dependency.
- **Review:** one independent deep review (Claude Opus 5.5) of `68b048f`; its one required fix and two of its test gaps are in `c52f84a`.
- **Correction (2026-12-13):** that test run reused compiled crates from another worktree, so it did not run the 10 unit tests of `safe_http` and `task_callback`. They passed in the full builds of `68b048f` (same source for both files) and of the sign-up lane, and all of it ran again from a clean build for 0.2.50.

## checkpoint/0.2.48 — Batch B: H2 remainder (PostgreSQL artifacts + sealed local object storage)

- **Local object storage (`bins/api/src/artifact_storage.rs`):** `LocalArtifactStorage` stages and opens `<DATA_DIR>/artifacts/<spaceId>/<storageKey>` with path-segment validation, `0o600` file permissions on Unix, and per-space `seal_artifact` / `open_artifact` encryption via `space_keys` when `ENCRYPTION_KEY` is configured (legacy plaintext remains readable).
- **PostgreSQL artifacts store (`bins/api/src/artifacts_pg.rs`):** `PgArtifactsStore` implements all 8 `artifacts.*` procedures (`create`, `get`, `getById`, `list`, `listSpace`, `listVersions`, `markUp`, `remove`) against the `"artifacts"` table under `SignedInGuard` actor isolation (`spaceId`, `botId`/`groupId`, private-bot `memberUserId`), staging bytes outside the SQL transaction, serializing family versioning with `pg_advisory_xact_lock`, enforcing `clientNonce` replay with compensating removal of duplicate staged files, and deleting both DB rows and disk files on `remove`. `collections.*` and `pins.*` delegate to `Artifacts2Store`.
- **Router wiring (`bins/api/src/{app,rpc_artifacts2,lib}.rs`):** Postgres mode in `live_router` mounts `rpc_artifacts2::router_with_guard_pg`; memory mode retains the seeded store.
- **Gated PG18 proof (`bins/api/tests/pg_artifacts.rs`):** `pg_artifacts_sealed_storage_replay_versions_send_and_remove` verifies sealed bytes on disk (no plaintext), `clientNonce` replay compensation, v1/v2 `listVersions` & `listSpace`, cross-router restart `threads.send` attachment + `artifacts.get`/`getById`, cross-space 404 isolation, and family removal of rows + disk files.
- **Verified gates:** `cargo test --workspace --locked` (68 suites: 1,325 passed, 0 failed, 36 ignored); `cargo clippy --workspace --locked --all-targets -- -D warnings` clean; PG18 `pg_artifacts` + `thread_send_content` passed (2/2); new files within `rakazo-devops` line/comment ratchets (`artifact_storage.rs` 192 lines, `artifacts_pg.rs` 983 lines).

## checkpoint/0.2.47 — Batch A: strict Clippy clean, H3/H4 startup hardening, L1 honest PG18 test gates

- **Clippy clean:** Fixed pre-existing `-D warnings` lints in `bins/worker/tests/pg_messaging_delivery.rs` (`ScriptedReplies` alias for `clippy::type-complexity`) and `bins/worker/src/messaging_delivery.rs` (`empty-line-after-outer-attr` and `redundant-pattern-matching`).
- **H3 / H4 startup hardening:**
  - `bins/worker/src/config.rs`: removed runtime `TEST_DATABASE_URL` fallback (`DATABASE_URL` only), added strict `resolve_storage_mode` validation rejecting unknown `RAKAZO_STORE`/`WAKEUP_DRIVER` values, conflicting store/driver pairs, and explicit Postgres without `DATABASE_URL`; added OS-random hex incarnation suffix to `worker_id` (`rakazo-worker-<pid>-<16hex>`).
  - `bins/api/src/{app,main}.rs`: added strict `parse_store_kind` and pre-bind validation in `run()` so unknown `RAKAZO_STORE` or `RAKAZO_STORE=postgres` without a valid `DATABASE_URL` returns `InvalidInput` cleanly before `TcpListener::bind`.
- **L1 honest test gates:** Converted all silent early-return `TEST_DATABASE_URL`, `RAKAZO_BACKUP_DRILL_URL`, and `RAKAZO_LIVE_BINARIES` tests across 29 files into explicit `#[ignore = "..."]` gates that panic if explicitly invoked without their prerequisite.
- **PG18 test isolation fixes:** Fixed `crates/memory/tests/postgres_memory.rs` (drop fresh stub tables after run + support real `space_members` columns), `bins/worker/tests/live_runtime.rs` (migrate + seed thread/bot/space for `0.2.43` completion persistence and check `claim_supported` for `run.continue`), and `bins/worker/tests/pg_content_migration.rs` (run in an isolated per-test schema).
- **Verified gates:** `cargo test --workspace --locked` (67 suites: 1,324 passed, 0 failed, 35 ignored); `cargo clippy --workspace --locked --all-targets -- -D warnings` clean; all 32 `TEST_DATABASE_URL` tests passed sequentially on a single fresh PG18 database (`rakazo_test`).

## checkpoint/0.2.15 – checkpoint/0.2.46 — Catch-up summary (recorded from git log)

- **0.2.15 – 0.2.20:** `H4` lease fences and coalescing wakes, `C2` zero-based message seq, `H11` claim-time task filter, `H10` webhook confirmation, `M6` bounded shutdown, `M4` `jiff` billing timezone windows, `M2` live SMTP via `lettre`, `M3` updater runtime image/pin verification, `H5a` strict `AGENT_RUNTIME` selection and premature-EOF failure.
- **0.2.21 – 0.2.30:** `H5b` Pi tool loop, `M5` all eight RPC fill procedures (`updater/*`, `releaseFreshness`, `skillDirectorySearch`, `createPairing`, `meetings.ask`, `pluginPreview`, `marketplace.catalog`), `H13` Docker supervisor HTTP client and async supervisor seam.
- **0.2.31 – 0.2.40:** `H1a`/`H1b` content codec (`messages`, `events`, `tasks`, `rakazo_runs` mirror) + search tokens + backfill, `H2` send-side attachments & multi-quote resolution, `H5` executor hooks + approval pause + `tool_effect_receipts`, `H7` PG routines & scheduler claims, `H9` shared PG API keys & mobile passkey handoff, `H8` PG thread pins & `LISTEN`/`NOTIFY` SSE replay, `H10` v2 scrypt webhook secret sealing.
- **0.2.41 – 0.2.46:** `H11` `messaging.send` + `messaging.reply` terminal 1:1 delivery, `M1` concurrent client-nonce replay recovery, `H8` worker bot-message persistence on completion, `H13` factory qualification + `PgComputerStore` lifecycle and control leases.

## checkpoint/0.2.14 — L1 worker single compilation

- `bins/worker/src/main.rs` consumes the library facade (`rakazo_worker::…`) instead of redeclaring all ten modules privately. The binary and lib previously compiled every module twice: 45 tests ran twice and warning surfaces split. Workspace test count drops 1291 → 1246 with zero behavior change; the count is now the unique-test count. `lib.rs` doc updated to match.
- Tests: 1246 passed, 0 failed, 0 ignored; clippy clean.

# Changelog

## checkpoint/0.2.13 — H6 durable task reads, M1 nonce recheck, hexe fix plan

- H6 (high, read path): `own_task` resolves tasks from `rakazo_runs` when the in-memory map misses (fresh state / other replica / after restart), gated by bot ownership (`bots.userId`) or space membership, then mirrors via the PG poller. Durable callback job delivery remains outstanding (initial cell records callback fields in memory only).
- M1 (medium): PG `threads.send` rechecks the client nonce under the thread row lock, so concurrent retries with the same nonce replay the winner instead of double-inserting.
- `docs/fix-plan-0.2.11.md` (hexe gpt-6.3-astra): all 22 review findings in 20 independently testable batches with verified references, designs, dependencies, and named regression tests. Both criticals stand; no finding refuted. Extra catch: a Rust test incorrectly excludes TS zero-based first-message sequence — recorded for its batch.
- PG cutover tests serialized (shared `RAKAZO_STORE` env): 3 gated proofs now run sequentially in-binary (cutover flow, C2 durable run/job, H6 fresh-state lookup) — all pass on real PG18.
- Tests: 1291 passed, 0 failed, 0 ignored; clippy clean.

# Changelog

## checkpoint/0.2.12 — review criticals C1+C2 and H3 fixed

- C1 (critical): durable ids are OS-random (`getrandom`) via a shared `unique_id` foundation helper in `store_pg`, used by the PG store, rpc_bots2, and public API task creation. Per-process counter+PID ids are gone for durable rows, and public task creation is insert-only (no ON CONFLICT reset of an existing run). Regression test: two fresh API states mint disjoint task id sets.
- C2 (critical): bot-targeted `threads.send` now creates the durable run in the send transaction — PG twin inserts the `rakazo_runs` row, cancels superseded queued runs for the thread/bot, and enqueues `run.continue` with the same SQL the queue uses; the in-memory store records runs (`memory_run`) with the same supersede semantics. Gated PG proof (`pg_threads_send_creates_durable_run_and_job`) plus an HTTP-level memory regression test (nonce replay returns the same run; second send cancels the first). Group sends keep receipt-only behavior.
- H3 (high): single-mode startup. The worker builds queue + run store from one mode decision (`build_queue_and_run_store` in the lib): explicit Postgres requires both stores on Postgres and any connect/schema failure is a fatal startup error. The API fails fast at boot when `RAKAZO_STORE=postgres` is explicit but no pool is configured, instead of silently serving in-memory stores.
- Tests: 1290 passed, 0 failed, 0 ignored (workspace run before import-only clippy fix; worker+api suites re-verified after); clippy clean.

# Changelog

## checkpoint/0.2.11 — independent QA plan + code review (hexe gpt-6.3-astra)

- `docs/qa-plan.md`: executable QA plan for the migration (freeze/disk discipline, offline gates, contract coverage, PG18 persistence proofs, crypto/format interoperability, cross-runtime cutover and rollback, binary/provider/recovery drills, 55-workflow acceptance matrix, external prerequisites, prioritized execution order).
- `docs/code-review-0.2.10.md`: severity-ranked review of HEAD (22 findings, Rust + TS citations). Recommendation: do not cut over 0.2.10 yet. Two criticals verified by the integrator in code: (C1) public task ids are `task_<counter>_<pid>` with per-process counters, so collisions across replicas/restarts can reset durable runs via the PG upsert; (C2) ordinary `threads.send` (PG and memory stores) returns a run receipt but creates no durable task/run or wakeup — only the public API path enqueues work. Highs include PG message codec/searchTokens bypass, attachments/multi-quote loss, worker store split-brain on partial startup failure, lease-fence gaps, scripted-runtime substitution, in-memory task/callback lookup, routine scheduler split, SSE/pins split state, api-key seeding vs imported rows, mobile passkey codes in-memory, webhook-reveal confirmation missing, unknown-job ack deletion + no live messaging send, skills flows disconnected, computer factory cannot provision via supervisor.
- Reviewer verification notes: clippy passed in-lane; its workspace test run failed on 4 loopback-bind tests inside its sandbox (environmental; integrator runs pass), and it counted 44 duplicated worker test entries (lib+bin harnesses) inside the 1,285 headline. Integrator sweep claims dispositioned in the review (macro claim corrected: two guarded `unreachable!` arms exist and are unreachable-by-construction; test-run claim corrected to external-effects-confirmed).
- Docs only; no code changes in this checkpoint.

# Changelog

## checkpoint/0.2.10 — dead stub removal (backup branch: backup/pre-stub-removal-0.2.9)

- Removed code superseded by working in-tree implementations: `crates/auth/src/better_auth_stub.rs` (whole Wave-4 placeholder module; real passkey/SCIM/sessions/MCP-OAuth modules exist), dead `Bots2Err::NotImplemented` 501 variant + mapping (zero construction sites), dead `AuthError::not_implemented` (zero callers), and the supervisor `BackendError::NotYetPorted` seam + 501 response + 11 dead match arms (shipped Docker/fake backends never constructed it; docker screen/browser tests now assert daemon-layer errors directly).
- Fixed one stale doc claiming the PG auth twin was unwired; selection via `live_router` landed in wave 3-4.
- Zero `todo!`/`unimplemented!`/`unreachable!` macros exist in the workspace (sweep-verified). Reachable seams remain documented at their sites (messaging live send, SMTP transport, webhook-reveal confirmation, skills execution, 15 cloud provider kinds, eight typed-503 procedures) — those need implementations, not deletions.
- Tests: 1285 passed, 0 failed, 0 ignored; clippy clean.

# Changelog

## checkpoint/0.2.9 — generic, consent-gated telemetry and analytics

- Telemetry is generic and operator-configured, never hardcoded to a fixed destination: the worker now exports real OTLP/HTTP spans (`rakazo.agent.run`, `pi.ai.request` on usage events, `pi.agent.tool` on tool events) only when the operator sets `OTEL_EXPORTER_OTLP_ENDPOINT` (plus optional `OTEL_EXPORTER_OTLP_HEADERS`), exactly the TS gate. Unset means the no-op exporter and nothing is sent anywhere. Attributes stay allowlist-sanitized with content attributes off; failures are logged and dropped, never failing a run. Exporter replaces the Wave-8 no-op stub; producers are wired in dispatch (Usage/Tool events + run span) and flushed at shutdown.
- Analytics capture forwards only to an operator-configured generic sink: captured events (screen views, model sign-in steps) POST best-effort to `RAKAZO_ANALYTICS_ENDPOINT` (optional `RAKAZO_ANALYTICS_TOKEN` bearer) when set, and nowhere otherwise. Events still record in-core as before.
- No destination is baked into the code: no n8n (or any vendor) endpoint exists in either codebase to remove; operators point the generic protocols at their own systems if they choose.
- Tests: 1286 passed, 0 failed, 0 ignored; clippy clean. New tests: OTLP payload shape, endpoint URL resolution, and a live local-collector POST proving sanitized batches arrive at the configured endpoint only.

# Changelog

## checkpoint/0.2.8 — TS storage-format compatibility (database cutover)

Foundation + DB formats written by the TS system are now readable by Rust, and Rust writes TS forms where shared-DB/rollback operation needs it:

- Passkey `publicKey`: Rust decodes the TS storage form (standard base64 of raw COSE CBOR) with a minimal CBOR decoder for EC2/OKP/RSA keys, so passkeys registered under TS verify after cutover (synced + device-bound tests). Rust still reads its own JSON form. Reverse direction (TS reading Rust-registered keys) not established.
- OAuth tokens: Rust opens Better Auth-sealed values (SHA-256(secret), XChaCha20-Poly1305, hex; `$ba$` envelopes) in addition to rkz1 and legacy plaintext, verified against vectors from real better-auth@1.7.30. Writes stay rkz1 (one-way TS-to-Rust cutover by design).
- Sessions: TS stores the raw token; the PG twin now writes raw and reads raw first (legacy SHA-256-hex fallback), with sliding refresh. Sign-in OTP rows use the TS plain identifier + `b64url(sha256(code)):{attempts}` value + deterministic id; password-reset identifiers use TS whole-string base64url hashing; generic/identity/reserve verification rows use TS identifier transforms and atomic deterministic reserve. Gated PG test inserts TS-format rows and drives Rust resolution end to end.
- API-key hashes use the TS base64url-no-pad SHA-256 form (legacy hex still verifies); passkey `transports` accepts comma-joined and JSON-array stored forms; NULL createdAt reads as epoch.
- Verified already-compatible (no change): Argon2id PHC password hashes, account scope/idToken text passthrough, JSONB vs TEXT columns, cuid TEXT ids, enum texts.
- Residuals: no Rust consumer yet for delete-account/export hashed-prefix verification flows (generic layer can address TS rows); passkey mobile codes remain memory-only; api_keys/invitation PG twins absent (in-memory raw tokens); messages searchTokens backfill not ported; OTP 3rd-guess error sequencing differs from TS (end state identical). Plugin encodings verified via public parity docs + in-repo sites (rakazo node_modules absent) — re-confirm against installed @better-auth dists before a real cutover.
- Tests: 1280 passed, 0 failed, 0 ignored; clippy clean; registry 494 pin intact.

# Changelog

## checkpoint/0.2.7 — final micro-gaps closed

- Passkey finish no longer 501s: native-missing credentials are rebuilt from stored COSE JSON (fail-closed 401 only when unrebuildable), the no-real-verifier fallback now disables the plugin (404, TS parity) instead of pairing an options-only verifier, and a latent bug was fixed where the real verifier serialized options under a `publicKey` wrapper so generation always errored.
- Registration now derives `deviceType`/`backedUp` from the credential backup flags instead of hardcoded synced defaults; device-bound (BE=0) passkeys registered in PG mode round-trip through stored-column reconstruction (new test). Residual: passkeys registered under the TS system (raw COSE bytes in `publicKey`) fail closed 401 and need re-registration after a DB cutover.
- OIDC reauth proof endpoints ported (`/confirm-identity`, `/request-identity-code`, `/account-security`) with TS-exact errors; OAuth access/refresh/id tokens sealed at rest (rkz1 AES-GCM, ENCRYPTION_KEY else BETTER_AUTH_SECRET), legacy plaintext sweep included; gated PG proof.
- Supervisor Docker screen/browser routes implemented (fake + Docker backends); the `NotYetPorted` 501 seam is now unreachable in shipped builds.
- Final 501 inventory: zero reachable 501s in api/auth/supervisor shipped builds. Remaining typed cuts are 503-class and documented: marketplace clients, credential pairing mint, updater check/apply sidecar, meetings.ask, releaseFreshness, pluginPreview; plus 15 live cloud computer provider kinds (typed library error, need provider accounts).
- Tests: 1264 passed, 0 failed, 0 ignored; clippy clean; registry 494 pin intact.

# Changelog

## checkpoint/0.2.6 — setComputer PG switch, social/SCIM parity

- `bots.setComputer` real mode-switch implemented on Postgres (schema-backed half; provider checkpoint/stop + per-user quota documented at the seam). The PG 501 inventory for rpc_bts/rpc_bots2 is now empty.
- Social sign-in (Google/Apple/OIDC) and SCIM directory implemented to TS/Better Auth parity: initiation, callback with state+marker single-use, account linking/creation rules, unconfigured-provider 404 `PROVIDER_NOT_FOUND`, full SCIM Users CRUD + discovery with operator token scopes, deactivated-account refusal. Non-sign-in OTP types now return the TS-parity 404 (TS blocks them itself) instead of 501. Proven end-to-end vs a local fake provider (RS256/JWKS) and on real PG18 (gated test).
- Remaining typed-501 surface, fully inventoried: passkey finish `Unavailable` mapping (reachable only for credentials lacking a native blob in the shipped passkey-real build; fallback-only otherwise), dead `Bots2Err::NotImplemented` variant (unreachable), supervisor Docker screen/browser `NotYetPorted` routes. Known depth gaps: OIDC reauth proof endpoint, OAuth token encryption at rest, exact SCIM resource-key derivation.
- Tests: 1229 passed, 0 failed, 0 ignored; clippy clean; registry 494 pin intact.

# Changelog

## checkpoint/0.2.5 — PG twins, binary lifecycle, ops rows

- Postgres twins for bots.update/remove/reorder and spaces.list/get/create (all six former typed-501 sites wired to PgStore; gated HTTP proof on real PG18, one group-dissolve scoping bug found and fixed by the test). Zero 501 sites remain in rpc_bts.rs.
- rpc_bots2 is Postgres-backed in PG mode (archive/import/templates/email/webhooks class); OTP codes, password-reset tokens, and passkey credentials persist in PG. Gated proof test added.
- Binary lifecycle seeded: PublicApiState wired to live stores (RAKAZO_SEED_* env), worker gained a Postgres run store; real api+worker+CLI binaries complete a task lifecycle against a local fake model server (PG variant) with memory-mode gated test beside it.
- Ops rows resolved: E2 dev-branch DB naming/prune logic and E8 ratchet runner implemented in Rust (new bins/devops crate, tested); F1 tag-to-image build-plan derivation added to the updater. E5 (paid LLM-judge evals), F3 (desktop signing/notarization), F4 (EAS mobile release), F5 (Fly PR previews) recorded as formal cuts requiring external services/certs/accounts — no fake tests.
- Remaining typed 501s by documented cut: bots.setComputer real mode-switch on PG; social sign-in/SCIM auth routes (need provider config). Non-sign-in OTP types return 501 exactly like TS, which blocks them itself.
- New workspace member bins/devops (14 crates/bins total). Tests: 1212 passed, 0 failed, 0 ignored; clippy clean.

# Changelog

## checkpoint/0.2.4 — gap closure

- `threads/subscribe` SSE frames now carry `data: {"json":<event>}` exactly like TS oRPC; the strict frame test is un-ignored and passing (0 ignored tests workspace-wide). Retained `id:`/heartbeat-comment lines are ignored by TS clients.
- The 49 other-class fill procedures are store-backed (shared FillStore + shared BTS store wired in `build_router`), with round-trip tests; two procedures stay typed 503 by design (pairing-secret minting, update-claim). A few TS-forbidden procedures now return 403 per current TS.
- Postgres store selection in `live_router` was broken (never called `selected_pg_stores`) and is fixed: `RAKAZO_STORE=postgres` installs PG auth + bots/threads stores; a gated `pg_cutover` test drives sign-up → session → bots → threads over HTTP on real PostgreSQL 18 and asserts rows land in PG. Remaining typed gaps on PG: spaces/bots.update-remove-reorder, rpc_bots2 class, OTP/reset/passkey credentials (no PG twins yet).
- Worker run lifecycle proven against a local fake model server through the real dispatch path; CLI proven against the real api binary in-process (no stub server).
- Six of thirteen previously untested workflows gained seam tests (A12, B6, C3, E1, E6, F6); seven remain blocked on missing Rust code paths (E2, E5, E8, F1, F3, F4, F5 in docs/qa-comparison.md), recorded honestly there.
- Tests: 1174 passed, 0 failed, 0 ignored; clippy clean.

# Changelog

## checkpoint/0.2.3 — QA vs original

- Registry completeness: the full contract has 494 procedures (388 client-called + 106 other; earlier counts missed the 7 nested `credentialProviders/*`). Every procedure now resolves non-404; the 49 previously missing other-class procedures return typed responses (401 unauthenticated, 400 invalid input, fixture-shaped success when authenticated; two intentionally typed 503s where minting a pairing secret or claiming an update started would be fabrication). A registry test pins the 494 inventory and posts all of them.
- Error envelopes match the TS oRPC wire exactly: errors are `{json:{code,message,status[,data]}}`, validation failures return the generic message instead of leaking serde text, unmatched procedures return a typed 404 envelope, wrong methods a typed 405, and 503s carry `Retry-After: 5`.
- The api binary now mounts ONE session-backed store graph (`live_router`): a real sign-up/session cookie authorizes bots/threads in the same process (previously the binary mounted unguarded separate stores and returned 401 to valid sessions).
- Crypto parity vs Node vectors: signed cookies use standard base64 exactly like TS with dual-spelling verification; the encrypted-search blind index now does NFKC folding, Unicode category tokenization, the 21 Han ranges, and JS UTF-16 prefix lengths; the missing connector actor id derivation (`rkz_` + HMAC-SHA256 hex) was added; fresh `rkz1:` AES-GCM vectors round-trip both directions.
- Binary smokes against real processes: api (:3100 defaults), supervisor (fake-Docker), worker (memory queue + health file + clean SIGTERM), updater (fake deploy dir, rollback fail-closed), CLI against a stub `/api/v1` server.
- Gated Postgres QA on a real PostgreSQL 18: schema apply (182 tables), lease queue topology, dual-path memory store; one test-isolation bug fixed (stub assumption vs real bots table).
- `docs/qa-comparison.md`: all 55 documented workflows mapped to Rust modules with tested-live / tested-seam / untested state (7 / 35 / 13).
- Tests: 1096 passed, 0 failed, 1 ignored (`threads/subscribe` framing strict test — SSE frames still carry bare events instead of TS `{json:event}` frames; the envelope unwrap for requests is fixed, frame shape remains).

## checkpoint/0.2.2 — Wave 9 batch 2: procedures 216 → 387 of 388

- All 172 remaining client-called procedures implemented across billing, bots, runs, routines, threads, pages/page-docs, voice, notifications, mail, search, workspaces, credentials, computer control, MCP, agent skills, artifacts, scheduler, updater, memory, activity, access grants, capabilities. No client-called procedure returns 404.
- One partial: `threads/subscribe` streams over SSE but frames bare events where TS wraps `{json:event}`.
- Tests: 1070 passed, 0 failed, clippy clean.

## checkpoint/0.2.1 — Wave 9 batch 1: procedures 25 → 216 of 388

- Account/auth, organizations, spaces, models, settings, connections, integrations, vault, connectors, bots-crud implemented; `passkey-real` now compiles against the latest webauthn crates with green tests (no live authenticator ceremony run yet).
- Tests: 945 passed, 0 failed, clippy clean.

## checkpoint/0.2.0 — Waves 1–8: skeleton to first RPC surface

- Research pack (`docs/01..05`), 13-crate workspace skeleton, contracts/domain ports, Postgres schema/topology/queue, auth (Argon2, sessions, API keys, content crypto), adapters (LLM, messaging REST, GitHub, MCP, voice, mailer), memory with Postgres twins, worker/supervisor/updater/CLI binaries, page-kit data model, first 25 RPC procedures, smoke bins.
- Tests: 850 passed, 0 failed, clippy clean.
