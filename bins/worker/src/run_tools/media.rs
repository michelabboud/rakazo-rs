//! `generate_image` and `generate_video` (PAG-16): the bot-facing
//! tools over the shared generation path. A call settles its
//! source first (saved job, then the run's sources), reads any
//! attached pictures before pricing an edit, and never asks the
//! service twice — the effect row's recovery hook re-reads the
//! saved job instead (U1). TS root: `callMediaTool` in
//! `run-tools-files.ts` (C) over `media-sources.ts`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use rakazo_adapters::AbortSignal;
use rakazo_adapters::ai_recipient::ai_recipient;
use rakazo_adapters::media::{MediaProvider, MediaSignal};
use rakazo_db::PgJobQueue;
use rakazo_db::billing::{
    HeldImage, MediaKind as DbMediaKind, MediaPrices, PriceMediaOutcome, price_media,
};
use rakazo_db::media_jobs::{
    MediaJobSource, MediaJobs, MediaRunRef, STATUS_COMPLETED, STATUS_FAILED,
};
use rakazo_db::run_artifacts::FileDeps;
use serde_json::{Value, json};

use super::context::RunToolContext;
use super::reply::ToolCall;
use super::registry::{Offer, ToolSpec};
use super::reply::{RecoverFn, ToolError, ToolHandler, ToolReply};
use crate::media::deliver::Delivery;
use crate::media::generate::{
    GenerateError, GenerateOutcome, GenerateRequest, MediaCharge, MediaPrice, MediaToolKind,
    PriceReply, generate_media_from_tool,
};
use crate::media::pictures::{attached_picture_ids, attached_source_images};
use crate::media::schedule_media_poll;
use crate::media::source::{
    MediaSourceDeps, ResolvedMediaSource, RunMediaSources, SourceError,
    media_video_provider_for_source, resolve_run_media_sources,
};
use crate::queue::WorkerQueue;

/// "Media generation is unavailable." (PAG-15/16 texts).
const MEDIA_UNAVAILABLE: &str = "Media generation is unavailable.";
/// "Video job is unavailable."
const VIDEO_JOB_UNAVAILABLE: &str = "Video job is unavailable.";
/// "The image model can't change an attached picture."
const IMAGE_EDITS_UNAVAILABLE: &str = "The image model can't change an attached picture.";

fn error_value(text: &str) -> Value {
    json!({ "error": text })
}

/// The hosted price check behind the shared path (M1–M5): the
/// saved charge is read from the job at billing time; only this
/// check refuses (the local plans below are BIL-14's).
struct HostedPrice {
    pool: sqlx::PgPool,
    space_id: String,
    provider: Arc<dyn MediaProvider>,
}

#[async_trait]
impl MediaPrice for HostedPrice {
    async fn price(
        &self,
        kind: MediaToolKind,
        held_by: Option<&HeldImage>,
        input_images: i64,
    ) -> Result<PriceReply, String> {
        let prices = self.provider.prices();
        let outcome = price_media(
            &self.pool,
            &self.space_id,
            match kind {
                MediaToolKind::Image => DbMediaKind::Image,
                MediaToolKind::Video => DbMediaKind::Video,
            },
            &MediaPrices {
                image_micros: prices.image_micros,
                video_micros: prices.video_micros,
            },
            input_images,
            held_by,
            Utc::now(),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(match outcome {
            PriceMediaOutcome::Charge {
                organization_id,
                micros,
            } => PriceReply::Charge(Some(MediaCharge {
                organization_id,
                micros,
            })),
            PriceMediaOutcome::Free => PriceReply::Charge(None),
            PriceMediaOutcome::Refused(text) => PriceReply::Refuse(text),
        })
    }
}

fn price_for(
    ctx: &RunToolContext,
    resolved: &ResolvedMediaSource,
    provider: &Arc<dyn MediaProvider>,
) -> Option<Arc<dyn MediaPrice>> {
    if matches!(resolved.record, MediaJobSource::Hosted) {
        Some(Arc::new(HostedPrice {
            pool: ctx.deps.pool.clone(),
            space_id: ctx.run.space_id.clone(),
            provider: Arc::clone(provider),
        }))
    } else {
        None
    }
}

/// Where a poll-by-id call's source comes from (J4): a settled
/// saved answer, the record saved on the job, unreadable, or
/// nothing saved at all (the normal path then reports it).
enum SavedJobSource {
    Settled(Value),
    Source(MediaJobSource),
    Unreadable,
    Absent,
}

async fn saved_job_source(ctx: &RunToolContext, args: &Value) -> SavedJobSource {
    let Some(job_id) = args.get("jobId").and_then(Value::as_str) else {
        return SavedJobSource::Absent;
    };
    let jobs = MediaJobs::new(ctx.deps.pool.clone());
    let job = match jobs
        .find_job_for_run(
            job_id,
            &ctx.run.space_id,
            &ctx.run.user_id,
            &ctx.run.bot_id,
            &ctx.run.thread_id,
        )
        .await
    {
        Ok(Some(job)) => job,
        _ => return SavedJobSource::Absent,
    };
    // A settled saved answer needs no provider at all (J4).
    let artifact_id = job
        .result
        .as_ref()
        .and_then(|result| result.get("artifactId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if job.status == STATUS_COMPLETED
        && let Some(artifact_id) = artifact_id
    {
        return SavedJobSource::Settled(json!({
            "status": "completed",
            "artifactId": artifact_id,
        }));
    }
    if job.status == STATUS_FAILED {
        return SavedJobSource::Settled(json!({ "status": "failed" }));
    }
    match MediaJobSource::from_request(&job.request) {
        Some(source) => SavedJobSource::Source(source),
        None => SavedJobSource::Unreadable,
    }
}

/// The run's settled sources, built once per run (the TS
/// `ctx.providers.media` closures cache their first build; a
/// failed key lookup inside a source is retried by that source).
#[derive(Default)]
struct MediaRunState {
    sources: tokio::sync::Mutex<Option<Arc<RunMediaSources>>>,
}

async fn run_media_sources(
    ctx: &Arc<RunToolContext>,
    deps: &MediaSourceDeps,
) -> Result<Arc<RunMediaSources>, SourceError> {
    let state = ctx.areas.get_or_init::<MediaRunState>();
    let mut slot = state.sources.lock().await;
    if let Some(sources) = slot.as_ref() {
        return Ok(Arc::clone(sources));
    }
    let sources = Arc::new(
        resolve_run_media_sources(deps, &ctx.run.user_id, &ctx.run.space_id).await?,
    );
    *slot = Some(Arc::clone(&sources));
    Ok(sources)
}

/// Whether the member declined this recipient (ACC-7 on the
/// media path, J2): the recipient key for the source's provider
/// against their declined list.
async fn media_recipient_declined(
    ctx: &RunToolContext,
    resolved: &ResolvedMediaSource,
    provider: &Arc<dyn MediaProvider>,
) -> Result<bool, String> {
    let provider_name: Option<String> = match &resolved.record {
        MediaJobSource::Connection { connection_id, .. } => {
            sqlx::query_scalar(
                r#"SELECT provider FROM user_model_credentials
                   WHERE id = $1 AND "userId" = $2"#,
            )
            .bind(connection_id)
            .bind(&ctx.run.user_id)
            .fetch_optional(&ctx.deps.pool)
            .await
            .map_err(|error| error.to_string())?
        }
        MediaJobSource::Hosted => Some(provider.id().to_owned()),
    };
    let Some(provider_name) = provider_name else {
        return Ok(false);
    };
    let Some(recipient) = ai_recipient(&provider_name, "model", None) else {
        return Ok(false);
    };
    let mut conn = ctx
        .deps
        .pool
        .acquire()
        .await
        .map_err(|error| error.to_string())?;
    let keys = rakazo_db::ai_consent::declined_keys(
        &mut conn,
        &ctx.run.user_id,
        &ctx.run.space_id,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(keys.contains(&recipient.key))
}

fn spawn_signal_watcher(
    source: AbortSignal,
    target: MediaSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !target.is_cancelled() {
            if source.is_aborted() {
                target.cancel();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
}

fn outcome_value(outcome: GenerateOutcome) -> Option<Value> {
    match outcome {
        GenerateOutcome::Error(text) => Some(error_value(&text)),
        GenerateOutcome::Completed { artifact_id } => Some(json!({
            "status": "completed",
            "artifactId": artifact_id,
        })),
        GenerateOutcome::Progress {
            job_id,
            status,
            progress,
        } => {
            let mut value = json!({ "jobId": job_id, "status": status });
            if let Some(progress) = progress {
                value["progress"] = json!(progress);
            }
            Some(value)
        }
        GenerateOutcome::AlreadyAttempted { job_id } => Some(json!({
            "jobId": job_id,
            "error": "Submission already attempted. Poll a video job; do not resubmit automatically.",
        })),
        GenerateOutcome::Nothing => None,
    }
}

/// Settle the run's source provider, or the reply it refuses with
/// (TS `callMediaTool` source steps, C113–141).
async fn settle_source(
    ctx: &Arc<RunToolContext>,
    call: &ToolCall,
    kind: MediaToolKind,
    source_deps: &MediaSourceDeps,
) -> Result<Option<ResolvedMediaSource>, ToolError> {
    // A poll by id settles from the job itself, settled answers
    // aside (J4): the record saved at submission decides.
    if kind == MediaToolKind::Video && call.args.get("prompt").is_none() {
        match saved_job_source(ctx, &call.args).await {
            SavedJobSource::Source(record) => {
                return match media_video_provider_for_source(
                    source_deps,
                    &ctx.run.user_id,
                    &record,
                )
                .await
                {
                    Ok(Some(provider)) => Ok(Some(ResolvedMediaSource { record, provider })),
                    Ok(None) => Ok(None),
                    Err(SourceError::Unavailable) => {
                        tracing::warn!("media.connection_secret_unavailable");
                        Ok(None)
                    }
                    Err(SourceError::Other(message)) => Err(ToolError::Failed(message)),
                };
            }
            SavedJobSource::Absent | SavedJobSource::Settled(_) => {}
            SavedJobSource::Unreadable => return Ok(None),
        }
    }
    let sources = match run_media_sources(ctx, source_deps).await {
        Ok(sources) => sources,
        Err(SourceError::Unavailable) => {
            tracing::warn!("media.connection_secret_unavailable");
            return Ok(None);
        }
        Err(SourceError::Other(message)) => return Err(ToolError::Failed(message)),
    };
    let media_source = match kind {
        MediaToolKind::Image => sources.image.as_ref(),
        MediaToolKind::Video => sources.video.as_ref(),
    };
    match media_source {
        None => Ok(None),
        Some(media_source) => match media_source.resolve().await {
            Ok(resolved) => Ok(resolved),
            Err(SourceError::Unavailable) => {
                tracing::warn!("media.connection_secret_unavailable");
                Ok(None)
            }
            Err(SourceError::Other(message)) => Err(ToolError::Failed(message)),
        },
    }
}

/// One tool call (TS `callMediaTool`): `None` only for the
/// recover probe that found nothing saved.
async fn call_media_tool(
    ctx: Arc<RunToolContext>,
    call: ToolCall,
    kind: MediaToolKind,
    recover_only: bool,
) -> Result<Option<Value>, ToolError> {
    if rakazo_core::runs::run_state::is_background_run_trigger(Some(&ctx.run.trigger)) {
        return Ok(Some(error_value(MEDIA_UNAVAILABLE)));
    }
    let source_deps = MediaSourceDeps {
        pool: ctx.deps.pool.clone(),
        secret_key: (ctx.deps.env)("ENCRYPTION_KEY"),
        transport: Arc::clone(&ctx.deps.media_transport),
        hosted: ctx.deps.hosted_media.clone(),
    };
    // A settled saved answer for this jobId needs no source (J4).
    if kind == MediaToolKind::Video
        && call.args.get("prompt").is_none()
        && let SavedJobSource::Settled(value) = saved_job_source(&ctx, &call.args).await
    {
        return Ok(Some(value));
    }
    let Some(resolved) = settle_source(&ctx, &call, kind, &source_deps).await? else {
        return Ok(Some(error_value(MEDIA_UNAVAILABLE)));
    };
    let provider = Arc::clone(&resolved.provider);
    let price = price_for(&ctx, &resolved, &provider);

    // Attached pictures for an edit (J1/J2): read only after the
    // editor and the recipient check pass, priced before reading.
    let mut images = Vec::new();
    if kind == MediaToolKind::Image
        && call.args.get("use_attached_images").and_then(Value::as_bool) == Some(true)
        && !recover_only
    {
        if !provider.capabilities().image_edits {
            return Ok(Some(error_value(IMAGE_EDITS_UNAVAILABLE)));
        }
        if media_recipient_declined(&ctx, &resolved, &provider)
            .await
            .map_err(ToolError::Failed)?
        {
            return Ok(Some(error_value(MEDIA_UNAVAILABLE)));
        }
        let ids = attached_picture_ids(
            &ctx.deps.pool,
            ctx.deps.ring.as_ref(),
            &ctx.run.space_id,
            &ctx.run.thread_id,
            &ctx.run.run_id,
            ctx.run.source_message_id.as_deref(),
            &ctx.run.trigger,
        )
        .await
        .map_err(ToolError::Failed)?;
        if ids.is_empty() {
            return Ok(Some(error_value("No picture is attached to this message.")));
        }
        if let Some(price) = &price {
            match price.price(kind, None, ids.len() as i64).await {
                Ok(PriceReply::Refuse(text)) => return Ok(Some(error_value(&text))),
                Ok(_) => {}
                Err(message) => return Err(ToolError::Failed(message)),
            }
        }
        images = match attached_source_images(
            &ctx.deps.pool,
            ctx.deps.ring.as_ref(),
            &ctx.deps.files,
            &*ctx.deps.render,
            &ctx.run.space_id,
            &ids,
        )
        .await
        {
            Ok(images) => images,
            Err(text) => return Ok(Some(error_value(&text))),
        };
        if images.is_empty() {
            return Ok(Some(error_value("No picture is attached to this message.")));
        }
    }

    let thread_generation: Option<i64> = sqlx::query_scalar(
        r#"SELECT "historyCompactionGeneration"::bigint FROM threads WHERE id = $1"#,
    )
    .bind(&ctx.run.thread_id)
    .fetch_optional(&ctx.deps.pool)
    .await
    .map_err(|error| ToolError::Failed(error.to_string()))?;

    let jobs = MediaJobs::new(ctx.deps.pool.clone());
    let run_ref = MediaRunRef {
        id: ctx.run.run_id.clone(),
        thread_id: ctx.run.thread_id.clone(),
        bot_id: ctx.run.bot_id.clone(),
        user_id: ctx.run.user_id.clone(),
        space_id: ctx.run.space_id.clone(),
    };
    let delivery = Delivery {
        jobs: jobs.clone(),
        files: FileDeps {
            pool: ctx.deps.pool.clone(),
            files: ctx.deps.files.clone(),
            ring: ctx.deps.ring.clone(),
            max_upload_size_bytes: None,
        },
        ring: ctx.deps.ring.clone(),
        run: run_ref.clone(),
        group_id: ctx.run.group_id.clone(),
        operation_id: call.execution_id.clone(),
        after_run: false,
        provider_id: provider.id().to_owned(),
        on_settled: None,
    };
    let execution_id = call
        .effect_id
        .clone()
        .unwrap_or_else(|| call.execution_id.clone());
    let signal = MediaSignal::new();
    let watcher = spawn_signal_watcher(ctx.signal.clone(), signal.clone());
    let outcome = generate_media_from_tool(
        &jobs,
        &delivery,
        GenerateRequest {
            kind,
            args: &call.args,
            execution_id: &execution_id,
            recover_only,
            images,
            provider,
            source: resolved.record.clone(),
            run: run_ref,
            thread_generation,
            price,
            signal: &signal,
        },
    )
    .await;
    watcher.abort();
    match outcome {
        Err(GenerateError::Aborted) => {
            Err(ToolError::Failed("Media generation was aborted".to_owned()))
        }
        Err(GenerateError::Paused) => Err(ToolError::Failed(MEDIA_UNAVAILABLE.to_owned())),
        Ok(outcome) => {
            // J13: a queued or running video gets its checks
            // scheduled behind the poll job; a queue failure only
            // logs (the recovery pass finds the row again).
            if let GenerateOutcome::Progress {
                job_id,
                status,
                ..
            } = &outcome
                && matches!(*status, "queued" | "running")
            {
                let created_at: Option<chrono::DateTime<Utc>> = match sqlx::query(
                    r#"SELECT "createdAt" AS created_at FROM external_effects WHERE id = $1"#,
                )
                .bind(job_id)
                .fetch_optional(&ctx.deps.pool)
                .await
                {
                    Ok(Some(row)) => {
                        rakazo_db::pg_timestamp::utc_timestamp(&row, "created_at").ok()
                    }
                    _ => None,
                };
                if let Some(created_at) = created_at {
                    let queue =
                        WorkerQueue::pg(PgJobQueue::new(ctx.deps.pool.clone()));
                    schedule_media_poll(&queue, job_id, created_at).await;
                }
            }
            Ok(outcome_value(outcome))
        }
    }
}

fn media_handler(kind: MediaToolKind) -> ToolHandler {
    Arc::new(move |ctx, call| {
        Box::pin(async move {
            match call_media_tool(ctx, call, kind, false).await? {
                Some(value) => Ok(ToolReply::new(value)),
                None => Ok(ToolReply::new(error_value(MEDIA_UNAVAILABLE))),
            }
        })
    })
}

/// The recovery hook (U1): a crashed call re-reads its saved job
/// and answers from it, or settles uncertain when nothing saved.
fn media_recover(kind: MediaToolKind) -> RecoverFn {
    Arc::new(move |ctx, call| {
        Box::pin(async move {
            call_media_tool(ctx, call, kind, true)
                .await
                .map(|value| value.map(ToolReply::new))
        })
    })
}

/// Offer gating (O1): hidden in background and creation runs and
/// while no source makes the kind within the allowance (the
/// loader computed that into the scope at turn load).
fn media_offer(kind: MediaToolKind) -> super::registry::OfferFn {
    Arc::new(move |ctx| {
        if ctx.run.trigger == "created" {
            return Offer::Hidden;
        }
        if rakazo_core::runs::run_state::is_background_run_trigger(Some(&ctx.run.trigger)) {
            return Offer::Hidden;
        }
        let enabled = match kind {
            MediaToolKind::Image => ctx.media_images_enabled,
            MediaToolKind::Video => ctx.media_video_enabled,
        };
        if enabled {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    })
}

fn image_spec() -> ToolSpec {
    let mut spec = ToolSpec::effect(
        "generate_image",
        "Generate or edit an image attached to the user's message; the finished picture is posted to the chat automatically",
        media_handler(MediaToolKind::Image),
    );
    spec.input_schema = json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string", "minLength": 1, "maxLength": 4000},
            "use_attached_images": {"type": "boolean"}
        },
        "required": ["prompt"],
        "additionalProperties": false
    });
    spec.offer = media_offer(MediaToolKind::Image);
    spec.recover = Some(media_recover(MediaToolKind::Image));
    spec
}

fn video_spec() -> ToolSpec {
    let mut spec = ToolSpec::effect(
        "generate_video",
        "Generate a video from a prompt; the finished video is posted to the chat automatically (generation takes minutes)",
        media_handler(MediaToolKind::Video),
    );
    spec.input_schema = json!({
        "type": "object",
        "properties": {
            "prompt": {"type": "string", "minLength": 1, "maxLength": 4000},
            "jobId": {"type": "string", "minLength": 1, "maxLength": 200}
        },
        "additionalProperties": false
    });
    spec.offer = media_offer(MediaToolKind::Video);
    spec.recover = Some(media_recover(MediaToolKind::Video));
    spec
}

pub fn register(registrar: &mut super::registry::ToolRegistrar, _deps: &crate::run_tools::context::ToolDeps) {
    registrar.tool(image_spec());
    registrar.tool(video_spec());
}
