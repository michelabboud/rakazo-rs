//! The runtime steering claim callback (TOOL-10
//! T10-19..T10-24): durable rows claimed into the live
//! turn through `rakazo_db::steering`, mapped to the
//! adapters' steering message shape. Images are not
//! carried yet (initial-prompt path only discovers them
//! through history); text forms are the loop's job.

use std::sync::Arc;

use rakazo_adapters::agent_runtime::{
    AgentSteeringMessage, SteeringClaim, SteeringOrigin as RuntimeOrigin,
};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::steering::{ClaimSteering, SteeringOrigin as DbOrigin, claim};
use sqlx::PgPool;

fn map_origin(origin: DbOrigin) -> RuntimeOrigin {
    match origin {
        DbOrigin::User => RuntimeOrigin::User,
        DbOrigin::Member => RuntimeOrigin::Member,
        DbOrigin::Messaging => RuntimeOrigin::Messaging,
        DbOrigin::Webhook => RuntimeOrigin::Webhook,
        DbOrigin::Routine => RuntimeOrigin::Routine,
    }
}

/// Build the claim callback for one run's turn. Claim
/// failures log and yield nothing rather than failing the
/// turn (the persisted claim event is the durable record;
/// a missed claim retries at the next boundary).
#[allow(clippy::too_many_arguments)]
pub fn claim_callback(
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    thread_id: String,
    bot_id: String,
    run_id: String,
    lease_owner: String,
    lease_fence: i32,
) -> SteeringClaim {
    Arc::new(move |seen_ids| {
        let pool = pool.clone();
        let ring = ring.clone();
        let thread_id = thread_id.clone();
        let bot_id = bot_id.clone();
        let run_id = run_id.clone();
        let lease_owner = lease_owner.clone();
        Box::pin(async move {
            let mut tx = match pool.begin().await {
                Ok(tx) => tx,
                Err(error) => {
                    tracing::warn!(%error, run_id, "steering claim begin failed");
                    return Vec::new();
                }
            };
            let claimed = claim(
                &mut tx,
                ring.as_ref(),
                &ClaimSteering {
                    thread_id: &thread_id,
                    bot_id: &bot_id,
                    run_id: &run_id,
                    lease_owner: &lease_owner,
                    lease_fence,
                    seen_ids: &seen_ids,
                },
            )
            .await;
            match claimed {
                Ok(rows) => {
                    if let Err(error) = tx.commit().await {
                        tracing::warn!(%error, run_id, "steering claim commit failed");
                        return Vec::new();
                    }
                    rows.into_iter()
                        .map(|row| AgentSteeringMessage {
                            id: row.id,
                            message_id: row.message_id,
                            text: row.text,
                            origin: Some(map_origin(row.origin)),
                            history_text: None,
                            images: None,
                            image_file_fallback: None,
                        })
                        .collect()
                }
                Err(error) => {
                    tracing::warn!(error = %error, run_id, "steering claim failed");
                    Vec::new()
                }
            }
        })
    })
}
