# PAG-15 · Services that make images and videos (library)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | PAG-12 (`fetch_web`), PAG-13 (`detect_image` in `model_picture.rs`) |
| Grade | **B** (paid calls outside) |
| Size | no procedure; about 900 new lines without tests |
| Files you may create or edit | create `crates/adapters/src/media/{mod,images_api,fal,openai,openrouter,openrouter_models,fake,factory}.rs`, `crates/adapters/tests/media.rs`; edit `.env.example` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod media;` |

## Scope

The trait, four services, their prices and the one the deployment has configured. Not in it: which connection of a person is used (PAG-16), the choice of models in the settings (MOD-19; it uses `openrouter_models.rs` and `OPENAI_IMAGE_MODELS` from here).

## Contract

```rust
#[async_trait] pub trait MediaProvider: Send + Sync {
    fn id(&self) -> &'static str;            // "fal", "openai", "openrouter", "fake"
    fn capabilities(&self) -> Capabilities;  // images, video, offline, image_edits
    fn prices(&self) -> Prices;              // image_micros, video_micros: i64
    fn prices_listed(&self) -> Option<Listed>; // image, video: bool; none for "fake"
    async fn accepts_image_edits(&self) -> bool; // default: true
    async fn image(&self, prompt: &str, images: &[SourceImage], signal) -> Result<Output, MediaError>;
    async fn start_video(&self, prompt: &str, signal) -> Result<VideoJob, MediaError>;
    async fn poll_video(&self, id: &str, signal) -> Result<VideoJob, MediaError>;
}
pub struct Output { pub bytes: Vec<u8>, pub mime: &'static str, pub cost_micros: Option<i64> }
pub enum VideoJob { Queued{id, progress}, Running{id, progress}, Failed{id}, Completed{id, output} }
```

`MediaError` has a code and the text `Media generation: <code>`: `invalid_input`, `unsupported`, `authentication`, `rate_limit`, `provider_failure`, `output_limit` (`packages/adapter-kit/src/media-generation.ts:50-55`). Nothing the service says is in it. A stop by the caller is its own value, never a `MediaError`.

## Behaviour

`P` = `packages/adapters/src/media/media-generation-provider.ts`, `I` = `packages/adapters/src/media/images-api.ts`, `O` = `packages/adapters/src/providers/media/openai/openai-media.ts`, `R` = `packages/adapters/src/providers/media/openrouter/openrouter-media.ts`.

| Id | Rule | TS |
|---|---|---|
| G1 | Prompt trimmed, 1 to 4,000. Output: images PNG, JPEG, WebP; video MP4; not empty; at most 10 MB, else `output_limit`. | P 17-35 |
| G2 | Status 429 → `rate_limit`; 401, 403 → `authentication`; all else, also a body that cannot be read → `provider_failure`. No redirects. | P 160-176; I 70-78 |
| G3 | Base address: http(s), no user, query or fragment ("Invalid media generation base URL"); a final `/` is cut. | P 105-114; I 45-57 |
| G4 | An output address is foreign: `fetch_web` with 0 redirects, 60 s, 10 MB, **without** the key. | P 222-247; I 157-181 |
| G5 | Unknown model: 200,000 micros per image, 800,000 per video. | P 73-77 |
| F1 | fal, `https://queue.fal.run`, header `Authorization: Key …`, 30 s, answers up to 100,000 bytes. Start: POST `/<model>` with `{prompt, num_frames:65, frames_per_second:16, resolution:"480p"}` or `{prompt, num_images:1, image_size:"square", output_format:"png"}`. Model id by the pattern at 116. | P 88-118, 147-195 |
| F2 | `request_id, status_url, response_url`; both addresses must start with the base address. Job id = JSON `{"status","response"}`. Status `IN_QUEUE`, `IN_PROGRESS`, `COMPLETED`; `error` set → failed. | P 61-70, 135-146, 182-211 |
| F3 | Image: start, then look every second, 120 times, 180 s in all. Result `images[0].url` (exactly one) or `video.url`; its content type must be `image/png` or `video/mp4`. | P 212-276 |
| F4 | Prices: `fal-ai/flux/schnell` 3,000; `fal-ai/flux/dev` 25,000; `fal-ai/wan/v2.2-a14b/text-to-video` 163,000. No edits. | P 79-86 |
| A1 | Images API: POST JSON with bearer key, `{…extra, model, prompt, n:1}`, 180 s. Answer `data[0].b64_json` or `.url`; a wrong `usage` counts as none. Largest answer: the base64 length of 10 MB × 1.0625 + 64 KiB. Base64 may have white space; length and characters are checked. The type is read from the bytes. | I 16-43, 84-155, 183-191 |
| A2 | Media model id: 1 to 200 of letters, digits, `_ . : / @ + -`, else "Invalid media model id". | I 22, 64-68 |
| B1 | OpenAI: `/images/generations`, with pictures `/images/edits` and `images:[{image_url:"data:…"}]`. Not for `dall-e…` (no edits). No video. | O 46-118 |
| B2 | Prices and token rates: the table at the cited lines. Cost = (input − image tokens) × text + image tokens × image + output × output rate, rounded. Unknown when a count is missing, when pictures were sent and none counted, or when image tokens exceed the input. | O 19-33, 89-108 |
| C1 | OpenRouter: image POST `/images` with `input_references:[{type:"image_url",image_url:{url}}]`; cost `usage.cost` × 1,000,000. `provider:{zdr:true}` when the connection keeps no data. | R 115-139, 174-176 |
| C2 | Video POST `/videos {model, prompt, duration:4}`; GET `/videos/<id>`; ids `[A-Za-z0-9_-]{1,200}`; the answer must have the asked id. `pending` queued, `in_progress` running, `completed`, the others failed. Completed at the start counts as running. | R 51-56, 140-189 |
| C3 | Content: GET `/videos/<id>/content?index=0`, 120 s, type `video/mp4`, with the key, from the service itself. Other calls 30 s, 100,000 bytes. | R 30-32, 190-235 |
| C4 | Prices: the tables at the cited lines. | R 38-48 |
| C5 | `accepts_image_edits`: no model → no; own base address → yes; else the public list says no → no; not listed or list not readable → yes. | R 101-114 |
| C6 | Public lists `/images/models`, `/videos/models`: 10 s, 2 MB, kept for an hour, equal reads joined, an error not kept. Only models that take text and make images, or videos that can last 4 s. | packages/adapters/src/providers/media/openrouter/openrouter-media-models.ts |
| D1 | `fake`: prices 0, one PNG, one small MP4 (same bytes), video job `fake-video`, finished at the first look. Not offered in production unless configured. | P 279-315 |
| E1 | `MEDIA_GENERATION_PROVIDER` empty or `disabled`: none. Unknown: "Unknown media generation provider". `_API_KEY` and at least one of `_IMAGE_MODEL`, `_VIDEO_MODEL`: else "Media generation requires credentials and at least one model". `openai` with a video model or without an image model: "This media generation provider makes images only; set an image model". An empty `_BASE_URL` is the service's own. These errors stop the start. | packages/adapters/src/media/media-generation-factory.ts:9-32 |

## Build steps

1. `mod.rs` (types, G1, G3). 2. `images_api.rs`. 3. Each service with a local test server. 4. `factory.rs`.

## Acceptance tests

1. G1, G2, G3, A2, E1: every text and code.
2. fal: full start, wait, download; foreign `status_url`; two images; wrong type; the key is not in the download.
3. Images API: inline with line breaks, by address, damaged base64, one byte too large, wrong `usage`.
4. OpenAI: both paths, cost of B2 with each of the four "unknown" cases.
5. OpenRouter: each status, other id, finished at the start, content of a wrong type, `zdr`, C5 with four lists, C6 cache with a given clock.
6. Stop during the wait: the stop, not an error code; no second start.
7. `Debug` and logs hold no key, prompt or output address.

## Traps

- Never repeat a start: it may already be paid. No retry layer around these calls.
- `cost_micros` 0 from a service is a real cost of 0, not "unknown".
