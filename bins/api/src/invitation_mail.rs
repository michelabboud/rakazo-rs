//! The organization invitation email (ORG-3 step 4):
//! English text and HTML with every inserted value
//! escaped in the HTML, sent through the auth mail
//! queue's general lane. TS source:
//! `organizationInvitationEmail` in
//! `packages/auth/src/organization-invitation-email.tsx`
//! and `sendInvitationEmail` in
//! `apps/api/src/email/invitation-email.ts` (the invitee's
//! locale still falls back to English here, as in the
//! other Rust mails).

use rakazo_adapters::TransactionalEmail;

use crate::auth_routes::{AuthMailQueue, escape_html};

/// `{inviter} invited you to {organization} on Rakazo`,
/// with the button and the seven-day small print.
pub(crate) fn organization_invitation(
    to: &str,
    organization: &str,
    inviter: &str,
    url: &str,
) -> TransactionalEmail {
    // A subject is one line: names carrying line breaks
    // lose them, as the mail libraries here require.
    let subject = format!("{inviter} invited you to {organization} on Rakazo")
        .replace(['\n', '\r'], " ");
    let text = format!(
        "{inviter} invited you to join {organization} on Rakazo.\n\nJoin {organization}: {url}\n\nThis invitation expires in 7 days. Sign in with this email address to accept it."
    );
    let html = format!(
        "<p>{} invited you to join {} on Rakazo.</p><p><a href=\"{}\">Join {}</a></p><p>This invitation expires in 7 days. Sign in with this email address to accept it.</p>",
        escape_html(inviter),
        escape_html(organization),
        escape_html(url),
        escape_html(organization),
    );
    let mut message = TransactionalEmail::new(to, subject, text);
    message.html = Some(html);
    message
}

/// The space invite's mail (V8): subject "{inviter}
/// invited you to {space} on Rakazo", the join sentence,
/// the "Join {space}" button, and the seven-day small
/// print — no sign-in line here: whoever holds this
/// link may join from any account (TS
/// `spaceInvitationEmail`).
pub(crate) fn space_invitation(
    to: &str,
    space: &str,
    inviter: &str,
    url: &str,
) -> TransactionalEmail {
    let subject = format!("{inviter} invited you to {space} on Rakazo")
        .replace(['\n', '\r'], " ");
    let text = format!(
        "{inviter} invited you to join {space} on Rakazo.\n\nJoin {space}: {url}\n\nThis invitation expires in 7 days."
    );
    let html = format!(
        "<p>{} invited you to join {} on Rakazo.</p><p><a href=\"{}\">Join {}</a></p><p>This invitation expires in 7 days.</p>",
        escape_html(inviter),
        escape_html(space),
        escape_html(url),
        escape_html(space),
    );
    let mut message = TransactionalEmail::new(to, subject, text);
    message.html = Some(html);
    message
}

/// Send one invitation mail; whether it went out is the
/// answer (`emailed`), never an error for the inviter,
/// who still holds the link. Failures log their class
/// only — never the address or the link.
pub(crate) async fn deliver(queue: &AuthMailQueue, mail: TransactionalEmail) -> bool {
    let delivered = match queue.reserve() {
        Ok(permit) => permit.deliver(mail).await.is_ok(),
        Err(_) => false,
    };
    if !delivered {
        tracing::warn!(
            class = "invitation_email_failed",
            "organization invitation email delivery failed"
        );
    }
    delivered
}
