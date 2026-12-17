//! The rows a new organization's home is made of (ORG-2
//! step 2, moved from `auth_home_pg::create_home_rows`):
//! owner member, default space under the organization id,
//! owner space member, the sealed first memory document,
//! and the notification preference. TS source:
//! `packages/db/src/account/bootstrap-user.ts`
//! (`createOrganizationWithDefaultSpace`). The member goes
//! in before the space, so the trigger joining members to
//! an existing default space finds none and the explicit
//! space member cannot collide. Every insert joins an
//! existing row instead of failing, so a converged retry
//! (same slug) is safe.

use chrono::{DateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, DataKey, seal_text};
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use sqlx::{PgConnection, Postgres, Transaction};

/// The first memory document's text (B11).
pub const HOME_MEMORY: &str =
    "# Space memory\n\nPreferences and context kept within this space live here.\n";

/// What one home needs (ORG-2 step 2). `masters` seals the
/// memory document when the deployment has encryption keys;
/// without them the text is stored plain, exactly as the
/// sign-up path does today.
pub struct HomeRows<'a> {
    pub organization_id: &'a str,
    pub user_id: &'a str,
    pub name: &'a str,
    pub now: DateTime<Utc>,
    pub memory_text: &'a str,
    pub masters: Option<&'a [MasterKey]>,
}

fn new_row_id() -> Result<String, sqlx::Error> {
    rakazo_auth::generate_session_token()
        .map_err(|_| sqlx::Error::Configuration("could not generate a workspace row id".into()))
}

/// Insert member, default space, space member, first
/// memory document, and notification preference for one
/// organization inside `tx`. The organization row itself
/// is the caller's (sign-up converges on the personal
/// slug; see `auth_home_pg`).
pub async fn insert(
    tx: &mut Transaction<'_, Postgres>,
    rows: &HomeRows<'_>,
) -> Result<(), sqlx::Error> {
    let now = rows.now;
    sqlx::query(
        r#"INSERT INTO "member" ("id", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, 'owner', $4)
           ON CONFLICT ("organizationId", "userId") DO NOTHING"#,
    )
    .bind(new_row_id()?)
    .bind(rows.organization_id)
    .bind(rows.user_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "spaces"
             ("id", "organizationId", "name", "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $1, $2, TRUE, $3, $4)
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(rows.organization_id)
    .bind(rows.name)
    .bind(rows.user_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "space_members"
             ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $2, $3, 'owner', $4)
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(new_row_id()?)
    .bind(rows.organization_id)
    .bind(rows.user_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    crate::tenant::set_tenant(tx, rows.organization_id, rows.user_id).await?;
    create_memory(tx, rows).await?;
    sqlx::query(
        r#"INSERT INTO "notification_preferences" ("id", "spaceId", "userId")
           VALUES ($1, $2, $3) ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(new_row_id()?)
    .bind(rows.organization_id)
    .bind(rows.user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The space's `MEMORY.md` (scope `user`), sealed when the
/// deployment has master keys, skipped when it exists.
async fn create_memory(
    tx: &mut Transaction<'_, Postgres>,
    rows: &HomeRows<'_>,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
            SELECT 1 FROM "memory_documents"
            WHERE "spaceId" = $1 AND "userId" = $2
              AND "scope" = 'user' AND "botId" IS NULL AND "path" = 'MEMORY.md')"#,
    )
    .bind(rows.organization_id)
    .bind(rows.user_id)
    .fetch_one(&mut **tx)
    .await?;
    if exists {
        return Ok(());
    }
    let id = new_row_id()?;
    let content = match rows.masters {
        Some(masters) => {
            let ring = ContentKeyRing::new(masters.to_vec());
            let key = home_memory_key(tx, &ring, rows.organization_id).await?;
            let location = ContentLocation {
                table: "memory_documents".into(),
                column: "content".into(),
                row_id: id.clone(),
                owner: rows.user_id.into(),
            };
            seal_text(&key, &location, rows.memory_text)
        }
        None => rows.memory_text.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO "memory_documents"
             ("id", "spaceId", "userId", "scope", "path", "content", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'user', 'MEMORY.md', $4, $5, $5)
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(id)
    .bind(rows.organization_id)
    .bind(rows.user_id)
    .bind(content)
    .bind(rows.now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The space key for sealing, minting version 1 when the
/// space has none (the tx-local twin of
/// `space_keys::ensure_current_key`, kept private to this
/// transaction until commit). Moved from `auth_home_pg`.
pub async fn home_memory_key(
    conn: &mut PgConnection,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<DataKey, sqlx::Error> {
    const LATEST_KEY_SQL: &str = r#"SELECT "id", "version", "masterKeyId", "wrappedKey"
        FROM "space_keys" WHERE "spaceId" = $1 ORDER BY "version" DESC LIMIT 1"#;
    type KeyRow = (String, i32, String, String);
    let invalid =
        || sqlx::Error::Configuration("invalid personal workspace encryption configuration".into());
    let open = |(id, version, master, wrapped): KeyRow| {
        ring.register_record(&id, space_id, i64::from(version), &master, &wrapped)
            .map_err(|_| invalid())
    };
    if let Some(row) = sqlx::query_as::<_, KeyRow>(LATEST_KEY_SQL)
        .bind(space_id)
        .fetch_optional(&mut *conn)
        .await?
    {
        return open(row);
    }
    const FIRST_VERSION: i32 = 1;
    let id = format!("key_{space_id}_{FIRST_VERSION}");
    let (key, master, wrapped) = ring.mint_space_key(&id, space_id, i64::from(FIRST_VERSION));
    let inserted = sqlx::query(
        r#"INSERT INTO "space_keys"
             ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
           VALUES ($1, $2, $3, $4, $5) ON CONFLICT ("spaceId", "version") DO NOTHING"#,
    )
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
    let row = sqlx::query_as::<_, KeyRow>(LATEST_KEY_SQL)
        .bind(space_id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(invalid)?;
    open(row)
}
