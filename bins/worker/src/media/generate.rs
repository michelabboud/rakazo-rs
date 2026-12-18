//! The one generation path (PAG-16, used by PAG-17): take a slot,
//! ask the service once, store a finished output, deliver it, and
//! answer. TS root: `generateMediaFromTool` in
//! `media-generation-tools.ts` (T). Runs here as data, not run
//! context, so the tools and the background poll share it.
//!
//! A call is never started twice: the slot row, the saved service
//! id, and the checkpointed artifact each settle what a retry may
//! still do (J5, J8, J11). Errors the bot can act on come back as
//! `GenerateOutcome::Error` with TS's texts; a caller stop aborts,
//! and a pause refusal (RKZ01 from the poll's follow-up) rides out
//! as `GenerateError::Paused` so the poll waits held (Q12).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use rakazo_adapters::media::{
    MediaError, MediaProvider, MediaSignal, Output, SourceImage, VideoJob, validate_generated,
    validate_prompt,
};
use rakazo_db::billing::HeldImage;
use rakazo_db::media_jobs::{
    CreateJobError, MediaJob, MediaJobSource, MediaJobs, MediaRunRef,
    OwnKeySpend, STATUS_COMPLETED, STATUS_FAILED, STATUS_PENDING, STATUS_POLLING,
    STATUS_SUBMITTING, SavedChargeRead, parse_saved_job, read_saved_charge, settle_video_in,
};
use serde_json::{Value, json};

use super::deliver::{AttachJob, DeliverError, Delivery, HookError, StoredCharge, message_block_for_artifact};

/// "Media generation is unavailable." (TS `MEDIA_UNAVAILABLE`).
pub const MEDIA_UNAVAILABLE: &str = "Media generation is unavailable.";
/// "Video job is unavailable." (TS `VIDEO_JOB_UNAVAILABLE`).
pub const VIDEO_JOB_UNAVAILABLE: &str = "Video job is unavailable.";
/// "The image model can't change an attached picture."
pub const IMAGE_EDITS_UNAVAILABLE: &str = "The image model can't change an attached picture.";
/// The generic failure text (TS outer catch): the submission may
/// have been accepted, so nothing retries automatically (J12).
const GENERIC_FAILURE: &str =
    "Media generation failed. Submission may have been accepted; do not retry automatically.";

/// Which tool is generating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaToolKind {
    Image,
    Video,
}

impl MediaToolKind {
    pub fn tool_name(&self) -> &'static str {
        match self {
            MediaToolKind::Image => "generate_image",
            MediaToolKind::Video => "generate_video",
        }
    }

    pub fn role(&self) -> &'static str {
        match self {
            MediaToolKind::Image => "image",
            MediaToolKind::Video => "video",
        }
    }
}

/// What a hosted submission will charge, or why it is refused
/// (TS `price` callback; BIL-14 `price_media` behind it in PAG-16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaCharge {
    pub organization_id: String,
    pub micros: i64,
}

/// One price check's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PriceReply {
    /// Charge this when the file lands, or nothing (`None`).
    Charge(Option<MediaCharge>),
    /// Refused with TS's text for the bot to read.
    Refuse(String),
}

/// Prices a new submission (M1–M5). Only the deployment's hosted
/// service is priced; own connections pass no pricer at all.
#[async_trait]
pub trait MediaPrice: Send + Sync {
    async fn price(
        &self,
        kind: MediaToolKind,
        held_by: Option<&HeldImage>,
        input_images: i64,
    ) -> Result<PriceReply, String>;
}

/// What one generation call answers (TS's result objects).
#[derive(Clone, Debug, PartialEq)]
pub enum GenerateOutcome {
    /// `{error}`: a text the bot reads.
    Error(String),
    /// `{status: "completed", artifactId}`.
    Completed { artifact_id: String },
    /// `{jobId, status: "queued" | "running" | "failed", progress?}`.
    Progress {
        job_id: String,
        status: &'static str,
        progress: Option<f64>,
    },
    /// `{jobId, error: "Submission already attempted. …"}` (J5).
    AlreadyAttempted { job_id: String },
    /// Nothing to recover (`recoverOnly` miss): the TS `undefined`.
    Nothing,
}

impl GenerateOutcome {
    pub fn is_settled(&self) -> bool {
        match self {
            GenerateOutcome::Completed { .. } => true,
            GenerateOutcome::Progress { status, .. } => *status == "failed",
            _ => false,
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, GenerateOutcome::Error(_) | GenerateOutcome::AlreadyAttempted { .. })
    }
}

/// Failures that ride past the outcome mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenerateError {
    /// The caller's stop (TS rethrow after `throwIfAborted`).
    Aborted,
    /// The database refused a follow-up run in a paused space
    /// (RKZ01): the whole transaction is undone and the poll waits
    /// held (Q12). Only the poll path raises this.
    Paused,
}

type GenResult<T> = Result<T, GenerateError>;

/// Internal failure before the outcome mapping (TS throws).
enum GenErr {
    Aborted,
    Paused,
    /// A service failure code (TS `MediaGenerationError`): its
    /// message is the bot-visible text.
    Media(MediaError),
    /// Anything else (TS outer catch generic text).
    Other,
}

impl GenErr {
    /// The outcome mapping (TS outer catch): a caller stop rides
    /// out as `Aborted` (checked again here, as TS re-checks the
    /// signal), a pause refusal waits held, a service code is the
    /// bot's error text, and anything else is the generic text.
    fn into_outcome(self, signal: &MediaSignal) -> Result<GenerateOutcome, GenerateError> {
        if signal.is_cancelled() {
            return Err(GenerateError::Aborted);
        }
        match self {
            GenErr::Aborted => Err(GenerateError::Aborted),
            GenErr::Paused => Err(GenerateError::Paused),
            GenErr::Media(MediaError::Aborted) => Err(GenerateError::Aborted),
            GenErr::Media(code) => Ok(GenerateOutcome::Error(code.to_string())),
            GenErr::Other => Ok(GenerateOutcome::Error(GENERIC_FAILURE.to_owned())),
        }
    }
}

impl From<MediaError> for GenErr {
    fn from(error: MediaError) -> Self {
        match error {
            MediaError::Aborted => GenErr::Aborted,
            code => GenErr::Media(code),
        }
    }
}

impl From<DeliverError> for GenErr {
    fn from(error: DeliverError) -> Self {
        match error {
            DeliverError::Paused => GenErr::Paused,
            DeliverError::Other(_) => GenErr::Other,
        }
    }
}

impl From<HookError> for GenErr {
    fn from(error: HookError) -> Self {
        match error {
            HookError::Paused => GenErr::Paused,
            HookError::RecipientGone | HookError::Other(_) => GenErr::Other,
        }
    }
}

/// One generation call (TS options object).
pub struct GenerateRequest<'a> {
    pub kind: MediaToolKind,
    pub args: &'a Value,
    pub execution_id: &'a str,
    pub recover_only: bool,
    pub images: Vec<SourceImage>,
    pub provider: Arc<dyn MediaProvider>,
    pub source: MediaJobSource,
    pub run: MediaRunRef,
    pub thread_generation: Option<i64>,
    pub price: Option<Arc<dyn MediaPrice>>,
    pub signal: &'a MediaSignal,
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn saved_job_json(saved: &rakazo_db::media_jobs::SavedJob) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("provider".to_owned(), json!(saved.provider));
    if let Some(job_id) = &saved.job_id {
        object.insert("jobId".to_owned(), json!(job_id));
    }
    if let Some(artifact_id) = &saved.artifact_id {
        object.insert("artifactId".to_owned(), json!(artifact_id));
    }
    Value::Object(object)
}

fn file_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        _ => "bin",
    }
}

fn prompt_of(args: &Value) -> Result<String, GenErr> {
    let raw = args.get("prompt").and_then(Value::as_str).unwrap_or("");
    // TS parses with the prompt schema at the call: a bad prompt
    // throws past the service codes to the generic text. Slot
    // creation already refused it with its own text (J6).
    validate_prompt(raw).map_err(|_| GenErr::Other)
}

/// The generation path both tools share (TS `generateMediaFromTool`).
pub async fn generate_media_from_tool(
    jobs: &MediaJobs,
    delivery: &Delivery,
    mut req: GenerateRequest<'_>,
) -> Result<GenerateOutcome, GenerateError> {
    let video = req.kind == MediaToolKind::Video;
    let capabilities = req.provider.capabilities();
    if !(if video {
        capabilities.video
    } else {
        capabilities.images
    }) {
        return Ok(GenerateOutcome::Error(MEDIA_UNAVAILABLE.to_owned()));
    }
    let images = if video {
        Vec::new()
    } else {
        std::mem::take(&mut req.images)
    };
    if !images.is_empty() && !capabilities.image_edits {
        return Ok(GenerateOutcome::Error(
            IMAGE_EDITS_UNAVAILABLE.to_owned(),
        ));
    }
    // Before any submission slot is taken, so a refused edit
    // leaves the run's slots whole.
    if !images.is_empty() && !req.provider.accepts_image_edits().await {
        return Ok(GenerateOutcome::Error(
            IMAGE_EDITS_UNAVAILABLE.to_owned(),
        ));
    }
    match generate_inner(jobs, delivery, &req, images).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => error.into_outcome(req.signal),
    }
}

async fn generate_inner(
    jobs: &MediaJobs,
    delivery: &Delivery,
    req: &GenerateRequest<'_>,
    images: Vec<SourceImage>,
) -> Result<GenerateOutcome, GenErr> {
    let video = req.kind == MediaToolKind::Video;
    let args = req.args;
    let run = &req.run;

    // J3: a jobId is allowed only alone, for a video.
    let job_id_arg = args.get("jobId");
    if job_id_arg.is_some() {
        let valid = video
            && matches!(job_id_arg, Some(Value::String(text)) if !text.is_empty() && utf16_len(text) <= 200)
            && args.get("prompt").is_none();
        if !valid {
            return Ok(GenerateOutcome::Error(
                "Use a prompt to submit or jobId alone to poll a video.".to_owned(),
            ));
        }
    }

    let mut reservation: Option<MediaJob> = None;
    let mut polling = false;

    if video
        && let Some(Value::String(job_id)) = job_id_arg
    {
            let job = jobs
                .find_job_for_run(job_id, &run.space_id, &run.user_id, &run.bot_id, &run.thread_id)
                .await
                .map_err(|_| GenErr::Other)?;
            let Some(job) = job else {
                return Ok(GenerateOutcome::Error(VIDEO_JOB_UNAVAILABLE.to_owned()));
            };
            let saved = parse_saved_job(job.result.as_ref());
            if saved.as_ref().map(|s| s.provider.as_str()) != Some(req.provider.id()) {
                return Ok(GenerateOutcome::Error(
                    "Video job provider changed or submission is uncertain. Do not resubmit automatically."
                        .to_owned(),
                ));
            }
            let saved = saved.expect("provider checked above");
            if job.status == STATUS_COMPLETED
                && let Some(artifact_id) = saved.artifact_id.clone()
            {
                return Ok(GenerateOutcome::Completed { artifact_id });
            }
            if job.status == STATUS_FAILED {
                return Ok(GenerateOutcome::Progress {
                    job_id: job.id.clone(),
                    status: "failed",
                    progress: None,
                });
            }
            if saved.job_id.is_none() && saved.artifact_id.is_none() {
                return Ok(GenerateOutcome::Error(
                    "Submission is uncertain. Do not resubmit automatically.".to_owned(),
                ));
            }
            reservation = Some(job);
        }

    if reservation.is_none() {
        let prior = jobs
            .find_prior_by_execution(&run.id, req.execution_id)
            .await
            .map_err(|_| GenErr::Other)?;
        if let Some(prior) = prior {
            let saved = parse_saved_job(prior.result.as_ref());
            if let Some(saved) = &saved
                && saved.artifact_id.is_some()
            {
                if prior.status == STATUS_COMPLETED {
                    return Ok(GenerateOutcome::Completed {
                        artifact_id: saved.artifact_id.clone().expect("checked above"),
                    });
                }
                reservation = Some(prior.clone());
            }
            if reservation.is_none() {
                if video
                    && let Some(saved) = &saved
                    && saved.job_id.is_some()
                {
                    return Ok(GenerateOutcome::Progress {
                        status: if prior.status == STATUS_FAILED {
                            "failed"
                        } else {
                            "queued"
                        },
                        job_id: prior.id.clone(),
                        progress: None,
                    });
                }
                if req.recover_only {
                    return Ok(GenerateOutcome::Nothing);
                }
                return Ok(GenerateOutcome::AlreadyAttempted {
                    job_id: prior.id.clone(),
                });
            }
        }
    }

    if reservation.is_none() {
        if req.recover_only {
            return Ok(GenerateOutcome::Nothing);
        }
        let prompt_raw = args.get("prompt").and_then(Value::as_str).unwrap_or("");
        let prompt = match validate_prompt(prompt_raw) {
            Ok(prompt) => prompt,
            Err(_) => {
                return Ok(GenerateOutcome::Error(
                    "A prompt of 1–4000 characters is required.".to_owned(),
                ));
            }
        };
        let priced: Option<MediaCharge> = match &req.price {
            None => None,
            Some(price) => {
                match price
                    .price(req.kind, None, images.len() as i64)
                    .await
                {
                    Ok(PriceReply::Charge(charge)) => charge,
                    Ok(PriceReply::Refuse(text)) => {
                        return Ok(GenerateOutcome::Error(text));
                    }
                    Err(_) => return Err(GenErr::Other),
                }
            }
        };
        // A unique slot makes the per-run cap durable even across
        // concurrent calls and restarts (J7).
        let limit: usize = if video { 2 } else { 8 };
        let mut request = json!({
            "tool": req.kind.tool_name(),
            "prompt": prompt,
            "executionId": req.execution_id,
            "mediaSource": req.source.to_json(),
        });
        if let Some(charge) = &priced {
            request["charge"] =
                json!({ "organizationId": charge.organization_id, "micros": charge.micros });
        }
        if let Some(generation) = req.thread_generation {
            request["threadGeneration"] = json!(generation);
        }
        let result = json!({ "provider": req.provider.id() });
        let mut created: Option<MediaJob> = None;
        for slot in 0..limit {
            let key = if video {
                format!("media:{}:{slot}", run.id)
            } else {
                format!("media:{}:image:{slot}", run.id)
            };
            match jobs
                .create_job(&run.space_id, &run.id, &key, &request, &result)
                .await
            {
                Ok(job) => {
                    created = Some(job);
                    break;
                }
                Err(CreateJobError::SlotTaken) => continue,
                Err(CreateJobError::Db(_)) => return Err(GenErr::Other),
            }
        }
        let Some(job) = created else {
            return Ok(GenerateOutcome::Error(format!(
                "Media generation limit reached ({limit} submissions per run)."
            )));
        };
        reservation = Some(job);
        // Images: the saved price now holds the balance, so the
        // service is asked again with this row held (M5); a
        // refusal frees the slot.
        if !video
            && priced.is_some()
            && let Some(price) = &req.price
        {
                let held = HeldImage {
                    id: reservation.as_ref().expect("slot taken").id.clone(),
                    created_at: reservation
                        .as_ref()
                        .expect("slot taken")
                        .created_at,
                };
                match price
                    .price(MediaToolKind::Image, Some(&held), images.len() as i64)
                    .await
                {
                    Ok(PriceReply::Charge(_)) => {}
                    Ok(PriceReply::Refuse(text)) => {
                        jobs.delete_job(&held.id).await.map_err(|_| GenErr::Other)?;
                        return Ok(GenerateOutcome::Error(text));
                    }
                    Err(_) => {
                        jobs.delete_job(&held.id).await.ok();
                        return Err(GenErr::Other);
                    }
                }
            }
    }

    let reservation = reservation.expect("prior or slot");
    let saved = parse_saved_job(reservation.result.as_ref()).ok_or(GenErr::Other)?;

    // A file saved by an earlier attempt: deliver it, never ask
    // the service again (J5).
    if let Some(artifact_id) = &saved.artifact_id {
        let artifact = jobs
            .load_artifact(artifact_id, &run.space_id, &run.user_id, &run.bot_id)
            .await
            .map_err(|_| GenErr::Other)?;
        let Some(artifact) = artifact else {
            return Ok(GenerateOutcome::Error(
                "Generated attachment is unavailable.".to_owned(),
            ));
        };
        delivery
            .publish(
                jobs.pool(),
                &message_block_for_artifact(&artifact),
                &reservation.id,
                &artifact.id,
            )
            .await
            .map_err(GenErr::from)?;
        return Ok(GenerateOutcome::Completed {
            artifact_id: artifact.id,
        });
    }

    // Read before the provider is asked, so a request that cannot
    // be read discards no output (M8).
    let charge = match read_saved_charge(&reservation.request) {
        SavedChargeRead::Free => None,
        SavedChargeRead::Charge(charge) => Some(charge),
        SavedChargeRead::Mismatch => return Err(GenErr::Other),
    };

    // J11: one look at a time; a stale claim may be taken over.
    if video && matches!(job_id_arg, Some(Value::String(_))) {
        let claimed = jobs
            .claim_poll(
                &reservation.id,
                Utc::now() - chrono::Duration::minutes(5),
            )
            .await
            .map_err(|_| GenErr::Other)?;
        if !claimed {
            return Ok(if req.recover_only {
                GenerateOutcome::Progress {
                    job_id: reservation.id.clone(),
                    status: "running",
                    progress: None,
                }
            } else {
                GenerateOutcome::Error(
                    "Video job is already being checked or needs recovery. Do not resubmit automatically."
                        .to_owned(),
                )
            });
        }
        polling = true;
    }

    // The service is asked once (J8).
    enum Asked {
        Image(Output),
        Video(VideoJob),
    }
    let prompt = if video && saved.job_id.is_some() {
        String::new()
    } else {
        prompt_of(args)?
    };
    let asked_result: Result<Asked, MediaError> = match (video, &saved.job_id) {
        (true, Some(job_id)) => req
            .provider
            .poll_video(job_id, req.signal)
            .await
            .map(Asked::Video),
        (true, None) => req
            .provider
            .start_video(&prompt, req.signal)
            .await
            .map(Asked::Video),
        (false, _) => req
            .provider
            .image(&prompt, &images, req.signal)
            .await
            .map(Asked::Image),
    };
    let asked = match asked_result {
        Ok(asked) => asked,
        Err(error) => {
            // Release only this check's claim; a finished or
            // failed job stays settled (J11).
            if polling {
                jobs.release_poll(&reservation.id).await.ok();
            }
            if !video {
                jobs.fail_image(&reservation.id).await.ok();
            }
            return Err(GenErr::from(error));
        }
    };

    // Store a video service answer under its claim (J8 settle):
    // only from this check's status and only while the result
    // still equals the saved one. A provider failure settles with
    // the hook (the poll's follow-up) in one transaction.
    if video
        && let Asked::Video(job) = &asked
    {
            let new_status = match job {
                VideoJob::Failed { .. } => STATUS_FAILED,
                VideoJob::Completed { .. } => STATUS_POLLING,
                VideoJob::Queued { .. } | VideoJob::Running { .. } => STATUS_PENDING,
            };
            let new_result = json!({ "provider": req.provider.id(), "jobId": job.id() });
            let expected_status = if polling {
                STATUS_POLLING
            } else {
                STATUS_SUBMITTING
            };
            let expected_result = saved_job_json(&saved);
            let failed = matches!(job, VideoJob::Failed { .. });
            if failed && let Some(hook) = &delivery.on_settled {
                let mut tx = jobs
                    .pool()
                    .begin()
                    .await
                    .map_err(|_| GenErr::Other)?;
                let moved = settle_video_in(
                    &mut tx,
                    &reservation.id,
                    expected_status,
                    &expected_result,
                    new_status,
                    &new_result,
                )
                .await
                .map_err(|_| GenErr::Other)?;
                if moved {
                    hook.on_settled(&mut tx, false)
                        .await
                        .map_err(GenErr::from)?;
                }
                tx.commit().await.map_err(|_| GenErr::Other)?;
            } else {
                jobs.settle_video(
                    &reservation.id,
                    expected_status,
                    &expected_result,
                    new_status,
                    &new_result,
                )
                .await
                .map_err(|_| GenErr::Other)?;
            }
    }

    // A running video answers with its job (J13).
    let (output, fetched_job_id): (Output, Option<String>) = match &asked {
        Asked::Image(output) => (output.clone(), None),
        Asked::Video(VideoJob::Completed { id, output }) => {
            (output.clone(), Some(id.clone()))
        }
        Asked::Video(job) => {
            let status = match job {
                VideoJob::Queued { .. } => "queued",
                VideoJob::Running { .. } => "running",
                VideoJob::Failed { .. } => "failed",
                VideoJob::Completed { .. } => unreachable!(),
            };
            return Ok(GenerateOutcome::Progress {
                job_id: reservation.id.clone(),
                status,
                progress: job.progress(),
            });
        }
    };

    let fetched = match &fetched_job_id {
        Some(job_id) => json!({ "provider": req.provider.id(), "jobId": job_id }),
        None => json!({ "provider": req.provider.id() }),
    };

    // Check the output, save the file with its charge and spend,
    // then post it (J9, J10). A finished video that could not be
    // stored releases its claim so a later check retries it.
    let attach_outcome: Result<rakazo_db::run_artifacts::Attached, GenErr> = async {
        validate_generated(output.bytes.len(), output.mime, video).map_err(GenErr::from)?;
        req.signal.check().map_err(GenErr::from)?;
        let stored_charge = charge.as_ref().map(|saved_charge| StoredCharge {
            organization_id: saved_charge.organization_id.clone(),
            kind: req.kind.role(),
            micros: output.cost_micros.unwrap_or(saved_charge.micros),
        });
        let spend = match &req.source {
            MediaJobSource::Connection { model, .. } => {
                let listed = req.provider.prices_listed();
                let prices = req.provider.prices();
                let cost_micros = output.cost_micros.or_else(|| match req.kind {
                    MediaToolKind::Video if listed.is_some_and(|l| l.video) => {
                        Some(prices.video_micros)
                    }
                    MediaToolKind::Image if listed.is_some_and(|l| l.image) => {
                        Some(prices.image_micros * (1 + images.len() as i64))
                    }
                    _ => None,
                });
                Some(OwnKeySpend {
                    role: req.kind.role(),
                    provider: req.provider.id().to_owned(),
                    model: model.clone(),
                    cost_micros,
                    estimated: output.cost_micros.is_none(),
                })
            }
            MediaJobSource::Hosted => None,
        };
        let file_name = format!(
            "generated-{}.{}",
            reservation.id,
            file_extension(output.mime)
        );
        delivery
            .attach(
                &output,
                &file_name,
                &AttachJob {
                    id: reservation.id.clone(),
                    result: fetched.clone(),
                    charge: stored_charge,
                    spend,
                },
            )
            .await
            .map_err(GenErr::from)
    }
    .await;
    let attached = match attach_outcome {
        Ok(attached) => attached,
        Err(error) => {
            if video && fetched_job_id.is_some() {
                jobs.settle_video(
                    &reservation.id,
                    STATUS_POLLING,
                    &fetched,
                    STATUS_PENDING,
                    &fetched,
                )
                .await
                .ok();
            }
            if !video {
                jobs.fail_image(&reservation.id).await.ok();
            }
            return Err(error);
        }
    };
    delivery
        .publish(jobs.pool(), &attached.block, &reservation.id, &attached.artifact_id)
        .await
        .map_err(GenErr::from)?;
    Ok(GenerateOutcome::Completed {
        artifact_id: attached.artifact_id,
    })
}
