//! The upload persist path, streamed create/download, and the
//! space listing for [`super::PgArtifactsStore`], split out of
//! `artifacts_pg.rs` (ratchet file-size cap): the bytes-to-row
//! transaction with its version-clash retries (S3/S5/S8), the
//! route-facing streaming entry points, and `listSpace` (L1-L4).

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{AssertSqlSafe, Row};
use tokio::io::AsyncRead;

use rakazo_contracts::{
    artifacts::{
        Artifact, ArtifactWithVersionCount, ListSpaceArtifactsInput, ListSpaceArtifactsOutput,
    },
    ids::Id,
};

use super::{ARTIFACT_COLS, PgArtifactRow, PgArtifactsStore, db_err, iso_of, unique_hex};
use crate::{
    artifact_storage::ArtifactReader,
    auth_guard::ActorContext,
    conversation_scope::{Chat, lock_chat, lock_membership, space_member_sql},
    pg_timestamp::utc_timestamp,
    rpc::RpcError,
    rpc_artifacts2::{
        ArtifactListCursor, bad_request, chat_moved, decode_artifact_cursor,
        encode_artifact_cursor, isolation_not_found, parse, sid, to_value,
    },
};

/// TS `matchesIfNoneMatch` (http/conditional-request.ts): `*`, or
/// a comma list of quoted tags, weak `W/` prefixes ignored.
pub(crate) fn matches_if_none_match(header: &str, etag: &str) -> bool {
    if header.trim() == "*" {
        return true;
    }
    let bytes = header.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        if bytes[i..].starts_with(b"W/") {
            i += 2;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
        }
        if i < bytes.len() && bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
                if &header[start..i] == etag {
                    return true;
                }
            }
        }
        while i < bytes.len() && bytes[i] != b',' {
            i += 1;
        }
        i += 1;
    }
    false
}

/// One persist attempt failed in a way the caller either retries
/// (a unique clash) or surfaces.
enum PersistFailure {
    Retry,
    Error(RpcError),
}

const ARTIFACT_RETRY_CODE: &str = "ARTIFACT_VERSION_RETRY";

fn retry_sentinel() -> RpcError {
    RpcError {
        code: ARTIFACT_RETRY_CODE,
        message: "artifact version clash".into(),
        status: 500,
    }
}

/// SQLSTATE 23505 (unique) or 23503 (foreign key on the family
/// root): the whole transaction runs again (S8).
fn is_retryable_insert(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db) => matches!(db.code().as_deref(), Some("23505") | Some("23503")),
        _ => false,
    }
}

/// One opened download: the artifact, its etag, and the byte
/// reader (absent when the client's tag is fresh).
pub(crate) struct Download {
    pub artifact: Artifact,
    pub etag: String,
    pub reader: Option<ArtifactReader>,
}

impl PgArtifactsStore {
    /// The bot a group upload is stored under: its first member's
    /// bot (S5). A bot upload keeps its named bot.
    pub(crate) async fn insert_bot_id(
        &self,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
    ) -> Result<Option<String>, RpcError> {
        match group_id {
            None => Ok(bot_id.map(|bot| bot.as_str().to_owned())),
            Some(group_id) => {
                let found: Option<String> = sqlx::query_scalar(
                    r#"SELECT gm."botId" FROM chat_group_members gm
                       JOIN bots b ON b.id = gm."botId" AND b."archivedAt" IS NULL
                       WHERE gm."groupId" = $1
                       ORDER BY gm."createdAt" ASC, gm."botId" ASC LIMIT 1"#,
                )
                .bind(group_id.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| db_err("first group bot", err))?;
                found.map(Some).ok_or_else(isolation_not_found)
            }
        }
    }

    /// Insert the row for bytes already in storage, retrying the
    /// whole transaction on a version-family or nonce clash (S8,
    /// five attempts as in TS `withResolvedArtifactVersion`). The
    /// stored file is removed on replay and on any failure.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn insert_stored(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        chat: &Chat,
        name: &str,
        description: Option<&str>,
        mime_type: &str,
        storage_key: &str,
        size: i32,
        hash: &str,
        client_nonce: Option<&str>,
        standalone: bool,
    ) -> Result<Artifact, RpcError> {
        let name = rakazo_core::attachments::stored_name(name, mime_type);
        let insert_bot_id = self.insert_bot_id(bot_id, group_id).await?;
        let artifact_id = format!("art_{}", unique_hex(12)?);
        let space_id = actor.actor.space_id.as_str();
        let mut attempt: u32 = 0;
        let tx_res: Result<(Artifact, bool), RpcError> = loop {
            attempt += 1;
            match self
                .persist_attempt(
                    actor,
                    bot_id,
                    insert_bot_id.as_deref(),
                    group_id,
                    chat,
                    &name,
                    description,
                    mime_type,
                    &artifact_id,
                    storage_key,
                    size,
                    hash,
                    client_nonce,
                    standalone,
                )
                .await
            {
                Ok(done) => break Ok(done),
                Err(PersistFailure::Error(err)) => break Err(err),
                Err(PersistFailure::Retry) if attempt < 5 => continue,
                Err(PersistFailure::Retry) => {
                    break Err(db_err(
                        "insert artifact",
                        "artifact version clash after retries",
                    ));
                }
            }
        };

        match tx_res {
            Ok((artifact, replayed)) => {
                if replayed {
                    self.storage.remove_bytes(space_id, storage_key).await;
                }
                Ok(artifact)
            }
            Err(err) => {
                self.storage.remove_bytes(space_id, storage_key).await;
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_attempt(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        insert_bot_id: Option<&str>,
        group_id: Option<&Id>,
        chat: &Chat,
        name: &str,
        description: Option<&str>,
        mime_type: &str,
        artifact_id: &str,
        storage_key: &str,
        size: i32,
        hash: &str,
        client_nonce: Option<&str>,
        standalone: bool,
    ) -> Result<(Artifact, bool), PersistFailure> {
        let space_id = actor.actor.space_id.as_str();
        let user_id = actor.actor.user_id.as_str();
        let member_user_id = chat.member_user_id.as_deref();
        let tx_res: Result<(Artifact, bool), RpcError> = async {
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|err| db_err("begin artifact tx", err))?;

            if lock_membership(&mut tx, &actor.actor)
                .await
                .map_err(|err| db_err("lock artifact space membership", err))?
                .is_none()
            {
                return Err(isolation_not_found());
            }
            if !lock_chat(&mut tx, &actor.actor, &chat.thread_id, false)
                .await
                .map_err(|err| db_err("lock artifact chat", err))?
            {
                return Err(chat_moved());
            }

            // S3: the bot row is held FOR SHARE (lock_chat with
            // touch_bot=false); a bot that switched between shared
            // and private chats moved this upload's audience.
            if group_id.is_none() {
                let mode: Option<String> = sqlx::query_scalar(
                    r#"SELECT "conversationMode" FROM bots WHERE id = $1 AND "spaceId" = $2"#,
                )
                .bind(&chat.bot_id)
                .bind(space_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|err| db_err("lock artifact bot mode", err))?;
                let expected_member =
                    (mode.as_deref() == Some("private")).then_some(actor.actor.user_id.as_str());
                if expected_member != member_user_id {
                    return Err(chat_moved());
                }
            }

            // PAG-19: the shared family lock and lookup (PAG-4
            // S6/S7) live in rakazo-db, so API uploads and worker
            // run files serialize on the one TS lock text.
            let version_key = rakazo_db::run_artifacts::VersionKey {
                space_id,
                bot_id: insert_bot_id,
                group_id: group_id.map(Id::as_str),
                member_user_id,
                name,
            };
            rakazo_db::run_artifacts::lock_version_family(&mut tx, &version_key)
                .await
                .map_err(|err| db_err("artifact version lock", err))?;

            if let Some(nonce) = client_nonce
                && let Some(existing) =
                    Self::find_replayed_with(&mut *tx, actor, bot_id, group_id, chat, nonce).await?
            {
                tx.commit()
                    .await
                    .map_err(|err| db_err("commit replay tx", err))?;
                return Ok((existing.to_artifact(), true));
            }

            let (root_artifact_id, version): (Option<String>, i32) = if standalone {
                (None, 1)
            } else {
                rakazo_db::run_artifacts::resolve_version_in_tx(&mut tx, &version_key)
                    .await
                    .map_err(|err| db_err("resolve artifact version", err))?
            };

            let insert_sql = format!(
                r#"INSERT INTO "artifacts"
                   ("id", "spaceId", "botId", "groupId", "userId", "name", "description",
                    "mimeType", "size", "hash", "storageKey", "rootArtifactId", "version",
                    "standalone", "clientNonce", "memberUserId")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
                   RETURNING {ARTIFACT_COLS}"#
            );
            let inserted = sqlx::query(AssertSqlSafe(insert_sql))
                .bind(artifact_id)
                .bind(space_id)
                .bind(insert_bot_id)
                .bind(group_id.map(Id::as_str))
                .bind(user_id)
                .bind(name)
                .bind(description)
                .bind(mime_type)
                .bind(size)
                .bind(hash)
                .bind(storage_key)
                .bind(root_artifact_id.as_deref())
                .bind(version)
                .bind(standalone)
                .bind(client_nonce)
                .bind(member_user_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| {
                    if is_retryable_insert(&err) {
                        retry_sentinel()
                    } else {
                        db_err("insert artifact", err)
                    }
                })?;

            let row =
                PgArtifactRow::from_row(&inserted).map_err(|err| db_err("decode artifact", err))?;
            tx.commit()
                .await
                .map_err(|err| db_err("commit artifact", err))?;
            Ok((row.to_artifact(), false))
        }
        .await;

        match tx_res {
            Ok(done) => Ok(done),
            Err(err) if err.code == ARTIFACT_RETRY_CODE => Err(PersistFailure::Retry),
            Err(err) => Err(PersistFailure::Error(err)),
        }
    }

    /// Streamed upload for the HTTP route (PAG-4): resolves the
    /// chat, answers a nonce replay without touching the body,
    /// streams the bytes to storage under the upload limit, then
    /// persists the row. TS `createOwnedArtifactStream`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_stream<R>(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        expected_thread_id: Option<&Id>,
        name: &str,
        reported_mime: &str,
        client_nonce: Option<&str>,
        reader: &mut R,
    ) -> Result<Artifact, RpcError>
    where
        R: AsyncRead + Unpin,
    {
        let chat = self
            .artifact_chat(actor, bot_id, group_id, expected_thread_id)
            .await?;
        if let Some(nonce) = client_nonce
            && let Some(existing) =
                Self::find_replayed_with(&self.pool, actor, bot_id, group_id, &chat, nonce).await?
        {
            return Ok(existing.to_artifact());
        }
        let mime_type = rakazo_core::attachments::upload_mime(name, reported_mime)
            .map_err(|message| bad_request(&message))?;
        let storage_key = unique_hex(16)?;
        let space_id = actor.actor.space_id.as_str();
        let stored = self
            .storage
            .write_stream(
                &self.pool,
                self.keyring.as_deref(),
                space_id,
                &storage_key,
                reader,
                self.upload_limit,
            )
            .await?;
        let size = match i32::try_from(stored.size) {
            Ok(size) => size,
            Err(_) => {
                self.storage.remove_bytes(space_id, &storage_key).await;
                return Err(bad_request("Attachment exceeds the size limit"));
            }
        };
        self.insert_stored(
            actor,
            bot_id,
            group_id,
            &chat,
            name,
            None,
            &mime_type,
            &storage_key,
            size,
            &stored.hash,
            client_nonce,
            false,
        )
        .await
    }

    /// Open a file for the download route (PAG-4): the artifact,
    /// its etag, and the bytes reader unless the client's tag is
    /// fresh. TS `openArtifactStream`.
    pub(crate) async fn open_download(
        &self,
        actor: &ActorContext,
        artifact_id: &Id,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        if_none_match: Option<&str>,
    ) -> Result<Download, RpcError> {
        let row = Self::find_visible(&self.pool, actor, artifact_id, bot_id, group_id).await?;
        let etag = format!(
            "\"{}\"",
            row.hash
                .as_deref()
                .filter(|h| !h.is_empty())
                .unwrap_or(&row.id)
        );
        let fresh = if_none_match.is_some_and(|header| matches_if_none_match(header, &etag));
        if fresh {
            return Ok(Download {
                artifact: row.to_artifact(),
                etag,
                reader: None,
            });
        }
        let reader = self
            .storage
            .open_stream(
                &self.pool,
                self.keyring.as_deref(),
                actor.actor.space_id.as_str(),
                &row.storage_key,
            )
            .await?;
        Ok(Download {
            artifact: row.to_artifact(),
            etag,
            reader: Some(reader),
        })
    }

    pub(crate) async fn list_space(
        &self,
        actor: &ActorContext,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: ListSpaceArtifactsInput = parse(input, "artifacts.listSpace")?;
        if parsed.limit.is_some_and(|limit| !(1..=60).contains(&limit)) {
            return Err(bad_request(
                "artifacts.listSpace input is invalid: limit out of range",
            ));
        }
        let take = parsed.limit.unwrap_or(30).clamp(1, 60) as usize;
        let made_by_bots = parsed.made_by_bots.unwrap_or(false);
        let scope_bot = parsed.bot_id.clone();
        let mut as_of_dt: Option<DateTime<Utc>> = None;
        let mut cursor_pos: Option<(DateTime<Utc>, String)> = None;
        if let Some(cursor) = &parsed.cursor {
            let decoded = decode_artifact_cursor(cursor)?;
            let cursor_bot = decoded.bot_id.as_deref().map(sid);
            if cursor_bot != scope_bot || decoded.made_by_bots != made_by_bots {
                return Err(bad_request("Invalid artifact cursor"));
            }
            as_of_dt = Some(
                DateTime::parse_from_rfc3339(&decoded.as_of)
                    .map(|dt| dt.with_timezone(&Utc))
                    .map_err(|_| bad_request("Invalid artifact cursor"))?,
            );
            let cursor_created = DateTime::parse_from_rfc3339(&decoded.created_at)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| bad_request("Invalid artifact cursor"))?;
            cursor_pos = Some((cursor_created, decoded.id));
        }

        // L1-L3: one statement over the visible set as of the bound;
        // the first page binds at the database clock (or the newest
        // row, for rows stamped ahead of it), later pages keep the
        // bound the cursor froze. L2: madeByBots reads the latest
        // row's run or meeting session.
        let as_of_ts: DateTime<Utc> = match as_of_dt {
            Some(ts) => ts,
            None => {
                let row = sqlx::query(
                    r#"SELECT GREATEST(clock_timestamp(), COALESCE(
                         (SELECT MAX("createdAt") FROM "artifacts" WHERE "spaceId" = $1),
                         clock_timestamp())) AS "bound""#,
                )
                .bind(actor.actor.space_id.as_str())
                .fetch_one(&self.pool)
                .await
                .map_err(|err| db_err("artifacts.listSpace bound", err))?;
                utc_timestamp(&row, "bound").map_err(|err| db_err("decode artifact bound", err))?
            }
        };
        let as_of = iso_of(as_of_ts);
        let sql = format!(
            r#"WITH scoped AS (
                 SELECT * FROM "artifacts"
                 WHERE "spaceId" = $1
                   AND ($4::text IS NULL OR "botId" = $4)
                   AND ("memberUserId" IS NULL OR "memberUserId" = $2)
                   AND "createdAt" <= $3
                   AND "mimeType" <> 'text/html;profile=mcp-app'
                   AND "mimeType" NOT LIKE '%;profile=step-screenshot'
                   AND {membership}
               ),
               latest AS (
                 SELECT DISTINCT ON (COALESCE("rootArtifactId", id))
                   id, "botId", "groupId", "runId", "meetingSessionId", name,
                   description, "mimeType", size, version, "createdAt", "rootArtifactId"
                 FROM scoped
                 ORDER BY COALESCE("rootArtifactId", id), version DESC
               ),
               counts AS (
                 SELECT COALESCE("rootArtifactId", id) AS "familyId",
                        COUNT(*)::int AS "versionCount"
                 FROM scoped
                 GROUP BY COALESCE("rootArtifactId", id)
               )
               SELECT latest.id, COALESCE(latest."rootArtifactId", latest.id) AS "familyId",
                      latest."botId", latest."groupId", latest."runId", latest.name,
                      latest.description, latest."mimeType", latest.size, latest.version,
                      latest."createdAt", counts."versionCount"
               FROM latest
               JOIN counts ON counts."familyId" = COALESCE(latest."rootArtifactId", latest.id)
               WHERE true {made_by_bots_filter} {cursor_filter}
               ORDER BY latest."createdAt" DESC, latest.id DESC
               LIMIT $7"#,
            membership = space_member_sql!("$1", "$2"),
            made_by_bots_filter = if made_by_bots {
                r#"AND (latest."runId" IS NOT NULL OR latest."meetingSessionId" IS NOT NULL)"#
            } else {
                ""
            },
            cursor_filter = if cursor_pos.is_some() {
                r#"AND (latest."createdAt", latest.id) < ($5, $6)"#
            } else {
                ""
            },
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .bind(as_of_ts)
            .bind(scope_bot.as_ref().map(Id::as_str))
            .bind(cursor_pos.as_ref().map(|(created, _)| *created))
            .bind(cursor_pos.as_ref().map(|(_, id)| id.clone()))
            .bind(take as i64 + 1)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.listSpace", err))?;

        let mut items: Vec<ArtifactWithVersionCount> = Vec::new();
        let mut page_last: Option<(DateTime<Utc>, String)> = None;
        for (index, row) in rows.iter().enumerate() {
            let created_at =
                utc_timestamp(row, "createdAt").map_err(|err| db_err("decode artifact", err))?;
            if index + 1 == take {
                page_last = Some((
                    created_at,
                    row.try_get::<String, _>("id")
                        .map_err(|err| db_err("decode artifact", err))?,
                ));
            }
            items.push(ArtifactWithVersionCount {
                artifact: Artifact {
                    id: sid(&row
                        .try_get::<String, _>("familyId")
                        .map_err(|err| db_err("decode artifact", err))?),
                    bot_id: row
                        .try_get::<Option<String>, _>("botId")
                        .map_err(|err| db_err("decode artifact", err))?
                        .as_deref()
                        .map(sid),
                    group_id: row
                        .try_get::<Option<String>, _>("groupId")
                        .map_err(|err| db_err("decode artifact", err))?
                        .as_deref()
                        .map(sid),
                    run_id: row
                        .try_get::<Option<String>, _>("runId")
                        .map_err(|err| db_err("decode artifact", err))?
                        .as_deref()
                        .map(sid),
                    name: row
                        .try_get("name")
                        .map_err(|err| db_err("decode artifact", err))?,
                    description: row
                        .try_get("description")
                        .map_err(|err| db_err("decode artifact", err))?,
                    mime_type: row
                        .try_get("mimeType")
                        .map_err(|err| db_err("decode artifact", err))?,
                    size: i64::from(
                        row.try_get::<i32, _>("size")
                            .map_err(|err| db_err("decode artifact", err))?,
                    ),
                    version: i64::from(
                        row.try_get::<i32, _>("version")
                            .map_err(|err| db_err("decode artifact", err))?,
                    ),
                    created_at: iso_of(created_at),
                },
                version_count: i64::from(
                    row.try_get::<i32, _>("versionCount")
                        .map_err(|err| db_err("decode artifact", err))?,
                ),
            });
        }
        let has_more = items.len() > take;
        items.truncate(take);
        let next_cursor = if has_more {
            page_last.map(|(created_at, id)| {
                encode_artifact_cursor(&ArtifactListCursor {
                    created_at: iso_of(created_at),
                    id,
                    bot_id: scope_bot.as_ref().map(|b| b.as_str().to_owned()),
                    made_by_bots,
                    as_of: as_of.clone(),
                })
            })
        } else {
            None
        };
        Ok(to_value(ListSpaceArtifactsOutput { items, next_cursor }))
    }
}
