//! OpenRouter service (PAG-15 C1–C5): images through
//! `POST /images`, four-second videos through the async job
//! API, bytes from the job's own content endpoint.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_BYTES;
use serde_json::{Value, json};

use super::images_api::{
    ImagesApiRequest, ImagesApiUsage, check_media_model_id, image_data_url,
    request_images_api_image,
};
use super::openrouter_models::{MediaCatalogKind, VIDEO_SECONDS, open_router_media_models};
use super::{
    Capabilities, ListedPrices, MediaError, MediaHttpRequest, MediaProvider, MediaSignal,
    MediaTransport, Output, Prices, SourceImage, UNKNOWN_IMAGE_MICROS, UNKNOWN_VIDEO_MICROS,
    VideoJob, map_transport_error, media_base_url, media_http_error, validate_generated,
    validate_prompt,
};

const API: &str = "https://openrouter.ai/api/v1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_JSON_BYTES: usize = 100_000;

fn image_micros(model: &str) -> Option<i64> {
    Some(match model {
        "openai/gpt-image-2" => 211_000,
        "openai/gpt-image-1" => 250_000,
        "openai/gpt-image-1-mini" => 52_000,
        "google/gemini-2.5-flash-image" => 40_000,
        _ => return None,
    })
}

fn video_micros(model: &str) -> Option<i64> {
    Some(match model {
        "google/veo-3.1-lite" => 320_000,
        "google/veo-3.1-fast" => 480_000,
        "google/veo-3.1" => 1_600_000,
        _ => return None,
    })
}

fn job_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= 200
        && id.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub struct OpenRouterMediaProvider {
    api_key: String,
    image_model: Option<String>,
    video_model: Option<String>,
    zero_data_retention: bool,
    base_url: String,
    custom_base: bool,
    transport: Arc<dyn MediaTransport>,
}

impl OpenRouterMediaProvider {
    pub fn new(
        api_key: impl Into<String>,
        image_model: Option<String>,
        video_model: Option<String>,
        zero_data_retention: bool,
        base_url: Option<&str>,
        transport: Arc<dyn MediaTransport>,
    ) -> Result<Self, String> {
        let custom_base = base_url.is_some();
        let base_url = media_base_url(base_url.unwrap_or(API))?;
        for model in [&image_model, &video_model].into_iter().flatten() {
            check_media_model_id(model)?;
        }
        Ok(Self {
            api_key: api_key.into(),
            image_model,
            video_model,
            zero_data_retention,
            base_url,
            custom_base,
            transport,
        })
    }

    fn routing(&self) -> Value {
        if self.zero_data_retention {
            json!({ "provider": { "zdr": true } })
        } else {
            json!({})
        }
    }

    async fn request(
        &self,
        path: &str,
        body: Option<&Value>,
        signal: &MediaSignal,
    ) -> Result<Value, MediaError> {
        signal.check()?;
        let merged_body = body.map(|value| {
            let mut merged = self.routing();
            if let (Some(slot), Some(extra)) = (merged.as_object_mut(), value.as_object()) {
                for (key, item) in extra {
                    slot.insert(key.clone(), item.clone());
                }
            }
            merged
        });
        let mut headers = vec![(
            "Authorization".to_owned(),
            format!("Bearer {}", self.api_key),
        )];
        if merged_body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let response = self
            .transport
            .send(
                MediaHttpRequest {
                    method: if merged_body.is_some() { "POST" } else { "GET" },
                    url: format!("{}{path}", self.base_url),
                    headers,
                    body: merged_body.map(|v| serde_json::to_vec(&v).expect("or body")),
                },
                REQUEST_TIMEOUT,
                MAX_JSON_BYTES,
                signal,
            )
            .await
            .map_err(|err| map_transport_error(err, signal))?;
        if !(200..300).contains(&response.status) {
            return Err(media_http_error(response.status));
        }
        serde_json::from_slice(&response.body).map_err(|_| MediaError::provider_failure())
    }

    fn job(body: &Value) -> Result<VideoJob, MediaError> {
        let id = body
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| job_id_ok(id))
            .ok_or_else(MediaError::provider_failure)?
            .to_owned();
        let status = body
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(MediaError::provider_failure)?;
        let progress = body.get("progress").and_then(Value::as_f64).filter(|p| {
            (0.0..=100.0).contains(p)
        });
        Ok(match status {
            "pending" => VideoJob::Queued { id, progress },
            "in_progress" => VideoJob::Running { id, progress },
            "completed" => VideoJob::Completed {
                id,
                output: Output {
                    bytes: Vec::new(),
                    mime: "video/mp4",
                    cost_micros: None,
                },
            },
            "failed" | "cancelled" | "expired" => VideoJob::Failed { id },
            _ => return Err(MediaError::provider_failure()),
        })
    }

    async fn content(&self, id: &str, signal: &MediaSignal) -> Result<Vec<u8>, MediaError> {
        signal.check()?;
        let response = self
            .transport
            .send(
                MediaHttpRequest {
                    method: "GET",
                    url: format!("{}/videos/{id}/content?index=0", self.base_url),
                    headers: vec![(
                        "Authorization".to_owned(),
                        format!("Bearer {}", self.api_key),
                    )],
                    body: None,
                },
                DOWNLOAD_TIMEOUT,
                ATTACHMENT_MAX_BYTES,
                signal,
            )
            .await
            .map_err(|err| map_transport_error(err, signal))?;
        if !(200..300).contains(&response.status) {
            return Err(media_http_error(response.status));
        }
        let content_type = response
            .content_type
            .as_deref()
            .map(|ct| ct.split(';').next().unwrap_or("").trim().to_lowercase());
        if content_type.as_deref() != Some("video/mp4") {
            return Err(MediaError::provider_failure());
        }
        Ok(response.body)
    }
}

#[async_trait]
impl MediaProvider for OpenRouterMediaProvider {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: self.image_model.is_some(),
            video: self.video_model.is_some(),
            offline: false,
            image_edits: self.image_model.is_some(),
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: self
                .image_model
                .as_deref()
                .and_then(image_micros)
                .unwrap_or(UNKNOWN_IMAGE_MICROS),
            video_micros: self
                .video_model
                .as_deref()
                .and_then(video_micros)
                .unwrap_or(UNKNOWN_VIDEO_MICROS),
        }
    }

    fn prices_listed(&self) -> Option<ListedPrices> {
        Some(ListedPrices {
            image: self.image_model.as_deref().is_some_and(|m| image_micros(m).is_some()),
            video: self.video_model.as_deref().is_some_and(|m| video_micros(m).is_some()),
        })
    }

    async fn accepts_image_edits(&self) -> bool {
        let Some(model) = self.image_model.clone() else {
            return false;
        };
        if self.custom_base {
            return true;
        }
        let listed = open_router_media_models(
            MediaCatalogKind::Images,
            self.transport.as_ref(),
            Instant::now(),
        )
        .await
        .ok();
        listed
            .as_ref()
            .and_then(|entries| entries.iter().find(|entry| entry.id == model))
            .and_then(|entry| entry.accepts_images)
            .unwrap_or(true)
    }

    async fn image(
        &self,
        prompt: &str,
        images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        let Some(model) = self.image_model.clone() else {
            return Err(MediaError::Code("unsupported"));
        };
        let mut extra = self.routing();
        if !images.is_empty() {
            extra.as_object_mut().expect("routing object").insert(
                "input_references".to_owned(),
                json!(images
                    .iter()
                    .map(|image| json!({
                        "type": "image_url",
                        "image_url": { "url": image_data_url(image) },
                    }))
                    .collect::<Vec<_>>()),
            );
        }
        let cost = |usage: &ImagesApiUsage| -> Option<i64> {
            usage.cost.map(|cost| (cost * 1_000_000.0).round() as i64)
        };
        request_images_api_image(
            self.transport.as_ref(),
            &ImagesApiRequest {
                endpoint: format!("{}/images", self.base_url),
                api_key: &self.api_key,
                model: &model,
                prompt,
                extra_body: Some(extra),
                cost_micros: Some(&cost),
            },
            signal,
        )
        .await
    }

    async fn start_video(
        &self,
        prompt: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        let Some(model) = self.video_model.clone() else {
            return Err(MediaError::Code("unsupported"));
        };
        let prompt = validate_prompt(prompt)?;
        let body = self.request(
            "/videos",
            Some(&json!({
                "model": model,
                "prompt": prompt,
                "duration": VIDEO_SECONDS,
            })),
            signal,
        )
        .await?;
        let job = Self::job(&body)?;
        // A job finished at submit is downloaded by the first poll.
        Ok(match job {
            VideoJob::Completed { id, .. } => VideoJob::Running {
                id,
                progress: None,
            },
            other => other,
        })
    }

    async fn poll_video(&self, id: &str, signal: &MediaSignal) -> Result<VideoJob, MediaError> {
        if !job_id_ok(id) {
            return Err(MediaError::Code("invalid_input"));
        }
        let body = self.request(&format!("/videos/{id}"), None, signal).await?;
        let job = Self::job(&body)?;
        if job.id() != id {
            return Err(MediaError::provider_failure());
        }
        if !matches!(job, VideoJob::Completed { .. }) {
            return Ok(job);
        }
        let cost_micros = body
            .get("usage")
            .and_then(|usage| usage.get("cost"))
            .and_then(Value::as_f64)
            .filter(|cost| *cost >= 0.0)
            .map(|cost| (cost * 1_000_000.0).round() as i64);
        let bytes = self.content(id, signal).await?;
        validate_generated(bytes.len(), "video/mp4", true)?;
        Ok(VideoJob::Completed {
            id: id.to_owned(),
            output: Output {
                bytes,
                mime: "video/mp4",
                cost_micros,
            },
        })
    }
}
