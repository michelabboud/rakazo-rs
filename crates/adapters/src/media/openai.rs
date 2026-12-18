//! OpenAI Images API service (PAG-15 B1/B2): generations and
//! JSON edits; no video.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use super::images_api::{ImagesApiRequest, ImagesApiUsage, check_media_model_id, image_data_url, request_images_api_image};
use super::{
    Capabilities, ListedPrices, MediaError, MediaProvider, MediaSignal, MediaTransport, Output,
    Prices, SourceImage, UNKNOWN_IMAGE_MICROS, VideoJob, media_base_url,
};

const API: &str = "https://api.openai.com/v1";

struct ModelRates {
    image_micros: i64,
    text_token: Option<f64>,
    image_token: Option<f64>,
    output_token: Option<f64>,
}

fn model_rates(model: &str) -> Option<ModelRates> {
    Some(match model {
        "gpt-image-2" => ModelRates {
            image_micros: 211_000,
            text_token: Some(5.0),
            image_token: Some(8.0),
            output_token: Some(30.0),
        },
        "gpt-image-1" => ModelRates {
            image_micros: 250_000,
            text_token: Some(5.0),
            image_token: Some(10.0),
            output_token: Some(40.0),
        },
        "gpt-image-1-mini" => ModelRates {
            image_micros: 52_000,
            text_token: Some(2.0),
            image_token: Some(2.5),
            output_token: Some(8.0),
        },
        "dall-e-3" => ModelRates {
            image_micros: 40_000,
            text_token: None,
            image_token: None,
            output_token: None,
        },
        "dall-e-2" => ModelRates {
            image_micros: 20_000,
            text_token: None,
            image_token: None,
            output_token: None,
        },
        _ => return None,
    })
}

/// The image models a key's picker offers, newest first
/// (TS `OPENAI_IMAGE_MODELS`; used by MOD-19's picker).
pub const OPENAI_IMAGE_MODELS: [(&str, &str); 3] = [
    ("gpt-image-2", "GPT Image 2"),
    ("gpt-image-1", "GPT Image 1"),
    ("gpt-image-1-mini", "GPT Image 1 Mini"),
];

pub struct OpenAiMediaProvider {
    api_key: String,
    image_model: String,
    base_url: String,
    transport: Arc<dyn MediaTransport>,
}

impl OpenAiMediaProvider {
    pub fn new(
        api_key: impl Into<String>,
        image_model: impl Into<String>,
        base_url: Option<&str>,
        transport: Arc<dyn MediaTransport>,
    ) -> Result<Self, String> {
        let base_url = media_base_url(base_url.unwrap_or(API))?;
        let image_model = image_model.into();
        check_media_model_id(&image_model)?;
        Ok(Self {
            api_key: api_key.into(),
            image_model,
            base_url,
            transport,
        })
    }
}

#[async_trait]
impl MediaProvider for OpenAiMediaProvider {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: true,
            video: false,
            offline: false,
            // DALL·E edits only take uploaded files, not the
            // JSON this adapter sends.
            image_edits: !self.image_model.starts_with("dall-e"),
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: model_rates(&self.image_model)
                .map(|rates| rates.image_micros)
                .unwrap_or(UNKNOWN_IMAGE_MICROS),
            video_micros: 0,
        }
    }

    fn prices_listed(&self) -> Option<ListedPrices> {
        Some(ListedPrices {
            image: model_rates(&self.image_model).is_some(),
            video: false,
        })
    }

    async fn image(
        &self,
        prompt: &str,
        images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        if !images.is_empty() && !self.capabilities().image_edits {
            return Err(MediaError::Code("unsupported"));
        }
        let model = self.image_model.clone();
        let image_count = images.len();
        let cost = move |usage: &ImagesApiUsage| -> Option<i64> {
            let rates = model_rates(&model)?;
            let output_rate = rates.output_token?;
            let input_tokens = usage.input_tokens?;
            let output_tokens = usage.output_tokens?;
            let image_tokens = usage.image_tokens;
            // A partial or inconsistent count would misprice the
            // picture, so it is then charged at its saved price.
            if (image_count > 0 && !image_tokens.is_some_and(|t| t > 0))
                || image_tokens.unwrap_or(0) > input_tokens
            {
                return None;
            }
            let text_tokens = (input_tokens - image_tokens.unwrap_or(0)) as f64;
            let cost = text_tokens * rates.text_token.unwrap_or(0.0)
                + image_tokens.unwrap_or(0) as f64 * rates.image_token.unwrap_or(0.0)
                + output_tokens as f64 * output_rate;
            Some(cost.round() as i64)
        };
        let extra_body = if images.is_empty() {
            None
        } else {
            Some(json!({
                "images": images.iter().map(|image| json!({ "image_url": image_data_url(image) })).collect::<Vec<_>>(),
            }))
        };
        request_images_api_image(
            self.transport.as_ref(),
            &ImagesApiRequest {
                endpoint: format!(
                    "{}/images/{}",
                    self.base_url,
                    if images.is_empty() { "generations" } else { "edits" }
                ),
                api_key: &self.api_key,
                model: &self.image_model,
                prompt,
                extra_body,
                cost_micros: Some(&cost),
            },
            signal,
        )
        .await
    }

    async fn start_video(&self, _prompt: &str, _signal: &MediaSignal) -> Result<VideoJob, MediaError> {
        Err(MediaError::Code("unsupported"))
    }

    async fn poll_video(&self, _id: &str, _signal: &MediaSignal) -> Result<VideoJob, MediaError> {
        Err(MediaError::Code("unsupported"))
    }
}
