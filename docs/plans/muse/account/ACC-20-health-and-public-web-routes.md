# ACC-20 · Health, error reports from clients, CSP reports and app association

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-2 (`window_counter.rs`), ACC-13 (`http_body.rs`). If one of them is not in main, create that file here exactly as the other package describes it and say so |
| Grade | **B** |
| Size | 10 HTTP routes, of which 4 exist in part or whole; about 900 new lines without tests |
| Files you may create or edit | edit `bins/api/src/health.rs`, `bins/api/src/monitoring.rs`; create `bins/api/src/native_monitoring.rs`, `bins/api/src/csp_report.rs`, `bins/api/src/app_association.rs`, `bins/api/src/dev_emails.rs`, `crates/logging/src/monitoring_event.rs`, `bins/api/tests/public_web_routes.rs` |
| Shared lines | `bins/api/src/lib.rs`, `crates/logging/src/lib.rs`: module lines · `bins/api/src/app.rs`: the new routes, and the session lookup for `MonitorState` · `bins/api/src/auth_guard.rs` `NON_RPC_SESSION_EXEMPTIONS`: the new paths with the reasons under Access |

## Scope

`GET /health`, `GET /ready`, `GET /internal/health`, `GET /api/monitoring/config`, `POST /api/monitoring/tunnel`, `POST /api/monitoring/native/{surface}/api/0/envelope/`, `POST /api/csp-report`, `GET /.well-known/apple-app-site-association`, `GET /.well-known/assetlinks.json`, `GET /api/dev/emails`.

Not in it: script assets (PAG-7), passkeys themselves, product events (ACC-9), the `Content-Security-Policy` header (the web client sets it).

## Today in Rust

- `health.rs`: `/health` is complete. `/ready` probes on every call. `/internal/health` does not exist.
- `monitoring.rs`: `router`, `get_config`, `post_tunnel`, `addressed_to`, `MonitorState::with_session_user_id`, trait `EnvelopeForwarder`. Missing: `session_user_id` is always `None` in the running server, the time limit, the native route.
- `crates/logging/src/sinks/sentry.rs`: `parse_dsn`, `monitoring_user_id`, `is_monitoring_user_id`, `scrub_monitoring_text`, `strip_monitoring_url`. `crates/logging/src/redaction.rs`: `redact_sensitive_text`.
- `client_ip::ClientIp` (request extension, resolved for trusted proxies). `crates/adapters/src/mailer.rs`: `EmulatorEmail::sent()` (1389), `email_emulator_from_env` (1454).

## Tables

None. `/ready` runs `SELECT 1`.

## Behaviour

TS: **H** = `apps/api/src/http/health.ts`, **M** = `apps/api/src/telemetry/monitoring.ts`, **N** = `apps/api/src/telemetry/native-monitoring.ts`, **L** = `packages/logging/src/monitoring.ts`, **C** = `apps/api/src/telemetry/csp-report.ts`.

**Health**

| Id | Rule | TS |
|---|---|---|
| H1 | `/ready`: `{ok, degraded}` and `database: "unreachable"` when the database is down; 200 when `ok`, else 503. `ok` = not degraded and database up. `degraded` is true when the secret store works without a real key. | H:52-65; `apps/api/src/app.ts:939` |
| H2 | Probe: one transaction, `SET LOCAL statement_timeout = 1500`, `SELECT 1`. The caller waits 1,500 ms at most. Only one probe runs at a time; later calls wait for the same one, each with its own 1,500 ms. | H:26-51, 78, 89-101, 119-131 |
| H3 | No probe when one has succeeded since start **and** a product statement succeeded within the last 10 s after the latest database failure. | H:55, 81, 125; `packages/db/src/database/database-outage.ts:81-95` |
| H4 | A failed probe clears "has succeeded once", except when it only waited for a free connection of the own pool while H3's second condition holds. A probe that ran out of time counts as up only when both conditions of H3 hold at that moment. | H:39-45, 56-58, 104-117 |
| H5 | Without a configured database the present answer of `health.rs` stays. | Rust decision |
| H6 | `/internal/health`: 404 when the request has `x-forwarded-for` or `forwarded` (any value that is not empty), or when the socket peer is not on a private network. Use the peer of the socket (`ConnectInfo`), never `ClientIp`. `::ffff:a.b.c.d` counts as `a.b.c.d`. | H:67-73, 83-86 |
| H7 | Private network = loopback, `10/8`, `172.16/12`, `192.168/16`, `100.64/10`, `::1`, `fc00::/7`. Link-local and cloud metadata addresses are not. | `packages/contracts/src/clients/network-host.ts:153-168` |
| H8 | Body: `ok: true`, `runtime`, `sandbox`, `integrations` (ids), `messaging` (boolean), `email`, `billing` (id or null), `jobs`, `realtime`, `secrets` (its description, no key), `degraded`, `revision` (`GIT_SHA` or null), `telemetry` (per log sink: pending and dropped lines). A part that Rust does not know yet is `null`; never invent a value. | H:73; `apps/api/src/app.ts:924-942` |

**Error reports**

| Id | Rule | TS |
|---|---|---|
| M1 | `config`: `no-store`. Not configured: `{"dsn":null}`. Else `dsn`, `environment`, `release`, `tunnel`, `userId`. `userId` is the pseudonym (`monitoring_user_id`) of the signed-in person, null without a session, without a secret, or when the session lookup fails. | M:55-67 |
| M2 | `tunnel`: more than 1 MiB → 413 as today; not configured → 404; addressed to another project → 403 `{"error":"Unknown DSN."}`. | M:69-76, 135-148 |
| M3 | Forwarding: `POST <envelopeUrl>?sentry_key=<key>`, type `application/x-sentry-envelope`, no redirects, 10 s in all. Answer: the status of the collector, an empty body, of its headers only `retry-after` and `x-sentry-rate-limits`. Status outside 2xx: one warning `client error report forwarding rejected` with the status. Any failure: 502 and `client error report forwarding failed`. | M:16-17, 103-133 |
| N1 | Native route: limit as M2. Not configured, or a surface other than `mobile` and `desktop`: 404. Anything wrong in N2 to N3: 400 without a body, nothing is forwarded. | M:78-97 |
| N2 | `content-encoding`: missing, `identity` or `gzip`; unpacked at most 1 MiB. `gzip` needs the unpacking crate (README, decision 3): without it answer 400 and write that into `docs/`. | N:171-175 |
| N3 | Envelope: the first line is JSON; then items of a header line and a payload. With `length`: a whole number, 0 or more, not beyond the end, followed by a line break or the end. Without: up to the line break. Items whose type is not `event` are skipped unread. At most 20 events, at least one. | N:176-212 |
| N4 | Output: first line `{"dsn": <configured dsn>}`, per event `{"type":"event","length":<bytes>}` and the event, every line ended by `\n`. The environment of the configuration replaces the one of the event. | N:185, 207-213 |
| N5 | The event is **built new** from the allow list, never cut down from the input: `level` (`fatal` or `error`), `event_id`, `platform`, `release`, `dist`, `message` (redacted, 8,192 characters), `timestamp`, at most 10 exceptions (type, value, module; the last 200 frames; mechanism), `tags`, at most 100 debug images. Field lists and the pattern of each tag: exactly the cited lines. | N:23-43, 50-148 |
| N6 | Breadcrumbs only for `mobile`, at most the last 100, with the allow list of categories and data keys and the shortened path. | N:150; L:77-172 |
| N7 | Neither message nor exception: message `<surface> native process crashed`. `user` = `{id, ip_address: null}` only when the event is not from an earlier start, its platform is `javascript` or `node`, and the id has the form of a pseudonym; else `{ip_address: null}`. | N:151-161; L:190-214 |

**CSP reports**

| Id | Rule | TS |
|---|---|---|
| C1 | In this order: type (before `;`, lower case) not `application/csp-report`, `application/reports+json` or `application/json` → 415. More than 30 requests of one address in 60 s → 429, `retry-after: 60`. Body over 64 KiB → 413. Not JSON → 400. Else 204. None of them has a body. The address: `throttle_key(ClientIp)`. | C:14-18, 127-140, 159 |
| C2 | Entries: an array gives every element of type `csp-violation` with an object `body` (names `effectiveDirective`, `blockedURL`, `documentURL`, `sourceFile`, `disposition`); an object gives its `csp-report` (`effective-directive`, else `violated-directive`; `blocked-uri`; `document-uri`; `source-file`; `disposition`). At most 20. | C:32-42, 66-84 |
| C3 | Every value: text, not empty, the first 512 characters. `directive`: up to the first space, must match `^[a-z][a-z-]*$`, else the entry is dropped. | C:43-44, 113-117 |
| C4 | `blocked`: missing → `unknown`; a word of that pattern stays; an http(s) or ws(s) address → its origin; another address → its scheme; else `unknown`. `page`: only the path, redacted; else `unknown`. `source`: without query and fragment, redacted. `disposition`: `report` or else `enforce`. | C:46-53, 87-111 |
| C5 | One warning `csp.violation` per (directive, blocked, page, source, disposition) and 60 s, with the fields `csp.directive`, `csp.blocked`, `csp.page`, `csp.disposition` and, when there, `csp.source`. | C:141-158 |

**Files for apps, and development**

| Id | Rule | TS |
|---|---|---|
| F1 | Apple file: `{"webcredentials":{"apps":[…]}}` from `PASSKEY_APPLE_APP_IDS` (list). Empty → 404. | `apps/api/src/http/app-association.ts:25-28`; `apps/api/src/env.ts:353` |
| F2 | Android file: one entry, `relation` `["delegate_permission/common.get_login_creds"]`, `target` `{namespace:"android_app", package_name:"com.rakazo.app", sha256_cert_fingerprints}` from `PASSKEY_ANDROID_CERT_SHA256`. A value that is no SHA-256 fingerprint stops the start with `PASSKEY_ANDROID_CERT_SHA256 must list SHA-256 fingerprints`. Empty → 404. | `app-association.ts:29-41`; `env.ts:354, 570-590` |
| D1 | `/api/dev/emails` is mounted only when the local mail emulator is the mail provider and the server runs in development. JSON list of the mails sent, `no-store`. | `apps/api/src/app.ts:785-794` |

## Access

| Route | Who | Reason in the exemption list |
|---|---|---|
| `/internal/health` | callers on the server's own network, not through a proxy (H6) | "Answers only its own network" |
| native envelope, `/api/csp-report` | everyone; browsers and crash reporters send no sign-in | "Reports without sign-in; bounded and reduced to an allow list" |
| the two `.well-known` files | everyone | "Public association files" |
| `/api/dev/emails` | development only | "Mounted only with the local mail emulator" |

## Transactions and order

Only H2. The probe's future is shared; a caller that gives up does not stop it.

## Build steps

1. `health.rs`: `Readiness { verified_once, last_success, last_failure, in_flight }` with a clock that tests can set. `last_success` comes from one place: check whether `crates/db` has a common query hook. If not, let the probe itself and the session lookup of `auth_guard` report success and failure, and say so in the report.
2. `monitoring_event.rs`: N5 to N7 as pure functions on `serde_json::Value`.
3. `native_monitoring.rs`, then M1 and M3 in `monitoring.rs`. `app.rs` gives `MonitorState` the resolver of the session guard.
4. `csp_report.rs`: pure `parse_reports(&Value) -> Vec<Violation>`, then the route.
5. `app_association.rs`, `dev_emails.rs`.

## Acceptance tests (`bins/api/tests/public_web_routes.rs`)

1. `/ready`: 50 calls at once give one probe; a hanging database: 503 after 1.5 s and no second probe; after a success and a fresh product statement: no probe; after a failure later than the last success: a probe. (H2-H4)
2. `/internal/health`: peer `127.0.0.1`, `::ffff:172.17.0.1`, `100.64.0.1` → 200; `203.0.113.5`, `169.254.1.1`, any peer with a forwarding header → 404. The body holds no environment value. (H6-H8)
3. `config` signed in, signed out, with a session lookup that fails. (M1)
4. Forwarding: other headers are dropped; 429 with `retry-after` is passed on; a collector that hangs: 502 after 10 s with a paused clock. (M3)
5. Native: the cases of `apps/api/src/telemetry/native-monitoring.test.ts`, and: length beyond the end, 21 events, only attachments, surface `web`. (N1-N7)
6. An event with unknown keys at every level: none of them in the output. (N5)
7. CSP: both forms; the 31st request; a body of 64 KiB + 1; an entry with the directive `<x>`; the same violation twice gives one line; the query of the page address is in no line. (C1-C5)
8. Both association files with and without configuration. `/api/dev/emails` in production: the answer of an unknown path. (F1, F2, D1)

## Traps

- `ClientIp` trusts the configured proxies; H6 asks who is at the other end of the socket. They are two questions.
- The order in C1 matters: a wrong type is not counted.
- Lengths in N3 and N4 are bytes, limits in N5 are UTF-16 units; cut at a character border.

## Open points

- `gzip` in N2 waits for README decision 3. The native apps send `gzip`, so until then their reports are refused.
