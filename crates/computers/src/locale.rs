//! The computer owner's time zone and app language for a
//! start (TOOL-15, T15-13): the computer's clock and
//! browser see the account's instead of the server's.
//! Unknown or unreadable leaves the provider defaults: a
//! computer still starts without them. TS:
//! `computerOwnerLocale` in `computer-lifecycle.ts`.

use sqlx::PgPool;

/// `(timezone, language)` for the start request; empty
/// when the owner or the columns are missing.
pub async fn owner_locale(pool: &PgPool, user_id: &str) -> (Option<String>, Option<String>) {
    let row = sqlx::query("SELECT timezone, locale FROM \"user\" WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await;
    match row {
        Ok(Some(row)) => {
            use sqlx::Row as _;
            let timezone: Option<String> = row.try_get("timezone").ok().flatten();
            let language: Option<String> = row.try_get("locale").ok().flatten();
            (
                timezone.filter(|value| !value.is_empty()),
                language.filter(|value| !value.is_empty()),
            )
        }
        Ok(None) => (None, None),
        Err(error) => {
            tracing::warn!("computer owner locale unavailable: {error}");
            (None, None)
        }
    }
}
