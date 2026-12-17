//! The signed-in account on Postgres (ACC-3): `me`,
//! `preferences/update` (with the time-zone move and the bot
//! restyle pass) and `preferences/adoptTimezone`, in the account
//! area mount. ACC-26's `bootstrap` embeds `me` by calling
//! [`me`] directly.
//! TS sources: apps/api/src/routes/shared.ts (`meDto`),
//! apps/api/src/routes/account.ts (`preferences.*`).

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::Row;

use rakazo_contracts::{
    account::{
        AccountChatPreferences, AdoptTimezoneInput, AvatarStyle, ChatPreferences, ComputerHost,
        LabToggle, Me, PreferencesUpdateInput, is_valid_time_zone, resolve_labs,
    },
    bots_avatar::resolve_bot_avatar_set,
    ids::Actor,
};
use rakazo_db::{
    account_preferences::{
        LabsChange, PreferencePatch, adopt_timezone, bots_to_restyle, load_account, restyle_bot,
        save_patch,
    },
    account_timezone::change_timezone,
    queue::{Job, PgJobQueue},
};

use crate::{
    account_settings::offers_host_computer,
    auth_guard::ActorContext,
    rpc::RpcError,
    rpc_account_pg::{AccountPg, Call, preferences_changed},
};

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

/// The model fields of `me` (Scope): the models area implements
/// this trait for real; the env-only default below stands in.
pub struct ModelFields {
    pub needs_model: bool,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_credential_id: Option<Option<String>>,
    pub host_credential_provider: Option<String>,
    pub host_credential_source: Option<String>,
    /// The deployment model runs on host credentials (TS env
    /// `deploymentModelHostCredentials`).
    pub host_credentials: bool,
}

/// How `me` fills its model fields.
pub trait ModelSummary {
    fn of(&self, actor: &Actor) -> ModelFields;
}

/// The env-only default (ACC-3 step 4): no model needed when the
/// runtime is scripted or the deployment has a configured model
/// (a deployment key for the provider, or host credentials with an
/// explicit model); the deployment's provider and model otherwise.
pub struct EnvModelSummary;

fn env_trimmed(name: &str) -> String {
    std::env::var(name)
        .map(|v| v.trim().to_owned())
        .unwrap_or_default()
}

fn deployment_key_present(provider: &str) -> bool {
    let var = match provider {
        "anthropic" => "ANTHROPIC_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        _ => return false,
    };
    !env_trimmed(var).is_empty()
}

impl ModelSummary for EnvModelSummary {
    fn of(&self, _actor: &Actor) -> ModelFields {
        let provider = {
            let configured = env_trimmed("PI_DEFAULT_PROVIDER");
            if configured.is_empty() {
                "openrouter".to_owned()
            } else {
                configured
            }
        };
        let explicit_model = env_trimmed("PI_DEFAULT_MODEL");
        let key = deployment_key_present(&provider);
        let host_credentials =
            !key && !explicit_model.is_empty() && env_trimmed("PI_DEFAULT_CREDENTIALS") == "host";
        let configured = key || host_credentials;
        let scripted = env_trimmed("AGENT_RUNTIME") == "scripted";
        ModelFields {
            needs_model: !scripted && !configured,
            default_provider: Some(provider.clone()),
            default_model: (!explicit_model.is_empty()).then_some(explicit_model),
            default_credential_id: Some(None),
            host_credential_provider: host_credentials.then(|| provider.clone()),
            host_credential_source: host_credentials.then(|| "host".to_owned()),
            host_credentials,
        }
    }
}

/// The deployment settings row fields `me` reads (M6, model gates).
struct DeploymentSettings {
    computer_host: Option<String>,
    computer_provider: Option<String>,
    computer_provider_cipher: Option<String>,
    default_model_provider: Option<String>,
    deployment_model_provider: Option<String>,
    deployment_model_id: Option<String>,
}

async fn load_deployment_settings(pool: &sqlx::PgPool) -> Result<DeploymentSettings, RpcError> {
    let row = sqlx::query(
        r#"SELECT "computerHost", "computerProvider", "computerProviderCipher",
                  "defaultModelProvider", "deploymentModelProvider", "deploymentModelId"
           FROM deployment_settings WHERE id = 'default'"#,
    )
    .fetch_optional(pool)
    .await
    .map_err(|_| storage_error())?;
    Ok(match row {
        Some(row) => DeploymentSettings {
            computer_host: row.try_get("computerHost").unwrap_or_default(),
            computer_provider: row.try_get("computerProvider").unwrap_or_default(),
            computer_provider_cipher: row.try_get("computerProviderCipher").unwrap_or_default(),
            default_model_provider: row.try_get("defaultModelProvider").unwrap_or_default(),
            deployment_model_provider: row.try_get("deploymentModelProvider").unwrap_or_default(),
            deployment_model_id: row.try_get("deploymentModelId").unwrap_or_default(),
        },
        None => DeploymentSettings {
            computer_host: None,
            computer_provider: None,
            computer_provider_cipher: None,
            default_model_provider: None,
            deployment_model_provider: None,
            deployment_model_id: None,
        },
    })
}

/// TS `effectiveSandboxProvider`: an admin's stored provider wins
/// over the env one, but only where settings route at all (never
/// for `desktop`/`fake`, which keep the env choice).
fn effective_sandbox_provider(settings: &DeploymentSettings, env_provider: &str) -> String {
    if matches!(env_provider, "desktop" | "fake") {
        return env_provider.to_owned();
    }
    match (
        &settings.computer_provider_cipher,
        &settings.computer_provider,
    ) {
        (Some(_), Some(stored)) => stored.clone(),
        _ => env_provider.to_owned(),
    }
}

/// TS `computerHostFor` (M6).
fn computer_host_for(stored: Option<&str>, provider: &str) -> Option<ComputerHost> {
    if provider == "desktop" {
        return Some(ComputerHost::ThisMac);
    }
    if !offers_host_computer(provider) {
        return None;
    }
    match stored {
        Some("this-mac") => Some(ComputerHost::ThisMac),
        Some("docker") => Some(ComputerHost::Docker),
        _ => None,
    }
}

/// `me` (M1-M9) for the signed-in actor, read fresh from Postgres.
pub(crate) async fn me(pg: &AccountPg, context: &ActorContext) -> Result<Me, RpcError> {
    let settings = &pg.account;
    let user_id = context.actor.user_id.as_str();
    let row = load_account(&pg.pool, user_id)
        .await
        .map_err(|_| storage_error())?
        .ok_or_else(storage_error)?;
    let deployment = load_deployment_settings(&pg.pool).await?;
    let model = EnvModelSummary.of(&context.actor);
    // Host credentials show only while the active default is the
    // deployment's own (S hostCredentials gate).
    let host_active = model.host_credentials
        && deployment.deployment_model_provider.is_none()
        && deployment.deployment_model_id.is_none()
        && deployment.default_model_provider.is_none();
    let labs = resolve_labs(&row.labs, &settings.deployment_labs);
    let sandbox_provider = effective_sandbox_provider(&deployment, &settings.sandbox_provider_env);
    let experiments = rakazo_adapters::experiments::Experiments::from_env();
    let billing_enabled = crate::rpc_onboarding_progress_pg::billing_configured();
    let is_admin = row.email_verified
        && settings
            .admin_emails
            .iter()
            .any(|admin| admin == &row.email.to_lowercase());
    Ok(Me {
        meetings_enabled: None,
        inbound_origin: settings.inbound_origin.clone(),
        max_upload_size_bytes: Some(settings.max_upload_size_bytes),
        max_attachments_per_message: Some(settings.max_attachments_per_message),
        labs: labs.clone(),
        labs_available: rakazo_contracts::account::LAB_FEATURES
            .iter()
            .filter(|feature| !settings.deployment_labs.iter().any(|d| d == *feature))
            .map(|f| (*f).to_owned())
            .collect(),
        ticket_board_enabled: labs.iter().any(|lab| lab == "board"),
        phone_calls_enabled: false,
        nav_links: settings.nav_links.clone(),
        user_id: context.actor.user_id.clone(),
        email: row.email.clone(),
        name: row.name.clone(),
        space_id: context.actor.space_id.clone(),
        is_deployment_owner: false,
        is_admin,
        needs_model: model.needs_model,
        default_provider: model.default_provider.clone(),
        default_model: model.default_model.clone(),
        default_credential_id: model.default_credential_id.clone(),
        host_credential_provider: host_active
            .then(|| model.host_credential_provider.clone())
            .flatten(),
        host_credential_source: host_active
            .then(|| model.host_credential_source.clone())
            .flatten(),
        computer_host: computer_host_for(deployment.computer_host.as_deref(), &sandbox_provider),
        can_choose_host_computer: settings.desktop_host_choice
            && offers_host_computer(&sandbox_provider),
        sandbox_provider,
        computer_settings_enabled: Some(settings.computer_settings_enabled),
        template_sharing_enabled: Some(!settings.admin_emails.is_empty()),
        mcp_stdio_enabled: is_admin && settings.mcp_stdio_enabled,
        avatar_style: AvatarStyle::Organic,
        bot_avatar_set: Some(
            match resolve_bot_avatar_set(Some(&row.bot_avatar_set)) {
                rakazo_contracts::bots_avatar::BotAvatarSet::Rakazo => "rakazo",
                rakazo_contracts::bots_avatar::BotAvatarSet::Organic => "organic",
            }
            .to_owned(),
        ),
        chat_preferences: Some(AccountChatPreferences {
            chat: ChatPreferences {
                composer_model_picker: row.composer_model_picker,
                stream_replies: row.stream_replies,
            },
            notification_sounds: Some(row.notification_sounds),
        }),
        timezone: Some(row.timezone.clone()),
        locale: Some(row.locale.clone()),
        billing_enabled,
        needs_signup_survey: Some(billing_enabled && !row.has_signup_survey),
        signup_survey_before_payment: Some(
            billing_enabled
                && !row.has_signup_survey
                && row.billing_trial_used_at.is_none()
                && matches!(row.signup_surface.as_deref(), Some("web" | "desktop"))
                && experiments.variant("signup-survey-order", user_id) == "survey-first",
        ),
        onboarding_walkthrough: Some(
            billing_enabled
                && experiments.variant("onboarding-walkthrough", user_id) == "walkthrough",
        ),
        payment_wallet_provider: Some(None),
    })
}

fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn valid_timezone(value: &str) -> Result<(), RpcError> {
    if is_valid_time_zone(value) {
        Ok(())
    } else {
        Err(RpcError::bad_request("Unknown timezone"))
    }
}

/// Announce a committed zone move (Z10): the `routines` signal for
/// each moved space, then a wake-up job per retimed routine. A
/// failed enqueue is logged; the save stands.
async fn announce_zone_move(pg: &AccountPg, move_: &rakazo_db::account_timezone::ZoneMove) {
    for space_id in &move_.space_ids {
        rakazo_db::space_changes::publish(
            &pg.pool,
            space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Routines,
        )
        .await;
    }
    if move_.wake.is_empty() {
        return;
    }
    let queue = PgJobQueue::new(pg.pool.clone());
    for (routine_id, next_ms) in &move_.wake {
        let scheduled_for = DateTime::<Utc>::from_timestamp_millis(*next_ms)
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            .unwrap_or_default();
        let job = Job {
            name: "routine.wakeup".to_owned(),
            payload: json!({"routineId": routine_id, "scheduledFor": scheduled_for}),
            queue_name: None,
            available_at: DateTime::<Utc>::from_timestamp_millis(*next_ms),
            max_attempts: None,
            replace_key: Some(format!("routine:{routine_id}")),
        };
        if let Err(error) = queue.enqueue(&job).await {
            tracing::error!(routine_id, %error, "timezone move wakeup enqueue");
        }
    }
}

/// `preferences/update` (P1-P6).
pub(crate) async fn update(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let parsed: PreferencesUpdateInput = parse(call.input, "preferences.update")?;
    // The chat-preferences patch is strict in TS (no other key).
    if let Some(object) = call.input.get("chatPreferences").and_then(Value::as_object)
        && object.keys().any(|key| {
            !matches!(
                key.as_str(),
                "composerModelPicker" | "streamReplies" | "notificationSounds"
            )
        })
    {
        return Err(RpcError::bad_request(
            "preferences.update input is invalid: unknown chatPreferences field",
        ));
    }
    let chat_given = parsed.chat_preferences.as_ref().is_some_and(|chat| {
        chat.chat.composer_model_picker.is_some()
            || chat.chat.stream_replies.is_some()
            || chat.notification_sounds.is_some()
    });
    if parsed.chat_preferences.is_some() && !chat_given {
        return Err(RpcError::bad_request("Nothing to update"));
    }
    if parsed.avatar_style.is_none()
        && parsed.bot_avatar_set.is_none()
        && parsed.chat_preferences.is_none()
        && parsed.timezone.is_none()
        && parsed.locale.is_none()
        && parsed.lab_toggle.is_none()
    {
        return Err(RpcError::bad_request("Nothing to update"));
    }
    if let Some(Some(timezone)) = &parsed.timezone {
        valid_timezone(timezone)?;
    }
    let labs_change = match &parsed.lab_toggle {
        None => LabsChange::None,
        Some(toggle) => {
            let LabToggle { feature, enabled } = toggle;
            if !rakazo_contracts::account::LAB_FEATURES.contains(&feature.as_str()) {
                return Err(RpcError::bad_request(
                    "preferences.update input is invalid: unknown lab feature",
                ));
            }
            // A deployment-on feature is not the account's choice:
            // toggling it on stores it disabled (P3).
            let stored_enabled =
                *enabled && !pg.account.deployment_labs.iter().any(|lab| lab == feature);
            LabsChange::Toggle {
                feature: feature.clone(),
                enabled: stored_enabled,
            }
        }
    };
    let patch = PreferencePatch {
        locale: parsed.locale.as_ref().map(|locale| {
            serde_json::to_value(*locale)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        }),
        bot_avatar_set: parsed.bot_avatar_set.clone(),
        composer_model_picker: parsed
            .chat_preferences
            .as_ref()
            .and_then(|c| c.chat.composer_model_picker),
        stream_replies: parsed
            .chat_preferences
            .as_ref()
            .and_then(|c| c.chat.stream_replies),
        notification_sounds: parsed
            .chat_preferences
            .as_ref()
            .and_then(|c| c.notification_sounds),
        marketing_email_opt_out_at: None,
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Some(timezone) = &parsed.timezone {
        let moved = change_timezone(
            &pg.pool,
            user_id,
            timezone.as_deref(),
            &patch,
            &labs_change,
            now_ms,
        )
        .await
        .map_err(|_| storage_error())?;
        announce_zone_move(pg, &moved).await;
    } else {
        save_patch(&pg.pool, user_id, &patch, &labs_change)
            .await
            .map_err(|_| storage_error())?;
    }
    preferences_changed(pg, user_id);
    if let Some(new_set) = &parsed.bot_avatar_set {
        restyle_pass(pg, user_id, new_set).await;
    }
    let fresh = me(pg, call.context).await?;
    serde_json::to_value(fresh).map_err(|_| storage_error())
}

/// The bot restyle pass (P5): each unpinned bot with a thread, in
/// its own transaction; the pass ends when a newer save changed
/// the default again, and a failed bot is logged and skipped.
async fn restyle_pass(pg: &AccountPg, user_id: &str, new_set: &str) {
    let bots = match bots_to_restyle(&pg.pool, user_id, new_set).await {
        Ok(bots) => bots,
        Err(error) => {
            tracing::error!(error = %error, "bot style restyle list");
            return;
        }
    };
    for bot in bots {
        if bot.thread_id.is_none() {
            continue;
        }
        match load_account(&pg.pool, user_id).await {
            Ok(Some(row)) if row.bot_avatar_set == new_set => {}
            _ => break,
        }
        if let Err(error) = restyle_bot(&pg.pool, user_id, &bot, new_set).await {
            tracing::error!(error = %error, bot_id = %bot.bot_id, "bot style restyle");
        }
    }
}

/// `preferences/adoptTimezone` (A1).
pub(crate) async fn adopt(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let user_id = call.context.actor.user_id.as_str();
    let parsed: AdoptTimezoneInput = parse(call.input, "preferences.adoptTimezone")?;
    valid_timezone(&parsed.timezone)?;
    let changed = adopt_timezone(&pg.pool, user_id, &parsed.timezone)
        .await
        .map_err(|_| storage_error())?;
    if changed {
        preferences_changed(pg, user_id);
    }
    let fresh = me(pg, call.context).await?;
    serde_json::to_value(fresh).map_err(|_| storage_error())
}
