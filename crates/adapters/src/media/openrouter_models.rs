//! OpenRouter's public media model catalogs (PAG-15 C6): kept
//! for an hour, equal reads joined, a failed read not kept.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::images_api::is_media_model_id;
use super::{MediaHttpRequest, MediaSignal, MediaTransport};

pub const VIDEO_SECONDS: i64 = 4;

const API: &str = "https://openrouter.ai/api/v1";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 2_000_000;
const FRESH: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, PartialEq)]
pub struct MediaModelOption {
    pub id: String,
    pub label: String,
    /// Images only: whether the model takes pictures in.
    pub accepts_images: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaCatalogKind {
    Images,
    Video,
}

type CatalogCache = HashMap<MediaCatalogKind, (Instant, Vec<MediaModelOption>)>;

fn cache() -> &'static Mutex<CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn makes_from_prompt_images(entry: &Value) -> Option<(String, String, bool)> {
    let id = entry.get("id")?.as_str()?;
    if !is_media_model_id(id) {
        return None;
    }
    let name = entry.get("name")?.as_str()?;
    if name.is_empty() || name.chars().map(char::len_utf16).sum::<usize>() > 200 {
        return None;
    }
    let architecture = entry.get("architecture")?;
    let inputs = architecture.get("input_modalities")?.as_array()?;
    let outputs = architecture.get("output_modalities")?.as_array()?;
    let has = |list: &[Value], wanted: &str| list.iter().any(|v| v.as_str() == Some(wanted));
    if !has(inputs, "text") || !has(outputs, "image") {
        return None;
    }
    Some((id.to_owned(), name.to_owned(), has(inputs, "image")))
}

fn makes_from_prompt_video(entry: &Value) -> Option<(String, String)> {
    let id = entry.get("id")?.as_str()?;
    if !is_media_model_id(id) {
        return None;
    }
    let name = entry.get("name")?.as_str()?;
    if name.is_empty() || name.chars().map(char::len_utf16).sum::<usize>() > 200 {
        return None;
    }
    let durations = entry.get("supported_durations")?;
    if durations.is_null() {
        return None;
    }
    let durations = durations.as_array()?;
    if !durations
        .iter()
        .any(|d| d.as_i64() == Some(VIDEO_SECONDS) || d.as_f64() == Some(4.0))
    {
        return None;
    }
    Some((id.to_owned(), name.to_owned()))
}

/// The public image or video catalog. `now` is the caller's
/// clock so tests can age the cache (TS `Date.now()`).
pub async fn open_router_media_models(
    kind: MediaCatalogKind,
    transport: &dyn MediaTransport,
    now: Instant,
) -> Result<Vec<MediaModelOption>, String> {
    {
        let cache = cache().lock().expect("catalog cache");
        if let Some((at, models)) = cache.get(&kind)
            && now.duration_since(*at) < FRESH
        {
            return Ok(models.clone());
        }
    }
    let path = match kind {
        MediaCatalogKind::Images => "images/models",
        MediaCatalogKind::Video => "videos/models",
    };
    let signal = MediaSignal::new();
    let response = transport
        .send(
            MediaHttpRequest {
                method: "GET",
                url: format!("{API}/{path}"),
                headers: Vec::new(),
                body: None,
            },
            TIMEOUT,
            MAX_BYTES,
            &signal,
        )
        .await
        .map_err(|_| "media model catalog read failed".to_owned())?;
    if !(200..300).contains(&response.status) {
        return Err(format!("Media model catalog answered {}", response.status));
    }
    let body: Value =
        serde_json::from_slice(&response.body).map_err(|_| "media model catalog read failed".to_owned())?;
    let Some(data) = body.get("data").and_then(Value::as_array) else {
        return Err("media model catalog read failed".to_owned());
    };
    let models: Vec<MediaModelOption> = data
        .iter()
        .filter_map(|entry| match kind {
            MediaCatalogKind::Images => makes_from_prompt_images(entry).map(|(id, label, accepts)| MediaModelOption {
                id,
                label,
                accepts_images: Some(accepts),
            }),
            MediaCatalogKind::Video => makes_from_prompt_video(entry).map(|(id, label)| MediaModelOption {
                id,
                label,
                accepts_images: None,
            }),
        })
        .collect();
    cache()
        .lock()
        .expect("catalog cache")
        .insert(kind, (now, models.clone()));
    Ok(models)
}

/// Forget every cached catalog (TS test hook).
pub fn clear_open_router_media_models_for_test() {
    cache().lock().expect("catalog cache").clear();
}
