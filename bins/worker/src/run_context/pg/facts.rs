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
#[allow(clippy::too_many_arguments)]
pub(super) async fn build_facts(
    loader: &mut Loader<'_>,
    prompt: &str,
    source_from_person: bool,
    non_owner_chat: bool,
    disabled_tools: &HashSet<String>,
    source_nonce: Option<String>,
    external: bool,
    computers: Option<&dyn rakazo_adapters::paired_computer::UserDeviceGateway>,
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
    // ACC-24 (A:623-655): whose computer this run may
    // use (D1 over a D2-checked routine), and whether
    // one is paired. The phone grant is ACC-16's fill.
    let owner_computer_routine = if loader.scope.trigger == "routine" {
        crate::run_tools::owner_device::routine_run_uses_owner_computer(
            &mut *loader.conn,
            &crate::run_tools::owner_device::RoutineRunRef {
                trigger: &loader.scope.trigger,
                routine_id: loader.scope.routine_id.as_deref(),
                user_id: &loader.scope.user_id,
                bot_id: &loader.scope.bot_id,
                task_id: loader.scope.task_id.as_deref(),
                thread_is_group: loader.scope.group_id.is_some(),
            },
        )
        .await?
    } else {
        false
    };
    let user_computer_owner = crate::run_tools::owner_device::user_computer_owner(
        conversation_trigger,
        conversation_source_is_user,
        non_owner_chat,
        &loader.scope.user_id,
        &loader.scope.owner_id,
        owner_computer_routine,
    );
    let (user_computer, user_computer_connected, user_computer_shell, user_computer_screen) = match (&user_computer_owner, computers) {
        (Some(owner), Some(gateway)) if !disabled_tools.contains("user_computer_shell") => {
            match gateway.list(owner).await {
                Ok(devices) if !devices.is_empty() => {
                    let shell = devices.iter().any(|device| !device.screen_only);
                    let screen = devices.iter().any(|device| {
                        rakazo_core::computers::host_screen::has_screen_control(
                            device.platform.as_deref(),
                        )
                    });
                    if shell || screen {
                        (
                            crate::run_tools::facts::UserComputerState::Paired,
                            devices.iter().any(|device| device.connected),
                            shell,
                            screen,
                        )
                    } else {
                        (crate::run_tools::facts::UserComputerState::None, false, false, false)
                    }
                }
                Ok(_) => (crate::run_tools::facts::UserComputerState::Unpaired, false, false, false),
                Err(error) => {
                    tracing::warn!(error = %error, "paired computers read failed; continuing not asked");
                    (crate::run_tools::facts::UserComputerState::None, false, false, false)
                }
            }
        }
        _ => (crate::run_tools::facts::UserComputerState::None, false, false, false),
    };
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
        user_computer,
        user_computer_connected,
        phone_app_usage: false,
        user_computer_owner,
        owner_computer_routine,
        user_computer_shell,
        user_computer_screen,
    }
};
    Ok(facts)
}

/// MSG-27 B2 offer facts: whether the bot belongs to
/// another threaded group, and whether this group's send
/// named nobody (`groupReplyOptional`, user turns only).
pub(super) async fn bot_offer_facts(
    loader: &mut Loader<'_>,
    run_id: &str,
) -> Result<(bool, bool), ContextError> {
    let has_groups: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM chat_groups g
           WHERE g."spaceId" = $1 AND g."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM threads t WHERE t."groupId" = g.id)
             AND EXISTS (SELECT 1 FROM chat_group_members gm
                         JOIN bots b ON b.id = gm."botId"
                         WHERE gm."groupId" = g.id AND gm."botId" = $2
                           AND b."archivedAt" IS NULL)
             AND ($3::text IS NULL OR g.id <> $3))"#,
    )
    .bind(&loader.scope.space_id)
    .bind(&loader.scope.bot_id)
    .bind(loader.scope.group_id.as_deref())
    .fetch_one(&mut *loader.conn)
    .await
    .map_err(|_| ContextError::Storage)?;
    let group_reply_optional = if loader.scope.group_id.is_some()
        && loader.scope.trigger == "user"
    {
        sqlx::query_scalar::<_, bool>(
            r#"SELECT COALESCE("groupReplyOptional", false) FROM runs WHERE id = $1"#,
        )
        .bind(run_id)
        .fetch_optional(&mut *loader.conn)
        .await
        .map_err(|_| ContextError::Storage)?
        .unwrap_or(false)
    } else {
        false
    };
    Ok((has_groups, group_reply_optional))
}
