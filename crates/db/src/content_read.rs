//! Read-side key resolution for sealed JSON columns.

use rakazo_auth::content_crypto::{ContentLocation, SEALED_FIELD, is_ciphertext, json_key_ids};
use rakazo_auth::content_rows::{ContentKeyRing, open_json_located};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum ContentReadError {
    #[error("stored content encryption is unavailable")]
    MissingKeyRing,
    #[error("stored content could not be opened")]
    Unreadable,
    #[error("stored content key lookup failed")]
    Storage,
}

/// Use the caller's snapshot, or acquire a connection only for an uncached key.
pub enum ContentSource<'a> {
    Transaction(&'a mut PgConnection),
    Pool(&'a PgPool),
}

/// Plaintext rows need no key lookup. A reserved envelope must authenticate
/// before any of its contents can reach a caller.
pub async fn open_json(
    db: ContentSource<'_>,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    location: &ContentLocation,
    value: Value,
) -> Result<Value, ContentReadError> {
    open_json_with_key_error(
        db,
        ring,
        space_id,
        location,
        value,
        ContentReadError::Unreadable,
    )
    .await
}

/// An unavailable key is a storage failure for an event follower, which can retry the cursor.
pub async fn open_event_payload(
    db: ContentSource<'_>,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    location: &ContentLocation,
    value: Value,
) -> Result<Value, ContentReadError> {
    open_json_with_key_error(
        db,
        ring,
        space_id,
        location,
        value,
        ContentReadError::Storage,
    )
    .await
}

async fn open_json_with_key_error(
    db: ContentSource<'_>,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    location: &ContentLocation,
    value: Value,
    key_error: ContentReadError,
) -> Result<Value, ContentReadError> {
    let valid_envelope = |item: &Value| {
        item.get(SEALED_FIELD)
            .is_none_or(|field| field.as_str().is_some_and(is_ciphertext))
    };
    if !value.as_array().map_or_else(
        || valid_envelope(&value),
        |items| items.iter().all(valid_envelope),
    ) {
        return Err(ContentReadError::Unreadable);
    }
    let mut key_ids = json_key_ids(&value);
    if key_ids.is_empty() {
        return Ok(value);
    }
    let ring = ring.ok_or(ContentReadError::MissingKeyRing)?;
    key_ids.sort_unstable();
    key_ids.dedup();
    let missing: Vec<_> = key_ids
        .into_iter()
        .filter(|id| ring.key_by_id(id).is_none())
        .collect();
    if !missing.is_empty() {
        let mut pooled;
        let conn = match db {
            ContentSource::Transaction(conn) => conn,
            ContentSource::Pool(pool) => {
                pooled = pool
                    .acquire()
                    .await
                    .map_err(|_| ContentReadError::Storage)?;
                &mut *pooled
            }
        };
        for id in missing {
            load_key(conn, ring, space_id, &id, key_error).await?;
        }
    }
    open_json_located(ring, location, space_id, &value).map_err(|_| ContentReadError::Unreadable)
}

async fn load_key(
    conn: &mut PgConnection,
    ring: &ContentKeyRing,
    space_id: &str,
    id: &str,
    key_error: ContentReadError,
) -> Result<(), ContentReadError> {
    let row = sqlx::query(
        r#"SELECT "version", "masterKeyId", "wrappedKey" FROM "space_keys"
           WHERE "id" = $1 AND "spaceId" = $2"#,
    )
    .bind(id)
    .bind(space_id)
    .fetch_optional(conn)
    .await
    .map_err(|_| ContentReadError::Storage)?
    .ok_or(key_error)?;
    let version: i32 = row
        .try_get("version")
        .map_err(|_| ContentReadError::Storage)?;
    let master: &str = row
        .try_get("masterKeyId")
        .map_err(|_| ContentReadError::Storage)?;
    let wrapped: &str = row
        .try_get("wrappedKey")
        .map_err(|_| ContentReadError::Storage)?;
    ring.register_record(id, space_id, i64::from(version), master, wrapped)
        .map(|_| ())
        .map_err(|_| key_error)
}

/// Open a text column sealed by the canonical content codec.
pub async fn open_text(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    location: &ContentLocation,
    value: &str,
) -> Result<String, ContentReadError> {
    let Some(ring) = load_text_ring(conn, ring, Some(space_id), value).await? else {
        return Ok(value.to_owned());
    };
    rakazo_auth::content_rows::open_prompt_text(ring, location, space_id, value)
        .map_err(|_| ContentReadError::Unreadable)
}

/// The mirror prompt uses the same space key lookup with its own storage codec.
pub async fn open_run_prompt(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    space_id: Option<&str>,
    location: &ContentLocation,
    value: &str,
) -> Result<String, ContentReadError> {
    let Some(ring) = load_text_ring(conn, ring, space_id, value).await? else {
        return Ok(value.to_owned());
    };
    rakazo_auth::content_rows::open_mirror_prompt(ring, location, value)
        .map_err(|_| ContentReadError::Unreadable)
}

async fn load_text_ring<'a>(
    conn: &mut PgConnection,
    ring: Option<&'a ContentKeyRing>,
    space_id: Option<&str>,
    value: &str,
) -> Result<Option<&'a ContentKeyRing>, ContentReadError> {
    use rakazo_auth::content_crypto::{CIPHERTEXT_PREFIX, ciphertext_key_id};

    if !value.starts_with(CIPHERTEXT_PREFIX) {
        return Ok(None);
    }
    let ring = ring.ok_or(ContentReadError::MissingKeyRing)?;
    let space_id = space_id.ok_or(ContentReadError::Unreadable)?;
    let id = ciphertext_key_id(value).ok_or(ContentReadError::Unreadable)?;
    if ring.key_by_id(id).is_none() {
        load_key(conn, ring, space_id, id, ContentReadError::Unreadable).await?;
    }
    if !ring.key_by_id(id).is_some_and(|key| key.space_id == space_id) {
        return Err(ContentReadError::Unreadable);
    }
    Ok(Some(ring))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_auth::content_rows::seal_message_blocks;
    use serde_json::json;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    #[tokio::test]
    async fn json_read_passes_plaintext_and_requires_keys_for_envelopes() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let location = ContentLocation {
            table: "messages".into(),
            column: "blocks".into(),
            row_id: "message".into(),
            owner: "thread".into(),
        };
        let value = json!([{"kind":"text","text":"hello"}]);
        assert_eq!(
            open_json(
                ContentSource::Pool(&pool),
                None,
                "space",
                &location,
                value.clone()
            )
            .await
            .unwrap(),
            value
        );

        let ring =
            ContentKeyRing::from_env(&|key| (key == "ENCRYPTION_KEY").then(|| "36".repeat(32)))
                .unwrap();
        let (key, _, _) = ring.mint_space_key("key", "space", 1);
        let sealed = seal_message_blocks(&key, &location, &value);
        assert!(matches!(
            open_json(
                ContentSource::Pool(&pool),
                None,
                "space",
                &location,
                sealed.clone()
            )
            .await,
            Err(ContentReadError::MissingKeyRing)
        ));
        assert!(matches!(
            open_json(
                ContentSource::Pool(&pool),
                Some(&ring),
                "other",
                &location,
                sealed.clone()
            )
            .await,
            Err(ContentReadError::Unreadable)
        ));
        assert_eq!(
            open_json(
                ContentSource::Pool(&pool),
                Some(&ring),
                "space",
                &location,
                sealed
            )
            .await
            .unwrap(),
            value
        );
    }
}
