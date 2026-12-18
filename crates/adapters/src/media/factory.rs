//! The deployment's configured service (PAG-15 E1): env names
//! are the TS deployment's, so one `.env` drives both stacks.

use std::collections::HashMap;
use std::sync::Arc;

use super::MediaProvider;
use super::fake::FakeMediaProvider;
use super::fal::FalMediaProvider;
use super::openai::OpenAiMediaProvider;
use super::openrouter::OpenRouterMediaProvider;
use super::SafeMediaTransport;

fn trimmed<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// The configured provider, or `None` when disabled/unset.
/// Errors stop the start (TS factory throws).
pub fn create_media_generation_provider(
    env: &HashMap<String, String>,
) -> Result<Option<Arc<dyn MediaProvider>>, String> {
    create_media_generation_provider_with(
        env,
        Arc::new(SafeMediaTransport::new()),
    )
}

pub fn create_media_generation_provider_with(
    env: &HashMap<String, String>,
    transport: Arc<dyn super::MediaTransport>,
) -> Result<Option<Arc<dyn MediaProvider>>, String> {
    let kind = env
        .get("MEDIA_GENERATION_PROVIDER")
        .map(|value| value.trim().to_lowercase());
    let Some(kind) = kind.filter(|kind| !kind.is_empty()) else {
        return Ok(None);
    };
    if kind == "disabled" {
        return Ok(None);
    }
    if kind == "fake" {
        return Ok(Some(Arc::new(FakeMediaProvider)));
    }
    if kind != "fal" && kind != "openai" && kind != "openrouter" {
        return Err("Unknown media generation provider".to_owned());
    }
    let api_key = trimmed(env, "MEDIA_GENERATION_API_KEY");
    let image_model = trimmed(env, "MEDIA_GENERATION_IMAGE_MODEL").map(str::to_owned);
    let video_model = trimmed(env, "MEDIA_GENERATION_VIDEO_MODEL").map(str::to_owned);
    // Blank means the provider's own default, so one provider's
    // URL never reaches another.
    let base_url = trimmed(env, "MEDIA_GENERATION_BASE_URL").map(str::to_owned);
    if api_key.is_none() || (image_model.is_none() && video_model.is_none()) {
        return Err("Media generation requires credentials and at least one model".to_owned());
    }
    let api_key = api_key.expect("checked above");
    if kind == "openai" {
        if video_model.is_some() || image_model.is_none() {
            return Err(
                "This media generation provider makes images only; set an image model"
                    .to_owned(),
            );
        }
        return Ok(Some(Arc::new(OpenAiMediaProvider::new(
            api_key,
            image_model.expect("checked above"),
            base_url.as_deref(),
            transport,
        )?)));
    }
    if kind == "openrouter" {
        return Ok(Some(Arc::new(OpenRouterMediaProvider::new(
            api_key,
            image_model,
            video_model,
            false,
            base_url.as_deref(),
            transport,
        )?)));
    }
    Ok(Some(Arc::new(FalMediaProvider::new(
        api_key,
        base_url.as_deref(),
        image_model,
        video_model,
        transport,
    )?)))
}
