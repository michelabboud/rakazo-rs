//! MEM-19 pre-claim reads and post-commit firing steps (W8, P1).
//! TS sources: `listAgentSkillRecords` in `skill-tools.ts` (visible
//! skills through `personalOrOrganizationItemListIn`, hidden
//! builtins, dedupe by name), `routineRunModelPin` in
//! `model-selection.ts`, `accountDeactivated` in `@rakazo/db`, and
//! the `routine.fired` event append in `run-routines.ts`.

use rakazo_auth::content_crypto::{ContentLocation, ciphertext_key_id, open_text};
use rakazo_core::skill_expand::{SkillMentionRecord, builtin_skill_records, merge_builtin_skills};

use super::RoutineRepository;
use crate::error::Result;
use crate::pg_row::column;
use crate::pg_timestamp::from_epoch_millis;

/// TS `routineRunModelPin`: the model columns a routine's run starts
/// with — all empty unless both provider and model are set, in
/// which case the run is pinned to them.
pub fn routine_model_pin(
    model_provider: Option<&str>,
    model_id: Option<&str>,
    thinking_level: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>, bool) {
    match (model_provider, model_id) {
        (Some(provider), Some(model)) if !provider.is_empty() && !model.is_empty() => (
            Some(provider.to_owned()),
            Some(model.to_owned()),
            thinking_level.map(str::to_owned),
            true,
        ),
        _ => (None, None, None, false),
    }
}

impl RoutineRepository {
    /// TS `accountDeactivated`: the owner's account is deactivated.
    pub async fn owner_deactivated(&self, user_id: &str) -> Result<bool> {
        let row: Option<Option<chrono::NaiveDateTime>> =
            sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1"#)
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.flatten().is_some())
    }

    /// The organization whose items the owner in this space can use,
    /// or none (TS `sharingOrganizationId` through
    /// `organizationItemIn`: a live organization — one whose default
    /// space is not being deleted — holding this space, with the
    /// owner a non-guest member).
    async fn sharing_organization_id(
        &self,
        space_id: &str,
        user_id: &str,
    ) -> Result<Option<String>> {
        let org: Option<Option<String>> = sqlx::query_scalar(
            r#"SELECT s."organizationId" FROM spaces s
               WHERE s.id = $1 AND s."organizationId" IS NOT NULL
                 AND EXISTS (
                     SELECT 1 FROM spaces live
                     WHERE live."organizationId" = s."organizationId"
                       AND live."isDefault" AND live."deletingAt" IS NULL
                 )
                 AND EXISTS (
                     SELECT 1 FROM member m
                     WHERE m."organizationId" = s."organizationId"
                       AND m."userId" = $2 AND m.role <> 'guest'
                 )"#,
        )
        .bind(space_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(org.flatten())
    }

    /// TS `listAgentSkillRecords` for one routine owner: the skills
    /// visible in the space (own skills in this space, everywhere,
    /// or shared into it, plus the sharing organization's), merged
    /// under the built-ins the user has not hidden, deduped by
    /// lowercase name with the first winning.
    pub async fn list_visible_skill_records(
        &self,
        space_id: &str,
        user_id: &str,
    ) -> Result<Vec<SkillMentionRecord>> {
        let organization_id = self.sharing_organization_id(space_id, user_id).await?;
        let rows = sqlx::query(
            r#"SELECT s.name, s.content FROM agent_skills s
               WHERE (s."userId" = $2 AND (
                        s."spaceId" = $1 OR s."allSpaces"
                        OR EXISTS (SELECT 1 FROM agent_skill_spaces a
                                   WHERE a."skillId" = s.id AND a."spaceId" = $1)))
                  OR ($3::text IS NOT NULL AND s."organizationId" = $3)
               ORDER BY s."organizationId" ASC NULLS FIRST, s.name ASC, s.id ASC"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(&organization_id)
        .fetch_all(&self.pool)
        .await?;
        let mut user_skills = Vec::with_capacity(rows.len());
        for row in &rows {
            user_skills.push(SkillMentionRecord {
                name: column(row, "name")?,
                content: column(row, "content")?,
            });
        }
        let hidden: Vec<String> = sqlx::query_scalar::<_, Vec<String>>(
            r#"SELECT COALESCE("hiddenBuiltinSkills", ARRAY[]::text[]) FROM "user" WHERE id = $1"#,
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or_default()
        .iter()
        .map(|name| name.to_lowercase())
        .collect();
        let merged = merge_builtin_skills(builtin_skill_records(&hidden), user_skills);
        let mut seen: Vec<String> = Vec::new();
        let mut records = Vec::new();
        for record in merged {
            let key = record.name.trim().to_lowercase();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            records.push(record);
        }
        Ok(records)
    }

    /// Open one stored `tasks.prompt` back to plaintext for the
    /// coalescing comparison (sealed under a fresh IV each time, so
    /// equality is judged after decryption). `None` when the value
    /// is sealed but cannot be opened here.
    pub(super) async fn open_task_prompt(
        &self,
        space_id: &str,
        task_id: &str,
        thread_id: &str,
        stored: &str,
    ) -> Option<String> {
        let Some(key_id) = ciphertext_key_id(stored) else {
            return Some(stored.to_owned());
        };
        let ring = self.ring.as_ref()?;
        let key = ring.key_by_id(key_id)?;
        let _ = space_id;
        open_text(
            &key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            stored,
        )
        .ok()
    }

    /// P1's `routine.fired` event, appended after the claim commits
    /// (TS best effort: an error here is logged, never fatal).
    pub async fn append_routine_fired(
        &self,
        space_id: &str,
        thread_id: &str,
        bot_id: &str,
        run_id: &str,
        routine_id: &str,
        scheduled_for_ms: i64,
    ) -> Result<()> {
        let scheduled_for = from_epoch_millis(scheduled_for_ms)?
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let key = self.sealing_key(space_id).await?;
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "append routine.fired",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        crate::chat_blocks::append_event_with_run_in(
            &mut tx,
            key.as_ref(),
            space_id,
            thread_id,
            bot_id,
            Some(run_id),
            "routine.fired",
            serde_json::json!({
                "routineId": routine_id,
                "scheduledFor": scheduled_for,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
