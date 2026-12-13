use super::*;

const IMPORT_RECORD_SQL: &str = r#"SELECT "importKey", "requestDigest", "botId" FROM agent_imports
    WHERE "spaceId" = $1 AND "userId" = $2 AND "importKey" IN ($3, $4)
    ORDER BY ("importKey" = $3) DESC LIMIT 1"#;

async fn import_record(
    conn: &mut PgConnection,
    actor: &Actor,
    key: &str,
) -> Result<Option<(String, Option<String>, String)>, Bots2Err> {
    Ok(sqlx::query_as(IMPORT_RECORD_SQL)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(trim_import_field(key))
        .bind(key)
        .fetch_optional(conn)
        .await?)
}

impl PgBots2Store {
    async fn require_content_creation(
        conn: &mut PgConnection,
        actor: &Actor,
    ) -> Result<(), Bots2Err> {
        let paused: bool =
            sqlx::query_scalar(r#"SELECT "pausedAt" IS NOT NULL FROM spaces WHERE id = $1"#)
                .bind(actor.space_id.as_str())
                .fetch_one(conn)
                .await?;
        if paused {
            return Err(StoreError::Forbidden("This space is paused").into());
        }
        Ok(())
    }

    pub(super) async fn require_bot_creation(
        conn: &mut PgConnection,
        actor: &Actor,
    ) -> Result<bool, Bots2Err> {
        Self::require_content_creation(&mut *conn, actor).await?;
        // Serialize with a policy save even when there is no policy row yet.
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
            .bind(format!("space-policy:{}", actor.space_id))
            .execute(&mut *conn)
            .await?;
        let (allowed, model_locked): (bool, bool) = sqlx::query_as(concat!(
            r#"SELECT COALESCE(p."membersCreateBots", TRUE) OR "#,
            space_owner_role_sql!(),
            r#", COALESCE(p."modelProvider", '') <> '' AND COALESCE(p."modelId", '') <> ''
               FROM space_members sm LEFT JOIN space_policies p ON p."spaceId" = sm."spaceId"
               WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
        ))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_one(conn)
        .await?;
        if !allowed {
            return Err(
                StoreError::Forbidden("Only this Space's owner can create bots here").into(),
            );
        }
        Ok(model_locked)
    }

    pub async fn import_bot_pg(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: &str,
        input: &CreateBotInput,
    ) -> Result<Bot, Bots2Err> {
        self.import_bot_with_digest_pg(
            actor, key, ImportDigest { current: digest, legacy: None }, input,
        ).await
    }

    pub(in crate::rpc_bots2) async fn import_bot_with_digest_pg(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: ImportDigest<'_>,
        input: &CreateBotInput,
    ) -> Result<Bot, Bots2Err> {
        self.create_imported(actor, key, digest, input, ImportKind::Agent)
            .await
            .map(|(bot, _)| bot)
    }

    pub async fn create_from_template_bot_pg(
        &self,
        actor: &Actor,
        template: &BotTemplate,
        name: &str,
    ) -> Result<(Bot, bool), Bots2Err> {
        let key = format!("template:{}", template.id);
        self.create_imported(
            actor,
            Some(&key),
            ImportDigest {
                current: &key,
                legacy: None,
            },
            &CreateBotInput {
                name: name.to_owned(),
                description: template.description.clone(),
                instructions: template.instructions.clone(),
                ..CreateBotInput::default()
            },
            ImportKind::Template,
        )
        .await
    }

    pub(in crate::rpc_bots2) async fn replay_import_bot_pg(
        &self,
        actor: &Actor,
        key: &str,
        digest: ImportDigest<'_>,
    ) -> Result<Option<Bot>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let Some((_, stored, id)) = import_record(&mut tx, actor, key).await? else {
            tx.commit().await?;
            return Ok(None);
        };
        if !digest.accepts(stored.as_deref()) {
            return Err(StoreError::Conflict(IMPORT_REUSED_MESSAGE.into()).into());
        }
        let bot = match self.get_bot_on(&mut tx, actor, &id, true).await {
            Ok(bot) => Some(bot),
            Err(Bots2Err::Store(StoreError::NotFound)) => None,
            Err(other) => return Err(other),
        };
        tx.commit().await?;
        Ok(bot)
    }

    async fn create_imported(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: ImportDigest<'_>,
        input: &CreateBotInput,
        kind: ImportKind,
    ) -> Result<(Bot, bool), Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let space = actor.space_id.as_str();
        let user = actor.user_id.as_str();
        if let Some(key) = key {
            // Lock the import key before reading it, including the first import.
            sqlx::query(
                r#"SELECT pg_advisory_xact_lock(hashtextextended(
                       jsonb_build_array('agent-import'::text, $1::text, $2::text, $3::text)::text, 0))"#,
            )
            .bind(space)
            .bind(user)
            .bind(trim_import_field(key))
            .execute(&mut *tx)
            .await?;
            if let Some((record_key, stored, bot_id)) = import_record(&mut tx, actor, key).await? {
                if matches!(kind, ImportKind::Agent) && !digest.accepts(stored.as_deref()) {
                    return Err(StoreError::Conflict(IMPORT_REUSED_MESSAGE.into()).into());
                }
                match self
                    .get_bot_on(&mut tx, actor, &bot_id, matches!(kind, ImportKind::Agent))
                    .await
                {
                    Ok(bot) => {
                        tx.commit().await?;
                        return Ok((bot, false));
                    }
                    Err(Bots2Err::Store(StoreError::NotFound)) => {}
                    Err(other) => return Err(other),
                }
                sqlx::query(
                    r#"DELETE FROM agent_imports WHERE "spaceId" = $1 AND "userId" = $2 AND "importKey" = $3"#,
                )
                .bind(space)
                .bind(user)
                .bind(record_key)
                .execute(&mut *tx)
                .await?;
            }
        }
        Self::require_bot_creation(&mut tx, actor).await?;
        let id = self
            .inner
            .create_bot_on(&mut tx, actor, input, BotNameSource::Request)
            .await?;
        if let Some(key) = key {
            sqlx::query(
                r#"INSERT INTO agent_imports (id, "spaceId", "userId", "botId", source, created,
                      "importKey", "requestDigest") VALUES ($1, $2, $3, $4, $5, '{}'::jsonb, $6, $7)"#,
            )
            .bind(self.new_id("import"))
            .bind(space)
            .bind(user)
            .bind(&id)
            .bind(kind.source())
            .bind(trim_import_field(key))
            .bind(digest.current)
            .execute(&mut *tx)
            .await?;
        }
        let bot = self.get_bot_on(&mut tx, actor, &id, false).await?;
        tx.commit().await?;
        Ok((bot, true))
    }

    pub async fn list_groups_active_pg(&self, actor: &Actor) -> Result<Vec<Group>, Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        let groups = self.inner.active_groups_on(&mut tx, actor, None).await?;
        tx.commit().await?;
        Ok(groups)
    }

    pub async fn create_group_validated_pg(
        &self,
        actor: &Actor,
        name: &str,
        bot_ids: &[String],
    ) -> Result<Group, Bots2Err> {
        let name = validate_import_group(name, bot_ids)?;
        let mut tx = self.member_transaction(actor).await?;
        Self::require_content_creation(&mut tx, actor).await?;
        // The order is stable when concurrent group writes share member bots.
        let members: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots WHERE "spaceId" = $1 AND id = ANY($2)
                  AND "archivedAt" IS NULL ORDER BY id FOR SHARE"#,
        )
        .bind(actor.space_id.as_str())
        .bind(bot_ids)
        .fetch_all(&mut *tx)
        .await?;
        if members.len() != bot_ids.len() {
            return bot2_not_found();
        }
        let group_id = self.new_id("group");
        let now = Utc::now();
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $5)"#,
        )
        .bind(&group_id)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(name)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        for (position, bot_id) in bot_ids.iter().enumerate() {
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
                   VALUES ($1, $2, $3, $4)"#,
            )
            .bind(self.new_id("member"))
            .bind(&group_id)
            .bind(bot_id)
            .bind(now + chrono::Duration::milliseconds(position as i64))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "groupId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(self.new_id("thread"))
        .bind(actor.space_id.as_str())
        .bind(&group_id)
        .bind(actor.user_id.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let group = self
            .inner
            .active_groups_on(&mut tx, actor, Some(&group_id))
            .await?
            .pop()
            .ok_or_else(|| Bots2Err::Db("created group chat is missing".into()))?;
        tx.commit().await?;
        Ok(group)
    }
}

enum ImportKind {
    Agent,
    Template,
}

impl ImportKind {
    fn source(&self) -> &'static str {
        match self {
            Self::Agent => "import",
            Self::Template => "template",
        }
    }
}
