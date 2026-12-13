use super::*;
use crate::pg_timestamp::utc_timestamp;

impl PgBots2Store {
    pub async fn find_approved_template_pg(
        &self,
        actor: &Actor,
        template_id: &str,
    ) -> Result<Option<BotTemplate>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        self.set_system_context(
            &mut tx,
            "look up approved bot templates across Spaces",
            &["bots", "bot_template_shares"],
        )
        .await?;
        let row = sqlx::query(
            r#"SELECT s.id, s."templateId" AS template_id, s."version" AS version,
               s."template" AS template
               FROM "bot_template_shares" s
               JOIN "bots" b ON b."id" = s."botId"
               WHERE s."templateId" = $1 AND s."status" = 'approved'
                 AND s."version" >= 1 AND b."archivedAt" IS NULL
               LIMIT 1"#,
        )
        .bind(template_id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(content) = stored_template(&row)? else {
            return Ok(None);
        };
        Ok(Some(BotTemplate {
            id: row.try_get("template_id")?,
            version: i64::from(row.try_get::<i32, _>("version")?),
            name: content.name,
            summary: content.summary,
            sample: content.sample,
            description: content.description,
            instructions: content.instructions,
            skills: content.skills,
            routines: content.routines,
            apps: content.apps,
        }))
    }

    pub async fn template_draft_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<BotTemplateContent, Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        let draft = Self::template_draft_on(&mut tx, actor, bot_id, include_archived).await?;
        tx.commit().await?;
        Ok(draft)
    }

    async fn template_draft_on(
        conn: &mut sqlx::PgConnection,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<BotTemplateContent, Bots2Err> {
        let row = sqlx::query(concat!(
            r#"SELECT b.name, b.description, b.instructions, b."userId" = $2 AS is_creator
               FROM bots b WHERE b."spaceId" = $1 AND b.id = $3
                   AND ($4 OR b."archivedAt" IS NULL) AND "#,
            crate::conversation_scope::space_member_sql!("$1", "$2"),
        ))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(bot_id)
        .bind(include_archived)
        .fetch_optional(conn)
        .await?
        .ok_or(StoreError::NotFound)?;
        require_creator(&row, SHARE_ONLY_CREATOR)?;
        Ok(template_profile(
            row.try_get("name")?,
            row.try_get("description")?,
            row.try_get("instructions")?,
        ))
    }
}

pub(in crate::rpc_bots2) fn share_status_text(status: BotTemplateShareStatus) -> &'static str {
    match status {
        BotTemplateShareStatus::Pending => "pending",
        BotTemplateShareStatus::Approved => "approved",
        BotTemplateShareStatus::Rejected => "rejected",
    }
}

fn stored_template(row: &PgRow) -> Result<Option<BotTemplateContent>, Bots2Err> {
    let json: Value = row.try_get("template")?;
    let entries_have_shape = |column: &str, fields: &[&str]| {
        json[column].as_array().is_some_and(|entries| {
            entries.iter().all(|entry| {
                entry
                    .as_object()
                    .is_some_and(|object| object.keys().all(|key| fields.contains(&key.as_str())))
            })
        })
    };
    if entries_have_shape("skills", &["name", "description", "body"])
        && entries_have_shape("routines", &["name", "prompt", "crons"])
        && !json.get("sample").is_some_and(Value::is_null)
        && let Ok(content) = serde_json::from_value(json)
        && template_content_is_valid(&content)
    {
        return Ok(Some(content));
    }
    tracing::warn!(
        share_id = row.try_get::<&str, _>("id")?,
        "stored bot template is unreadable"
    );
    Ok(None)
}

fn share_row_to_dto(
    row: &PgRow,
    template: BotTemplateContent,
) -> Result<BotTemplateShare, Bots2Err> {
    let status_text: String = row.try_get("status")?;
    let status = pg_text_to_enum::<BotTemplateShareStatus>(&status_text)
        .ok_or_else(|| Bots2Err::Db("stored template review status is invalid".into()))?;
    let created = utc_timestamp(row, "created_at")?;
    Ok(BotTemplateShare {
        id: row.try_get("id")?,
        status,
        reason: row.try_get("reason")?,
        template,
        created_at: iso_of(created),
    })
}

pub const SHARE_SELECT: &str = r#"SELECT "id" AS id, "status" AS status,
  "reason" AS reason, "template" AS template,
  "createdAt" AS created_at FROM "bot_template_shares""#;

impl PgBots2Store {
    pub async fn share_template_pg(
        &self,
        actor: &Actor,
        input: &ShareBotTemplateInput,
    ) -> Result<BotTemplateShare, Bots2Err> {
        let bot_id = &input.bot_id;
        let now = Utc::now();
        let mut tx = self.member_transaction(actor).await?;
        Self::lock_creator_bot(&mut tx, actor, bot_id, false).await?;
        let mut template = Self::template_draft_on(&mut tx, actor, bot_id, false).await?;
        if template_fingerprint(&template) != input.fingerprint {
            return Err(StoreError::Conflict(TEMPLATE_CHANGED.into()).into());
        }
        template.summary.clone_from(&input.summary);
        sqlx::query(
            r#"DELETE FROM "bot_template_shares" WHERE "botId" = $1
               AND "status" IN ('pending', 'rejected')"#,
        )
        .bind(bot_id)
        .execute(&mut *tx)
        .await?;
        let approved = sqlx::query(
            r#"SELECT "templateId" AS template_id FROM "bot_template_shares"
               WHERE "botId" = $1 AND "status" = 'approved' LIMIT 1"#,
        )
        .bind(bot_id)
        .fetch_optional(&mut *tx)
        .await?;
        let template_id = match &approved {
            Some(r) => r.try_get::<String, _>("template_id")?,
            None => format!(
                "shared-{}",
                fnv_hex(&format!("{bot_id}:{}", self.next_counter()))
            ),
        };
        let share_id = self.new_id("share");
        sqlx::query(
            r#"INSERT INTO "bot_template_shares"
               ("id", "templateId", "botId", "userId", "template", "status",
                "reason", "version", "reviewedAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5::jsonb, 'pending', NULL, NULL, NULL, $6, $7)"#,
        )
        .bind(&share_id)
        .bind(&template_id)
        .bind(bot_id)
        .bind(actor.user_id.as_str())
        .bind(sqlx::types::Json(&template))
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(BotTemplateShare {
            id: share_id,
            status: BotTemplateShareStatus::Pending,
            reason: None,
            template,
            created_at: iso_of(now),
        })
    }

    pub async fn unshare_template_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        Self::lock_creator_bot(&mut tx, actor, bot_id, true).await?;
        sqlx::query(r#"DELETE FROM bot_template_shares WHERE "botId" = $1"#)
            .bind(bot_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn list_template_shares_pg(
        &self,
        actor: &Actor,
        status: BotTemplateShareStatus,
    ) -> Result<Vec<BotTemplateShare>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let sql = match status {
            BotTemplateShareStatus::Pending => format!(
                "{SHARE_SELECT} WHERE \"status\" = $1 \
                 ORDER BY \"createdAt\" ASC, \"id\" ASC LIMIT 200"
            ),
            _ => format!(
                "{SHARE_SELECT} WHERE \"status\" = $1 \
                 ORDER BY COALESCE(\"reviewedAt\", \"createdAt\") DESC, \"id\" ASC LIMIT 200"
            ),
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(share_status_text(status))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut shares = Vec::with_capacity(rows.len());
        for row in &rows {
            if let Some(template) = stored_template(row)? {
                shares.push(share_row_to_dto(row, template)?);
            }
        }
        Ok(shares)
    }
}

impl PgBots2Store {
    pub async fn review_template_share_pg(
        &self,
        actor: &Actor,
        input: &ReviewBotTemplateShareInput,
    ) -> Result<BotTemplateShare, Bots2Err> {
        let (share_id, decision, reason) = match input {
            ReviewBotTemplateShareInput::Approve { id } => (id.clone(), true, None),
            ReviewBotTemplateShareInput::Reject { id, reason } => {
                (id.clone(), false, Some(reason.clone()))
            }
        };
        let now = Utc::now();
        let mut tx = self.member_transaction(actor).await?;
        if !self.is_admin(actor) {
            return Err(StoreError::Forbidden("Forbidden").into());
        }
        self.set_system_context(
            &mut tx,
            "review bot templates across Spaces",
            &["bots", "bot_template_shares"],
        )
        .await?;
        // Share and unshare lock the bot first as well.
        let owner_id: Option<String> = sqlx::query_scalar(
            r#"SELECT b."userId" FROM bot_template_shares s JOIN bots b ON b.id = s."botId"
               WHERE s.id = $1 FOR UPDATE OF b"#,
        )
        .bind(&share_id)
        .fetch_optional(&mut *tx)
        .await?;
        let row = sqlx::query(
            r#"SELECT "userId" AS user_id, "templateId" AS template_id, status
               FROM bot_template_shares WHERE id = $1 FOR UPDATE"#,
        )
        .bind(&share_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return bot2_not_found();
        };
        let status_text: String = row.try_get("status")?;
        let status = pg_text_to_enum::<BotTemplateShareStatus>(&status_text)
            .ok_or_else(|| Bots2Err::Db("stored template review status is invalid".into()))?;
        if status == BotTemplateShareStatus::Rejected
            || (decision && status != BotTemplateShareStatus::Pending)
        {
            return Err(Bots2Err::Store(StoreError::Conflict(
                "That request was already reviewed.".into(),
            )));
        }
        if decision {
            let share_user: String = row.try_get("user_id")?;
            let template_id: String = row.try_get("template_id")?;
            if owner_id.as_deref() != Some(share_user.as_str()) {
                return Err(Bots2Err::Store(StoreError::Conflict(
                    "This bot changed hands since it was sent.".into(),
                )));
            }
            let listed_version: Option<i32> = sqlx::query_scalar(
                r#"SELECT MAX("version") FROM "bot_template_shares"
                   WHERE "templateId" = $1 AND "status" = 'approved'"#,
            )
            .bind(&template_id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                r#"DELETE FROM "bot_template_shares" WHERE "templateId" = $1
                   AND "status" = 'approved'"#,
            )
            .bind(&template_id)
            .execute(&mut *tx)
            .await?;
            let next_template_id = if listed_version.is_none() {
                format!(
                    "shared-{}",
                    fnv_hex(&format!("{share_id}:{}", self.next_counter()))
                )
            } else {
                template_id
            };
            sqlx::query(
                r#"UPDATE "bot_template_shares" SET "status" = 'approved',
                   "version" = $2, "reason" = NULL, "reviewedAt" = $3,
                   "updatedAt" = $4, "templateId" = $5 WHERE "id" = $1"#,
            )
            .bind(&share_id)
            .bind(listed_version.unwrap_or(0) + 1)
            .bind(now)
            .bind(now)
            .bind(next_template_id)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                r#"UPDATE "bot_template_shares" SET "status" = 'rejected',
                   "reason" = $2, "reviewedAt" = $3, "updatedAt" = $4
                   WHERE "id" = $1"#,
            )
            .bind(&share_id)
            .bind(reason.as_deref())
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SHARE_SELECT} WHERE \"id\" = $1"
        )))
        .bind(&share_id)
        .fetch_one(&mut *tx)
        .await?;
        let template = stored_template(&updated)?
            .ok_or_else(|| Bots2Err::Db("stored bot template is unreadable".into()))?;
        let dto = share_row_to_dto(&updated, template)?;
        tx.commit().await?;
        Ok(dto)
    }
}
