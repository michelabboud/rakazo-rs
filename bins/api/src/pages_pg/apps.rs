//! `pageApps.install` and `pageApps.remove` over Postgres
//! (PAG-9). TS `installPageApp` and `removePageApp` in
//! `apps/api/src/content/page-apps.ts`; the session the
//! install binds to is the call's own (N5).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use rakazo_contracts::artifacts::{
    OkOutput, PageAbility, PageAppInstall, PageAppInstallInput, PageAppRemoveInput,
    PageIconColor,
};
use rakazo_db::pages::apps::{InstallOutcome, install_app, remove_app};
use serde_json::{Value, json};

use super::{PagesPgState, isolation_not_found, parse, storage_error, to_value};
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{envelope_input, require_actor};

fn error_response(err: RpcError, no_store: bool) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response();
    if no_store {
        response.headers_mut().insert(
            "cache-control",
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    response
}

/// The stored colour word as the wire enum; an unknown
/// colour is null (TS `PageIconColorSchema.safeParse`).
fn wire_color(stored: &Option<String>) -> Option<PageIconColor> {
    match stored.as_deref() {
        Some("blue") => Some(PageIconColor::Blue),
        Some("indigo") => Some(PageIconColor::Indigo),
        Some("purple") => Some(PageIconColor::Purple),
        Some("pink") => Some(PageIconColor::Pink),
        Some("red") => Some(PageIconColor::Red),
        Some("orange") => Some(PageIconColor::Orange),
        Some("yellow") => Some(PageIconColor::Yellow),
        Some("green") => Some(PageIconColor::Green),
        Some("teal") => Some(PageIconColor::Teal),
        Some("gray") => Some(PageIconColor::Gray),
        _ => None,
    }
}

fn ability_word(ability: &PageAbility) -> &'static str {
    match ability {
        PageAbility::Ask => "ask",
        PageAbility::Notify => "notify",
    }
}

/// `POST /rpc/pageApps/install` (TS `pageApps.install`):
/// the token shows once, in this answer only, uncacheable.
pub(crate) async fn install_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let ctx = actor.as_ref().map(|Extension(ctx)| ctx.clone());
        let actor = require_actor(&actor)?;
        let input: Value = envelope_input(&body)?;
        let parsed: PageAppInstallInput = parse(&input, "pageApps.install")?;
        let token_seed = rakazo_auth::generate_session_token().map_err(|_| storage_error())?;
        let token = format!("rkpa_{token_seed}");
        let asked: Vec<String> = parsed
            .abilities
            .iter()
            .map(|ability| ability_word(ability).to_string())
            .collect();
        let session_id = ctx.as_ref().and_then(|ctx| ctx.session_id.clone());
        match install_app(
            &state.pool,
            actor.user_id.as_str(),
            actor.space_id.as_str(),
            parsed.page_id.as_str(),
            session_id.as_deref(),
            &asked,
            &token,
        )
        .await
        .map_err(|_| storage_error())?
        {
            InstallOutcome::Installed(app) => {
                let app_id = rakazo_contracts::ids::Id::new(app.app_id)
                    .map_err(|_| storage_error())?;
                Ok(PageAppInstall {
                    app_id,
                    token,
                    title: app.title,
                    icon: app.icon,
                    icon_color: wire_color(&app.icon_color),
                })
            }
            InstallOutcome::PageGone => Err(isolation_not_found()),
            InstallOutcome::TooMany => Err(RpcError {
                code: "TOO_MANY_PAGE_APPS",
                message: format!(
                    "You can install up to {} page apps",
                    rakazo_db::pages::apps::MAX_APPS_PER_USER
                ),
                status: 409,
            }),
        }
    }
    .await;
    match result {
        Ok(install) => {
            let mut response = Json(json!({ "json": to_value(install) })).into_response();
            response.headers_mut().insert(
                "cache-control",
                axum::http::HeaderValue::from_static("no-store"),
            );
            response
        }
        Err(err) => error_response(err, true),
    }
}

/// `POST /rpc/pageApps/remove` (TS `pageApps.remove`):
/// deleting a stranger's app deletes nothing, and the
/// answer still reads ok (N7).
pub(crate) async fn remove_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let actor = require_actor(&actor)?;
        let input = envelope_input(&body)?;
        let parsed: PageAppRemoveInput = parse(&input, "pageApps.remove")?;
        remove_app(&state.pool, actor.user_id.as_str(), parsed.app_id.as_str())
            .await
            .map_err(|_| storage_error())?;
        Ok(to_value(OkOutput { ok: true }))
    }
    .await;
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err, false),
    }
}
