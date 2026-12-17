//! Product mail (ACC-21): the shared layout, the 19 email
//! languages, deployment-supplied copy, and the three
//! templates. TS sources: `packages/auth/src/email.tsx`,
//! `email-copy/*`, `welcome-email.tsx`,
//! `model-connection-email.tsx`, `agent-import-email.tsx`.

pub mod copy;
pub mod layout;
pub mod lifecycle;
pub mod locale;
pub mod templates;

pub use copy::{EmailCopy, EmailCopyId, deployment_copy};
pub use layout::{Block, Inline, render};
pub use locale::{email_locale, greeting, match_ui_locale, translate};
pub use templates::{agent_import, model_credit, referral, welcome};
