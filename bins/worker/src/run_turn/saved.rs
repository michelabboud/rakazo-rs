//! Saved-turn storage glue (TOOL-10 step 5): load the
//! checkpoint text for a resuming turn and stamp the
//! executor's occurrence assignments into a capture
//! before it is stored (TS `saveTurnCheckpoint`).

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use serde_json::Value;
use sqlx::PgPool;

/// A captured checkpoint serializer (loop-built, lazy).
pub type Serializer = Arc<dyn Fn() -> String + Send + Sync>;

/// Load the saved turn text for a run, if one is stored.
pub async fn load_saved(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    space_id: &str,
) -> Result<Option<String>, String> {
    let state = rakazo_db::run_turns::load(pool, ring, run_id, space_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(state.checkpoint)
}

/// Stamp `effectOccurrences` into the captured JSON
/// (TS `saveTurnCheckpoint`). Unparseable captures pass
/// through unchanged (the loop only builds valid JSON).
pub fn inject_occurrences(blob: &str, occurrences: &[Value]) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(blob) else {
        return blob.to_owned();
    };
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "effectOccurrences".to_owned(),
            Value::Array(occurrences.to_vec()),
        );
    }
    serde_json::to_string(&value).unwrap_or_else(|_| blob.to_owned())
}

/// The occurrence entries a saved blob carries, for
/// executor restore. Best-effort: unparseable blobs and
/// missing fields yield nothing (the loop's own restore
/// validation decides whether the checkpoint is usable).
pub fn occurrences_in(blob: &str) -> Vec<Value> {
    let Ok(value) = serde_json::from_str::<Value>(blob) else {
        return Vec::new();
    };
    value
        .get("effectOccurrences")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}
