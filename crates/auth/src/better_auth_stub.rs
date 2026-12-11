//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//! (Better Auth 1.7: email+password, 6-digit email OTP (10 min), passkeys,
//! Google/Apple OIDC, SCIM directory, MCP OAuth — JWT, DPoP replay check,
//! 300 s access tokens; session-create hook bootstraps first space.)
//!
//! TODO(Wave 4): live Better Auth parity is Wave 4 per
//! docs/04-ember-execution-plan.md. These stubs record the surface so callers
//! compile against it; every function fails closed until the port lands.
//! Planned crates (docs/03-rust-stack.md §1 #6): `jsonwebtoken`, `argon2`,
//! `webauthn-rs`, own session/SCIM/API-key tables on Postgres.

/// Error returned by every stub until Wave 4.
#[derive(Debug, thiserror::Error)]
#[error("not implemented: Better Auth parity is Wave 4 (TODO)")]
pub struct NotYetPorted;

pub type StubResult<T> = Result<T, NotYetPorted>;

pub mod passkey {
    //! TODO(Wave 4): WebAuthn passkeys (web + mobile) via `webauthn-rs`.
    //! TS source: ~/projects/rakazo/packages/auth/src/index.ts (passkey plugin).
}

pub mod scim {
    //! TODO(Wave 4): SCIM directory provisioning routes.
    //! TS source: ~/projects/rakazo/packages/auth/src/index.ts (SCIM plugin).
}

pub mod sessions {
    //! TODO(Wave 4): email+password sessions; password reset revokes sessions;
    //! 6-digit email OTP (10 min); session-create hook bootstraps first space.
    //! TS source: ~/projects/rakazo/packages/auth/src/index.ts.
}

pub mod mcp_oauth {
    //! TODO(Wave 4): MCP OAuth — JWT access (300 s), DPoP replay check.
    //! TS source: ~/projects/rakazo/packages/auth/src/index.ts.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stubs_fail_closed() {
        assert!(NotYetPorted.to_string().contains("Wave 4"));
    }
}
