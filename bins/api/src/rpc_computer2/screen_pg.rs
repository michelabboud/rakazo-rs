//! Screen control procedures over PostgreSQL (TOOL-32): TS
//! routes `computer.ts` (takeover/release/input/uploadFile/
//! terminalUrl/screenUrl/preview/heartbeat) on the control
//! procedures in `rakazo_db::computer_control` +
//! `rakazo_computers::control`. The takeover/release/heartbeat
//! arms replace the supervisor-era record mirrors in
//! `rpc_computer2.rs`.

use std::sync::Arc;

use base64::Engine as _;
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::{PgPool, Row as _};

use rakazo_adapters::computer_providers::descriptor;
use rakazo_adapters::computers::{
    ComputerAction, ComputerActionRequest, ComputerInput, ControlLeaseRef, PortableFile,
    SandboxError, SandboxProvider, ScreenRequest, ScreenView, TerminalRequest,
};
use rakazo_adapters::types::AdapterContext;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_computers::control::{
    ControlError, ControlGrant, expire_stale_for_computer, keep_computer_awake,
    release_screen_control, renew_screen_control, schedule_computer_sleep, take_screen_control,
};
use rakazo_computers::{RoutedProvider, SandboxEnv};
use rakazo_contracts::computers::{
    ComputerPointerInput, ComputerPointerKind, ComputerReleaseReason, ExistingLease,
    HeartbeatInput, PreviewInput, ReleaseComputerInput, ScreenUrlInput, TakeoverInput,
    TerminalUrlOutput, UploadFileInput,
};
use rakazo_db::computer_control::{
    BotComputer, ComputerControlRow, lookup_bot_computer, mark_computer_gone,
    record_computer_run_end, waiting_takeover_run,
};
use rakazo_db::error::DbError;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::reactions::answer_takeover_request;

use super::{
    Actor, COMPUTER_CONTROL_ALREADY_HELD, PgComputerStore, RpcError, conflict, entity_not_found,
    forbidden, ok, parse, to_value,
};

mod support;

pub(crate) use support::resolve_screen_proxy_secret;

use support::{
    attachment_size_label, control_ended, parse_computer_mode, payload_number,
    payload_string, resolve_bot_upload_path, resolve_web_origin, scroll_direction,
    transfer_max_bytes,
    with_view_only,
};

pub(super) const DEV_SCREEN_PROXY_SECRET_PLACEHOLDER: &str = "dev-screen-proxy-secret-change-me-32chars";
const COMPUTER_SCREEN_PATH: &str = "/computer-screen/screen.html";

/// The PG screen surface: the routed sandbox plus the control
/// orchestration, built once per store.
pub struct ComputerScreenPg {
    pool: PgPool,
    queue: PgJobQueue,
    sandbox: Arc<RoutedProvider>,
    ring: Option<Arc<ContentKeyRing>>,
    screen_secret: Result<String, String>,
    web_origin: String,
}

impl ComputerScreenPg {
    pub async fn build(pool: PgPool) -> Result<Arc<Self>, String> {
        let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
        let sandbox_env = SandboxEnv::new(
            rakazo_adapters::sandbox::provider_env::resolve_sandbox_provider(&env_map),
            rakazo_adapters::sandbox::provider_env::sandbox_provider_options_from_env(&env_map)
                .map_err(|error| error.to_string())?,
        );
        let secrets = rakazo_db::secrets::SecretStore::from_process_env()
            .ok()
            .map(Arc::new);
        let sandbox =
            rakazo_computers::create_run_sandbox(Some(pool.clone()), secrets, &sandbox_env)
                .await
                .map_err(|error| error.to_string())?;
        Ok(Arc::new(Self {
            queue: PgJobQueue::new(pool.clone()),
            pool,
            sandbox: Arc::new(sandbox),
            ring: ContentKeyRing::from_process_env().map(Arc::new),
            screen_secret: resolve_screen_proxy_secret(),
            web_origin: resolve_web_origin(),
        }))
    }

    fn secret(&self) -> Result<&str, RpcError> {
        match &self.screen_secret {
            Ok(secret) => Ok(secret),
            Err(message) => Err(RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: message.clone(),
                status: 500,
            }),
        }
    }

    fn ring(&self) -> Option<&Arc<ContentKeyRing>> {
        self.ring.as_ref()
    }

    async fn lookup(
        &self,
        actor: &Actor,
        procedure: &str,
        bot_id: &str,
    ) -> Result<BotComputer, RpcError> {
        lookup_bot_computer(
            &self.pool,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            bot_id,
        )
        .await
        .map_err(db_error)?
        .ok_or_else(|| entity_not_found(procedure, "bot", bot_id))
    }

    /// Adapter context for a screen operation, carrying the
    /// execution lease's screen lease id when a run holds the
    /// computer (TS `computerScreenContext`).
    async fn screen_context(
        &self,
        actor: &Actor,
        computer_id: &str,
        bot_id: &str,
        operation: &str,
    ) -> AdapterContext {
        let mut context =
            AdapterContext::new(operation, actor.space_id.as_str(), actor.user_id.as_str());
        context.bot_id = Some(bot_id.to_owned());
        let lease = sqlx::query(
            r#"SELECT "runId", fence FROM computer_execution_leases
               WHERE "computerId" = $1 AND "botId" = $2 AND "expiresAt" > now()"#,
        )
        .bind(computer_id)
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await;
        if let Ok(Some(lease)) = lease {
            let run_id: String = lease.try_get("runId").unwrap_or_default();
            let fence: i64 = lease.try_get("fence").unwrap_or(0);
            context.screen_lease_id = Some(format!("{run_id}:{fence}"));
        }
        context
    }

    /// Clear a gone sandbox ref so the UI offers a boot (TS
    /// `clearGoneSandbox`): true when the error was gone-ness.
    async fn clear_gone(&self, computer: &ComputerControlRow, error: &SandboxError) -> bool {
        if !matches!(error, SandboxError::ComputerNotFound) {
            return false;
        }
        tracing::warn!(
            "computer {} sandbox {:?} is gone",
            computer.id,
            computer.provider_ref
        );
        if let Ok(true) = mark_computer_gone(
            &self.pool,
            &computer.id,
            computer.provider_ref.as_deref().unwrap_or_default(),
            None,
        )
        .await
        {
            record_computer_run_end(&self.pool, &computer.id, computer.running_since, "gone").await;
        }
        true
    }

    async fn expire_stale(&self, computer: Option<&ComputerControlRow>) -> Result<bool, RpcError> {
        expire_stale_for_computer(
            &self.pool,
            &self.queue,
            self.ring(),
            &self.sandbox,
            computer,
        )
        .await
        .map_err(|error| control_error(&error, "computer.status"))
    }
}

fn db_error(error: DbError) -> RpcError {
    tracing::error!(error = %error, "computer control db failed");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal Server Error".into(),
        status: 500,
    }
}

fn provider_error(error: &SandboxError) -> RpcError {
    tracing::error!(error = %error, "computer provider failed");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal Server Error".into(),
        status: 500,
    }
}

fn control_error(error: &ControlError, procedure: &str) -> RpcError {
    match error {
        ControlError::BotNotFound => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: "Internal Server Error".into(),
            status: 500,
        },
        ControlError::MustBeRunning => RpcError::bad_request("computer must be running"),
        ControlError::AnotherPerson => conflict("Someone else is using this computer"),
        ControlError::AlreadyHeld => RpcError {
            code: "CONFLICT",
            message: format!(
                "You already control this computer. ({COMPUTER_CONTROL_ALREADY_HELD})"
            ),
            status: 409,
        },
        ControlError::Busy => conflict("Computer is busy"),
        ControlError::ScheduleFailed(message) => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: message.clone(),
            status: 500,
        },
        ControlError::Provider(inner) => provider_error(inner),
        ControlError::Db(inner) => {
            tracing::error!(error = %inner, procedure = %procedure, "computer control db failed");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
        ControlError::Sqlx(inner) => {
            tracing::error!(error = %inner, procedure = %procedure, "computer control db failed");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
    }
}

impl ComputerScreenPg {
    pub async fn takeover(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: TakeoverInput = parse(input, "computer.takeover")?;
        let grant: ControlGrant = take_screen_control(
            &self.pool,
            &self.queue,
            self.ring(),
            &self.sandbox,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            parsed.bot_id.as_str(),
            parsed.existing_lease.as_ref().map(|lease| match lease {
                ExistingLease::Reject => "reject",
                ExistingLease::Replace => "replace",
            }),
        )
        .await
        .map_err(|error| match &error {
            ControlError::BotNotFound => {
                entity_not_found("computer.takeover", "bot", parsed.bot_id.as_str())
            }
            other => control_error(other, "computer.takeover"),
        })?;
        let lease_id = rakazo_contracts::ids::Id::new(grant.lease_id).map_err(|_| RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: "Internal Server Error".into(),
            status: 500,
        })?;
        Ok(to_value(&rakazo_contracts::computers::TakeoverOutput {
            lease_id,
            expires_at: grant
                .expires_at
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
        }))
    }

    /// Hand back this person's control of the bot's screen
    /// (TS `handBack` in the release procedure).
    async fn hand_back(
        &self,
        actor: &Actor,
        bot_id: &str,
        lease_id: Option<&str>,
    ) -> Result<(), RpcError> {
        let bot = self.lookup(actor, "computer.release", bot_id).await?;
        if let Some(computer) = &bot.computer {
            release_screen_control(
                &self.pool,
                &self.queue,
                self.ring(),
                &self.sandbox,
                actor.space_id.as_str(),
                actor.user_id.as_str(),
                computer,
                bot_id,
                "released",
                lease_id,
                "screen.release",
            )
            .await
            .map_err(|error| control_error(&error, "computer.release"))?;
        }
        Ok(())
    }

    pub async fn release(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ReleaseComputerInput = parse(input, "computer.release")?;
        if parsed.reason.is_none() && parsed.run_id.is_none() {
            self.hand_back(
                actor,
                parsed.bot_id.as_str(),
                parsed.lease_id.as_ref().map(|id| id.as_str()),
            )
            .await?;
            return Ok(ok());
        }
        let reason = match &parsed.reason {
            Some(ComputerReleaseReason::Skipped) => "skipped",
            _ => "done",
        };
        let answered = self
            .answer_computer_request(
                actor,
                &parsed.bot_id.to_string(),
                reason,
                parsed.run_id.as_ref(),
            )
            .await?;
        if answered {
            return Ok(ok());
        }
        // The card waits for its answer to land, so one that
        // changed nothing must say so.
        if parsed.run_id.is_some() {
            return Err(conflict("The bot is no longer waiting"));
        }
        self.hand_back(
            actor,
            parsed.bot_id.as_str(),
            parsed.lease_id.as_ref().map(|id| id.as_str()),
        )
        .await?;
        Ok(ok())
    }

    /// Answer a bot's request for help on its screen (TS
    /// `answerComputerRequest`): only the person it asked
    /// answers; control is handed back before the answer lands.
    async fn answer_computer_request(
        &self,
        actor: &Actor,
        bot_id: &str,
        reason: &str,
        run_id: Option<&rakazo_contracts::ids::Id>,
    ) -> Result<bool, RpcError> {
        let Some(bot) = lookup_bot_computer(
            &self.pool,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            bot_id,
        )
        .await
        .map_err(db_error)?
        else {
            return Ok(false);
        };
        if bot.archived_at.is_some() {
            return Ok(false);
        }
        let Some(computer) = &bot.computer else {
            return Ok(false);
        };
        let Some((waiting_id, waiting_user)) = waiting_takeover_run(
            &self.pool,
            actor.space_id.as_str(),
            bot_id,
            computer,
            run_id.map(|id| id.as_str()),
        )
        .await
        .map_err(db_error)?
        else {
            return Ok(false);
        };
        if waiting_user != actor.user_id.as_str() {
            return Err(conflict("The bot is waiting for someone else"));
        }
        release_screen_control(
            &self.pool,
            &self.queue,
            self.ring(),
            &self.sandbox,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            computer,
            bot_id,
            reason,
            None,
            "screen.release",
        )
        .await
        .map_err(|error| control_error(&error, "computer.release"))?;
        let answered = answer_takeover_request(
            &self.pool,
            self.ring(),
            actor.space_id.as_str(),
            bot_id,
            &waiting_id,
            reason,
        )
        .await
        .map_err(|error| {
            tracing::error!(error = ?error, "answer takeover request failed");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        })?;
        if !answered {
            return Ok(false);
        }
        rakazo_db::chat_blocks::wake_run(&self.pool, &waiting_id).await;
        Ok(true)
    }

    pub async fn heartbeat(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: HeartbeatInput = parse(input, "computer.heartbeat")?;
        let bot = self
            .lookup(actor, "computer.heartbeat", parsed.bot_id.as_str())
            .await?;
        let computer = bot.computer.as_ref();
        let holder = holds_expected(
            computer,
            &bot.bot_id,
            actor,
            parsed.control_lease_id.as_ref(),
        )?;
        if holder
            && let Some(computer) = computer
            && let Some(lease_id) = &computer.control_lease_id
        {
            let renewed = renew_screen_control(
                &self.pool,
                &computer.id,
                lease_id,
                rakazo_computers::control::control_lease_expires_at(Utc::now()),
                Utc::now(),
            )
            .await
            .map_err(|error| control_error(&error, "computer.heartbeat"))?;
            if !renewed && parsed.control_lease_id.is_some() {
                return Err(control_ended());
            }
        }
        if let Some(computer) = &bot.computer
            && computer.state == "running"
            && computer.provider_ref.is_some()
        {
            let _ = sqlx::query(
                r#"UPDATE computers SET "updatedAt" = now() WHERE id = $1 AND state = 'running'"#,
            )
            .bind(&computer.id)
            .execute(&self.pool)
            .await;
            schedule_computer_sleep(&self.queue, &computer.id).await;
            let reference = computer.computer_ref(&bot.bot_id);
            let _ = self.sandbox.keep_alive(&reference).await;
        }
        Ok(ok())
    }
}

/// TS `holdsExpectedComputerControl`: an expected lease that
/// does not match the held one ends the call (CONFLICT).
fn holds_expected(
    computer: Option<&ComputerControlRow>,
    bot_id: &str,
    actor: &Actor,
    expected_lease_id: Option<&rakazo_contracts::ids::Id>,
) -> Result<bool, RpcError> {
    let holder = computer.is_some_and(|computer| {
        computer.holds_computer_control(bot_id, actor.user_id.as_str(), Utc::now())
    });
    if let Some(expected) = expected_lease_id
        && (!holder
            || computer.and_then(|c| c.control_lease_id.as_deref()) != Some(expected.as_str()))
    {
        return Err(control_ended());
    }
    Ok(holder)
}

impl ComputerScreenPg {
    pub async fn input(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ComputerPointerInput = parse(input, "computer.input")?;
        let bot_id = parsed.bot_id.as_str();
        let bot = self.lookup(actor, "computer.input", bot_id).await?;
        let computer = bot.computer.as_ref();
        let holds = computer.is_some_and(|computer| {
            computer.holds_computer_control(bot_id, actor.user_id.as_str(), Utc::now())
        });
        if !holds {
            self.expire_stale(computer).await?;
            return Err(forbidden("Forbidden"));
        }
        let computer = computer.expect("holds implies a computer");
        if computer.provider_ref.is_none() {
            return Ok(ok());
        }
        let reference = computer.computer_ref(bot_id);
        let lease_ref = ControlLeaseRef {
            lease_id: computer.control_lease_id.clone().unwrap_or_default(),
            holder: "user".to_owned(),
            fence: i64::from(computer.control_fence),
        };
        let context = self
            .screen_context(actor, &computer.id, bot_id, "input")
            .await;
        // Teaching is recorded by the taught-skills session
        // (MEM-12 not yet ported in Rust): until then every input
        // applies straight to the desktop, never recorded.
        match parsed.kind {
            ComputerPointerKind::Key => {
                let key = payload_string(&parsed.payload, "key");
                self.sandbox
                    .send_input(
                        &reference,
                        ComputerInput::Key {
                            key,
                            modifiers: None,
                        },
                        &lease_ref,
                        &context,
                    )
                    .await
                    .map_err(|error| provider_error(&error))?;
            }
            ComputerPointerKind::Clipboard => {
                let text = payload_string(&parsed.payload, "text");
                self.sandbox
                    .send_input(
                        &reference,
                        ComputerInput::Clipboard { text },
                        &lease_ref,
                        &context,
                    )
                    .await
                    .map_err(|error| provider_error(&error))?;
            }
            ComputerPointerKind::Pointer => {
                let x = payload_number(&parsed.payload, "x").unwrap_or(0.0);
                let y = payload_number(&parsed.payload, "y").unwrap_or(0.0);
                let button = match parsed.payload.get("button").and_then(Value::as_str) {
                    Some(button) => button.to_owned(),
                    None => "left".to_owned(),
                };
                let pointer_type = match parsed.payload.get("type").and_then(Value::as_str) {
                    Some(kind) => kind.to_owned(),
                    None => "click".to_owned(),
                };
                self.sandbox
                    .send_input(
                        &reference,
                        ComputerInput::Pointer {
                            x,
                            y,
                            button: Some(button),
                            pointer_type,
                        },
                        &lease_ref,
                        &context,
                    )
                    .await
                    .map_err(|error| provider_error(&error))?;
            }
            ComputerPointerKind::Scroll => {
                let direction = scroll_direction(parsed.payload.get("direction"));
                let amount = payload_number(&parsed.payload, "amount").unwrap_or(3.0);
                let (x, y) = match (
                    payload_number(&parsed.payload, "x"),
                    payload_number(&parsed.payload, "y"),
                ) {
                    (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => {
                        (Some(x.round()), Some(y.round()))
                    }
                    _ => (None, None),
                };
                self.sandbox
                    .act(
                        &reference,
                        ComputerActionRequest {
                            actions: vec![ComputerAction::Scroll {
                                direction,
                                amount: Some(amount),
                                x,
                                y,
                            }],
                            observe: None,
                            settle_ms: None,
                        },
                        &context,
                    )
                    .await
                    .map_err(|error| provider_error(&error))?;
            }
        }
        let _ = sqlx::query(
            r#"UPDATE computers SET "updatedAt" = now() WHERE id = $1 AND state = 'running'"#,
        )
        .bind(&computer.id)
        .execute(&self.pool)
        .await;
        schedule_computer_sleep(&self.queue, &computer.id).await;
        Ok(ok())
    }

    pub async fn upload_file(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: UploadFileInput = parse(input, "computer.uploadFile")?;
        let bot_id = parsed.bot_id.as_str();
        let mut bot = self.lookup(actor, "computer.uploadFile", bot_id).await?;
        if self.expire_stale(bot.computer.as_ref()).await? {
            bot = self.lookup(actor, "computer.uploadFile", bot_id).await?;
        }
        let Some(computer) = bot.computer.clone() else {
            return Err(entity_not_found("computer.uploadFile", "bot", bot_id));
        };
        if computer.state != "running" || computer.provider_ref.is_none() {
            return Err(conflict("Start the computer first."));
        }
        if !computer.holds_computer_control(bot_id, actor.user_id.as_str(), Utc::now()) {
            return Err(forbidden("Take control first."));
        }
        let max_bytes = transfer_max_bytes(&computer.kind);
        let oversized =
            |label: &str| RpcError::bad_request(format!("File exceeds the {label} upload limit."));
        if parsed.content_base64.len() > (max_bytes.div_ceil(3)) * 4 {
            return Err(oversized(&attachment_size_label(max_bytes)));
        }
        let content = base64::engine::general_purpose::STANDARD
            .decode(parsed.content_base64.as_bytes())
            .unwrap_or_default();
        if content.len() > max_bytes {
            return Err(oversized(&attachment_size_label(max_bytes)));
        }
        keep_computer_awake(&self.pool, &self.queue, &computer.id).await;
        let stored_path = resolve_bot_upload_path(&computer.scope, bot_id, &parsed.path)?;
        let reference = computer.computer_ref(bot_id);
        let context = self
            .screen_context(actor, &computer.id, bot_id, "upload")
            .await;
        self.sandbox
            .write_file(
                &reference,
                PortableFile {
                    path: stored_path,
                    content,
                    executable: false,
                },
                &context,
            )
            .await
            .map_err(|error| provider_error(&error))?;
        Ok(ok())
    }
}

/// The server's file limit, lowered to what the computer's own
/// transport can carry (TS `transferMaxBytes`).
impl ComputerScreenPg {
    fn scope_for(
        bot: &BotComputer,
        computer: &ComputerControlRow,
    ) -> rakazo_core::node::screen_capability::ScreenCapabilityScope {
        rakazo_core::node::screen_capability::ScreenCapabilityScope {
            bot_id: bot.bot_id.clone(),
            computer_id: computer.id.clone(),
            bot_generation: i64::from(bot.screen_generation),
            computer_generation: i64::from(computer.screen_generation),
            control_lease_id: computer.control_lease_id.clone(),
        }
    }

    fn seal(
        &self,
        url: &str,
        bot: &BotComputer,
        computer: &ComputerControlRow,
        headers: Option<&std::collections::BTreeMap<String, String>>,
        tunnel: Option<&str>,
    ) -> Result<String, RpcError> {
        let secret = self.secret()?;
        rakazo_core::node::screen_capability::add_screen_proxy_capability(
            url,
            secret,
            &self.web_origin,
            &Self::scope_for(bot, computer),
            Utc::now().timestamp_millis(),
            headers,
            tunnel,
        )
        .map_err(|error| RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: error.to_string(),
            status: 500,
        })
    }

    pub async fn screen_url(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScreenUrlInput = parse(input, "computer.screenUrl")?;
        let bot_id = parsed.bot_id.as_str();
        let mut bot = self.lookup(actor, "computer.screenUrl", bot_id).await?;
        if self.expire_stale(bot.computer.as_ref()).await? {
            bot = self.lookup(actor, "computer.screenUrl", bot_id).await?;
        }
        let Some(computer) = bot.computer.clone() else {
            return Ok(to_value(&json!({ "url": null })));
        };
        if computer.provider_ref.is_none()
            || (computer.state != "running" && computer.state != "booting")
        {
            return Ok(to_value(&json!({ "url": null })));
        }
        // Everyone in the Space can watch; only the person
        // holding control can drive it.
        let holder = holds_expected(
            Some(&computer),
            bot_id,
            actor,
            parsed.control_lease_id.as_ref(),
        )?;
        let interactive = holder && parsed.view_only != Some(true);
        let reference = computer.computer_ref(bot_id);
        let context = self
            .screen_context(actor, &computer.id, bot_id, "screen")
            .await;
        let session = match self
            .sandbox
            .connect_screen(
                &reference,
                ScreenRequest {
                    view: ScreenView::Stream,
                    interactive,
                    control_token: if interactive {
                        computer.control_lease_id.clone()
                    } else {
                        None
                    },
                },
                &context,
            )
            .await
        {
            Ok(session) => session,
            Err(error) => {
                if matches!(error, SandboxError::ScreenUnavailable) {
                    return Err(RpcError {
                        code: "CONFLICT",
                        message: error.to_string(),
                        status: 409,
                    });
                }
                if self.clear_gone(&computer, &error).await {
                    return Ok(to_value(&json!({ "url": null })));
                }
                return Err(provider_error(&error));
            }
        };
        let Some(session_url) = &session.url else {
            return Ok(to_value(&json!({ "url": null })));
        };
        if parsed.preview != Some(true) {
            schedule_computer_sleep(&self.queue, &bot.computer.as_ref().expect("computer").id)
                .await;
        }
        let view_url = with_view_only(session_url, !interactive);
        let headers = session.headers.as_ref().map(|map| {
            map.iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<std::collections::BTreeMap<_, _>>()
        });
        let url = self.seal(
            &view_url,
            &bot,
            &computer,
            headers.as_ref(),
            session.tunnel.as_deref(),
        )?;
        let mut output = json!({ "url": url });
        // The web viewer serves its own SDK and only allows
        // same-origin framing. The fragment carries the one-use
        // login without sending it in the request for the viewer
        // itself.
        if parsed.view_only == Some(true)
            && session.single_use_sign_in.is_some()
            && url == view_url
            && let Ok(issued) = url::Url::parse(&view_url)
            && issued.scheme() != "http"
            && issued.scheme() != "https"
        {
            let viewer_url = format!(
                "{}{COMPUTER_SCREEN_PATH}",
                self.web_origin.trim_end_matches('/')
            );
            let mut viewer = url::Url::parse(&viewer_url).expect("viewer url");
            viewer.set_fragment(Some(issued.query().unwrap_or_default()));
            output["externalUrl"] = Value::String(viewer.to_string());
        }
        if let Some(sign_in) = &session.single_use_sign_in {
            output["singleUseSignIn"] = json!({
                "screen": format!(
                    "{}:{}",
                    sign_in.screen,
                    if interactive { "control" } else { "view" }
                ),
            });
        }
        Ok(output)
    }

    pub async fn terminal_url(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let bot_id = input.get("botId").and_then(Value::as_str).ok_or_else(|| {
            RpcError::bad_request("computer.terminalUrl input is invalid: missing botId")
        })?;
        let mut bot = self.lookup(actor, "computer.terminalUrl", bot_id).await?;
        if self.expire_stale(bot.computer.as_ref()).await? {
            bot = self.lookup(actor, "computer.terminalUrl", bot_id).await?;
        }
        let Some(computer) = bot.computer.clone() else {
            return Ok(to_value(&TerminalUrlOutput { url: None }));
        };
        let terminal_capable =
            descriptor(&computer.kind).is_some_and(|definition| definition.capabilities.terminal);
        if computer.provider_ref.is_none() || computer.state != "running" || !terminal_capable {
            return Ok(to_value(&TerminalUrlOutput { url: None }));
        }
        // Same rule as the interactive screen: only the user
        // holding this bot's control lease.
        if !computer.holds_computer_control(bot_id, actor.user_id.as_str(), Utc::now())
            || computer.control_lease_id.is_none()
        {
            return Err(forbidden("Take control first."));
        }
        let reference = computer.computer_ref(bot_id);
        let context = self
            .screen_context(actor, &computer.id, bot_id, "terminal")
            .await;
        let cwd = terminal_cwd(&computer.scope, bot_id);
        let session = match self
            .sandbox
            .connect_terminal(
                &reference,
                TerminalRequest {
                    control_token: computer.control_lease_id.clone().unwrap_or_default(),
                    cwd,
                },
                &context,
            )
            .await
        {
            Some(Ok(session)) => session,
            None => return Ok(to_value(&TerminalUrlOutput { url: None })),
            Some(Err(error)) => {
                if self.clear_gone(&computer, &error).await {
                    return Ok(to_value(&TerminalUrlOutput { url: None }));
                }
                return Err(provider_error(&error));
            }
        };
        keep_computer_awake(&self.pool, &self.queue, &computer.id).await;
        let headers = if session.headers.is_empty() {
            None
        } else {
            Some(
                session
                    .headers
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
        };
        let sealed = self.seal(
            &with_view_only(&session.url, false),
            &bot,
            &computer,
            headers.as_ref(),
            session.tunnel.as_deref(),
        )?;
        Ok(to_value(&TerminalUrlOutput { url: Some(sealed) }))
    }

    pub async fn preview(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PreviewInput = parse(input, "computer.preview")?;
        let bot_id = parsed.bot_id.as_str();
        let bot = self.lookup(actor, "computer.preview", bot_id).await?;
        let Some(computer) = bot.computer.clone() else {
            return Ok(to_value(&json!({ "image": null })));
        };
        if computer.provider_ref.is_none() || computer.state != "running" {
            return Ok(to_value(&json!({ "image": null })));
        }
        // A card shows the screen only while its run waits,
        // before and after the capture.
        let still_waiting = |screen: &ComputerScreenPg, computer: ComputerControlRow| {
            let pool = screen.pool.clone();
            let space_id = actor.space_id.as_str().to_owned();
            let bot_id = bot_id.to_owned();
            let run_id = parsed.run_id.as_ref().map(|id| id.to_string());
            async move {
                match run_id {
                    None => true,
                    Some(run_id) => {
                        waiting_takeover_run(&pool, &space_id, &bot_id, &computer, Some(&run_id))
                            .await
                            .map(|waiting| waiting.is_some())
                            .unwrap_or(false)
                    }
                }
            }
        };
        if !still_waiting(self, computer.clone()).await {
            return Ok(to_value(&json!({ "image": null })));
        }
        let reference = computer.computer_ref(bot_id);
        let context = self
            .screen_context(actor, &computer.id, bot_id, "screen")
            .await;
        let observation = match self.sandbox.observe(&reference, &context).await {
            Ok(observation) => Some(observation),
            Err(error) => {
                if self.clear_gone(&computer, &error).await {
                    None
                } else {
                    tracing::warn!(error = %error, "computer.preview_failed");
                    None
                }
            }
        };
        let Some(observation) = observation else {
            return Ok(to_value(&json!({ "image": null })));
        };
        if !still_waiting(self, computer).await {
            return Ok(to_value(&json!({ "image": null })));
        }
        let data = base64::engine::general_purpose::STANDARD.encode(&observation.image);
        Ok(to_value(&json!({
            "image": format!("data:{};base64,{data}", observation.mime_type.as_str()),
        })))
    }
}

fn terminal_cwd(scope: &str, bot_id: &str) -> Option<String> {
    match parse_computer_mode(scope) {
        Ok("team") => Some(format!("bots/{bot_id}")),
        _ => None,
    }
}

impl PgComputerStore {
    /// The lazily built PG screen surface (routed sandbox over
    /// this pool, built once per store).
    pub async fn screen(&self) -> Result<Arc<ComputerScreenPg>, RpcError> {
        self.screen_cell
            .get_or_init(|| async {
                ComputerScreenPg::build(self.pool.clone()).await
            })
            .await
            .clone()
            .map_err(|message| RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message,
                status: 500,
            })
    }
}
