use rakazo_db::content_read::ContentSource;
use sqlx::{PgConnection, Postgres, Transaction, postgres::PgRow};

use super::*;
use crate::{
    conversation_scope::{
        ensure_archived_member_threads, ensure_member_threads, lock_chat, lock_membership,
        space_member_sql,
    },
    store::{BotNameSource, DuplicateModelPin, SPACE_OWNER_REQUIRED},
    store_pg::{assert_can_change_bot, bot_manager_sql, bot_select, space_owner_role_sql},
};

mod credentials;
mod imports;
mod templates;

pub use templates::SHARE_SELECT;
#[cfg(test)]
pub(super) use templates::share_status_text;

pub(super) fn bot2_not_found<T>() -> Result<T, Bots2Err> {
    Err(StoreError::NotFound.into())
}

macro_rules! bot2_select {
    ($($history:literal)?) => {
        bot_select!(r#"
    b."webhookSecretId" IS NOT NULL AS webhook_configured,
    (SELECT c."scope" FROM "computers" c WHERE c.id = b."computerId"
       AND c."spaceId" = b."spaceId") AS computer_scope,
"# $(, $history)?)
    };
}

pub(super) const BOT2_SELECT: &str = bot2_select!();

pub(super) fn bot2_get_sql() -> String {
    format!(
        "{BOT2_SELECT} WHERE b.\"spaceId\" = $1 AND b.\"id\" = $4
         AND ($3 OR b.\"archivedAt\" IS NULL) AND {}",
        space_member_sql!("$1", "$2"),
    )
}

pub(super) fn bot2_list_archived_sql() -> String {
    format!(
        "{} WHERE b.\"spaceId\" = $1 AND b.\"archivedAt\" IS NOT NULL
         AND b.id = ANY($3) AND {}
         ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC",
        bot2_select!("NULL::text"),
        space_member_sql!("$1", "$2"),
    )
}

pub(super) const BOT2_DUPLICATE_FIELDS_SQL: &str = r#"UPDATE "bots" SET
  "disabledBuiltinTools" = $3, "replyMode" = $4, "avatarSet" = $5,
  "avatarSetPinned" = $6, "modelProvider" = $7, "modelId" = $8,
  "modelCredentialId" = $9, "thinkingLevel" = $10, "updatedAt" = $11
  WHERE "id" = $1 AND "spaceId" = $2"#;

const BOT_TARGET_SQL: &str = concat!(
    r#"SELECT b."userId" = $3 AS is_creator, b."conversationMode" AS mode,
       b."webhookSecretId" AS secret_id, b."browserEgress" AS egress, "#,
    bot_manager_sql!("$3"),
    r#" FROM bots b JOIN space_members sm ON sm."spaceId" = b."spaceId"
       JOIN spaces s ON s.id = sm."spaceId"
       WHERE b.id = $1 AND b."spaceId" = $2 AND sm."userId" = $3
         AND s."deletingAt" IS NULL AND ($4 OR b."archivedAt" IS NULL)"#,
);

pub(super) fn require_creator(row: &PgRow, message: &'static str) -> Result<(), Bots2Err> {
    if !row.try_get::<bool, _>("is_creator")? {
        return Err(StoreError::Forbidden(message).into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum TargetLock {
    None,
    Share,
    Update,
}

impl PgBots2Store {
    pub(super) async fn workspace_transaction(
        &self,
        actor: &Actor,
    ) -> Result<Transaction<'_, Postgres>, Bots2Err> {
        let mut tx = self.pool.begin().await?;
        crate::auth_home_pg::set_workspace_tenant(
            &mut tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?;
        Ok(tx)
    }

    pub(super) async fn member_transaction(
        &self,
        actor: &Actor,
    ) -> Result<Transaction<'_, Postgres>, Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        lock_membership(&mut tx, actor)
            .await?
            .ok_or(StoreError::NotFound)?;
        Ok(tx)
    }

    async fn set_system_context(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        reason: &str,
        protected_tables: &[&str],
    ) -> Result<(), Bots2Err> {
        crate::auth_home_pg::set_workspace_system(tx, &self.system_key, reason, protected_tables)
            .await?;
        Ok(())
    }

    pub(super) async fn require_membership(&self, actor: &Actor) -> Result<(), Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        let member: bool = sqlx::query_scalar(concat!("SELECT ", space_member_sql!("$1", "$2")))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_one(&mut *tx)
            .await?;
        if !member {
            return bot2_not_found();
        }
        tx.commit().await?;
        Ok(())
    }

    async fn bot_target(
        conn: &mut PgConnection,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
        lock: TargetLock,
    ) -> Result<PgRow, Bots2Err> {
        let locking = match lock {
            TargetLock::None => "",
            TargetLock::Share => " FOR SHARE OF b",
            TargetLock::Update => " FOR UPDATE OF b",
        };
        let sql = format!("{BOT_TARGET_SQL}{locking}");
        Ok(sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(include_archived)
            .fetch_optional(conn)
            .await?
            .ok_or(StoreError::NotFound)?)
    }

    pub(super) async fn lock_creator_bot(
        conn: &mut PgConnection,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<(), Bots2Err> {
        let row =
            Self::bot_target(conn, actor, bot_id, include_archived, TargetLock::Update).await?;
        require_creator(&row, SHARE_ONLY_CREATOR)
    }

    async fn row_to_bot2(&self, conn: &mut PgConnection, row: &PgRow) -> Result<Bot, Bots2Err> {
        let mut bot = self
            .inner
            .row_to_bot_with_source(row, ContentSource::Transaction(conn))
            .await?;
        bot.computer_mode = match row.try_get::<Option<&str>, _>("computer_scope")? {
            Some("dedicated") => ComputerMode::Dedicated,
            _ => ComputerMode::Team,
        };
        bot.webhook_configured = row.try_get("webhook_configured")?;
        if bot.thread_id.is_empty() {
            return Err(Bots2Err::Db("bot chat is missing".into()));
        }
        Ok(bot)
    }

    async fn get_bot_on(
        &self,
        conn: &mut PgConnection,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<Bot, Bots2Err> {
        // Hold the mode while selecting or creating this member's chat.
        Self::bot_target(conn, actor, bot_id, include_archived, TargetLock::Share).await?;
        ensure_member_threads(
            &mut *conn,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            Some(bot_id),
            include_archived,
        )
        .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(bot2_get_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(include_archived)
            .bind(bot_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(StoreError::NotFound)?;
        self.row_to_bot2(conn, &row).await
    }

    pub async fn get_bot2(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<Bot, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = self
            .get_bot_on(&mut tx, actor, bot_id, include_archived)
            .await?;
        tx.commit().await?;
        Ok(bot)
    }

    pub async fn list_archived_bots_pg(&self, actor: &Actor) -> Result<Vec<Bot>, Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        if lock_membership(&mut tx, actor).await?.is_none() {
            return Ok(Vec::new());
        }
        let archived_ids: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots WHERE "spaceId" = $1 AND "archivedAt" IS NOT NULL
               ORDER BY id FOR SHARE"#,
        )
        .bind(actor.space_id.as_str())
        .fetch_all(&mut *tx)
        .await?;
        ensure_archived_member_threads(&mut tx, actor, &archived_ids).await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(bot2_list_archived_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(archived_ids)
            .fetch_all(&mut *tx)
            .await?;
        let mut bots = Vec::with_capacity(rows.len());
        for row in &rows {
            if PgStore::bot_row_has_chat(row)? {
                bots.push(self.row_to_bot2(&mut tx, row).await?);
            }
        }
        tx.commit().await?;
        Ok(bots)
    }

    /// Load the lifecycle bot under the target lock with
    /// the change check repeated (ORG-22 Access).
    async fn lifecycle_bot(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<rakazo_db::bot_lifecycle::LifecycleBot, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let target = Self::bot_target(&mut tx, actor, bot_id, true, TargetLock::Update).await?;
        assert_can_change_bot(&target, None)?;
        let fields = sqlx::query(
            r#"SELECT "userId", name, "archivedAt", "computerId", "webhookSecretId"
               FROM bots WHERE id = $1"#,
        )
        .bind(bot_id)
        .fetch_one(&mut *tx)
        .await?;
        let bot = rakazo_db::bot_lifecycle::LifecycleBot {
            id: bot_id.to_owned(),
            space_id: actor.space_id.as_str().to_owned(),
            user_id: fields.try_get("userId")?,
            name: fields.try_get("name")?,
            archived_at: fields.try_get("archivedAt")?,
            computer_id: fields.try_get("computerId")?,
            webhook_secret_id: fields.try_get("webhookSecretId")?,
        };
        tx.commit().await?;
        Ok(bot)
    }

    async fn template_listing_changed(&self, bot_id: &str) {
        let shared = rakazo_db::groups::any_shared_as_template(
            &self.pool,
            std::slice::from_ref(&bot_id.to_owned()),
        )
        .await
        .unwrap_or(false);
        if shared {
            rakazo_db::space_changes::publish(
                &self.pool,
                "deployment:model",
                rakazo_contracts::spaces::SpaceChangeKind::BotTemplates,
            )
            .await;
        }
    }

    pub async fn archive_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        let bot = self.lifecycle_bot(actor, bot_id).await?;
        let archived = rakazo_db::bot_lifecycle::archive(&self.pool, &bot, None)
            .await
            .map_err(|error| match error {
                rakazo_db::bot_lifecycle::LifecycleError::Database(inner) => {
                    Bots2Err::Db(inner.to_string())
                }
                rakazo_db::bot_lifecycle::LifecycleError::ComputerLimit(limit) => {
                    Bots2Err::Store(StoreError::BadRequest(format!(
                        "User computer limit ({limit}) reached"
                    )))
                }
            })?;
        let data_dir = crate::bot_teardown::data_dir();
        let deps = crate::bot_teardown::TeardownDeps {
            pool: &self.pool,
            supervisor: self.inner.supervisor().as_ref(),
            data_dir: Some(&data_dir),
        };
        crate::bot_teardown::after_archive(&deps, &bot, &archived).await;
        self.template_listing_changed(bot_id).await;
        Ok(())
    }

    pub async fn restore_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        let bot = self.lifecycle_bot(actor, bot_id).await?;
        rakazo_db::bot_lifecycle::restore(&self.pool, &bot, actor.user_id.as_str())
            .await
            .map_err(|error| match error {
                rakazo_db::bot_lifecycle::LifecycleError::Database(inner) => {
                    Bots2Err::Db(inner.to_string())
                }
                rakazo_db::bot_lifecycle::LifecycleError::ComputerLimit(limit) => {
                    Bots2Err::Store(StoreError::BadRequest(format!(
                        "User computer limit ({limit}) reached"
                    )))
                }
            })?;
        self.template_listing_changed(bot_id).await;
        Ok(())
    }

    pub async fn duplicate_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<Bot, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let source = self.get_bot_on(&mut tx, actor, bot_id, false).await?;
        let model_locked = Self::require_bot_creation(&mut tx, actor).await?;
        let pin = DuplicateModelPin::from_source(&source, model_locked);
        let input = duplicate_input(&source);
        let id = self
            .inner
            .create_bot_on(&mut tx, actor, &input, BotNameSource::Copy)
            .await?;
        if source.computer_mode == ComputerMode::Dedicated {
            self.inner
                .set_bot_computer_on(&mut tx, actor, &id, ComputerMode::Dedicated)
                .await?;
        }
        sqlx::query(BOT2_DUPLICATE_FIELDS_SQL)
            .bind(&id)
            .bind(actor.space_id.as_str())
            .bind(&source.disabled_builtin_tools)
            .bind(pg_enum_to_text(&source.reply_mode).unwrap_or_else(|| "chat".into()))
            .bind(
                source
                    .avatar_set
                    .as_ref()
                    .and_then(pg_enum_to_text)
                    .as_deref()
                    .unwrap_or("organic"),
            )
            .bind(source.avatar_set_pinned.unwrap_or(false))
            .bind(pin.provider)
            .bind(pin.model)
            .bind(pin.credential)
            .bind(pin.thinking.as_ref().and_then(pg_enum_to_text))
            .bind(Utc::now())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"INSERT INTO bot_mcp_servers (id, "spaceId", "botId", "userId", "serverId",
                       "allowAllTools", "allowedTools", "createdAt", "updatedAt")
               SELECT 'assignment-' || gen_random_uuid(), "spaceId", $4, "userId", "serverId",
                      "allowAllTools", "allowedTools", $5, $5
               FROM bot_mcp_servers WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = $3"#,
        )
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(bot_id)
        .bind(&id)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        let duplicate = self.get_bot_on(&mut tx, actor, &id, false).await?;
        tx.commit().await?;
        Ok(duplicate)
    }

    pub async fn groups_removed_by_deleting_bot_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Vec<rakazo_contracts::bots_rpc::RemovePreviewEntry>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, true, TargetLock::Share).await?;
        if !bot.try_get::<bool, _>("may_manage")? {
            return Err(StoreError::Forbidden(SPACE_OWNER_REQUIRED).into());
        }
        // The removal preview includes archived groups that would be dissolved.
        let rows = sqlx::query(
            r#"SELECT g.id, g.name FROM chat_groups g
               WHERE g."spaceId" = $1
                 AND EXISTS (SELECT 1 FROM chat_group_members m
                   WHERE m."groupId" = g.id AND m."botId" = $2)
                 AND (SELECT count(*) FROM chat_group_members m JOIN bots b ON b.id = m."botId"
                   WHERE m."groupId" = g.id AND m."botId" <> $2
                      AND b."spaceId" = g."spaceId" AND b."archivedAt" IS NULL) < $3
               ORDER BY g.name, g.id"#,
        )
        .bind(actor.space_id.as_str())
        .bind(bot_id)
        .bind(GROUP_MEMBER_MIN as i64)
        .fetch_all(&mut *tx)
        .await?;
        let groups = rows
            .iter()
            .map(|row| {
                Ok(rakazo_contracts::bots_rpc::RemovePreviewEntry {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                })
            })
            .collect::<Result<_, sqlx::Error>>()?;
        tx.commit().await?;
        Ok(groups)
    }

    pub async fn restore_instructions_pg(
        &self,
        actor: &Actor,
        input: &RestoreInstructionsInput,
    ) -> Result<Bot, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let target =
            Self::bot_target(&mut tx, actor, &input.bot_id, false, TargetLock::Update).await?;
        assert_can_change_bot(&target, None)?;
        let mut bot = self
            .get_bot_on(&mut tx, actor, &input.bot_id, false)
            .await?;
        if !lock_chat(&mut tx, actor, &bot.thread_id, false).await? {
            return bot2_not_found();
        }
        let now = Utc::now();
        if restore_instruction_version(&mut bot, input, || InstructionVersion {
            id: self.new_id("instr"),
            instructions: input.expected_instructions.clone(),
            reason: "Restore".into(),
            created_at: iso_of(now),
        })? {
            sqlx::query(
                r#"UPDATE bots SET instructions = $3, "instructionHistory" = $4, "updatedAt" = $5
                   WHERE id = $1 AND "spaceId" = $2"#,
            )
            .bind(&input.bot_id)
            .bind(actor.space_id.as_str())
            .bind(&bot.instructions)
            .bind(sqlx::types::Json(&bot.instruction_history))
            .bind(now)
            .execute(&mut *tx)
            .await?;
            bot.updated_at = iso_of(now);
        }
        tx.commit().await?;
        Ok(bot)
    }

    pub async fn set_computer_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> Result<Bot, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let target = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Update).await?;
        assert_can_change_bot(&target, None)?;
        let mut bot = self.get_bot_on(&mut tx, actor, bot_id, false).await?;
        if bot.computer_mode != mode {
            self.inner
                .set_bot_computer_on(&mut tx, actor, bot_id, mode)
                .await?;
            bot = self.get_bot_on(&mut tx, actor, bot_id, false).await?;
        }
        tx.commit().await?;
        Ok(bot)
    }
}
