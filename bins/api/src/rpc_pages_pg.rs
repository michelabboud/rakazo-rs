//! The pages mount over Postgres (PAG-1): the same twenty
//! routes as the seeded memory router, with the five
//! library procedures (list, get, rename, pin, remove)
//! over the real tables and the rest answering
//! not-connected instead of seeded data. The memory router
//! keeps serving memory mode; `app.rs` chooses by store
//! kind. TS source: `apps/api/src/routes/pages.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::post;
use axum::{Router, middleware};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::pages_pg::{PagesPgState, apps, ask, listing, mutations, run_pg};
use crate::rpc::RpcError;

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, auth_secret: Option<String>, web_origin: String) -> Router {
    build_router(PagesPgState::new(pool, auth_secret, web_origin), None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: PagesPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: PagesPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/pages/list", post(listing::list_h))
        .route("/rpc/pages/get", post(listing::get_h))
        .route("/rpc/pages/rename", post(mutations::rename_h))
        .route("/rpc/pages/setVisibility", post(not_connected_h))
        .route("/rpc/pages/pin", post(mutations::pin_h))
        .route("/rpc/pages/remove", post(mutations::remove_h))
        .route("/rpc/pages/readSource", post(not_connected_h))
        .route("/rpc/pages/followSource", post(not_connected_h))
        .route("/rpc/pages/ask", post(ask::ask_rpc_h))
        .route("/rpc/pageReviews/get", post(not_connected_h))
        .route("/rpc/pageReviews/grants", post(not_connected_h))
        .route("/rpc/pageReviews/grant", post(not_connected_h))
        .route("/rpc/pageReviews/revoke", post(not_connected_h))
        .route("/rpc/pageReviews/comment", post(not_connected_h))
        .route("/rpc/pageReviews/resolve", post(not_connected_h))
        .route("/rpc/pageReviews/askRevision", post(not_connected_h))
        .route("/rpc/pageReviews/publish", post(not_connected_h))
        .route("/rpc/pageReviews/saveState", post(not_connected_h))
        .route("/rpc/pageReviews/image", post(not_connected_h))
        .route("/rpc/pageApps/install", post(apps::install_h))
        .route("/rpc/pageApps/remove", post(apps::remove_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

async fn not_connected_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&state, &actor, &body, |_state, _actor, _input| async {
        Err(RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "This procedure is not connected yet".to_string(),
            status: 503,
        })
    })
    .await
}
