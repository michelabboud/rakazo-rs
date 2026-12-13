# 0002. Request limits on the sign-in routes

Status: accepted, 2026-12-13

## Context

The TypeScript server limits the sign-in routes per client address through Better Auth, in production only. A limit per client address does not bound what many clients together can do to one account, or how much mail one mailbox receives. The Rust server had no limits at all.

## Decision

- **Per client address:** the TypeScript limits plus 10 requests to complete a password reset in 15 minutes. IPv6 clients count per /64, and requests without a known address share one counter.
- **Per email address:** five mails in 15 minutes for each kind (sign-in code, password reset, verification, identity confirmation), and 20 failed password sign-ins in 15 minutes. A correct password clears the failures for the allowance used. A password reset clears the anonymous password counter. The answer is the same whether or not the address has an account.
- **Per returning browser.** A successful sign-in to an existing account can issue or refresh a signed 180-day cookie only if the account email is verified, or if the server delivers no mail and so cannot verify one. For each address, the browser keeps its slot from a valid cookie or gets one of eight slots at random. Browsers in the same slot share an allowance. Each address has at most nine allowances for each limit, one for requests without a valid cookie and eight for slots. The cookie can carry up to five addresses.
- **On by default in every environment.** `AUTH_RATE_LIMIT_ENABLED` turns the limits off. A value that cannot be read stops startup.
- **Shared counters.** In PostgreSQL mode all API instances use the existing `"rateLimit"` table. Email addresses are stored as keyed hashes, so this mode requires `BETTER_AUTH_SECRET`. An instance caches a refusal for at most 10 seconds. It still reports the actual time left on the limit. A reset clears the local anonymous password refusal. Other instances check the store again once their cached refusal expires.
- **Password work is capped.** Each process runs at most one password hash or check per available logical CPU, with a minimum of one worker. Workers keep their slots until the work ends, even if a request goes away. A request that waits three seconds for a worker gets 503 with `Retry-After`. Only invalid credentials add a sign-in failure.
- **A check that needs an unavailable counter store answers 503.** A cached refusal still answers 429.

## Alternatives rejected

- **Limits per client address only, as TypeScript does.** Simplest, but leaves guesses and mail per account unbounded.
- **Locking the account after failed passwords.** Anyone could lock out somebody else until an administrator steps in.
- **Counters in each process.** No database work, but the real limit then grows with the number of instances and resets on restart.
- **Continuing when the counter store is down.** The same database holds the accounts, so sign-in could not finish anyway.

## Consequences

- A new browser or one without a valid cookie for the address shares the anonymous allowances. If an allowance is exhausted, its password sign-ins or new mail of that kind can be refused for 15 minutes after the last counted request. An unexpired code or reset link already received still works within its own limits. Configured passkey and provider sign-in keep their own route limits and checks. Every browser still shares the applicable per-client allowance, including the 15-minute credential limit.
- On a server that delivers mail, an account with an unverified address has only the anonymous allowance. Signing in with an emailed code verifies the address.
- A cookie stays valid for 180 days after the address changes hands. Its holder can share the eight slots, never add to them.
- Deployments behind a proxy must configure `TRUSTED_PROXIES` for that proxy. When forwarding is untrusted, the API counts clients by the connected peer.
- An existing PostgreSQL deployment without `BETTER_AUTH_SECRET` does not start until it is set or the limits are switched off.
