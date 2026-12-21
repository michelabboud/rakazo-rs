//! Inbound mail files (MSG-20 split of `inbound_mail`):
//! storing a saved mail's attachments as artifacts.

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::inbound_email::{HEADER_MAX_CHARS, InboundEmail};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::artifact_files::ArtifactFiles;
use crate::error::DbError;

/// One saved mail file as the inbox row lists it (TS
/// `EmailAttachment`): kept (with its artifact) or named
/// only.
#[derive(Clone, Debug)]
pub struct StoredMailFile {
    pub artifact_id: Option<String>,
    pub name: String,
    pub mime_type: Option<String>,
    pub size: i64,
}

impl StoredMailFile {
    pub(crate) fn to_json(&self) -> Value {
        let mut json = json!({ "name": self.name });
        if let Some(artifact_id) = &self.artifact_id {
            json["artifactId"] = json!(artifact_id);
            json["mimeType"] = json!(self.mime_type.clone().unwrap_or_default());
            json["size"] = json!(self.size);
        }
        json
    }
}

/// Why storing one file stopped: a validation refusal
/// (TS `AttachmentValidationError`, named only) or a
/// storage failure (the request fails so the relay
/// retries).
#[derive(Debug)]
pub enum AttachmentStoreError {
    Refused,
    Storage(DbError),
}

impl From<DbError> for AttachmentStoreError {
    fn from(error: DbError) -> Self {
        Self::Storage(error)
    }
}

impl From<sqlx::Error> for AttachmentStoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(DbError::Sqlx(error))
    }
}

/// What a stored file came back as.
#[derive(Clone, Debug)]
pub struct StoredAttachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
}

/// Stores one mail file as the owner's artifact (TS
/// `storeAttachment` over `createOwnedArtifact`): a
/// nonce replay returns the earlier row; validation
/// refusals are `Refused`; the row versions by name
/// unless `standalone`.
#[allow(clippy::too_many_arguments)]
pub async fn store_email_attachment(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    files: &ArtifactFiles,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    member_user_id: Option<&str>,
    name: &str,
    mime_type: &str,
    bytes: &[u8],
    nonce: &str,
    standalone: bool,
    max_bytes: usize,
) -> std::result::Result<StoredAttachment, AttachmentStoreError> {
    let existing: Option<(String, String, String, i64)> = sqlx::query_as(
        r#"SELECT id, name, "mimeType", size FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 AND "clientNonce" = $3"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(nonce)
    .fetch_optional(pool)
    .await?;
    if let Some((id, name, mime_type, size)) = existing {
        return Ok(StoredAttachment {
            id,
            name,
            mime_type,
            size,
        });
    }
    let mime_type = rakazo_core::inbound_files::inbound_attachment_mime_type(name, mime_type);
    if rakazo_core::inbound_files::inbound_attachment_refusal(
        name,
        &mime_type,
        Some(bytes.len() as i64),
        max_bytes,
    )
    .is_some()
    {
        return Err(AttachmentStoreError::Refused);
    }
    let stored_name = rakazo_core::attachments::stored_name(name, &mime_type);
    let storage_key = crate::bot_mail::random_hex(16);
    files
        .write_bytes(pool, ring, space_id, &storage_key, bytes)
        .await
        .map_err(|error| AttachmentStoreError::Storage(DbError::Message(error.to_string())))?;
    let hash = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    };
    let artifact_id = format!("art_{}", crate::bot_mail::random_hex(12));
    let size = bytes.len() as i64;
    let mut tx = pool.begin().await?;
    let (root_artifact_id, version): (Option<String>, i32) = if standalone {
        (None, 1)
    } else {
        let key = crate::run_artifacts::VersionKey {
            space_id,
            bot_id: Some(bot_id),
            group_id: None,
            member_user_id,
            name: &stored_name,
        };
        crate::run_artifacts::lock_and_resolve_version(&mut tx, &key).await?
    };
    let inserted = sqlx::query(
        r#"INSERT INTO artifacts
             (id, "spaceId", "botId", "groupId", "userId", "runId", "memberUserId",
              name, "mimeType", size, hash, "storageKey", "rootArtifactId", version,
              standalone, "clientNonce", "createdAt")
           VALUES ($1,$2,$3,NULL,$4,NULL,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,now())
           ON CONFLICT ("spaceId", "userId", "clientNonce") DO NOTHING
           RETURNING id"#,
    )
    .bind(&artifact_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .bind(member_user_id)
    .bind(&stored_name)
    .bind(&mime_type)
    .bind(size)
    .bind(&hash)
    .bind(&storage_key)
    .bind(&root_artifact_id)
    .bind(version)
    .bind(standalone)
    .bind(nonce)
    .fetch_optional(&mut *tx)
    .await;
    match inserted {
        Ok(Some(_)) => {
            tx.commit().await?;
            Ok(StoredAttachment {
                id: artifact_id,
                name: stored_name,
                mime_type,
                size,
            })
        }
        Ok(None) => {
            tx.rollback().await?;
            let existing: Option<(String, String, String, i64)> = sqlx::query_as(
                r#"SELECT id, name, "mimeType", size FROM artifacts
                   WHERE "spaceId" = $1 AND "userId" = $2 AND "clientNonce" = $3"#,
            )
            .bind(space_id)
            .bind(user_id)
            .bind(nonce)
            .fetch_optional(pool)
            .await?;
            match existing {
                Some((id, name, mime_type, size)) => Ok(StoredAttachment {
                    id,
                    name,
                    mime_type,
                    size,
                }),
                None => Err(AttachmentStoreError::Storage(DbError::Message(
                    "artifact nonce race lost without a row".to_owned(),
                ))),
            }
        }
        Err(error) => Err(AttachmentStoreError::Storage(DbError::Sqlx(error))),
    }
}

/// Stores a mail's files in TS order (N16): explicit
/// before inline (original indexes kept for nonces),
/// only kept files count toward the limit, a refused
/// file is named only (inline: nothing), a storage
/// failure fails the caller.
#[allow(clippy::too_many_arguments)]
pub async fn store_mail_attachments(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    files: &ArtifactFiles,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    member_user_id: Option<&str>,
    email: &InboundEmail,
    standalone: bool,
    max_bytes: usize,
) -> std::result::Result<Vec<StoredMailFile>, AttachmentStoreError> {
    let key_hash = {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(email.key.as_bytes());
        let mut out = String::with_capacity(43);
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        for chunk in digest.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let triple = (b0 << 16) | (b1 << 8) | b2;
            for shift in [18, 12, 6, 0] {
                out.push(ALPHABET[(triple >> shift) as usize & 63] as char);
            }
        }
        out.truncate(43);
        out
    };
    let mut ordered: Vec<(usize, &rakazo_core::inbound_email::InboundEmailAttachment)> =
        email.attachments.iter().enumerate().collect();
    ordered.sort_by_key(|(_, file)| file.inline);
    let mut stored_files: Vec<StoredMailFile> = Vec::new();
    let mut kept = 0usize;
    for (index, file) in ordered {
        let name: String = file.name.chars().take(HEADER_MAX_CHARS).collect();
        if kept >= rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT {
            if !file.inline {
                stored_files.push(StoredMailFile {
                    artifact_id: None,
                    name,
                    mime_type: None,
                    size: 0,
                });
            }
            continue;
        }
        let nonce = format!("email-attachment:{bot_id}:{key_hash}:{index}");
        match store_email_attachment(
            pool,
            ring,
            files,
            space_id,
            user_id,
            bot_id,
            member_user_id,
            &file.name,
            &file.mime_type,
            &file.bytes,
            &nonce,
            standalone || file.inline,
            max_bytes,
        )
        .await
        {
            Ok(stored) => {
                kept += 1;
                stored_files.push(StoredMailFile {
                    artifact_id: Some(stored.id),
                    name: stored.name,
                    mime_type: Some(stored.mime_type),
                    size: stored.size,
                });
            }
            Err(AttachmentStoreError::Refused) => {
                if !file.inline {
                    tracing::warn!(file = %name, "email attachment was not stored");
                    stored_files.push(StoredMailFile {
                        artifact_id: None,
                        name,
                        mime_type: None,
                        size: 0,
                    });
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(stored_files)
}
