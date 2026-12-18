//! H2 remainder: Postgres-backed `artifacts.*` repository using
//! `LocalArtifactStorage` (`DATA_DIR/artifacts/<spaceId>/<storageKey>`).
//!
//! `collections.*` and `pins.*` delegate to `Artifacts2Store` until
//! their dedicated Postgres repositories land.

use std::sync::Arc;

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
        Artifact, ArtifactIdInput, ArtifactVersion, ArtifactWithContent, CreateArtifactInput,
        GetArtifactInput, ListVersionsInput, MarkUpArtifactInput, OkOutput,
    },
    ids::Id,
    threads_attachments::is_attachment_image_mime_type,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgExecutor, PgPool, Row};

use crate::{
    artifact_storage::LocalArtifactStorage,
    auth_guard::{ActorContext, SignedInGuard, TrustedOrigins, signed_in_guard},
    conversation_scope::{Chat, conversation_visible_sql, resolve_chat, space_member_sql},
    pg_timestamp::utc_timestamp,
    rpc::RpcError,
    rpc_artifacts2::{
        ARTIFACT_DESCRIPTION_MAX_LENGTH, ARTIFACT_NAME_MAX_LENGTH, ArtifactBotListInput,
        Artifacts2Store, bad_request, chat_moved, encode_base64, error_response,
        image_extension_for_mime, is_hidden_mime, is_step_screenshot, isolation_not_found, parse,
        sid, target_of, to_value, validate_marks, validate_nonce,
    },
};

mod ops;

const ARTIFACT_COLS: &str = r#""id", "botId", "groupId", "runId", "name", "description", "mimeType", "size", "version", "createdAt", "rootArtifactId", "storageKey", "memberUserId", "hash""#;

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: message.to_owned(),
        status: 500,
    }
}

fn db_err(context: &str, _err: impl std::fmt::Display) -> RpcError {
    tracing::warn!(context, "postgres artifact error");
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
    hash: Option<String>,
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
            hash: row.try_get("hash")?,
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
    upload_limit: usize,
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
        // TS reads the upload limit from the deployment env at
        // router mount and refuses to start on an invalid value.
        let upload_limit = match rakazo_core::attachments::upload_limit_from_env(
            std::env::var("MAX_UPLOAD_SIZE_MB").ok().as_deref(),
        ) {
            Ok(limit) => limit,
            Err(message) => panic!("{message}"),
        };
        let store = Self {
            pool,
            storage,
            keyring,
            fallback: Arc::new(Artifacts2Store::new_seeded()),
            upload_limit,
        };
        // T47-9: object storage without content keys is mixed
        // plaintext and ciphertext and is refused at start.
        if store.storage.has_object() && store.keyring.is_none() {
            panic!("Storing artifacts in object storage needs content encryption keys");
        }
        store
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The per-file upload limit in bytes (env-derived, M6).
    pub fn upload_limit(&self) -> usize {
        self.upload_limit
    }

    /// Override the env-derived upload limit (tests).
    pub fn with_upload_limit(mut self, upload_limit: usize) -> Self {
        self.upload_limit = upload_limit;
        self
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

    async fn artifact_chat(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        expected_thread_id: Option<&Id>,
    ) -> Result<Chat, RpcError> {
        let chat = resolve_chat(
            &self.pool,
            &actor.actor,
            bot_id.map(Id::as_str),
            group_id.map(Id::as_str),
            None,
            false,
        )
        .await
        .map_err(|err| db_err("resolve artifact chat", err))?
        .ok_or_else(isolation_not_found)?;
        if expected_thread_id.is_some_and(|expected| expected.as_str() != chat.thread_id) {
            return Err(chat_moved());
        }
        Ok(chat)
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
        chat: &Chat,
        nonce: &str,
    ) -> Result<Option<PgArtifactRow>, RpcError> {
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1 AND "userId" = $2 AND "clientNonce" = $3
                 AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $4 AND {visibility})"#,
            visibility = conversation_visible_sql!("$1", "$2", "FALSE"),
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .bind(nonce)
            .bind(&chat.thread_id)
            .fetch_optional(exec)
            .await
            .map_err(|err| db_err("find_replayed", err))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let found =
            PgArtifactRow::from_row(&row).map_err(|err| db_err("decode replay row", err))?;
        Self::verify_replay(found, bot_id, group_id, chat.member_user_id.as_deref()).map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stage_and_insert(
        &self,
        actor: &ActorContext,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
        chat: &Chat,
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
        let space_id = actor.actor.space_id.as_str();
        let storage_key = self
            .storage
            .write_bytes_auto(&self.pool, self.keyring.as_deref(), space_id, bytes)
            .await?;

        self.insert_stored(
            actor,
            bot_id,
            group_id,
            chat,
            &name,
            description.as_deref(),
            &mime_type,
            &storage_key,
            size,
            &hash,
            client_nonce,
            standalone,
        )
        .await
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
        let chat = self
            .artifact_chat(
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                parsed.expected_thread_id.as_ref(),
            )
            .await?;
        if let Some(nonce) = &parsed.client_nonce
            && let Some(existing) = Self::find_replayed_with(
                &self.pool,
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                &chat,
                nonce,
            )
            .await?
        {
            return Ok(to_value(existing.to_artifact()));
        }
        // M1-M4: the stored type is the upload-resolved one; M6/M7:
        // decoding enforces the env-derived limit with the TS texts.
        let mime_type = rakazo_core::attachments::upload_mime(&parsed.name, &parsed.mime_type)
            .map_err(|message| bad_request(&message))?;
        let bytes =
            rakazo_core::attachments::decode_base64(&parsed.content_base64, self.upload_limit)
                .map_err(|message| bad_request(&message))?;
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
                &chat,
                parsed.name,
                description,
                mime_type,
                &bytes,
                parsed.client_nonce.as_deref(),
                false,
            )
            .await?;
        Ok(to_value(artifact))
    }

    async fn find_visible<'e>(
        exec: impl PgExecutor<'e>,
        actor: &ActorContext,
        artifact_id: &Id,
        bot_id: Option<&Id>,
        group_id: Option<&Id>,
    ) -> Result<PgArtifactRow, RpcError> {
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "id" = $1
                 AND "spaceId" = $2
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3)
                 AND {membership}
                 AND ($4::text IS NULL OR ("botId" = $4 AND "groupId" IS NULL))
                 AND ($5::text IS NULL OR "groupId" = $5)"#,
            membership = space_member_sql!("$2", "$3"),
        );
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(artifact_id.as_str())
            .bind(actor.actor.space_id.as_str())
            .bind(actor.actor.user_id.as_str())
            .bind(bot_id.map(Id::as_str))
            .bind(group_id.map(Id::as_str))
            .fetch_optional(exec)
            .await
            .map_err(|err| db_err("find_visible artifact", err))?
            .ok_or_else(isolation_not_found)?;
        let parsed = PgArtifactRow::from_row(&row).map_err(|err| db_err("decode artifact", err))?;
        if is_step_screenshot(&parsed.mime_type) {
            return Err(isolation_not_found());
        }
        Ok(parsed)
    }

    async fn read_with_content(
        &self,
        actor: &ActorContext,
        row: PgArtifactRow,
    ) -> Result<Value, RpcError> {
        // L7: a row whose file is gone reads as not found, never a
        // storage failure (object: keys land here too).
        if !self
            .storage
            .object_exists(actor.actor.space_id.as_str(), &row.storage_key)
            .await
        {
            return Err(isolation_not_found());
        }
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
        self.artifact_chat(actor, bot_id.as_ref(), group_id.as_ref(), None)
            .await?;
        let row = Self::find_visible(
            &self.pool,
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
        let row = Self::find_visible(&self.pool, actor, &parsed.artifact_id, None, None).await?;
        self.read_with_content(actor, row).await
    }

    async fn list(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ArtifactBotListInput = parse(input, "artifacts.list")?;
        self.artifact_chat(actor, Some(&parsed.bot_id), None, None)
            .await?;
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1
                 AND "botId" = $2
                 AND "groupId" IS NULL
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3) AND {membership}
               ORDER BY "createdAt" DESC, "id" DESC"#,
            membership = space_member_sql!("$1", "$3"),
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

    async fn list_versions(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ListVersionsInput = parse(input, "artifacts.listVersions")?;
        let anchor = Self::find_visible(&self.pool, actor, &parsed.family_id, None, None).await?;
        let root = anchor.family_id().to_owned();
        let sql = format!(
            r#"SELECT {ARTIFACT_COLS} FROM "artifacts"
               WHERE "spaceId" = $1
                 AND ("id" = $2 OR "rootArtifactId" = $2)
                 AND ("memberUserId" IS NULL OR "memberUserId" = $3) AND {membership}
               ORDER BY "version" DESC"#,
            membership = space_member_sql!("$1", "$3"),
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(actor.actor.space_id.as_str())
            .bind(&root)
            .bind(actor.actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.listVersions", err))?;
        if rows.is_empty() {
            return Err(isolation_not_found());
        }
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
        let chat = self
            .artifact_chat(
                actor,
                bot_id.as_ref(),
                group_id.as_ref(),
                parsed.expected_thread_id.as_ref(),
            )
            .await?;
        if let Some(existing) = Self::find_replayed_with(
            &self.pool,
            actor,
            bot_id.as_ref(),
            group_id.as_ref(),
            &chat,
            &parsed.client_nonce,
        )
        .await?
        {
            return Ok(to_value(existing.to_artifact()));
        }
        let original = Self::find_visible(
            &self.pool,
            actor,
            &parsed.artifact_id,
            bot_id.as_ref(),
            group_id.as_ref(),
        )
        .await?;
        if original.member_user_id.is_some() && original.member_user_id != chat.member_user_id {
            return Err(chat_moved());
        }
        if !is_attachment_image_mime_type(&original.mime_type) || original.mime_type == "image/gif"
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
                &chat,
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

    /// L5/L6: each blob goes before its row and children before
    /// the root, which is deleted only under its own lock while
    /// childless. A storage failure leaves every row in place, so
    /// a repeat finishes the job; an upload racing the removal
    /// waits on the family lock and lands as version 1 of a new
    /// family once the root is gone. Never a bulk delete: the
    /// root's cascade would orphan its versions' files.
    async fn remove(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let parsed: ArtifactIdInput = parse(input, "artifacts.remove")?;
        let anchor = Self::find_visible(&self.pool, actor, &parsed.artifact_id, None, None).await?;
        let root_id = anchor.family_id().to_owned();
        let space_id = actor.actor.space_id.as_str();
        let user_id = actor.actor.user_id.as_str();
        loop {
            let members: Vec<(String, String)> = sqlx::query_as(
                r#"SELECT "id", "storageKey" FROM "artifacts"
                   WHERE "spaceId" = $1
                     AND ("id" = $2 OR "rootArtifactId" = $2)
                     AND ("memberUserId" IS NULL OR "memberUserId" = $3)"#,
            )
            .bind(space_id)
            .bind(&root_id)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_err("artifacts.remove members", err))?;
            if members.is_empty() {
                return Ok(to_value(OkOutput { ok: true }));
            }
            if let Some((child_id, child_key)) = members.iter().find(|(id, _)| id != &root_id) {
                self.storage
                    .try_remove_bytes(space_id, child_key)
                    .await
                    .map_err(|_| db_err("artifacts.remove blob", "storage removal failed"))?;
                sqlx::query(r#"DELETE FROM "artifacts" WHERE "id" = $1 AND "spaceId" = $2"#)
                    .bind(child_id)
                    .bind(space_id)
                    .execute(&self.pool)
                    .await
                    .map_err(|err| db_err("artifacts.remove child", err))?;
                continue;
            }
            let Some((_, root_key)) = members.iter().find(|(id, _)| id == &root_id) else {
                return Err(isolation_not_found());
            };
            let root_key = root_key.clone();
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|err| db_err("begin artifact root removal", err))?;
            let locked: Option<String> =
                sqlx::query_scalar(r#"SELECT id FROM "artifacts" WHERE id = $1 FOR UPDATE"#)
                    .bind(&root_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|err| db_err("artifacts.remove lock root", err))?;
            if locked.is_none() {
                tx.rollback()
                    .await
                    .map_err(|err| db_err("rollback artifact root removal", err))?;
                return Ok(to_value(OkOutput { ok: true }));
            }
            let has_child: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM "artifacts" WHERE "rootArtifactId" = $1)"#,
            )
            .bind(&root_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| db_err("artifacts.remove check child", err))?;
            if has_child {
                tx.rollback()
                    .await
                    .map_err(|err| db_err("rollback artifact root removal", err))?;
                continue;
            }
            self.storage
                .try_remove_bytes(space_id, &root_key)
                .await
                .map_err(|_| db_err("artifacts.remove blob", "storage removal failed"))?;
            sqlx::query(r#"DELETE FROM "artifacts" WHERE "id" = $1"#)
                .bind(&root_id)
                .execute(&mut *tx)
                .await
                .map_err(|err| db_err("artifacts.remove root", err))?;
            tx.commit()
                .await
                .map_err(|err| db_err("commit artifact root removal", err))?;
            return Ok(to_value(OkOutput { ok: true }));
        }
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
        (
            "/rpc/collections/records/list",
            "collections",
            "records/list",
        ),
        (
            "/rpc/collections/records/save",
            "collections",
            "records/save",
        ),
        (
            "/rpc/collections/records/archive",
            "collections",
            "records/archive",
        ),
        (
            "/rpc/collections/records/relations",
            "collections",
            "records/relations",
        ),
        (
            "/rpc/collections/records/activities",
            "collections",
            "records/activities",
        ),
        ("/rpc/pins/list", "pins", "list"),
        ("/rpc/pins/pin", "pins", "pin"),
        ("/rpc/pins/unpin", "pins", "unpin"),
        ("/rpc/pins/reorder", "pins", "reorder"),
    ];
    let mut router = Router::new();
    for (path, domain, proc_name) in routes {
        router = router.route(path, pg_procedure_route(domain, proc_name));
    }
    // The byte routes ride the same store; they authenticate and
    // guard cross-site cookie requests themselves (PAG-4), so the
    // signed-in layer stays on the RPC routes only.
    // The signed-in guard carries no origins of its own; the
    // product guard loads the same set from the process env.
    let origins = TrustedOrigins::from_process()
        .unwrap_or_else(|_| TrustedOrigins::from_vars(|_| Ok(None)).expect("unconfigured origins"));
    let http_router = crate::artifact_routes_pg::router_with_store(store.clone(), origins);
    let rpc_router = router.with_state(store);
    let rpc_router = match guard {
        Some(guard) => rpc_router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => rpc_router,
    };
    rpc_router.merge(http_router)
}
