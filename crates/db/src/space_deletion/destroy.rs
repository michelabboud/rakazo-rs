//! Destroying one bot of a claimed space (ORG-7 D6 =
//! ORG-22 D4-D8): the row transaction itself lives in
//! `crate::bot_lifecycle::destroy_bot_rows` (shared with
//! `bots/remove`); this module keeps the outcome type
//! and the claimed-space delegate. The caller destroys
//! the dedicated sandbox first (strict teardown) and
//! runs the after-effects (memory purge, meeting
//! retirements, screen releases) afterwards.

use sqlx::PgPool;

use super::{ClaimedBot, SpaceDeletionError, SpaceDeletionResult};
use crate::bot_lifecycle::{LifecycleBot, LifecycleError};
use crate::groups::MemoryTarget;
use crate::row_cascade::PageShareSecret;
use crate::run_teardown::StoppedWork;

/// What destroying one bot left for after-effects:
/// stored files, share secrets, dissolved groups, the
/// cancelled runs' computer uses, and the conversations
/// whose memory a purge targets (the MEM-8 seam).
#[derive(Clone, Debug, Default)]
pub struct DestroyedBot {
    pub artifact_keys: Vec<String>,
    pub page_share_secrets: Vec<PageShareSecret>,
    pub removed_group_ids: Vec<String>,
    pub stopped: StoppedWork,
    pub memories: Vec<MemoryTarget>,
    pub already_removed: bool,
    /// Member computers retired in the transaction, for
    /// their after-commit cleanup (ORG-22 D10).
    pub retired_computers: Vec<crate::member_computers::Retired>,
}

/// Destroy one bot of a claimed space (see the module
/// docs). A bot another removal already took is
/// `already_removed`, never an error.
pub async fn destroy_bot(
    pool: &PgPool,
    bot: &ClaimedBot,
    actor_user_id: &str,
    delete_memories: bool,
) -> SpaceDeletionResult<DestroyedBot> {
    let lifecycle = LifecycleBot {
        id: bot.id.clone(),
        space_id: bot.space_id.clone(),
        user_id: bot.user_id.clone(),
        name: bot.name.clone(),
        archived_at: bot.archived_at,
        computer_id: bot.computer_id.clone(),
        webhook_secret_id: bot.webhook_secret_id.clone(),
    };
    crate::bot_lifecycle::destroy_bot_rows(pool, &lifecycle, actor_user_id, delete_memories)
        .await
        .map_err(|error| match error {
            LifecycleError::Database(inner) => SpaceDeletionError::Database(inner),
            LifecycleError::ComputerLimit(limit) => SpaceDeletionError::Database(
                sqlx::Error::Configuration(Box::new(std::io::Error::other(format!(
                    "computer limit {limit} reached"
                )))),
            ),
        })
}
