//! Personal workspace provisioning. TS reference: packages/db/src/account/bootstrap-user.ts.

use std::{ffi::OsString, time::Duration};

use chrono::{DateTime, Utc};
use rakazo_auth::{
    content_crypto::{ContentLocation, DataKey, seal_text},
    content_rows::{ContentKeyRing, MasterKey, master_keys_from_env},
};
use sqlx::{ConnectOptions, PgConnection, PgPool, Postgres, Transaction};

pub(crate) const PERSONAL_SPACE_NAME: &str = "Personal";
const PERSONAL_SLUG_PREFIX: &str = "user-";
const PERSONAL_SLUG_LENGTH: usize = 12;
const OWNER_ROLE: &str = "owner";
const HOME_MEMORY_PATH: &str = "MEMORY.md";
const HOME_MEMORY: &str =
    "# Space memory\n\nPreferences and context kept within this space live here.\n";

const BACKFILL_PAGE_SIZE: i64 = 128;
const BACKFILL_TIMEOUTS_SQL: &str = "SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '30s'";
const ACCOUNT_TRIES: usize = 3;
const DATABASE_TRIES: usize = 3;
const ACCOUNT_RETRY_DELAYS: [Duration; ACCOUNT_TRIES - 1] =
    [Duration::from_millis(100), Duration::from_millis(250)];
const DATABASE_RETRY_DELAYS: [Duration; DATABASE_TRIES - 1] =
    [Duration::from_millis(250), Duration::from_secs(1)];

#[derive(Debug, thiserror::Error)]
enum HomeError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("personal organization slugs are already in use")]
    SlugConflict,
    #[error("could not open the existing personal space key")]
    InvalidSpaceKey,
}

impl From<HomeError> for sqlx::Error {
    fn from(error: HomeError) -> Self {
        match error {
            HomeError::Database(error) => error,
            other => configuration_error(&other.to_string()),
        }
    }
}

pub(crate) fn home_space_id(user_id: &str) -> String {
    format!("space_{user_id}")
}

pub(crate) fn personal_slug(user_id: &str) -> String {
    let end = user_id
        .char_indices()
        .nth(PERSONAL_SLUG_LENGTH)
        .map_or(user_id.len(), |(end, _)| end);
    format!("{PERSONAL_SLUG_PREFIX}{}", &user_id[..end])
}

fn extended_slug(user_id: &str) -> String {
    format!("{PERSONAL_SLUG_PREFIX}{user_id}-personal")
}

fn new_row_id() -> Result<String, sqlx::Error> {
    rakazo_auth::generate_session_token()
        .map_err(|_| configuration_error("could not generate a personal workspace row id"))
}

fn configuration_error(message: &str) -> sqlx::Error {
    sqlx::Error::Configuration(message.into())
}

pub(crate) async fn set_workspace_tenant(
    tx: &mut Transaction<'_, Postgres>,
    space_id: &str,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let context = rakazo_db::DbContext::tenant(space_id, user_id);
    let settings = rakazo_db::settings_for(Some(&context), "");
    let [space, user, bypass, key] = settings.params();
    sqlx::query(rakazo_db::LOCAL_SETTINGS_SQL)
        .bind(space)
        .bind(user)
        .bind(bypass)
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) fn workspace_system_key(pool: &PgPool) -> String {
    rakazo_db::rls_bypass_key(Some(pool.connect_options().to_url_lossy().as_str()))
}

/// Apply the existing system context for the rest of this transaction.
pub(crate) async fn set_workspace_system(
    tx: &mut Transaction<'_, Postgres>,
    bypass_key: &str,
    reason: &str,
    protected_tables: &[&str],
) -> Result<(), sqlx::Error> {
    let context = rakazo_db::DbContext::system(reason);
    let settings = rakazo_db::settings_for(Some(&context), bypass_key);
    let [space, user, bypass, key] = settings.params();
    sqlx::query(rakazo_db::LOCAL_SETTINGS_SQL)
        .bind(space)
        .bind(user)
        .bind(bypass)
        .bind(key)
        .execute(&mut **tx)
        .await?;

    let restricted: bool = sqlx::query_scalar(
        r#"SELECT to_regprocedure('app_rls_bypass()') IS NOT NULL
            AND EXISTS (SELECT 1 FROM unnest($1::text[]) AS rls_table(name)
                        WHERE row_security_active(rls_table.name))"#,
    )
    .bind(protected_tables)
    .fetch_one(&mut **tx)
    .await?;
    if restricted
        && !sqlx::query_scalar::<_, bool>("SELECT app_rls_bypass()")
            .fetch_one(&mut **tx)
            .await?
    {
        return Err(sqlx::Error::Configuration(
            "workspace lookup requires the database system context".into(),
        ));
    }
    Ok(())
}

/// The caller has just inserted or exclusively locked the user row.
pub(crate) async fn create_home(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let masters = home_master_keys(|name| std::env::var_os(name))?;
    create_home_with_keys(tx, user_id, now, masters.as_deref()).await?;
    Ok(())
}

async fn create_home_with_keys(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    now: DateTime<Utc>,
    masters: Option<&[MasterKey]>,
) -> Result<(), HomeError> {
    let space_id = home_space_id(user_id);
    let organization = r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt")
        VALUES ($1, $2, $3, $4) ON CONFLICT ("slug") DO NOTHING"#;
    for slug in [personal_slug(user_id), extended_slug(user_id)] {
        let inserted = sqlx::query(organization)
            .bind(&space_id)
            .bind(PERSONAL_SPACE_NAME)
            .bind(slug)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        if inserted.rows_affected() == 1 {
            // The TypeScript member trigger only joins existing default spaces.
            return create_home_rows(tx, user_id, &space_id, now, masters).await;
        }
    }
    Err(HomeError::SlugConflict)
}

async fn create_home_rows(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    space_id: &str,
    now: DateTime<Utc>,
    masters: Option<&[MasterKey]>,
) -> Result<(), HomeError> {
    sqlx::query(r#"INSERT INTO "member" ("id", "organizationId", "userId", "role", "createdAt")
        VALUES ($1, $2, $3, $4, $5)"#)
        .bind(new_row_id()?)
        .bind(space_id)
        .bind(user_id)
        .bind(OWNER_ROLE)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query(r#"INSERT INTO "spaces"
        ("id", "organizationId", "name", "isDefault", "createdByUserId", "createdAt")
        VALUES ($1, $1, $2, TRUE, $3, $4)"#)
        .bind(space_id)
        .bind(PERSONAL_SPACE_NAME)
        .bind(user_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query(r#"INSERT INTO "space_members"
        ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
        VALUES ($1, $2, $2, $3, $4, $5)"#)
        .bind(new_row_id()?)
        .bind(space_id)
        .bind(user_id)
        .bind(OWNER_ROLE)
        .bind(now)
        .execute(&mut **tx)
        .await?;

    set_workspace_tenant(tx, space_id, user_id).await?;
    create_home_memory(tx, space_id, user_id, now, masters).await?;
    sqlx::query(r#"INSERT INTO "notification_preferences" ("id", "spaceId", "userId")
        VALUES ($1, $2, $3) ON CONFLICT ("spaceId", "userId") DO NOTHING"#)
        .bind(new_row_id()?)
        .bind(space_id)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(r#"INSERT INTO "deployment_settings" ("updatedAt")
        VALUES ($1) ON CONFLICT ("id") DO NOTHING"#)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn create_home_memory(
    tx: &mut Transaction<'_, Postgres>,
    space_id: &str,
    user_id: &str,
    now: DateTime<Utc>,
    masters: Option<&[MasterKey]>,
) -> Result<(), HomeError> {
    let exists: bool = sqlx::query_scalar(r#"SELECT EXISTS (
        SELECT 1 FROM "memory_documents" WHERE "spaceId" = $1 AND "userId" = $2
            AND "scope" = 'user' AND "botId" IS NULL AND "path" = $3)"#)
        .bind(space_id)
        .bind(user_id)
        .bind(HOME_MEMORY_PATH)
        .fetch_one(&mut **tx)
        .await?;
    if exists {
        return Ok(());
    }
    let id = new_row_id()?;
    let content = match masters {
        Some(masters) => {
            let ring = ContentKeyRing::new(masters.to_vec());
            let key = home_memory_key(tx, &ring, space_id).await?;
            let location = ContentLocation {
                table: "memory_documents".into(),
                column: "content".into(),
                row_id: id.clone(),
                owner: user_id.into(),
            };
            seal_text(&key, &location, HOME_MEMORY)
        }
        None => HOME_MEMORY.to_owned(),
    };
    sqlx::query(r#"INSERT INTO "memory_documents"
        ("id", "spaceId", "userId", "scope", "path", "content", "createdAt", "updatedAt")
        VALUES ($1, $2, $3, 'user', $4, $5, $6, $6)"#)
        .bind(id)
        .bind(space_id)
        .bind(user_id)
        .bind(HOME_MEMORY_PATH)
        .bind(content)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn home_master_keys(
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Vec<MasterKey>>, sqlx::Error> {
    let invalid = || configuration_error("invalid personal workspace encryption configuration");
    let read = |name| {
        env(name)
            .map(|value| value.into_string().map_err(|_| invalid()))
            .transpose()
            .map(|value| value.filter(|value| !value.trim().is_empty()))
    };
    let key = read("ENCRYPTION_KEY")?;
    let masters = read("ENCRYPTION_MASTER_KEYS")?;
    if key.is_none() && masters.is_none() {
        return Ok(None);
    }
    master_keys_from_env(&|name| match name {
        "ENCRYPTION_KEY" => key.clone(),
        "ENCRYPTION_MASTER_KEYS" => masters.clone(),
        _ => None,
    })
    .map(Some)
    .map_err(|_| invalid())
}

async fn home_memory_key(
    conn: &mut PgConnection,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<DataKey, HomeError> {
    const LATEST_KEY_SQL: &str = r#"SELECT "id", "version", "masterKeyId", "wrappedKey"
        FROM "space_keys" WHERE "spaceId" = $1 ORDER BY "version" DESC LIMIT 1"#;
    type KeyRow = (String, i32, String, String);
    let open = |(id, version, master, wrapped): KeyRow| {
        ring.register_record(&id, space_id, i64::from(version), &master, &wrapped)
            .map_err(|_| HomeError::InvalidSpaceKey)
    };
    if let Some(row) = sqlx::query_as(LATEST_KEY_SQL)
        .bind(space_id)
        .fetch_optional(&mut *conn)
        .await?
    {
        return open(row);
    }
    // Keep keys created here private to this transaction until its commit.
    const FIRST_VERSION: i32 = 1;
    let id = format!("key_{space_id}_{FIRST_VERSION}");
    let (key, master, wrapped) = ring.mint_space_key(&id, space_id, i64::from(FIRST_VERSION));
    let inserted = sqlx::query(r#"INSERT INTO "space_keys"
        ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
        VALUES ($1, $2, $3, $4, $5) ON CONFLICT ("spaceId", "version") DO NOTHING"#)
        .bind(id)
        .bind(space_id)
        .bind(FIRST_VERSION)
        .bind(master)
        .bind(wrapped)
        .execute(&mut *conn)
        .await?;
    if inserted.rows_affected() == 1 {
        return Ok(key);
    }
    let row = sqlx::query_as(LATEST_KEY_SQL)
        .bind(space_id)
        .fetch_optional(conn)
        .await?
        .ok_or(HomeError::InvalidSpaceKey)?;
    open(row)
}

async fn accounts_without_home<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    user_ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    // The Space survives membership removal. Never infer absence from a missing membership.
    sqlx::query_scalar(r#"SELECT u."id" FROM "user" u WHERE u."id" = ANY($1)
        AND NOT EXISTS (SELECT 1 FROM "spaces" s WHERE s."id" = 'space_' || u."id")
        AND NOT EXISTS (
            SELECT 1 FROM "spaces" s JOIN "organization" o ON o."id" = s."organizationId"
            WHERE s."isDefault" AND s."id" = o."id" AND s."createdByUserId" = u."id"
                AND o."slug" = 'user-' || left(u."id", 12)
        )"#)
        .bind(user_ids)
        .fetch_all(conn)
        .await
}

async fn backfill_transaction(pool: &PgPool) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    sqlx::raw_sql(BACKFILL_TIMEOUTS_SQL).execute(&mut *tx).await?;
    Ok(tx)
}

fn account_retryable(code: &str) -> bool {
    matches!(code, "55P03" | "57014" | "40001" | "40P01")
}

fn skipped_account_class(error: &HomeError) -> Option<std::borrow::Cow<'_, str>> {
    match error {
        HomeError::SlugConflict => Some("slug_conflict".into()),
        HomeError::InvalidSpaceKey => Some("invalid_space_key".into()),
        HomeError::Database(error) => error.as_database_error()?.code().filter(|code| {
            account_retryable(code) || code.starts_with("22") || code.starts_with("23")
        }),
    }
}

async fn retry_startup<T>(
    retry_account_timeouts: bool,
    mut attempt: impl AsyncFnMut() -> Result<T, HomeError>,
) -> Result<T, HomeError> {
    let mut database_delays = DATABASE_RETRY_DELAYS.into_iter();
    let mut account_delays = ACCOUNT_RETRY_DELAYS.into_iter();
    loop {
        let result = attempt().await;
        let Err(HomeError::Database(error)) = &result else {
            return result;
        };
        let code = error.as_database_error().and_then(|error| error.code());
        let delay = if crate::app::database_unavailable(error)
            || code.as_deref().is_some_and(|code| code.starts_with("08"))
        {
            database_delays.next()
        } else if retry_account_timeouts && code.as_deref().is_some_and(account_retryable) {
            account_delays.next()
        } else {
            None
        };
        let Some(delay) = delay else {
            return result;
        };
        tokio::time::sleep(delay).await;
    }
}

async fn backfill_account(
    pool: &PgPool,
    user_id: &str,
    masters: Option<&[MasterKey]>,
) -> Result<bool, HomeError> {
    let mut tx = backfill_transaction(pool).await?;
    let locked: Option<String> = sqlx::query_scalar(
        r#"SELECT "id" FROM "user" WHERE "id" = $1 FOR UPDATE"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    // Another instance may have provisioned this user while the lock waited.
    let mut created = false;
    if let Some(id) = locked
        && !accounts_without_home(&mut *tx, std::slice::from_ref(&id)).await?.is_empty()
    {
        create_home_with_keys(&mut tx, &id, Utc::now(), masters).await?;
        created = true;
    }
    tx.commit().await?;
    Ok(created)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct BackfillReport {
    pub(crate) created: usize,
    pub(crate) skipped: usize,
}

/// Walk the user index, releasing each user's locks before starting the next.
pub(crate) async fn backfill_homes(pool: &PgPool) -> Result<BackfillReport, sqlx::Error> {
    let report = backfill_homes_with_env(pool, |name| std::env::var_os(name)).await?;
    if report.skipped > 0 && report.created == 0 {
        tracing::error!(accounts_skipped = report.skipped, "personal space backfill skipped accounts and created no homes");
    }
    Ok(report)
}

async fn backfill_homes_with_env(
    pool: &PgPool,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<BackfillReport, sqlx::Error> {
    // Validate deployment-wide configuration before any account transaction.
    let masters = home_master_keys(env)?;
    let mut report = BackfillReport::default();
    let last: Option<String> = retry_startup(false, async || {
        let mut tx = backfill_transaction(pool).await?;
        let last = sqlx::query_scalar(r#"SELECT max("id") FROM "user""#)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(last)
    }).await?;
    let Some(last) = last else {
        return Ok(report);
    };

    let mut page_start = String::new();
    loop {
        let (missing, next) = retry_startup(false, async || {
            let mut tx = backfill_transaction(pool).await?;
            let mut ids: Vec<String> = sqlx::query_scalar(
                r#"SELECT "id" FROM "user" WHERE "id" >= $1 AND "id" <= $2 ORDER BY "id" LIMIT $3"#,
            )
            .bind(&page_start)
            .bind(&last)
            .bind(BACKFILL_PAGE_SIZE + 1)
            .fetch_all(&mut *tx)
            .await?;
            let next = if ids.len() as i64 > BACKFILL_PAGE_SIZE { ids.pop() } else { None };
            let missing = accounts_without_home(&mut *tx, &ids).await?;
            tx.commit().await?;
            Ok((missing, next))
        }).await?;

        for user_id in missing {
            match retry_startup(true, || backfill_account(pool, &user_id, masters.as_deref())).await {
                Ok(created) => report.created += usize::from(created),
                Err(error) => {
                    let Some(error_class) = skipped_account_class(&error) else {
                        return Err(error.into());
                    };
                    tracing::warn!(%user_id, %error_class, "skipped personal space backfill");
                    report.skipped += 1;
                }
            }
        }
        match next {
            Some(next) => page_start = next,
            None => return Ok(report),
        }
    }
}

/// Seed the development identity and its starter bot in the same transaction.
pub(crate) async fn seed_development_identity(
    pool: &PgPool,
    user_id: &str,
    email: &str,
    bot_name: &str,
) -> Result<(), sqlx::Error> {
    retry_startup(false, async || {
        seed_development_identity_once(pool, user_id, email, bot_name).await?;
        Ok(())
    }).await?;
    Ok(())
}

async fn seed_development_identity_once(
    pool: &PgPool,
    user_id: &str,
    email: &str,
    bot_name: &str,
) -> Result<(), sqlx::Error> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(r#"INSERT INTO "user" ("id", "name", "email", "createdAt", "updatedAt")
        VALUES ($1, 'Development User', $2, $3, $3) ON CONFLICT ("id") DO NOTHING"#)
        .bind(user_id)
        .bind(email)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    if inserted.rows_affected() == 0 {
        let existing: String = sqlx::query_scalar(r#"SELECT "email" FROM "user" WHERE "id" = $1"#)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if existing != email {
            return Err(configuration_error("the development user id belongs to another email"));
        }
        return tx.commit().await;
    }
    create_home(&mut tx, user_id, now).await?;
    let space_id = home_space_id(user_id);
    let bot_id = format!("bot_{}", new_row_id()?);
    sqlx::query(r#"INSERT INTO "bots"
        ("id", "spaceId", "userId", "name", "color", "createdAt", "updatedAt")
        VALUES ($1, $2, $3, $4, $5, $6, $6)"#)
        .bind(&bot_id)
        .bind(&space_id)
        .bind(user_id)
        .bind(bot_name)
        .bind(crate::store_pg::DEFAULT_BOT_COLOR)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(crate::store_pg::INSERT_THREAD_SQL)
        .bind(format!("thread_{}", new_row_id()?))
        .bind(&space_id)
        .bind(&bot_id)
        .bind(user_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[cfg(test)]
#[path = "auth_home_pg_tests.rs"]
mod tests;
