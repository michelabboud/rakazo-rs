//! PAG-15 acceptance against a scripted transport (the
//! codebase's emitter pattern): every text and code (1), fal
//! start/wait/download (2), Images API edges (3), OpenAI cost
//! rules (4), OpenRouter statuses/zdr/C5/C6 (5), abort during
//! the wait (6), and no secrets in errors (7).

#![allow(clippy::too_many_lines)]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rakazo_adapters::media::fake::FakeMediaProvider;
use rakazo_adapters::media::fal::FalMediaProvider;
use rakazo_adapters::media::images_api::is_media_model_id;
use rakazo_adapters::media::openai::OpenAiMediaProvider;
use rakazo_adapters::media::openrouter::OpenRouterMediaProvider;
use rakazo_adapters::media::openrouter_models::{
    MediaCatalogKind, clear_open_router_media_models_for_test, open_router_media_models,
};
use rakazo_adapters::media::{
    MediaError, MediaHttpRequest, MediaHttpResponse, MediaProvider, MediaSignal, MediaTransport,
    MediaTransportError, Output, SourceImage, VideoJob, media_base_url, media_http_error,
    validate_prompt,
};
use serde_json::{Value, json};

#[derive(Default)]
struct ScriptedTransport {
    sends: Mutex<VecDeque<Result<MediaHttpResponse, MediaTransportError>>>,
    fetches: Mutex<VecDeque<Result<MediaHttpResponse, MediaTransportError>>>,
    sent: Mutex<Vec<MediaHttpRequest>>,
    fetched: Mutex<Vec<String>>,
    on_send: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ScriptedTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn queue_send(&self, response: MediaHttpResponse) {
        self.sends.lock().unwrap().push_back(Ok(response));
    }
    fn queue_fetch(&self, response: MediaHttpResponse) {
        self.fetches.lock().unwrap().push_back(Ok(response));
    }
    fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    fn sent(&self) -> Vec<MediaHttpRequest> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl MediaTransport for ScriptedTransport {
    async fn send(
        &self,
        request: MediaHttpRequest,
        _timeout: Duration,
        _max_bytes: usize,
        _signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError> {
        self.sent.lock().unwrap().push(request);
        if let Some(hook) = &self.on_send {
            hook();
        }
        self.sends
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(MediaHttpResponse {
                status: 500,
                content_type: None,
                body: Vec::new(),
            }))
    }

    async fn fetch_output(
        &self,
        url: &str,
        _timeout: Duration,
        _max_bytes: usize,
        _signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError> {
        self.fetched.lock().unwrap().push(url.to_owned());
        self.fetches
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(MediaHttpResponse {
                status: 500,
                content_type: None,
                body: Vec::new(),
            }))
    }
}

fn json_response(status: u16, body: &Value) -> MediaHttpResponse {
    MediaHttpResponse {
        status,
        content_type: Some("application/json".to_owned()),
        body: serde_json::to_vec(body).unwrap(),
    }
}

fn bytes_response(status: u16, content_type: &str, body: &[u8]) -> MediaHttpResponse {
    MediaHttpResponse {
        status,
        content_type: Some(content_type.to_owned()),
        body: body.to_vec(),
    }
}

const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
const JPEG_BYTES: &[u8] = b"\xff\xd8\xff\xe0fake-jpeg-payload";

fn signal() -> MediaSignal {
    MediaSignal::new()
}

#[test]
fn texts_codes_and_factory() {
    // G1 prompt rule.
    assert_eq!(validate_prompt("  hi  ").unwrap(), "hi");
    assert_eq!(
        validate_prompt("   ").unwrap_err(),
        MediaError::Code("invalid_input")
    );
    assert_eq!(
        validate_prompt(&"x".repeat(4001)).unwrap_err(),
        MediaError::Code("invalid_input")
    );
    // G3 base URL.
    assert_eq!(
        media_base_url("https://x.test/api/").unwrap(),
        "https://x.test/api"
    );
    for raw in [
        "https://x.test/?q=1",
        "https://user@x.test",
        "ftp://x.test",
        "https://x.test/#frag",
    ] {
        assert_eq!(
            media_base_url(raw).unwrap_err(),
            "Invalid media generation base URL",
            "{raw}"
        );
    }
    // G2 status mapping.
    assert_eq!(media_http_error(429), MediaError::Code("rate_limit"));
    assert_eq!(media_http_error(401), MediaError::Code("authentication"));
    assert_eq!(media_http_error(403), MediaError::Code("authentication"));
    assert_eq!(media_http_error(500), MediaError::Code("provider_failure"));
    assert_eq!(
        MediaError::Code("rate_limit").to_string(),
        "Media generation: rate_limit"
    );
    // A2 model ids.
    assert!(is_media_model_id("a/b-c.d:e@f+g_h"));
    assert!(!is_media_model_id(""));
    assert!(!is_media_model_id("a b"));
    assert!(!is_media_model_id(&"x".repeat(201)));

    // E1 factory.
    use rakazo_adapters::media::factory::{
        create_media_generation_provider, create_media_generation_provider_with,
    };
    let empty: HashMap<String, String> = HashMap::new();
    assert!(create_media_generation_provider(&empty).unwrap().is_none());
    let disabled = HashMap::from([("MEDIA_GENERATION_PROVIDER".into(), "disabled".into())]);
    assert!(create_media_generation_provider(&disabled).unwrap().is_none());
    let bogus = HashMap::from([("MEDIA_GENERATION_PROVIDER".into(), "bogus".into())]);
    assert_eq!(
        create_media_generation_provider(&bogus).unwrap_err(),
        "Unknown media generation provider"
    );
    let no_key = HashMap::from([
        ("MEDIA_GENERATION_PROVIDER".into(), "fal".into()),
        ("MEDIA_GENERATION_IMAGE_MODEL".into(), "fal-ai/flux/dev".into()),
    ]);
    assert_eq!(
        create_media_generation_provider(&no_key).unwrap_err(),
        "Media generation requires credentials and at least one model"
    );
    let openai_video = HashMap::from([
        ("MEDIA_GENERATION_PROVIDER".into(), "openai".into()),
        ("MEDIA_GENERATION_API_KEY".into(), "k".into()),
        ("MEDIA_GENERATION_VIDEO_MODEL".into(), "sora".into()),
    ]);
    assert_eq!(
        create_media_generation_provider(&openai_video).unwrap_err(),
        "This media generation provider makes images only; set an image model"
    );
    let fake_env = HashMap::from([("MEDIA_GENERATION_PROVIDER".into(), "fake".into())]);
    let transport = ScriptedTransport::new();
    let fake = create_media_generation_provider_with(&fake_env, transport.clone()).unwrap().unwrap();
    assert_eq!(fake.id(), "fake");
    assert_eq!(fake.prices().image_micros, 0);
    assert!(fake.prices_listed().is_none());
}

#[tokio::test]
async fn fake_provider_outputs() {
    let fake = FakeMediaProvider;
    let out = fake.image("anything", &[], &signal()).await.unwrap();
    assert_eq!(out.mime, "image/png");
    assert!(out.bytes.starts_with(b"\x89PNG"));
    assert_eq!(out.cost_micros, Some(0));
    let job = fake.start_video("x", &signal()).await.unwrap();
    assert_eq!(job.id(), "fake-video");
    let done = fake.poll_video("fake-video", &signal()).await.unwrap();
    match done {
        VideoJob::Completed { output, .. } => {
            assert_eq!(output.mime, "video/mp4");
            assert!(output.bytes.len() > 100);
        }
        other => panic!("expected completed, got {other:?}"),
    }
    let cancelled = signal();
    cancelled.cancel();
    assert_eq!(
        fake.image("x", &[], &cancelled).await.unwrap_err(),
        MediaError::Aborted
    );
}

#[tokio::test]
async fn fal_full_flow_and_refusals() {
    let transport = ScriptedTransport::new();
    let provider = FalMediaProvider::new(
        "secret-key",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        Some("fal-ai/wan/v2.2-a14b/text-to-video".to_owned()),
        transport.clone(),
    )
    .unwrap();
    assert_eq!(
        provider.prices(),
        rakazo_adapters::media::Prices {
            image_micros: 25_000,
            video_micros: 163_000,
        }
    );
    transport.queue_send(json_response(
        200,
        &json!({
            "request_id": "r1",
            "status_url": "https://queue.fal.run/st",
            "response_url": "https://queue.fal.run/rs",
        }),
    ));
    transport.queue_send(json_response(200, &json!({"status": "IN_PROGRESS"})));
    transport.queue_send(json_response(200, &json!({"status": "COMPLETED", "error": null})));
    transport.queue_send(json_response(
        200,
        &json!({"images": [{"url": "https://cdn.test/x.png"}]}),
    ));
    transport.queue_fetch(bytes_response(200, "image/png", PNG_BYTES));
    let out = provider.image("a cat", &[], &signal()).await.unwrap();
    assert_eq!(out.bytes, PNG_BYTES);
    assert_eq!(out.mime, "image/png");
    let sent = transport.sent();
    assert_eq!(sent.len(), 4);
    assert!(sent.iter().all(|req| req
        .headers
        .iter()
        .any(|(n, v)| n == "Authorization" && v == "Key secret-key")));
    assert_eq!(
        transport.fetched.lock().unwrap().as_slice(),
        ["https://cdn.test/x.png"]
    );

    // Video: start then poll to completion.
    transport.queue_send(json_response(
        200,
        &json!({
            "request_id": "r2",
            "status_url": "https://queue.fal.run/st2",
            "response_url": "https://queue.fal.run/rs2",
        }),
    ));
    // poll() first reads status, then the result document.
    transport.queue_send(json_response(200, &json!({"status": "COMPLETED"})));
    transport.queue_send(json_response(
        200,
        &json!({"video": {"url": "https://cdn.test/v.mp4"}}),
    ));
    transport.queue_fetch(bytes_response(200, "video/mp4", b"fake-mp4"));
    let job = provider.start_video("waves", &signal()).await.unwrap();
    assert!(matches!(job, VideoJob::Queued { .. }));
    let done = provider.poll_video(job.id(), &signal()).await.unwrap();
    assert!(matches!(done, VideoJob::Completed { .. }), "{done:?}");

    // Foreign status_url is refused at submit (no poll happens).
    let transport2 = ScriptedTransport::new();
    let provider2 = FalMediaProvider::new(
        "k",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        None,
        transport2.clone(),
    )
    .unwrap();
    transport2.queue_send(json_response(
        200,
        &json!({
            "request_id": "r3",
            "status_url": "https://evil.test/st",
            "response_url": "https://queue.fal.run/rs",
        }),
    ));
    assert_eq!(
        provider2.image("x", &[], &signal()).await.unwrap_err(),
        MediaError::Code("provider_failure")
    );
    assert_eq!(transport2.sent_count(), 1);

    // Two images in the result: refused.
    let transport3 = ScriptedTransport::new();
    let provider3 = FalMediaProvider::new(
        "k",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        None,
        transport3.clone(),
    )
    .unwrap();
    transport3.queue_send(json_response(
        200,
        &json!({
            "request_id": "r4",
            "status_url": "https://queue.fal.run/st",
            "response_url": "https://queue.fal.run/rs",
        }),
    ));
    transport3.queue_send(json_response(200, &json!({"status": "COMPLETED"})));
    transport3.queue_send(json_response(
        200,
        &json!({"images": [{"url": "https://cdn.test/a.png"}, {"url": "https://cdn.test/b.png"}]}),
    ));
    assert_eq!(
        provider3.image("x", &[], &signal()).await.unwrap_err(),
        MediaError::Code("provider_failure")
    );

    // Wrong content type on the download: refused.
    let transport4 = ScriptedTransport::new();
    let provider4 = FalMediaProvider::new(
        "k",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        None,
        transport4.clone(),
    )
    .unwrap();
    transport4.queue_send(json_response(
        200,
        &json!({
            "request_id": "r5",
            "status_url": "https://queue.fal.run/st",
            "response_url": "https://queue.fal.run/rs",
        }),
    ));
    transport4.queue_send(json_response(200, &json!({"status": "COMPLETED"})));
    transport4.queue_send(json_response(
        200,
        &json!({"images": [{"url": "https://cdn.test/x.png"}]}),
    ));
    transport4.queue_fetch(bytes_response(200, "text/html", b"<html>"));
    assert_eq!(
        provider4.image("x", &[], &signal()).await.unwrap_err(),
        MediaError::Code("provider_failure")
    );
}

#[tokio::test]
async fn abort_during_fal_wait_starts_once() {
    let cancelled = signal();
    let canceller = cancelled.clone();
    let transport = ScriptedTransport {
        on_send: Some(Arc::new(move || {
            // The poll (second send) is where the stop lands.
            canceller.cancel();
        })),
        ..ScriptedTransport::default()
    };
    // Rebuild as Arc without the helper constructor for the hook.
    let transport = Arc::new(transport);
    let provider = FalMediaProvider::new(
        "k",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        None,
        transport.clone(),
    )
    .unwrap();
    transport.queue_send(json_response(
        200,
        &json!({
            "request_id": "r1",
            "status_url": "https://queue.fal.run/st",
            "response_url": "https://queue.fal.run/rs",
        }),
    ));
    let outcome = provider.image("x", &[], &cancelled).await;
    assert_eq!(outcome.unwrap_err(), MediaError::Aborted);
    // One start only: the submit was the last send (cancel hit
    // during it, so no poll followed).
    assert_eq!(transport.sent_count(), 1);
}

#[tokio::test]
async fn images_api_edges() {
    use rakazo_adapters::media::images_api::{ImagesApiRequest, request_images_api_image};
    let transport = ScriptedTransport::new();
    let request = ImagesApiRequest {
        endpoint: "https://api.test/images/generations".to_owned(),
        api_key: "k",
        model: "m1",
        prompt: "cat",
        extra_body: None,
        cost_micros: None,
    };
    // Inline base64 with line breaks.
    let mut b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        JPEG_BYTES,
    );
    b64.insert(8, '\n');
    transport.queue_send(json_response(200, &json!({"data": [{"b64_json": b64}]})));
    let out = request_images_api_image(&*transport, &request, &signal())
        .await
        .unwrap();
    assert_eq!(out.bytes, JPEG_BYTES);
    assert_eq!(out.mime, "image/jpeg");

    // Damaged base64.
    transport.queue_send(json_response(200, &json!({"data": [{"b64_json": "aGVsbG8!"}]})));
    assert_eq!(
        request_images_api_image(&*transport, &request, &signal())
            .await
            .unwrap_err(),
        MediaError::Code("provider_failure")
    );
    // Empty base64: the item does not match the schema.
    transport.queue_send(json_response(200, &json!({"data": [{"b64_json": ""}]})));
    assert_eq!(
        request_images_api_image(&*transport, &request, &signal())
            .await
            .unwrap_err(),
        MediaError::Code("provider_failure")
    );
    // By URL: the format is read from the bytes.
    transport.queue_send(json_response(
        200,
        &json!({"data": [{"url": "https://cdn.test/y.jpg"}]}),
    ));
    transport.queue_fetch(bytes_response(200, "image/png", JPEG_BYTES));
    let out = request_images_api_image(&*transport, &request, &signal())
        .await
        .unwrap();
    assert_eq!(out.mime, "image/jpeg", "bytes win over the label");
    // Status mapping.
    transport.queue_send(json_response(429, &json!({})));
    assert_eq!(
        request_images_api_image(&*transport, &request, &signal())
            .await
            .unwrap_err(),
        MediaError::Code("rate_limit")
    );
    transport.queue_send(json_response(401, &json!({})));
    assert_eq!(
        request_images_api_image(&*transport, &request, &signal())
            .await
            .unwrap_err(),
        MediaError::Code("authentication")
    );
    // One byte too large: decoded size over the attachment limit
    // (PNG magic, so the type check passes and the size decides).
    let mut huge = vec![b'A'; 10 * 1024 * 1024 + 1];
    huge[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    transport.queue_send(json_response(200, &json!({"data": [{"b64_json": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &huge)}]})));
    // The transport cap (MAX_RESPONSE_BYTES) rejects it as too
    // large before decode; either way it is output_limit.
    assert_eq!(
        request_images_api_image(&*transport, &request, &signal())
            .await
            .unwrap_err(),
        MediaError::Code("output_limit")
    );
}

#[tokio::test]
async fn openai_cost_rules() {
    let transport = ScriptedTransport::new();
    let provider = OpenAiMediaProvider::new("k", "gpt-image-1", None, transport.clone()).unwrap();
    let usage = |extra: &Value| {
        let mut body = json!({
            "data": [{"b64_json": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG_BYTES)}],
            "usage": {"input_tokens": 100, "output_tokens": 10, "input_tokens_details": {"image_tokens": 20}},
        });
        if let (Some(slot), Some(extra)) = (body.get_mut("usage").unwrap().as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                if value.is_null() {
                    slot.remove(key);
                } else {
                    slot.insert(key.clone(), value.clone());
                }
            }
        }
        body
    };
    // (100−20)×5 + 20×10 + 10×40 = 1000.
    transport.queue_send(json_response(200, &usage(&json!({}))));
    let out = provider.image("cat", &[], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, Some(1000));
    // Missing output_tokens: unknown cost.
    transport.queue_send(json_response(200, &usage(&json!({"output_tokens": null}))));
    let out = provider.image("cat", &[], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, None);
    // Image tokens over input: unknown cost.
    transport.queue_send(json_response(
        200,
        &usage(&json!({"input_tokens_details": {"image_tokens": 500}})),
    ));
    let out = provider.image("cat", &[], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, None);
    // Pictures sent but none counted: unknown cost.
    transport.queue_send(json_response(200, &usage(&json!({"input_tokens_details": {"image_tokens": 0}}))));
    let picture = SourceImage {
        bytes: PNG_BYTES.to_vec(),
        mime_type: "image/png".to_owned(),
    };
    let out = provider.image("cat", &[picture], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, None);
    let sent = transport.sent();
    let last_body: Value = serde_json::from_slice(sent.last().unwrap().body.as_ref().unwrap()).unwrap();
    assert!(last_body["images"][0]["image_url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    // Photo editing path used /edits for that call.
    assert!(sent.last().unwrap().url.ends_with("/images/edits"));

    // DALL·E: no edits (refused before any send), no token cost.
    let transport2 = ScriptedTransport::new();
    let dalle = OpenAiMediaProvider::new("k", "dall-e-3", None, transport2.clone()).unwrap();
    assert!(!dalle.capabilities().image_edits);
    assert_eq!(
        dalle
            .image(
                "cat",
                &[SourceImage {
                    bytes: PNG_BYTES.to_vec(),
                    mime_type: "image/png".to_owned(),
                }],
                &signal(),
            )
            .await
            .unwrap_err(),
        MediaError::Code("unsupported")
    );
    assert_eq!(transport2.sent_count(), 0);
    transport2.queue_send(json_response(
        200,
        &json!({
            "data": [{"b64_json": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG_BYTES)}],
            "usage": {"input_tokens": 10, "output_tokens": 5},
        }),
    ));
    let out = dalle.image("cat", &[], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, None);
    assert_eq!(dalle.prices().image_micros, 40_000);
    assert!(dalle.prices_listed().unwrap().image);
}

#[tokio::test]
async fn openrouter_statuses_zdr_and_content() {
    let transport = ScriptedTransport::new();
    let provider = OpenRouterMediaProvider::new(
        "k",
        Some("openai/gpt-image-1".to_owned()),
        Some("google/veo-3.1".to_owned()),
        true,
        None,
        transport.clone(),
    )
    .unwrap();
    assert_eq!(provider.prices().video_micros, 1_600_000);
    // Pending at submit.
    transport.queue_send(json_response(200, &json!({"id": "job1", "status": "pending"})));
    let job = provider.start_video("waves", &signal()).await.unwrap();
    assert!(matches!(job, VideoJob::Queued { .. }), "{job:?}");
    let sent = transport.sent();
    let body: Value = serde_json::from_slice(sent.last().unwrap().body.as_ref().unwrap()).unwrap();
    assert_eq!(body["provider"]["zdr"], true);
    assert_eq!(body["duration"], 4);
    // Running with progress; other id refused.
    transport.queue_send(json_response(
        200,
        &json!({"id": "job1", "status": "in_progress", "progress": 42}),
    ));
    let job = provider.poll_video("job1", &signal()).await.unwrap();
    assert!(matches!(job, VideoJob::Running { progress: Some(p), .. } if p == 42.0));
    transport.queue_send(json_response(200, &json!({"id": "other", "status": "in_progress"})));
    assert_eq!(
        provider.poll_video("job1", &signal()).await.unwrap_err(),
        MediaError::Code("provider_failure")
    );
    // Bad id shape: refused without a send.
    let before = transport.sent_count();
    assert_eq!(
        provider.poll_video("a/b", &signal()).await.unwrap_err(),
        MediaError::Code("invalid_input")
    );
    assert_eq!(transport.sent_count(), before);
    // Failed statuses map to Failed.
    for status in ["failed", "cancelled", "expired"] {
        transport.queue_send(json_response(200, &json!({"id": "job1", "status": status})));
        let job = provider.poll_video("job1", &signal()).await.unwrap();
        assert!(matches!(job, VideoJob::Failed { .. }), "{status}: {job:?}");
    }
    // Completed at submit reads as running (C2), then the poll
    // downloads content with the reported cost.
    transport.queue_send(json_response(200, &json!({"id": "job9", "status": "completed"})));
    let job = provider.start_video("waves", &signal()).await.unwrap();
    assert!(matches!(job, VideoJob::Running { .. }), "{job:?}");
    transport.queue_send(json_response(
        200,
        &json!({"id": "job9", "status": "completed", "usage": {"cost": 0.5}}),
    ));
    transport.queue_send(bytes_response(200, "video/mp4", b"video-bytes"));
    let done = provider.poll_video("job9", &signal()).await.unwrap();
    match done {
        VideoJob::Completed { output, .. } => {
            assert_eq!(output.bytes, b"video-bytes");
            assert_eq!(output.cost_micros, Some(500_000));
        }
        other => panic!("expected completed, got {other:?}"),
    }
    // Content of the wrong type is refused.
    transport.queue_send(json_response(200, &json!({"id": "job9", "status": "completed"})));
    transport.queue_send(bytes_response(200, "text/html", b"<html>"));
    assert_eq!(
        provider.poll_video("job9", &signal()).await.unwrap_err(),
        MediaError::Code("provider_failure")
    );
    // Image cost from usage.cost.
    transport.queue_send(json_response(
        200,
        &json!({
            "data": [{"b64_json": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG_BYTES)}],
            "usage": {"cost": 0.25},
        }),
    ));
    let out = provider.image("cat", &[], &signal()).await.unwrap();
    assert_eq!(out.cost_micros, Some(250_000));
}

#[tokio::test]
async fn openrouter_catalog_cache_and_edits_gate() {
    clear_open_router_media_models_for_test();
    let transport = ScriptedTransport::new();
    let catalog = json!({
        "data": [
            {"id": "openai/gpt-image-1", "name": "GPT Image 1", "architecture": {"input_modalities": ["text"], "output_modalities": ["image"]}},
            {"id": "google/gemini-2.5-flash-image", "name": "Gemini Flash", "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["image"]}},
            {"id": "bad id", "name": "Bad", "architecture": {"input_modalities": ["text"], "output_modalities": ["image"]}},
            {"id": "x/noimageout", "name": "NoImg", "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}},
        ]
    });
    transport.queue_send(json_response(200, &catalog));
    let now = Instant::now();
    let first = open_router_media_models(MediaCatalogKind::Images, &*transport, now)
        .await
        .unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].accepts_images, Some(false));
    assert_eq!(first[1].accepts_images, Some(true));
    // Within the hour: no new send.
    let before = transport.sent_count();
    let second = open_router_media_models(
        MediaCatalogKind::Images,
        &*transport,
        now + Duration::from_secs(1800),
    )
    .await
    .unwrap();
    assert_eq!(second, first);
    assert_eq!(transport.sent_count(), before);
    // After two hours: refetched; an error answer is not kept.
    transport.queue_send(json_response(500, &json!({})));
    assert!(open_router_media_models(
        MediaCatalogKind::Images,
        &*transport,
        now + Duration::from_secs(7200),
    )
    .await
    .is_err());
    transport.queue_send(json_response(200, &catalog));
    assert!(open_router_media_models(
        MediaCatalogKind::Images,
        &*transport,
        now + Duration::from_secs(7201),
    )
    .await
    .is_ok());

    // C5: listed model without image input refuses edits.
    let provider = OpenRouterMediaProvider::new(
        "k",
        Some("openai/gpt-image-1".to_owned()),
        None,
        false,
        None,
        transport.clone(),
    )
    .unwrap();
    assert!(!provider.accepts_image_edits().await);
    // Unlisted model: tried.
    let provider = OpenRouterMediaProvider::new(
        "k",
        Some("acme/unlisted".to_owned()),
        None,
        false,
        None,
        transport.clone(),
    )
    .unwrap();
    assert!(provider.accepts_image_edits().await);
    // Custom base URL: always tried, no catalog read.
    let before = transport.sent_count();
    let provider = OpenRouterMediaProvider::new(
        "k",
        Some("openai/gpt-image-1".to_owned()),
        None,
        false,
        Some("https://custom.test/v1"),
        transport.clone(),
    )
    .unwrap();
    assert!(provider.accepts_image_edits().await);
    assert_eq!(transport.sent_count(), before);
    // No image model: no edits.
    let provider = OpenRouterMediaProvider::new("k", None, None, false, None, transport.clone()).unwrap();
    assert!(!provider.accepts_image_edits().await);
    clear_open_router_media_models_for_test();
}

#[tokio::test]
async fn errors_hold_no_secrets() {
    let transport = ScriptedTransport::new();
    let provider = FalMediaProvider::new(
        "SECRETKEY123",
        None,
        Some("fal-ai/flux/dev".to_owned()),
        None,
        transport.clone(),
    )
    .unwrap();
    transport.queue_send(json_response(500, &json!({"error": "SECRETKEY123 SECRET PROMPT"})));
    let err = provider
        .image("SECRET PROMPT", &[], &signal())
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(!text.contains("SECRETKEY123"), "key leaked: {text}");
    assert!(!text.contains("SECRET PROMPT"), "prompt leaked: {text}");
    assert_eq!(text, "Media generation: provider_failure");
}

#[allow(dead_code)]
fn _unused(_: Output) {}
