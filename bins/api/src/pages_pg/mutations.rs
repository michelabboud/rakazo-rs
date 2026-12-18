//! `pages.rename`, `pages.pin`, and `pages.remove` over
//! Postgres (PAG-1). TS `renamePage`, `pinPage`, and
//! `removePage` in `apps/api/src/content/pages.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use rakazo_contracts::artifacts::{OkOutput, PageIdOnlyInput, PagePinInput, PageRenameInput};
use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::pages::{PinOutcome, pin_page, remove_page, rename_page, signal_page, signal_page_users};
use serde_json::Value;

use super::{PagesPgState, isolation_not_found, parse, run_pg, storage_error, summary_dto, to_value};
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_pages2::normalize_title;

/// `POST /rpc/pages/rename` (TS `pages.rename`).
pub(crate) async fn rename_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |state, actor, input| async move {
        rename(&state, &actor, &input).await
    })
    .await
}

async fn rename(state: &PagesPgState, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
    let parsed: PageRenameInput = parse(input, "pages.rename")?;
    let title = normalize_title(&parsed.title)?;
    let summary = rename_page(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        parsed.page_id.as_str(),
        &title,
    )
    .await
    .map_err(|_| storage_error())?
    .ok_or_else(isolation_not_found)?;
    signal_page(&state.pool, parsed.page_id.as_str(), &[]).await;
    Ok(to_value(summary_dto(&summary)?))
}

/// `POST /rpc/pages/pin` (TS `pages.pin`).
pub(crate) async fn pin_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |state, actor, input| async move {
        pin(&state, &actor, &input).await
    })
    .await
}

async fn pin(state: &PagesPgState, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
    let parsed: PagePinInput = parse(input, "pages.pin")?;
    let outcome = pin_page(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        parsed.page_id.as_str(),
        parsed.pinned,
    )
    .await
    .map_err(|_| storage_error())?;
    match outcome {
        PinOutcome::Done {
            summary,
            page_changed,
            pins_changed,
        } => {
            if page_changed {
                signal_page(&state.pool, parsed.page_id.as_str(), &[]).await;
            }
            if pins_changed {
                rakazo_db::space_changes::publish(
                    &state.pool,
                    actor.space_id.as_str(),
                    SpaceChangeKind::Pins,
                )
                .await;
            }
            Ok(to_value(summary_dto(&summary)?))
        }
        PinOutcome::LimitReached => Err(RpcError::bad_request(
            "At most 200 sidebar pins are allowed",
        )),
        PinOutcome::PageGone => Err(isolation_not_found()),
    }
}

/// `POST /rpc/pages/remove` (TS `pages.remove`): the page
/// leaves, then its pictures leave the artifact store and
/// its people hear of it. The sealed share row is gone with
/// the page row, so no store entry survives to forget.
pub(crate) async fn remove_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |state, actor, input| async move {
        remove(&state, &actor, &input).await
    })
    .await
}

async fn remove(state: &PagesPgState, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
    let parsed: PageIdOnlyInput = parse(input, "pages.remove")?;
    let removed = remove_page(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        parsed.page_id.as_str(),
    )
    .await
    .map_err(|_| storage_error())?
    .ok_or_else(isolation_not_found)?;
    for key in &removed.image_storage_keys {
        state
            .artifacts
            .remove_bytes(actor.space_id.as_str(), key)
            .await;
    }
    let mut recipients = vec![actor.user_id.as_str().to_owned()];
    recipients.extend(removed.reviewer_user_ids.iter().cloned());
    signal_page_users(&state.pool, &recipients).await;
    Ok(to_value(OkOutput { ok: true }))
}
