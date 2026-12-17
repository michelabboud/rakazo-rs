//! Account-by-address lookup for operator commands (OPS-3,
//! P5). TS source: `apps/api/src/cli/admin/account-target.ts`.
//! The address is trimmed and compared without case; an id
//! (no `@`) must match `^[A-Za-z0-9_-]{1,128}$`.

use sqlx::PgConnection;

use super::{AdminContext, AdminError};
use super::args::is_id_form;

/// The account (`id`, stored `email`) for an address, or the
/// P5 refusal when it is not exactly one account.
pub async fn by_email(
    ctx: &AdminContext,
    conn: &mut PgConnection,
    email: &str,
) -> Result<(String, String), AdminError> {
    let trimmed = email.trim();
    let rows: Vec<(String, String)> =
        sqlx::query_as(r#"SELECT id, email FROM "user" WHERE lower(email) = lower($1) LIMIT 2"#)
            .bind(trimmed)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
    match rows.as_slice() {
        [(id, stored)] => Ok((id.clone(), stored.clone())),
        _ => Err(AdminError::Refused(
            "No single account has that email".to_owned(),
        )),
    }
}

/// The account for an id, or the P5 refusal.
pub async fn by_id(
    ctx: &AdminContext,
    conn: &mut PgConnection,
    id: &str,
) -> Result<(String, String), AdminError> {
    let row: Option<(String, String)> =
        sqlx::query_as(r#"SELECT id, email FROM "user" WHERE id = $1"#)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
    row.ok_or_else(|| AdminError::Refused("No account has that id".to_owned()))
}

/// TS `adminAccountTarget`: a parseable email address wins;
/// otherwise a well-formed id; otherwise `None` (a usage
/// error at the command layer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountTarget {
    Email(String),
    Id(String),
}

pub fn target(value: &str) -> Option<AccountTarget> {
    let trimmed = value.trim();
    if trimmed.contains('@') && !trimmed.chars().any(char::is_whitespace) {
        return Some(AccountTarget::Email(trimmed.to_owned()));
    }
    is_id_form(trimmed).then(|| AccountTarget::Id(trimmed.to_owned()))
}

/// Resolve a target (either form) to the account.
pub async fn by_target(
    ctx: &AdminContext,
    conn: &mut PgConnection,
    target: &AccountTarget,
) -> Result<(String, String), AdminError> {
    match target {
        AccountTarget::Email(email) => by_email(ctx, conn, email).await,
        AccountTarget::Id(id) => by_id(ctx, conn, id).await,
    }
}
