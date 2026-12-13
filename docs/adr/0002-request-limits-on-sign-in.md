# 0002. Request limits on the sign-in routes

Status: accepted, 2026-12-13

## Context

The TypeScript server limits the sign-in routes per client address through Better Auth, in production only. A limit per client address does not bound what many clients together can do to one account, or how much mail one mailbox receives. The Rust server had no limits at all.

## Decision

- **Per client address:** the same routes, windows and maxima as TypeScript. IPv6 clients count per /64, and requests without a known address share one counter.
- **Per email address, added here:** five mails in 15 minutes for each kind (sign-in code, password reset, verification, identity confirmation), and 20 failed password sign-ins in 15 minutes. A correct password clears the failures. The answer is the same whether or not the address has an account.
- **On by default in every environment.** `AUTH_RATE_LIMIT_ENABLED` turns the limits off. A value that cannot be read stops startup.
- **Counters live in the existing `"rateLimit"` table** in PostgreSQL mode, so API instances share them. Email addresses are stored as keyed hashes, which makes `BETTER_AUTH_SECRET` mandatory in that mode.
- **An unavailable counter store answers 503.** The route never continues without its limit.

## Alternatives rejected

- **Limits per client address only, as TypeScript does.** Simplest, but leaves guesses and mail per account unbounded.
- **Locking the account after failed passwords.** Anyone could lock out somebody else until an administrator steps in.
- **Counters in each process.** No database work, but the real limit then grows with the number of instances and resets on restart.
- **Continuing when the counter store is down.** The same database holds the accounts, so sign-in could not finish anyway.

## Consequences

- Someone who knows an address can use up its password attempts for 15 minutes. The owner can still sign in with an emailed code, a passkey or a provider.
- Deployments behind a proxy must set `TRUSTED_PROXIES`; otherwise all visitors count as the proxy's one address.
- An existing PostgreSQL deployment without `BETTER_AUTH_SECRET` does not start until it is set or the limits are switched off.
