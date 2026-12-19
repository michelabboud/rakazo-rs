//! The screen turn guard (TOOL-18 T18-2/T18-3):
//! TS `screenBlocked` in `run-tools-computer.ts`
//! over `awaitScreenTurn` in `screen-turn.ts` — a
//! recording lesson or a person's grip on the
//! screen refuses the tool, and a person who used
//! the screen since the last look owes the bot a
//! fresh one. The bot's own screen lease is taken
//! at computer start (TOOL-43); this module reads
//! the person's.

use std::time::Duration;

use sqlx::PgConnection;

use super::super::context::RunToolContext;

/// How long a screen action waits for a person to
/// hand the screen back (TS `SCREEN_WAIT_MS`).
pub const SCREEN_WAIT_MS: u64 = 45_000;
const SCREEN_POLL_MS: u64 = 1_000;

/// A person holds the screen and did not hand it back.
pub const PERSON_HAS_CONTROL: &str = "A person has control of the screen, so this was not performed. File and shell tools still work.";
/// A person used the screen since the bot looked.
pub const PERSON_HANDED_BACK: &str = "A person used the screen and handed it back, so this was not performed. Take a fresh screenshot before continuing.";
/// A takeover hold still has the screen.
pub const DESKTOP_HELD_FOR_TAKEOVER: &str =
    "The user has the screen. File and shell tools still work.";
/// A lesson is recording on this bot's computer.
pub const TEACHING_IN_PROGRESS: &str =
    "Teaching is in progress. Stop teaching before using the computer.";

/// The stored computer row the guard reads: its id,
/// scope and owner, for the teaching check.
async fn stored_computer(ctx: &RunToolContext) -> Option<(String, String, String)> {
    if let Some(computer) = &ctx.computer
        && let Some(ready) = computer.started()
    {
        return Some((
            ready.row.id.clone(),
            ready.row.scope.clone(),
            ready.row.user_id.clone(),
        ));
    }
    sqlx::query_as(
        r#"SELECT c.id, c.scope, c."userId" FROM computers c
           WHERE c."spaceId" = $1 AND (
             EXISTS (SELECT 1 FROM bots b WHERE b."computerId" = c.id
                     AND b.id = $2 AND b."archivedAt" IS NULL)
             OR EXISTS (SELECT 1 FROM bots b WHERE c.scope = 'member'
                     AND c."memberBotId" = b.id AND b.id = $2
                     AND b."archivedAt" IS NULL
                     AND b."conversationMode" = 'private'))
           ORDER BY c."createdAt" DESC LIMIT 1"#,
    )
    .bind(&ctx.run.space_id)
    .bind(&ctx.run.bot_id)
    .fetch_optional(&ctx.deps.pool)
    .await
    .ok()
    .flatten()
}

async fn teaching_active(ctx: &RunToolContext, scope: &str, user_id: &str) -> bool {
    // A member's own computer is held only by that
    // member's lesson (TS `screenBlocked`).
    let found: Option<String> = if scope == "member" {
        sqlx::query_scalar(
            r#"SELECT id FROM taught_skills
               WHERE "spaceId" = $1 AND "botId" = $2 AND status = 'recording' AND "userId" = $3
               LIMIT 1"#,
        )
        .bind(&ctx.run.space_id)
        .bind(&ctx.run.bot_id)
        .bind(user_id)
        .fetch_optional(&ctx.deps.pool)
        .await
        .ok()
        .flatten()
    } else {
        sqlx::query_scalar(
            r#"SELECT id FROM taught_skills
               WHERE "spaceId" = $1 AND "botId" = $2 AND status = 'recording' AND "memberUserId" IS NULL
               LIMIT 1"#,
        )
        .bind(&ctx.run.space_id)
        .bind(&ctx.run.bot_id)
        .fetch_optional(&ctx.deps.pool)
        .await
        .ok()
        .flatten()
    };
    found.is_some()
}

/// Who holds the screen now (TS `readControl`):
/// a person's lease naming this bot, and the
/// computer's control fence.
async fn read_control(ctx: &RunToolContext, computer_id: &str) -> Option<(bool, i64)> {
    let row = rakazo_db::computer_control::computer_control_row(&ctx.deps.pool, computer_id)
        .await
        .ok()
        .flatten()?;
    let held = row.control_holder == "user"
        && row.control_lease_id.is_some()
        && row.control_bot_id.as_deref() == Some(ctx.run.bot_id.as_str());
    Some((held, i64::from(row.control_fence)))
}

/// Whether any screen tool may run now, and why not
/// (TS `screenBlocked`). `look` tools (observe,
/// snapshot) are how the bot catches up, so a owed
/// look never refuses them.
pub async fn screen_blocked(ctx: &RunToolContext, look: bool) -> Option<String> {
    let computer = ctx.computer.as_ref()?;
    if computer.held_for_takeover() {
        return Some(DESKTOP_HELD_FOR_TAKEOVER.to_owned());
    }
    let (computer_id, scope, user_id) = stored_computer(ctx).await?;
    if teaching_active(ctx, &scope, &user_id).await {
        return Some(TEACHING_IN_PROGRESS.to_owned());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(SCREEN_WAIT_MS);
    let mut control = read_control(ctx, &computer_id).await;
    loop {
        if !matches!(control, Some((true, _))) {
            break;
        }
        {
            let mut state = ctx.screen.lock().expect("screen lock");
            state.must_look = true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline || ctx.signal.is_aborted() {
            return Some(PERSON_HAS_CONTROL.to_owned());
        }
        let left = deadline.saturating_duration_since(now);
        tokio::time::sleep(Duration::from_millis(
            SCREEN_POLL_MS.min(left.as_millis() as u64),
        ))
        .await;
        control = read_control(ctx, &computer_id).await;
    }
    if let Some((_, fence)) = control {
        let mut state = ctx.screen.lock().expect("screen lock");
        if state.control_fence.is_some() && state.control_fence != Some(fence) {
            state.must_look = true;
        }
        state.control_fence = Some(fence);
        if !state.must_look || look {
            return None;
        }
        return Some(PERSON_HANDED_BACK.to_owned());
    }
    None
}

/// Whether the screen tools are offered for a run
/// (TOOL-18 T18-1, computed at turn load): the bot's
/// computer is a graphical kind that is available
/// and not the person's own machine, the model sees
/// images, and the computer is not off. TS reads
/// the selected provider's graphical capability;
/// the kind row stands in here (the vision term
/// gates production until model vision resolves).
pub async fn graphical_tools_allowed(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    computer_off: bool,
    model_sees_images: bool,
) -> bool {
    if computer_off || !model_sees_images {
        return false;
    }
    let kind: Option<String> = sqlx::query_scalar(
        r#"SELECT c.kind FROM computers c
           WHERE c."spaceId" = $1 AND (
             EXISTS (SELECT 1 FROM bots b WHERE b."computerId" = c.id
                     AND b.id = $2 AND b."archivedAt" IS NULL)
             OR EXISTS (SELECT 1 FROM bots b WHERE c.scope = 'member'
                     AND c."memberBotId" = b.id AND b.id = $2
                     AND b."archivedAt" IS NULL
                     AND b."conversationMode" = 'private'))
           ORDER BY c."createdAt" DESC LIMIT 1"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten();
    let Some(kind) = kind else {
        return false;
    };
    let capabilities = rakazo_adapters::computer_providers::sandbox_kind_capabilities(&kind);
    capabilities.unavailable != Some(true)
        && !capabilities.runs_on_user_machine
        && rakazo_adapters::computer_providers::descriptor(&kind).is_some()
}
