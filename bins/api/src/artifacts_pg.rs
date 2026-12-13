//! H2 remainder: Postgres-backed `artifacts.*` repository using
//! `LocalArtifactStorage` (`DATA_DIR/artifacts/<spaceId>/<storageKey>`).
//!
//! `collections.*` and `pins.*` delegate to `Artifacts2Store` until
//! their dedicated Postgres repositories land.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    middleware,
    response::IntoResponse,
    routing::{MethodRouter, post},
};
use chrono::{DateTime, Utc};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::{
    artifacts::{
        Artifact, ArtifactIdInput, ArtifactVersion, ArtifactWithContent, ArtifactWithVersionCount,
        CreateArtifactInput, GetArtifactInput, ListSpaceArtifactsInput, ListSpaceArtifactsOutput,
        ListVersionsInput, MarkUpArtifactInput, OkOutput,
    },
    ids::Id,
    threads_attachments::is_attachment_image_mime_type,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgExecutor, PgPool, Row};

use crate::{
    artifact_storage::LocalArtifactStorage,
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    pg_timestamp::utc_timestamp,
    rpc::RpcError,
    rpc_artifacts2::{
        ARTIFACT_DESCRIPTION_MAX_LENGTH, ARTIFACT_NAME_MAX_LENGTH, ATTACHMENT_MAX_BYTES,
        ArtifactBotListInput, ArtifactListCursor, Artifacts2Store, bad_request, chat_moved,
        decode_artifact_cursor, decode_base64, encode_artifact_cursor, encode_base64,
        error_response, image_extension_for_mime, is_hidden_mime, is_step_screenshot,
        isolation_not_found, parse, sid, target_of, to_value, validate_marks, validate_nonce,
    },
};

const ARTIFACT_COLS: &str = r#""id", "botId", "groupId", "runId", "name", "description", "mimeType", "size", "version", "createdAt", "rootArtifactId", "storageKey", "memberUserId""#;

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: message.to_owned(),
        status: 500,
    }
}

fn db_err(context: &str, err: impl std::fmt::Display) -> RpcError {
    tracing::warn!(context, error = %err, "postgres artifact error");
    internal_error("Internal server error")
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

fn unique_hex(bytes_len: usize) -> Result<String, RpcError> {
    let mut buf = vec![0u8; bytes_len];
    getrandom::fill(&mut buf).map_err(|err| {
        tracing::error!(error = %err, "getrandom failed");
        internal_error("Internal server error")
    })?;
    let mut hex = String::with_capacity(bytes_len * 2);
    for byte in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn iso_of(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[derive(Clone)]
struct PgArtifactRow {
    id: String,
    bot_id: Option<String>,
    group_id: Option<String>,
    run_id: Option<String>,
    name: String,
    description: Option<String>,
    mime_type: String,
    size: i32,
    version: i32,
    created_at: DateTime<Utc>,
    root_artifact_id: Option<String>,
    storage_key: String,
    member_user_id: Option<String>,
}

impl PgArtifactRow {
    fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            group_id: row.try_get("groupId")?,
            run_id: row.try_get("runId")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            mime_type: row.try_get("mimeType")?,
            size: row.try_get("size")?,
            version: row.try_get("version")?,
            created_at: utc_timestamp(row, "createdAt")?,
            root_artifact_id: row.try_get("rootArtifactId")?,
            storage_key: row.try_get("storageKey")?,
            member_user_id: row.try_get("memberUserId")?,
        })
    }

    fn family_id(&self) -> &str {
        self.root_artifact_id.as_deref().unwrap_or(&self.id)
    }

    fn to_artifact(&self) -> Artifact {
        Artifact {
            id: sid(&self.id),
            bot_id: self.bot_id.as_deref().map(sid),
            group_id: self.group_id.as_deref().map(sid),
            run_id: self.run_id.as_deref().map(sid),
            name: self.name.clone(),
            description: self.description.clone(),
            mime_type: self.mime_type.clone(),
            size: i64::from(self.size),
            version: i64::from(self.version),
            created_at: iso_of(self.created_at),
        }
    }
}

/// Postgres-backed `artifacts.*` store, delegating `collections.*` and
/// `pins.*` to [`Artifacts2Store`].
#[derive(Clone)]
pub struct PgArtifactsStore {
    pool: PgPool,
    storage: LocalArtifactStorage,
    keyring: Option<Arc<ContentKeyRing>>,
    fallback: Arc<Artifacts2Store>,
}

impl PgArtifactsStore {
    pub fn new(pool: PgPool) -> Self {
        Self::with_storage_and_keyring(
            pool,
            LocalArtifactStorage::from_env(),
            ContentKeyRing::from_process_env().map(Arc::new),
        )
    }

    pub fn with_storage_and_keyring(
        pool: PgPool,
        storage: LocalArtifactStorage,
        keyring: Option<Arc<ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            storage,
            keyring,
            fallback: Arc::new(Artifacts2Store::new_seeded()),
        }
    }

    pub async fn dispatch_as(
        &self,
        actor: &ActorContext,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        if domain != "artifacts" {
            return self.fallback.dispatch(domain, procedure, input);
        }
        match procedure {
            "create" => self.create(actor, input).await,
            "get" => self.get(actor, input).await,
            "getById" => self.get_by_id(actor, input).await,
            "list" => self.list(actor, input).await,
            "listSpace" => self.list_space(actor, input).await,
            "listVersions" => self.list_versions(actor, input).await,
            "markUp" => self.mark_up(actor, input).await,
            "remove" => self.remove(actor, input).await,
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    async fn resolve_target_audience(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
    ) -> Result<Option<String>, RpcError> {
        let space_id = actor.actor.space_id.as_str();
        if let Some(group) = group_id {
            let exists: Option<String> = sqlx::query_scalar(
                r#"SELECT "id" FROM "chat_groups" WHERE "id" = $1 AND "spaceId" = $2"#,
            )
            .bind(group.as_str())
            .bind(space_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_err("resolve group target", err))?;
            if exists.is_none() {
                return Err(isolation_not_found());
            }
            return Ok(None);
        }
        let bot = bot_id.ok_or_else(isolation_not_found)?;
        let mode: Option<String> = sqlx::query_scalar(
            r#"SELECT "conversationMode" FROM "bots" WHERE "id" = $1 AND "spaceId" = $2"#,
        )
        .bind(bot.as_str())
        .bind(space_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| db_err("resolve bot target", err))?;
        let Some(mode) = mode else {
            return Err(isolation_not_found());
        };
        Ok(if mode == "private" {
            Some(actor.actor.user_id.as_str().to_owned())
        } else {
            None
        })
    }

    fn verify_replay(
        found: PgArtifactRow,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        expected_member: Option<&str>,
    ) -> Result<PgArtifactRow, RpcError> {
        let same_target = match group_id {
            Some(g) => found.group_id.as_deref() == Some(g.as_str()),
            None => found.bot_id.as_deref() == bot_id.map(Id::as_str) && found.group_id.is_none(),
        };
        if !same_target {
            return Err(isolation_not_found());
        }
        if group_id.is_none() && found.member_user_id.as_deref() != expected_member {
            return Err(chat_moved());
        }
        Ok(found)
    }

    async fn find_replayed_with<'e, E: PgExecutor<'e>>(
        exec: E,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        expected_member: Option<&str>,
        nonce: &str,
    ) -> Result<Option<PgArtifactRow>, RpcError> {
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1 AND "userId" = $2 AND "clientNonce" = $3"#
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .bind(nonce)
            .fetch_optional(exec)
            .await
            .map_err(|err| db_err("find_replayed", err))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let found = PgArtifactRow::from_row(&row).map_err(|err| db_err("decode replay row", err))?;
        Self::verify_replay(found, bot_id, group_id, expected_member).map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stage_and_insert(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        member_user_id: Option<&str>,
        expected_thread_id: Option<&Id>,
        name: String,
        description: Option<String>,
        mime_type: String,
        bytes: &[u8],
        client_nonce: Option<&str>,
        standalone: bool,
    ) -> Result<Artifact, RpcError> {
        let size = i32::try_from(bytes.len())
            .map_err(|_| bad_request("Attachment exceeds the size limit"))?;
        let hash = sha256_hex(bytes);
        let artifact_id = format!("art_{}", unique_hex(12)?);
        let storage_key = unique_hex(16)?;
        let space_id = actor.actor.space_id.as_str();
        let user_id = actor.actor.user_id.as_str();

        self.storage
            .write_bytes(
                &self.pool,
                self.keyring.as_deref(),
                space_id,
                &storage_key,
                bytes,
            )
            .await?;

        let tx_res: Result<(Artifact, bool), RpcError> = async {
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|err| db_err("begin artifact tx", err))?;

            if group_id.is_none()
                && let Some(bot) = bot_id
            {
                let mode: Option<String> = sqlx::query_scalar(
                    r#"SELECT "conversationMode" FROM "bots"
                       WHERE "id" = $1 AND "spaceId" = $2 FOR SHARE"#,
                )
                .bind(bot.as_str())
                .bind(space_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|err| db_err("lock bot mode", err))?;
                let locked_member = match mode.as_deref() {
                    Some("private") => Some(user_id),
                    Some(_) => None,
                    None => return Err(isolation_not_found()),
                };
                if locked_member != member_user_id {
                    return Err(chat_moved());
                }
            }

            if let Some(thread_id) = expected_thread_id {
                let shown: Option<Option<String>> = sqlx::query_scalar(
                    r#"SELECT "memberUserId" FROM "threads" WHERE "id" = $1 AND "spaceId" = $2"#,
                )
                .bind(thread_id.as_str())
                .bind(space_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|err| db_err("check expected thread", err))?;
                if let Some(thread_member) = shown
                    && thread_member.as_deref() != member_user_id
                {
                    return Err(chat_moved());
                }
            }

            let target_key = group_id
                .map(Id::as_str)
                .or_else(|| bot_id.map(Id::as_str))
                .unwrap_or("");
            let lock_key = format!(
                "art:{space_id}:{target_key}:{}:{name}",
                member_user_id.unwrap_or("")
            );
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(&lock_key)
                .execute(&mut *tx)
                .await
                .map_err(|err| db_err("artifact version lock", err))?;

            if let Some(nonce) = client_nonce
                && let Some(existing) = Self::find_replayed_with(
                    &mut *tx,
                    actor,
                    bot_id,
                    group_id,
                    member_user_id,
                    nonce,
                )
                .await?
            {
                tx.commit()
                    .await
                    .map_err(|err| db_err("commit replay tx", err))?;
                return Ok((existing.to_artifact(), true));
            }

            let (root_artifact_id, version): (Option<String>, i32) = if standalone {
                (None, 1)
            } else {
                let prev = sqlx::query(
                    r#"SELECT "id", "rootArtifactId", "version" FROM "artifacts"
                       WHERE "spaceId" = $1
                         AND "botId" IS NOT DISTINCT FROM $2
                         AND "groupId" IS NOT DISTINCT FROM $3
                         AND "memberUserId" IS NOT DISTINCT FROM $4
                         AND "name" = $5
                         AND "standalone" = FALSE
                       ORDER BY "version" DESC
                       LIMIT 1"#,
                )
                .bind(space_id)
                .bind(bot_id.map(Id::as_str))
                .bind(group_id.map(Id::as_str))
                .bind(member_user_id)
                .bind(&name)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|err| db_err("resolve artifact version", err))?;
                match prev {
                    Some(row) => {
                        let prev_id: String = row
                            .try_get("id")
                            .map_err(|err| db_err("decode prev id", err))?;
                        let prev_root: Option<String> = row
                            .try_get("rootArtifactId")
                            .map_err(|err| db_err("decode prev root", err))?;
                        let prev_ver: i32 = row
                            .try_get("version")
                            .map_err(|err| db_err("decode prev ver", err))?;
                        (Some(prev_root.unwrap_or(prev_id)), prev_ver + 1)
                    }
                    None => (None, 1),
                }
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
                .bind(&artifact_id)
                .bind(space_id)
                .bind(bot_id.map(Id::as_str))
                .bind(group_id.map(Id::as_str))
                .bind(user_id)
                .bind(&name)
                .bind(description.as_deref())
                .bind(&mime_type)
                .bind(size)
                .bind(&hash)
                .bind(&storage_key)
                .bind(root_artifact_id.as_deref())
                .bind(version)
                .bind(standalone)
                .bind(client_nonce)
                .bind(member_user_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| db_err("insert artifact", err))?;

            let row =
                PgArtifactRow::from_row(&inserted).map_err(|err| db_err("decode artifact", err))?;
            tx.commit()
                .await
                .map_err(|err| db_err("commit artifact", err))?;
            Ok((row.to_artifact(), false))
        }
        .await;

        match tx_res {
            Ok((artifact, replayed)) => {
                if replayed {
                    self.storage.remove_bytes(space_id, &storage_key).await;
                }
                Ok(artifact)
            }
            Err(err) => {
                self.storage.remove_bytes(space_id, &storage_key).await;
                Err(err)
            }
        }
    }

    async fn create(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateArtifactInput = parse(input, "artifacts.create")?;
        let (bot_id, group_id) = target_of(&parsed.target)?;
        if parsed.name.is_empty()
            || parsed.name.chars().count() > ARTIFACT_NAME_MAX_LENGTH
            || parsed.name.trim().is_empty()
        {
            return Err(bad_request("artifacts.create input is invalid: name"));
        }
        if parsed
            .description
            .as_deref()
            .is_some_and(|d| d.chars().count() > ARTIFACT_DESCRIPTION_MAX_LENGTH)
        {
            return Err(bad_request(
                "artifacts.create input is invalid: description",
            ));
        }
        if parsed.mime_type.is_empty() || parsed.mime_type.contains('\0') {
            return Err(bad_request("artifacts.create input is invalid: mimeType"));
        }
        if parsed.content_base64.is_empty() {
            return Err(bad_request(
                "artifacts.create input is invalid: contentBase64",
            ));
        }
        if let Some(nonce) = &parsed.client_nonce {
            validate_nonce(nonce)?;
        }
        let member_user_id = self
            .resolve_target_audience(actor, bot_id.as_ref(), group_id.as_ref())
            .await?;
        if let Some(nonce) = &parsed.client_nonce
            && let Some(existing) = Self::find_replayed_with(
                &self.pool,
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                member_user_id.as_deref(),
                nonce,
            )
            .await?
        {
            return Ok(to_value(existing.to_artifact()));
        }
        let bytes = decode_base64(&parsed.content_base64)
            .ok_or_else(|| bad_request("Attachment content is not valid base64"))?;
        if bytes.is_empty() {
            return Err(bad_request("Attachment content is empty"));
        }
        if bytes.len() > ATTACHMENT_MAX_BYTES {
            return Err(bad_request("Attachment exceeds the size limit"));
        }
        let description = parsed
            .description
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        let artifact = self
            .stage_and_insert(
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                member_user_id.as_deref(),
                parsed.expected_thread_id.as_ref(),
                parsed.name,
                description,
                parsed.mime_type,
                &bytes,
                parsed.client_nonce.as_deref(),
                false,
            )
            .await?;
        Ok(to_value(artifact))
    }

    async fn find_visible(
        &self,
        actor: &ActorContext,
        artifact_id: &Id,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
    ) -> Result<PgArtifactRow, RpcError> {
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "id" = $1
                 AND "spaceId" = $2
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3)"#
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(artifact_id.as_str())
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_err("find_visible artifact", err))?
            .ok_or_else(isolation_not_found)?;
        let parsed = PgArtifactRow::from_row(&row).map_err(|err| db_err("decode artifact", err))?;
        if is_step_screenshot(&parsed.mime_type) {
            return Err(isolation_not_found());
        }
        let target_matches = match group_id {
            Some(g) => parsed.group_id.as_deref() == Some(g.as_str()),
            None => match bot_id {
                Some(b) => parsed.bot_id.as_deref() == Some(b.as_str()) && parsed.group_id.is_none(),
                None => true,
            },
        };
        if !target_matches {
            return Err(isolation_not_found());
        }
        Ok(parsed)
    }

    async fn read_with_content(
        &self,
        actor: &ActorContext,
        row: PgArtifactRow,
    ) -> Result<Value, RpcError> {
        let bytes = self
            .storage
            .read_bytes(
                &self.pool,
                self.keyring.as_deref(),
                actor.actor.space_id.as_str(),
                &row.storage_key,
            )
            .await?;
        Ok(to_value(ArtifactWithContent {
            artifact: row.to_artifact(),
            content_base64: encode_base64(&bytes),
        }))
    }

    async fn get(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: GetArtifactInput = parse(input, "artifacts.get")?;
        let (bot_id, group_id) = target_of(&parsed.target)?;
        let row = self
            .find_visible(
                actor,
                &parsed.artifact_id,
                bot_id.as_ref(),
                group_id.as_ref(),
            )
            .await?;
        self.read_with_content(actor, row).await
    }

    async fn get_by_id(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ArtifactIdInput = parse(input, "artifacts.getById")?;
        let row = self
            .find_visible(actor, &parsed.artifact_id, None, None)
            .await?;
        self.read_with_content(actor, row).await
    }

    async fn list(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ArtifactBotListInput = parse(input, "artifacts.list")?;
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1
                 AND "botId" = $2
                 AND "groupId" IS NULL
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3)
               ORDER BY "createdAt" DESC, "id" DESC"#
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(parsed.bot_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.list", err))?;
        let mut out = Vec::new();
        for row in rows {
            let parsed_row =
                PgArtifactRow::from_row(&row).map_err(|err| db_err("decode artifact", err))?;
            if !is_hidden_mime(&parsed_row.mime_type) {
                out.push(parsed_row.to_artifact());
            }
        }
        Ok(to_value(out))
    }

    async fn list_space(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ListSpaceArtifactsInput = parse(input, "artifacts.listSpace")?;
        if parsed.limit.is_some_and(|limit| !(1..=60).contains(&limit)) {
            return Err(bad_request(
                "artifacts.listSpace input is invalid: limit out of range",
            ));
        }
        let take = parsed.limit.unwrap_or(30).clamp(1, 60) as usize;
        let made_by_bots = parsed.made_by_bots.unwrap_or(false);
        let scope_bot = parsed.bot_id.clone();
        let mut as_of_dt = Utc::now();
        let mut as_of = iso_of(as_of_dt);
        let mut cursor_pos: Option<(String, String)> = None;
        if let Some(cursor) = &parsed.cursor {
            let decoded = decode_artifact_cursor(cursor)?;
            let cursor_bot = decoded.bot_id.as_deref().map(sid);
            if cursor_bot != scope_bot || decoded.made_by_bots != made_by_bots {
                return Err(bad_request("Invalid artifact cursor"));
            }
            as_of_dt = DateTime::parse_from_rfc3339(&decoded.as_of)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| bad_request("Invalid artifact cursor"))?;
            as_of = decoded.as_of;
            cursor_pos = Some((decoded.created_at, decoded.id));
        }

        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1
                 AND ("memberUserId" IS NULL OR "memberUserId" = $2)
                 AND "createdAt" <= $3
                 AND ($4::text IS NULL OR "botId" = $4)"#
        );
        let raw_rows = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .bind(as_of_dt)
            .bind(scope_bot.as_ref().map(Id::as_str))
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.listSpace", err))?;

        let mut scoped = Vec::new();
        for row in raw_rows {
            let r = PgArtifactRow::from_row(&row).map_err(|err| db_err("decode artifact", err))?;
            if !is_hidden_mime(&r.mime_type) {
                scoped.push(r);
            }
        }
        let mut families: BTreeMap<String, (usize, i64)> = BTreeMap::new();
        for (idx, row) in scoped.iter().enumerate() {
            let entry = families
                .entry(row.family_id().to_owned())
                .or_insert((idx, 0));
            entry.1 += 1;
            if row.version > scoped[entry.0].version {
                entry.0 = idx;
            }
        }
        let mut latest: Vec<(&PgArtifactRow, i64)> = families
            .into_values()
            .map(|(idx, count)| (&scoped[idx], count))
            .collect();
        if made_by_bots {
            latest.retain(|(row, _)| row.run_id.is_some());
        }
        if let Some((created_at, id)) = &cursor_pos {
            latest.retain(|(row, _)| {
                let row_created = iso_of(row.created_at);
                (row_created.as_str(), row.id.as_str()) < (created_at.as_str(), id.as_str())
            });
        }
        latest.sort_by(|a, b| {
            b.0.created_at
                .cmp(&a.0.created_at)
                .then_with(|| b.0.id.cmp(&a.0.id))
        });
        let has_more = latest.len() > take;
        let page: Vec<(&PgArtifactRow, i64)> = latest.into_iter().take(take).collect();
        let next_cursor = if has_more {
            page.last().map(|(row, _)| {
                encode_artifact_cursor(&ArtifactListCursor {
                    created_at: iso_of(row.created_at),
                    id: row.id.clone(),
                    bot_id: scope_bot.as_ref().map(|b| b.as_str().to_owned()),
                    made_by_bots,
                    as_of: as_of.clone(),
                })
            })
        } else {
            None
        };
        let items: Vec<ArtifactWithVersionCount> = page
            .into_iter()
            .map(|(row, version_count)| ArtifactWithVersionCount {
                artifact: Artifact {
                    id: sid(row.family_id()),
                    ..row.to_artifact()
                },
                version_count,
            })
            .collect();
        Ok(to_value(ListSpaceArtifactsOutput { items, next_cursor }))
    }

    async fn list_versions(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ListVersionsInput = parse(input, "artifacts.listVersions")?;
        let anchor = self
            .find_visible(actor, &parsed.family_id, None, None)
            .await?;
        let root = anchor.family_id().to_owned();
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1
                 AND ("id" = $2 OR "rootArtifactId" = $2)
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3)
               ORDER BY "version" DESC"#
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(&root)
            .bind(actor.actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.listVersions", err))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let r = PgArtifactRow::from_row(&row).map_err(|err| db_err("decode version", err))?;
            out.push(ArtifactVersion {
                id: sid(&r.id),
                version: i64::from(r.version),
                name: r.name,
                created_at: iso_of(r.created_at),
            });
        }
        Ok(to_value(out))
    }

    async fn mark_up(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: MarkUpArtifactInput = parse(input, "artifacts.markUp")?;
        let (bot_id, group_id) = target_of(&parsed.target)?;
        validate_nonce(&parsed.client_nonce)?;
        validate_marks(&parsed.marks)?;
        let member_user_id = self
            .resolve_target_audience(actor, bot_id.as_ref(), group_id.as_ref())
            .await?;
        if let Some(existing) = Self::find_replayed_with(
            &self.pool,
            actor,
            bot_id.as_ref(),
            group_id.as_ref(),
            member_user_id.as_deref(),
            &parsed.client_nonce,
        )
        .await?
        {
            return Ok(to_value(existing.to_artifact()));
        }
        let original = self
            .find_visible(
                actor,
                &parsed.artifact_id,
                bot_id.as_ref(),
                group_id.as_ref(),
            )
            .await?;
        if original.member_user_id.is_some() {
            return Err(chat_moved());
        }
        if !is_attachment_image_mime_type(&original.mime_type)
            || original.mime_type == "image/gif"
        {
            return Err(bad_request("Only a picture can be marked up."));
        }
        let bytes = self
            .storage
            .read_bytes(
                &self.pool,
                self.keyring.as_deref(),
                actor.actor.space_id.as_str(),
                &original.storage_key,
            )
            .await?;
        let stem = original
            .name
            .rsplit_once('.')
            .map_or(original.name.as_str(), |(s, _)| s);
        let stem = if stem.is_empty() { "picture" } else { stem };
        let suffix = format!("-marked{}", image_extension_for_mime(&original.mime_type));
        let keep = ARTIFACT_NAME_MAX_LENGTH.saturating_sub(suffix.chars().count());
        let name: String = stem.chars().take(keep).collect::<String>() + &suffix;
        let artifact = self
            .stage_and_insert(
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                member_user_id.as_deref(),
                parsed.expected_thread_id.as_ref(),
                name,
                None,
                original.mime_type,
                &bytes,
                Some(&parsed.client_nonce),
                true,
            )
            .await?;
        Ok(to_value(artifact))
    }

    async fn remove(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ArtifactIdInput = parse(input, "artifacts.remove")?;
        let anchor = self
            .find_visible(actor, &parsed.artifact_id, None, None)
            .await?;
        let root = anchor.family_id().to_owned();
        let keys: Vec<String> = sqlx::query_scalar(
            r#"DELETE FROM "artifacts"
               WHERE "spaceId" = $1
                 AND ("id" = $2 OR "rootArtifactId" = $2)
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3)
               RETURNING "storageKey""#,
        )
        .bind(actor.actor.space_id.as_str())
        .bind(&root)
        .bind(actor.actor.user_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|err| db_err("artifacts.remove", err))?;
        for key in keys {
            self.storage
                .remove_bytes(actor.actor.space_id.as_str(), &key)
                .await;
        }
        Ok(to_value(OkOutput { ok: true }))
    }
}

fn pg_procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<PgArtifactsStore>> {
    post(
        move |State(store): State<Arc<PgArtifactsStore>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let Some(Extension(actor)) = actor else {
                return error_response(unauthorized());
            };
            let input: Value = if body.is_empty() {
                Value::Null
            } else {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => value.get("json").cloned().unwrap_or(value),
                    Err(err) => {
                        return error_response(RpcError::bad_request(format!(
                            "Request body is not valid JSON: {err}"
                        )));
                    }
                }
            };
            match store.dispatch_as(&actor, domain, procedure, &input).await {
                Ok(output) => Json(json!({ "json": output })).into_response(),
                Err(err) => error_response(err),
            }
        },
    )
}

/// Builds the Postgres-backed `artifacts.*` router (with `collections.*`
/// and `pins.*` delegated to the fallback store) and optional
/// `SignedInGuard`.
pub fn router_with_guard(pool: PgPool, guard: Option<SignedInGuard>) -> Router {
    let store = Arc::new(PgArtifactsStore::new(pool));
    let routes = [
        ("/rpc/artifacts/list", "artifacts", "list"),
        ("/rpc/artifacts/listSpace", "artifacts", "listSpace"),
        ("/rpc/artifacts/listVersions", "artifacts", "listVersions"),
        ("/rpc/artifacts/create", "artifacts", "create"),
        ("/rpc/artifacts/get", "artifacts", "get"),
        ("/rpc/artifacts/getById", "artifacts", "getById"),
        ("/rpc/artifacts/markUp", "artifacts", "markUp"),
        ("/rpc/artifacts/remove", "artifacts", "remove"),
        ("/rpc/collections/list", "collections", "list"),
        ("/rpc/collections/get", "collections", "get"),
        ("/rpc/collections/create", "collections", "create"),
        ("/rpc/collections/update", "collections", "update"),
        ("/rpc/collections/archive", "collections", "archive"),
        ("/rpc/collections/records/list", "collections", "records/list"),
        ("/rpc/collections/records/save", "collections", "records/save"),
        ("/rpc/collections/records/archive", "collections", "records/archive"),
        ("/rpc/collections/records/relations", "collections", "records/relations"),
        ("/rpc/collections/records/activities", "collections", "records/activities"),
        ("/rpc/pins/list", "pins", "list"),
        ("/rpc/pins/pin", "pins", "pin"),
        ("/rpc/pins/unpin", "pins", "unpin"),
        ("/rpc/pins/reorder", "pins", "reorder"),
    ];
    let mut router = Router::new();
    for (path, domain, proc_name) in routes {
        router = router.route(path, pg_procedure_route(domain, proc_name));
    }
    let router = router.with_state(store);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}
