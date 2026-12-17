//! Start-of-run facts assembly (TOOL-39 step B):
//! the reads behind `RunFacts` over the loader's
//! snapshot transaction. Split out of `pg.rs` for
//! the line cap.

use std::collections::HashSet;

use super::Loader;
use crate::run_context::ContextError;
use crate::run_tools::facts::RunFacts;

/// T39-23: a read that only improves the answer logs
/// its class and yields the empty value; the run goes on.
fn warn_facts_read(what: &str, error: sqlx::Error) {
    tracing::warn!(
        class = ContextError::from(error).class(),
        "{what} read failed; continuing with the empty value"
    );
}

/// Gather the run facts (TS `createRunFacts` reads):
/// teammates, public mail address, labs, and the
/// derived owner/helper/nonce/reply fields.
pub(super) async fn build_facts(
    loader: &mut Loader<'_>,
    prompt: &str,
    source_from_person: bool,
    non_owner_chat: bool,
    disabled_tools: &HashSet<String>,
    source_nonce: Option<String>,
    external: bool,
) -> Result<RunFacts, ContextError> {
// TOOL-39 step B: gather the start-of-run facts
// once, in this snapshot (TS createRunFacts).
let facts = {
    let conversation_trigger = loader
        .origin_trigger
        .as_deref()
        .unwrap_or(loader.scope.trigger.as_str());
    let conversation_source_is_user = if loader.origin_trigger.is_some() {
        loader.origin_source_is_user
    } else {
        source_from_person
    };
    let teammates: std::collections::HashSet<String> =
        if loader.scope.group_id.is_some() || loader.scope.isolated_routine {
            std::collections::HashSet::new()
        } else {
            sqlx::query_scalar::<_, String>(
                r#"SELECT id FROM bots
                   WHERE "spaceId" = $1 AND "archivedAt" IS NULL AND id <> $2
                     AND EXISTS (SELECT 1 FROM threads t WHERE t."botId" = bots.id)
                   ORDER BY "createdAt" ASC LIMIT 40"#,
            )
            .bind(&loader.scope.space_id)
            .bind(&loader.scope.bot_id)
            .fetch_all(&mut *loader.conn)
            .await
            .map(|rows| rows.into_iter().collect())
            .unwrap_or_else(|error| {
                warn_facts_read("teammates", error);
                std::collections::HashSet::new()
            })
        };
    let public_email = match std::env::var("INBOUND_EMAIL_DOMAIN") {
        Ok(domain) if !domain.trim().is_empty() => {
            let name: Option<String> = sqlx::query_scalar::<_, Option<String>>(
                r#"SELECT name FROM bot_email_addresses WHERE "botId" = $1
                   ORDER BY "createdAt" ASC LIMIT 1"#,
            )
            .bind(&loader.scope.bot_id)
            .fetch_optional(&mut *loader.conn)
            .await
            .unwrap_or_else(|error| {
                warn_facts_read("public mail address", error);
                None
            })
            .flatten();
            name.map(|name| format!("{name}@{}", domain.trim()))
        }
        _ => None,
    };
    let owner_labs: Vec<String> = sqlx::query_scalar::<_, Vec<String>>(
        r#"SELECT labs FROM "user" WHERE id = $1"#,
    )
    .bind(&loader.scope.owner_id)
    .fetch_optional(&mut *loader.conn)
    .await
    .unwrap_or_else(|error| {
        warn_facts_read("labs", error);
        None
    })
    .unwrap_or_default();
    let deployment_labs: Vec<String> =
        if std::env::var("TICKET_BOARD_ENABLED").as_deref() == Ok("true") {
            vec!["board".to_owned()]
        } else {
            Vec::new()
        };
    crate::run_tools::facts::RunFacts {
        owner_started: rakazo_core::approvals::is_owner_started_run(
            conversation_trigger,
            conversation_source_is_user,
            non_owner_chat,
        ),
        helper_started: rakazo_core::run_origin::is_delegated_run(&loader.scope.trigger),
        call_client_nonce: if loader.scope.trigger == "call_end" {
            loader.scope.client_nonce.clone()
        } else if rakazo_core::runs::run_state::is_app_connection_follow_up(
            &loader.scope.trigger,
            loader.scope.client_nonce.as_deref(),
        ) {
            None
        } else {
            source_nonce
        },
        teammates,
        public_email,
        reply_mode: crate::run_tools::facts::run_reply_mode(
            &loader.scope.trigger,
            &loader.scope.reply_mode,
            Some(disabled_tools),
        ),
        labs: rakazo_contracts::account::resolve_labs(&owner_labs, &deployment_labs),
        computer_off: loader.scope.member_user_id.is_some()
            || loader.scope.conversation_mode == "private",
        disabled_tools: disabled_tools.clone(),
        fleet_running: loader.scope.fleet_management,
        routine_watch_note: crate::run_tools::facts::has_routine_watch_note(prompt),
        group_id: loader.scope.group_id.clone(),
        member_user_id: loader.scope.member_user_id.clone(),
        external,
        trigger: loader.scope.trigger.clone(),
    }
};
    Ok(facts)
}
