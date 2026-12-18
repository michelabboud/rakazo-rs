//! fal queue service (PAG-15 F1–F4): submit, wait by polling,
//! download the result from its untrusted URL.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_BYTES;
use serde_json::{Value, json};

use super::{
    Capabilities, ListedPrices, MediaError, MediaHttpRequest, MediaProvider, MediaSignal,
    MediaTransport, Output, Prices, SourceImage, UNKNOWN_VIDEO_MICROS, UNKNOWN_IMAGE_MICROS,
    VideoJob, map_transport_error, media_base_url, media_http_error, validate_generated,
    validate_prompt,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_DEADLINE: Duration = Duration::from_secs(180);
const MAX_JSON_BYTES: usize = 100_000;

pub struct FalMediaProvider {
    api_key: String,
    base_url: String,
    image_model: Option<String>,
    video_model: Option<String>,
    transport: std::sync::Arc<dyn MediaTransport>,
}

fn fal_model_ok(model: &str) -> bool {
    // TS: /^[a-zA-Z0-9_-][a-zA-Z0-9_.-]*(?:\/[a-zA-Z0-9_-][a-zA-Z0-9_.-]*)+$/
    let segment_ok = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    };
    let mut segments = model.split('/');
    segment_ok(segments.next().unwrap_or_default())
        && segments.next().is_some()
        && segments.all(segment_ok)
        && !model.starts_with('/')
}

impl FalMediaProvider {
    pub fn new(
        api_key: impl Into<String>,
        base_url: Option<&str>,
        image_model: Option<String>,
        video_model: Option<String>,
        transport: std::sync::Arc<dyn MediaTransport>,
    ) -> Result<Self, String> {
        let base_url = media_base_url(base_url.unwrap_or("https://queue.fal.run"))?;
        for model in [&image_model, &video_model].into_iter().flatten() {
            if !fal_model_ok(model) {
                return Err("Invalid media model endpoint".to_owned());
            }
        }
        Ok(Self {
            api_key: api_key.into(),
            base_url,
            image_model,
            video_model,
            transport,
        })
    }

    fn path(&self, raw: &str) -> Result<String, MediaError> {
        let base = reqwest::Url::parse(&format!("{}/", self.base_url.trim_end_matches('/')))
            .map_err(|_| MediaError::provider_failure())?;
        let url = base
            .join(raw)
            .map_err(|_| MediaError::provider_failure())?;
        let same_origin = url.origin() == base.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none();
        let under_base = url.as_str().starts_with(&format!("{}/", self.base_url.trim_end_matches('/')));
        if !same_origin || !under_base {
            return Err(MediaError::provider_failure());
        }
        Ok(url.as_str().to_owned())
    }

    async fn request(
        &self,
        path: &str,
        body: Option<&Value>,
        signal: &MediaSignal,
    ) -> Result<Value, MediaError> {
        signal.check()?;
        let url = self.path(path)?;
        let mut headers = vec![(
            "Authorization".to_owned(),
            format!("Key {}", self.api_key),
        )];
        if body.is_some() {
            headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        }
        let response = self
            .transport
            .send(
                MediaHttpRequest {
                    method: if body.is_some() { "POST" } else { "GET" },
                    url,
                    headers,
                    body: body.map(|value| serde_json::to_vec(value).expect("fal body")),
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

    async fn submit(
        &self,
        prompt: &str,
        video: bool,
        signal: &MediaSignal,
    ) -> Result<String, MediaError> {
        let model = if video {
            self.video_model.as_deref()
        } else {
            self.image_model.as_deref()
        }
        .ok_or(MediaError::Code("unsupported"))?;
        let prompt = validate_prompt(prompt)?;
        let body = if video {
            json!({
                "prompt": prompt,
                "num_frames": 65,
                "frames_per_second": 16,
                "resolution": "480p",
            })
        } else {
            json!({
                "prompt": prompt,
                "num_images": 1,
                "image_size": "square",
                "output_format": "png",
            })
        };
        let job = self
            .request(&format!("{}/{}", self.base_url, model), Some(&body), signal)
            .await?;
        let request_id = job
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(MediaError::provider_failure)?;
        let _ = request_id;
        let status_url = job
            .get("status_url")
            .and_then(Value::as_str)
            .ok_or_else(MediaError::provider_failure)?;
        let response_url = job
            .get("response_url")
            .and_then(Value::as_str)
            .ok_or_else(MediaError::provider_failure)?;
        let status = self.path(status_url)?;
        let response = self.path(response_url)?;
        Ok(json!({ "status": status, "response": response }).to_string())
    }

    async fn poll(&self, id: &str, signal: &MediaSignal) -> Result<PollOutcome, MediaError> {
        let parsed: Value =
            serde_json::from_str(id).map_err(|_| MediaError::Code("invalid_input"))?;
        let status_url = parsed
            .get("status")
            .and_then(Value::as_str)
            .ok_or(MediaError::Code("invalid_input"))?
            .to_owned();
        let response_url = parsed
            .get("response")
            .and_then(Value::as_str)
            .ok_or(MediaError::Code("invalid_input"))?
            .to_owned();
        let status = self.request(&status_url, None, signal).await?;
        let state = status
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(MediaError::provider_failure)?;
        if status.get("error").is_some_and(|err| !err.is_null()) {
            return Ok(PollOutcome::Failed);
        }
        match state {
            "COMPLETED" => {
                let value = self.request(&response_url, None, signal).await?;
                Ok(PollOutcome::Completed(value))
            }
            "IN_QUEUE" => Ok(PollOutcome::Queued),
            "IN_PROGRESS" => Ok(PollOutcome::Running),
            _ => Err(MediaError::provider_failure()),
        }
    }

    async fn download(
        &self,
        value: &Value,
        video: bool,
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        let url = if video {
            value
                .get("video")
                .and_then(|item| item.get("url"))
                .and_then(Value::as_str)
        } else {
            value
                .get("images")
                .and_then(Value::as_array)
                .filter(|images| images.len() == 1)
                .and_then(|images| images.first())
                .and_then(|item| item.get("url"))
                .and_then(Value::as_str)
        }
        .filter(|url| reqwest::Url::parse(url).is_ok())
        .ok_or_else(MediaError::provider_failure)?;
        // Output URLs are untrusted: pinned public fetch, no key.
        let response = self
            .transport
            .fetch_output(url, Duration::from_secs(60), ATTACHMENT_MAX_BYTES, signal)
            .await
            .map_err(|err| map_transport_error(err, signal))?;
        let expected = if video { "video/mp4" } else { "image/png" };
        let content_type = response
            .content_type
            .as_deref()
            .map(|ct| ct.split(';').next().unwrap_or("").trim().to_lowercase());
        if content_type.as_deref() != Some(expected) {
            return Err(MediaError::provider_failure());
        }
        validate_generated(response.body.len(), expected, video)?;
        Ok(Output {
            bytes: response.body,
            mime: if video { "video/mp4" } else { "image/png" },
            cost_micros: None,
        })
    }
}

enum PollOutcome {
    Queued,
    Running,
    Failed,
    Completed(Value),
}

#[async_trait]
impl MediaProvider for FalMediaProvider {
    fn id(&self) -> &'static str {
        "fal"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: self.image_model.is_some(),
            video: self.video_model.is_some(),
            offline: false,
            image_edits: false,
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: match self.image_model.as_deref() {
                Some("fal-ai/flux/schnell") => 3_000,
                Some("fal-ai/flux/dev") => 25_000,
                _ => UNKNOWN_IMAGE_MICROS,
            },
            video_micros: match self.video_model.as_deref() {
                Some("fal-ai/wan/v2.2-a14b/text-to-video") => 163_000,
                _ => UNKNOWN_VIDEO_MICROS,
            },
        }
    }

    fn prices_listed(&self) -> Option<ListedPrices> {
        Some(ListedPrices {
            image: matches!(
                self.image_model.as_deref(),
                Some("fal-ai/flux/schnell" | "fal-ai/flux/dev")
            ),
            video: self.video_model.as_deref() == Some("fal-ai/wan/v2.2-a14b/text-to-video"),
        })
    }

    async fn image(
        &self,
        prompt: &str,
        _images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        let started = Instant::now();
        let id = self.submit(prompt, false, signal).await?;
        loop {
            if started.elapsed() > IMAGE_DEADLINE {
                return Err(MediaError::provider_failure());
            }
            match self.poll(&id, signal).await? {
                PollOutcome::Completed(value) => return self.download(&value, false, signal).await,
                PollOutcome::Failed => return Err(MediaError::provider_failure()),
                PollOutcome::Queued | PollOutcome::Running => {}
            }
            signal.sleep(Duration::from_secs(1)).await?;
            if started.elapsed() > IMAGE_DEADLINE {
                return Err(MediaError::provider_failure());
            }
        }
    }

    async fn start_video(
        &self,
        prompt: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        let id = self.submit(prompt, true, signal).await?;
        Ok(VideoJob::Queued {
            id,
            progress: None,
        })
    }

    async fn poll_video(&self, id: &str, signal: &MediaSignal) -> Result<VideoJob, MediaError> {
        match self.poll(id, signal).await? {
            PollOutcome::Completed(value) => Ok(VideoJob::Completed {
                id: id.to_owned(),
                output: self.download(&value, true, signal).await?,
            }),
            PollOutcome::Queued => Ok(VideoJob::Queued {
                id: id.to_owned(),
                progress: None,
            }),
            PollOutcome::Running => Ok(VideoJob::Running {
                id: id.to_owned(),
                progress: None,
            }),
            PollOutcome::Failed => Ok(VideoJob::Failed { id: id.to_owned() }),
        }
    }
}
