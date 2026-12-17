//! One person's own space in an organization they belong
//! to (ORG-3 step 2): a non-default space they own, with
//! the sealed first memory document and notification
//! preferences. TS source: `createOwnSpace` /
//! `createSpaceDefaults` in
//! `packages/db/src/spaces/spaces.ts` (the memory text is
//! `# Space memory\n\n` there; the Rust schema seals it
//! exactly as the home rows do).

use chrono::{DateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, seal_text};
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use sqlx::PgConnection;

use crate::home_rows::home_memory_key;

/// The own space's first memory document text (TS
/// `createOwnSpace`).
pub const OWN_MEMORY: &str = "# Space memory\n\n";

/// What one own space needs. `masters` seals the memory
/// document when the deployment has encryption keys;
/// without them the text is stored plain, as the sign-up
/// path does for homes.
pub struct OwnSpace<'a> {
    pub organization_id: &'a str,
    pub user_id: &'a str,
    pub name: &'a str,
    pub now: DateTime<Utc>,
    pub masters: Option<&'a [MasterKey]>,
}

fn new_row_id() -> Result<String, sqlx::Error> {
    rakazo_auth::generate_session_token()
        .map_err(|_| sqlx::Error::Configuration("could not generate a workspace row id".into()))
}

/// Insert the space, the owner's space-member row, the
/// first memory document, and the notification
/// preference inside `tx`; answers the new space id.
pub async fn insert(tx: &mut PgConnection, space: &OwnSpace<'_>) -> Result<String, sqlx::Error> {
    let space_id = new_row_id()?;
    let now = space.now;
    sqlx::query(
        r#"INSERT INTO "spaces"
             ("id", "organizationId", "name", "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, $3, FALSE, $4, $5)"#,
    )
    .bind(&space_id)
    .bind(space.organization_id)
    .bind(space.name)
    .bind(space.user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "space_members"
             ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', $5)"#,
    )
    .bind(new_row_id()?)
    .bind(&space_id)
    .bind(space.organization_id)
    .bind(space.user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let document_id = new_row_id()?;
    let content = match space.masters {
        Some(masters) => {
            let ring = ContentKeyRing::new(masters.to_vec());
            let key = home_memory_key(tx, &ring, &space_id).await?;
            let location = ContentLocation {
                table: "memory_documents".into(),
                column: "content".into(),
                row_id: document_id.clone(),
                owner: space.user_id.into(),
            };
            seal_text(&key, &location, OWN_MEMORY)
        }
        None => OWN_MEMORY.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO "memory_documents"
             ("id", "spaceId", "userId", "scope", "path", "content", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'user', 'MEMORY.md', $4, $5, $5)"#,
    )
    .bind(&document_id)
    .bind(&space_id)
    .bind(space.user_id)
    .bind(content)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "notification_preferences" ("id", "spaceId", "userId")
           VALUES ($1, $2, $3)"#,
    )
    .bind(new_row_id()?)
    .bind(&space_id)
    .bind(space.user_id)
    .execute(&mut *tx)
    .await?;
    Ok(space_id)
}
