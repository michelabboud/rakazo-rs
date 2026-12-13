# 0001. How proving a mailbox treats credentials added before the proof

Status: accepted, 2026-12-13

## Context

An account can exist before its email address is proven: a password, passkeys, linked providers, sessions and API keys may already hang on it. The address is proven in three ways: signing in with an emailed code, resetting the password through a mailed link, or opening the verification link sent at sign-up. The server must not hand credentials of unknown origin to the mailbox owner, and must not take the owner's own password away.

## Decision

- **Emailed code and password reset** remove credentials added before the proof, in the transaction that opens the new session, as the TypeScript server does. API keys are removed as well; the TypeScript server keeps them.
- **Verification link, opened in the browser that signed up** (a valid session of that user, or a short-lived signed sign-up cookie): the address becomes verified and every credential stays.
- **Verification link, opened anywhere else:** nothing changes, the link stays usable, and the person is sent to sign in with an emailed code.
- An already verified user loses nothing when signing in by code.

## Alternatives rejected

- **Mark the address verified on any click, as TypeScript does.** Smallest change, but a click alone does not show who created the credentials.
- **Remove credentials on any click.** People lose the password they just chose, and a mail provider's automatic link check is enough to trigger it.
- **A confirmation page with a button.** Protects against automatic link checks, but adds a page and still needs the rule above to decide whether credentials stay.

## Consequences

- Someone who signs up on one device and opens the link on another finishes with an emailed code and then sets a password again.
- Sign-up answers set a cookie of the same shape whether or not the address already had an account.
- Behaviour differs from the TypeScript server in two places: the link opened elsewhere, and API keys.
