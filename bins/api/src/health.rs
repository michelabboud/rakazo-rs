//! TS source: ~/projects/rakazo/apps/api/src/http/health.ts
//! (`healthRoutes`, `databaseProbe`, `DATABASE_CHECK_TIMEOUT_MS` = 1500).
//! `/health` is public liveness with a constant body. `/ready` probes the
//! database with the same 1500 ms deadline and shapes as TS:
//! `{ok, degraded}` plus `database: "unreachable"` when the probe fails.
//! TODO(wave-5+): `/internal/health`, the recently-healthy shortcut and the
//! secret-store `degraded` signal arrive with their subsystems. With no
//! `DATABASE_URL` configured this port answers the degraded shape instead of
//! TS's no-probe `ok:true`, so a misconfigured deploy is visible.

use std::time::Duration;

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use sqlx::PgPool;

use crate::app::AppState;

/// TS `DATABASE_CHECK_TIMEOUT_MS`.
pub const DATABASE_CHECK_TIMEOUT_MS: u64 = 1500;

/// TS `databaseProbe` check: `SET LOCAL statement_timeout = 1500` then
/// `SELECT 1`, so a stuck probe ends on the server too.
async fn probe(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = 1500")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT 1").execute(&mut *tx).await?;
    tx.commit().await
}

#[derive(Debug, Serialize)]
pub struct ReadyBody {
    pub ok: bool,
    pub degraded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<&'static str>,
}

/// GET /health — TS `c.json({ ok: true })`, always.
pub async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

/// GET /ready — TS shape: `{ok, degraded, database?: "unreachable"}`,
/// 200 when ok, 503 otherwise.
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<ReadyBody>) {
    let Some(pool) = &state.pool else {
        // No (usable) database configured: degraded shape.
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyBody {
                ok: false,
                degraded: state.database_url.is_none(),
                database: Some("unreachable"),
            }),
        );
    };
    let outcome = tokio::time::timeout(
        Duration::from_millis(DATABASE_CHECK_TIMEOUT_MS),
        probe(pool),
    )
    .await;
    match outcome {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(ReadyBody {
                ok: true,
                degraded: false,
                database: None,
            }),
        ),
        Ok(Err(_)) | Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ReadyBody {
                ok: false,
                degraded: false,
                database: Some("unreachable"),
            }),
        ),
    }
}
