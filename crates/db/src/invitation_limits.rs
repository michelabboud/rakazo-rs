//! The daily invitation-email allowance (ORG-3, shared
//! with ORG-5 space invites): whether one more
//! invitation email may go to an address now, from any
//! organization or space. TS source:
//! `invitationEmailAllowance` / `recordInvitationEmail`
//! in `packages/db/src/spaces/organization-members.ts`
//! and `invitationRecipientKey` in
//! `apps/api/src/email/invitation-email.ts`.
//!
//! Each allowed email is recorded as a
//! `organization.invitation.sent` security event in the
//! same transaction that allows it, so the counts outlive
//! cancellations, resends and deletions; the address
//! appears only as a server-keyed hash.

use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;
use sqlx::PgConnection;

use crate::security_events::{Caller, SecurityEvent, record_in};
use crate::system_tx::lock_name;

/// Invitation emails one address receives per day, from
/// every organization together.
pub const MAX_INVITATION_EMAILS_PER_RECIPIENT_PER_DAY: i64 = 3;
/// Invitation emails one person sends per day across
/// every organization they manage.
pub const MAX_INVITATION_EMAILS_PER_INVITER_PER_DAY: i64 = 50;

/// The security-event type counting invitation emails.
pub const INVITATION_SENT: &str = "organization.invitation.sent";

#[derive(Debug, thiserror::Error)]
pub enum InviteLimitError {
    /// The inviter is past the daily send limit (I7).
    #[error("too many invitations today")]
    Rate,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type InviteLimitResult<T> = Result<T, InviteLimitError>;

/// Whether invitation mail may go out in this call:
/// `may_email` is the server sending at all and the
/// inviter's own address verified; `send` adds the
/// recipient's daily room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allowance {
    pub may_email: bool,
    pub send: bool,
}

fn hmac_hex(key: &[u8], message: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac key length");
    mac.update(message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The key naming an invited address in the security log:
/// hex HMAC-SHA256 of the lowercase address under the hex
/// text of the HMAC of `organization-invitation-recipient`
/// with the server's auth secret (TS `invitationRecipientKey`
/// over `router.ts`'s derived key).
pub fn recipient_key(auth_secret: &[u8], email: &str) -> String {
    let outer_key = hmac_hex(auth_secret, b"organization-invitation-recipient");
    hmac_hex(outer_key.as_bytes(), email.as_bytes())
}

/// Takes the sender and recipient locks (so two
/// invitations at once cannot both take the last email
/// allowed), then counts today's sends: past the
/// address's limit nothing is emailed; past the
/// inviter's the invitation is refused with `Rate`.
pub async fn allowance(
    tx: &mut PgConnection,
    inviter_id: &str,
    recipient: &str,
    server_sends: bool,
) -> InviteLimitResult<Allowance> {
    lock_name(tx, &format!("invitation-sender:{inviter_id}")).await?;
    lock_name(tx, &format!("invitation-recipient:{recipient}")).await?;
    let verified: bool = sqlx::query_scalar(
        r#"SELECT "emailVerified" FROM "user" WHERE id = $1"#,
    )
    .bind(inviter_id)
    .fetch_one(&mut *tx)
    .await?;
    let to_recipient: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM security_events
           WHERE type = $1 AND metadata ->> 'recipient' = $2
             AND "createdAt" > now() - interval '24 hours'"#,
    )
    .bind(INVITATION_SENT)
    .bind(recipient)
    .fetch_one(&mut *tx)
    .await?;
    let by_inviter: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM security_events
           WHERE type = $1 AND "userId" = $2
             AND "createdAt" > now() - interval '24 hours'"#,
    )
    .bind(INVITATION_SENT)
    .bind(inviter_id)
    .fetch_one(&mut *tx)
    .await?;
    let may_email = server_sends && verified;
    let send = may_email && to_recipient < MAX_INVITATION_EMAILS_PER_RECIPIENT_PER_DAY;
    if send && by_inviter >= MAX_INVITATION_EMAILS_PER_INVITER_PER_DAY {
        return Err(InviteLimitError::Rate);
    }
    Ok(Allowance { may_email, send })
}

/// Record one allowed invitation email in the caller's
/// transaction, under the inviter, with the caller's
/// metadata (an organization invitation names its
/// organization; a space invite names its space).
pub async fn record_sent_with(
    tx: &mut PgConnection,
    inviter_id: &str,
    metadata: &Map<String, Value>,
) -> InviteLimitResult<()> {
    let caller = Caller::default();
    let event = SecurityEvent::new(INVITATION_SENT, &caller, metadata)
        .with_user_space(Some(inviter_id), None);
    record_in(tx, &event).await?;
    Ok(())
}

/// Record one allowed organization-invitation email,
/// naming the organization and the recipient key.
pub async fn record_sent(
    tx: &mut PgConnection,
    inviter_id: &str,
    organization_id: &str,
    recipient: &str,
) -> InviteLimitResult<()> {
    let mut metadata = Map::new();
    metadata.insert(
        "organizationId".to_string(),
        Value::String(organization_id.to_string()),
    );
    metadata.insert(
        "recipient".to_string(),
        Value::String(recipient.to_string()),
    );
    record_sent_with(tx, inviter_id, &metadata).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipient_key_matches_openssl_vectors() {
        // openssl dgst -sha256 -hmac 'test-secret' over
        // "organization-invitation-recipient", then over
        // "person@example.test" keyed by that hex text.
        assert_eq!(
            recipient_key(b"test-secret", "person@example.test"),
            "1450f77781a1cb8dcb693a2d404a7028c79dcb10677c895fb395290b1b8fa8f2"
        );
        assert_eq!(
            recipient_key(b"test-secret", ""),
            "e24bceb9b55dc66530f2d53cff295b14243f65c5fd427fd1e5a7a828ef5ea20b"
        );
    }
}
