//! Wave 9 batch 1 — missing `models.*` procedures (the wave-7 gaps table
//! `models` section, plus the contract siblings `backups`/`setBackups`,
//! `replaceFallback`, `setDefault`, `probeCatalog` and
//! `organizationConnections/{available,list,create,remove}`).
//! TS sources: apps/api/src/routes/models.ts (+
//! organization-model-connections.ts, models/deployment-model-settings.ts,
//! bots/model-pins.ts disconnect preview) against
//! packages/contracts/src/models/{models-rpc,model-connections,model-roles,
//! media-models,deployment-model}.ts.
//!
//! `rpc_rrsm` already owns `models.list`/`forRole`/`credentials`; this
//! module owns the rest and never registers those three routes.
//!
//! Store: module-scoped in-memory [`Models2Store`] seeded with the same
//! catalog/credential fixtures as `rpc_rrsm` (TODO(wave-8+): swap for the
//! Postgres stores + actor resolution; provider probes/OAuth network calls
//! are adapter concerns — offline they are deterministic stubs over the
//! seeded catalog). API keys are validated and discarded: the contracts
//! `ModelCredential` carries only `hasKey`, and no handler echoes a key
//! (the deployment settings carry only the `keySaved` flag).
//!
//! Wiring: [`router`] registers one static `/rpc/models/<procedure>`
//! route per procedure (3-segment paths for `deployment/*` and
//! `organizationConnections/*`); static segments shadow the generic
//! `/rpc/{domain}/{procedure}` route in rpc.rs.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    ids::{Id, ThinkingLevel},
    models::{
        BeginOAuthInput, CancelOAuthInput, CompleteOAuthOutput, ConnectModelsInput,
        DeploymentModelSettings, DeploymentModelUpdate, DisconnectInput, DisconnectPreviewInput,
        LoginIdInput, MAX_ENABLED_MODEL_IDS, MAX_MODEL_BACKUPS, MAX_MODEL_CONNECTION_LABEL,
        MAX_MODEL_SETTINGS_PER_CONNECTION, MODEL_ROUTING_ID_MESSAGE, MODEL_SIGN_IN_EXPIRED_ERROR,
        MediaInput, MediaModelChoice, MediaModelOption, MediaModelRole, MediaModelRoleView,
        MediaModelsView, ModelBackupChoice, ModelCatalogAuth, ModelCatalogEntry,
        ModelCatalogProtocol, ModelConnectInput, ModelCredential, ModelCredentialAuthKind,
        ModelDisconnectPreview, ModelOAuthBegin, ModelRole, ModelRoleChoice, ModelRoleSettings,
        ModelRoleView, ModelSettingsSave, ModelsListOutput, OPENAI_COMPATIBLE_PROVIDER_ID,
        OkOutput, OrgConnectionsAvailable, OrgModelConnectionWithImages,
        OrganizationModelConnectInput, OrganizationModelConnection, ProbeCatalogInput,
        ProbeCliInput, ProbeCliOutput, ProbeOpenAiCompatibleInput, RenameModelConnectionInput,
        ReplaceFallbackInput, RoleInput, SelectOrgConnectionInput, SetDefaultModelInput,
        SetMediaInput, SetRoleInput, SubmitOAuthCodeInput, backup_choice_key,
        canonical_pi_provider_id, model_output_leaves_input_room, model_routing_id,
    },
    spaces::SettingsScope,
};
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

fn sid(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

/// TS `usableModelId` lives in contracts (`model_secret::usable_model_id`).
fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("contracts value serializes")
}

fn entity_not_found(procedure: &str, kind: &str, entity_id: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{procedure}: {kind} {entity_id} not found"),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

fn ok_true() -> OkOutput {
    OkOutput { ok: true }
}

/// One pending OAuth sign-in (TS `oauthLogins` begin/submit/complete/finish).
#[derive(Clone)]
struct OAuthLogin {
    login_id: String,
    provider: String,
    credential_id: Option<Id>,
    model_id: Option<String>,
    thinking_level: Option<Option<ThinkingLevel>>,
    make_default: Option<bool>,
    label: Option<String>,
    device_code: bool,
    submitted: bool,
    polls: u32,
    ready: bool,
}

#[derive(Clone)]
struct OrgConnection {
    connection: OrganizationModelConnection,
    supports_images: bool,
}

#[derive(Clone, Default)]
struct DeploymentState {
    provider: Option<String>,
    model_id: Option<String>,
    key_saved: bool,
}

#[derive(Default)]
struct Inner {
    credentials: Vec<ModelCredential>,
    catalog: Vec<ModelCatalogEntry>,
    /// (scope, role) → settings; key is `"{scope:?}:{role:?}"`.
    roles: HashMap<String, ModelRoleSettings>,
    /// (scope, media role) → choice; key is `"{scope:?}:{role:?}"`.
    media: HashMap<String, MediaModelChoice>,
    oauth_logins: Vec<OAuthLogin>,
    deployment: DeploymentState,
    org_connections: Vec<OrgConnection>,
    org_selected: Option<Id>,
    next_credential: u64,
    next_login: u64,
    next_org: u64,
}

/// In-memory models store. TODO(wave-8+): replace with Postgres stores.
pub struct Models2Store {
    inner: Mutex<Inner>,
}

impl Default for Models2Store {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl Models2Store {
    pub fn new_seeded() -> Self {
        let mut inner = Inner {
            credentials: seed_credentials(),
            catalog: seed_catalog(),
            org_connections: vec![OrgConnection {
                connection: OrganizationModelConnection {
                    id: sid("orgconn_fixture_openai"),
                    provider: "openai".into(),
                    model_id: "gpt-5".into(),
                    label: "OpenAI (org)".into(),
                },
                supports_images: true,
            }],
            ..Default::default()
        };
        // Seed every (scope, role) explicitly so a cleared primary stays cleared.
        let seeded = default_role_settings(&inner);
        for scope in [SettingsScope::Account, SettingsScope::Space] {
            for role in [ModelRole::Main, ModelRole::Approval, ModelRole::Computer] {
                inner.roles.insert(role_key(scope, role), seeded.clone());
            }
        }
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one `models.*` procedure (`procedure` may carry a slash for
    /// `deployment/get` and `organizationConnections/select`).
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        if domain != "models" {
            return Err(RpcError::not_found(&format!("{domain}/{procedure}")));
        }
        match procedure {
            "role" => self.role(input),
            "setRole" => self.set_role(input),
            "replaceFallback" => self.replace_fallback(input),
            "backups" => self.backups(),
            "setBackups" => self.set_backups(input),
            "media" => self.media(input),
            "setMedia" => self.set_media(input),
            "connect" => self.connect(input),
            "probeOpenAiCompatible" => self.probe_openai_compatible(input),
            "probeCatalog" => self.probe_catalog(input),
            "probeCli" => self.probe_cli(input),
            "beginOAuth" => self.begin_oauth(input),
            "submitOAuthCode" => self.submit_oauth_code(input),
            "completeOAuth" => self.complete_oauth(input),
            "finishOAuth" => self.finish_oauth(input),
            "cancelOAuth" => self.cancel_oauth(input),
            "setDefault" => self.set_default(input),
            "rename" => self.rename(input),
            "saveModelSettings" => self.save_model_settings(input),
            "disconnectPreview" => self.disconnect_preview(input),
            "disconnect" => self.disconnect(input),
            "deployment/get" => self.deployment_get(),
            "deployment/update" => self.deployment_update(input),
            "organizationConnections/available" => self.org_available(),
            "organizationConnections/select" => self.org_select(input),
            "organizationConnections/list" => self.org_list(),
            "organizationConnections/create" => self.org_create(input),
            "organizationConnections/remove" => self.org_remove(input),
            _ => Err(RpcError::not_found(&format!("models/{procedure}"))),
        }
    }
}

fn scope_of(scope: Option<SettingsScope>) -> SettingsScope {
    // TS: an omitted scope is whichever applies in the actor's Space.
    scope.unwrap_or(SettingsScope::Space)
}

fn role_key(scope: SettingsScope, role: ModelRole) -> String {
    format!("{scope:?}:{role:?}")
}

fn media_key(scope: SettingsScope, role: MediaModelRole) -> String {
    format!("{scope:?}:{role:?}")
}

fn default_role_settings(inner: &Inner) -> ModelRoleSettings {
    let primary = inner
        .credentials
        .iter()
        .find(|cred| cred.is_default)
        .or_else(|| inner.credentials.last())
        .and_then(|cred| {
            cred.model_id.as_ref().map(|model_id| ModelRoleChoice {
                choice: ModelBackupChoice {
                    provider: cred.provider.clone(),
                    model_id: model_id.clone(),
                },
                thinking_level: cred.thinking_level,
                credential_id: Some(cred.id.clone()),
                credit_offering_id: None,
            })
        });
    ModelRoleSettings {
        primary,
        backups: Vec::new(),
    }
}

fn role_settings(inner: &Inner, scope: SettingsScope, role: ModelRole) -> ModelRoleSettings {
    inner
        .roles
        .get(&role_key(scope, role))
        .cloned()
        .unwrap_or_else(|| default_role_settings(inner))
}

fn catalog_entry<'a>(
    inner: &'a Inner,
    provider: &str,
    model_id: &str,
) -> Option<&'a ModelCatalogEntry> {
    let provider = canonical_pi_provider_id(provider);
    inner
        .catalog
        .iter()
        .find(|entry| canonical_pi_provider_id(&entry.provider) == provider && entry.id == model_id)
}

fn choice_key(choice: &ModelRoleChoice) -> String {
    json!([
        canonical_pi_provider_id(&choice.choice.provider),
        choice.choice.model_id,
        choice.credential_id.as_ref().map(|id| id.as_str()),
        choice.credit_offering_id.as_ref().map(|id| id.as_str())
    ])
    .to_string()
}

/// TS `validateRoleChoices` offline core: the model must be catalogued (or
/// served by the named connection), decisions models never run as
/// main/computer, computer models must accept images, and backups never
/// run on a personal CLI.
fn validate_choice(
    inner: &Inner,
    procedure: &str,
    role: ModelRole,
    choice: &ModelRoleChoice,
    allow_cli: bool,
) -> Result<(), RpcError> {
    let provider = choice.choice.provider.trim();
    let model_id = choice.choice.model_id.trim();
    if provider.is_empty() || model_id.is_empty() {
        return Err(RpcError::bad_request(format!(
            "{procedure}: choose a provider and model"
        )));
    }
    if choice.credential_id.is_some() && choice.credit_offering_id.is_some() {
        return Err(RpcError::bad_request("Choose one funding connection"));
    }
    if let Some(cred_id) = &choice.credential_id {
        let cred = inner
            .credentials
            .iter()
            .find(|cred| &cred.id == cred_id)
            .ok_or_else(|| entity_not_found(procedure, "connection", cred_id.as_str()))?;
        if canonical_pi_provider_id(&cred.provider) != canonical_pi_provider_id(provider) {
            return Err(RpcError::bad_request(format!(
                "{procedure}: connection does not serve provider {provider}"
            )));
        }
        if !allow_cli && cred.auth_kind == Some(ModelCredentialAuthKind::Cli) {
            return Err(RpcError::bad_request(format!(
                "{procedure}: a CLI connection cannot be a backup"
            )));
        }
    }
    match catalog_entry(inner, provider, model_id) {
        Some(entry) => {
            if role == ModelRole::Approval {
                // `modelSupportsRole`: approval models are unconstrained.
            } else if entry.protocol == Some(ModelCatalogProtocol::Decisions) {
                return Err(RpcError::bad_request(format!(
                    "{procedure}: this model cannot run as the {role:?} model"
                )));
            } else if role == ModelRole::Computer && entry.images == Some(false) {
                return Err(RpcError::bad_request(format!(
                    "{procedure}: this model cannot see the computer screen"
                )));
            }
            if !allow_cli && entry.auth == Some(ModelCatalogAuth::Cli) {
                return Err(RpcError::bad_request(format!(
                    "{procedure}: a CLI model cannot be a backup"
                )));
            }
            Ok(())
        }
        None => {
            // Custom (openai-compatible) models are served by their connection.
            let served = inner.credentials.iter().any(|cred| {
                canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(provider)
                    && (cred.model_id.as_deref() == Some(model_id)
                        || cred
                            .enabled_model_ids
                            .as_ref()
                            .is_some_and(|ids| ids.iter().any(|id| id == model_id)))
            });
            if served && choice.credential_id.is_some() {
                Ok(())
            } else {
                Err(RpcError::bad_request(format!(
                    "{procedure}: unknown model {model_id} for provider {provider}"
                )))
            }
        }
    }
}

fn validate_backup_list(
    inner: &Inner,
    procedure: &str,
    role: ModelRole,
    backups: &[ModelRoleChoice],
    allow_cli: bool,
) -> Result<(), RpcError> {
    if backups.len() > MAX_MODEL_BACKUPS {
        return Err(RpcError::bad_request(format!(
            "{procedure}: at most {MAX_MODEL_BACKUPS} backups"
        )));
    }
    let mut seen: Vec<String> = Vec::new();
    for backup in backups {
        let key = choice_key(backup);
        if seen.contains(&key) {
            return Err(RpcError::bad_request("Backup models must be unique"));
        }
        seen.push(key);
        validate_choice(inner, procedure, role, backup, allow_cli)?;
    }
    Ok(())
}

fn require_active_override(procedure: &str, value: Option<bool>) -> Result<(), RpcError> {
    if value == Some(false) {
        return Err(RpcError::bad_request(format!(
            "{procedure}: requireActiveOverride must be true when given"
        )));
    }
    Ok(())
}

impl Models2Store {
    fn role_view(&self, inner: &Inner, scope: SettingsScope, role: ModelRole) -> ModelRoleView {
        let settings = role_settings(inner, scope, role);
        let deployment_choice =
            inner
                .deployment
                .provider
                .as_ref()
                .map(|provider| ModelRoleChoice {
                    choice: ModelBackupChoice {
                        provider: provider.clone(),
                        model_id: inner.deployment.model_id.clone().unwrap_or_default(),
                    },
                    thinking_level: None,
                    credential_id: None,
                    credit_offering_id: None,
                });
        let deployment_included = deployment_choice.as_ref().map(|deployment| {
            settings.primary.is_none() || settings.primary.as_ref() == Some(deployment)
        });
        let sees_images = if role == ModelRole::Main {
            settings.primary.as_ref().map(|primary| {
                catalog_entry(inner, &primary.choice.provider, &primary.choice.model_id)
                    .and_then(|entry| entry.images)
                    .unwrap_or(false)
                    || primary.credential_id.as_ref().is_some_and(|cred_id| {
                        inner
                            .credentials
                            .iter()
                            .find(|cred| &cred.id == cred_id)
                            .and_then(|cred| cred.supports_images)
                            .unwrap_or(false)
                    })
            })
        } else {
            None
        };
        ModelRoleView {
            settings,
            deployment_primary: deployment_choice.map(Some),
            deployment_included,
            sees_images,
        }
    }

    fn role(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: RoleInput = parse(input, "models.role")?;
        let inner = self.lock();
        Ok(to_value(self.role_view(
            &inner,
            scope_of(parsed.scope),
            parsed.role,
        )))
    }

    fn set_role(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetRoleInput = parse(input, "models.setRole")?;
        require_active_override("models.setRole", parsed.require_active_override)?;
        let scope = scope_of(parsed.scope);
        let mut inner = self.lock();
        if let Some(Some(primary)) = &parsed.update.primary {
            validate_choice(&inner, "models.setRole", parsed.role, primary, true)?;
        }
        if let Some(backups) = &parsed.update.backups {
            validate_backup_list(&inner, "models.setRole", parsed.role, backups, false)?;
        }
        let mut settings = role_settings(&inner, scope, parsed.role);
        if let Some(primary) = parsed.update.primary {
            settings.primary = primary;
        }
        if let Some(backups) = parsed.update.backups {
            settings.backups = backups;
        }
        inner.roles.insert(role_key(scope, parsed.role), settings);
        Ok(to_value(self.role_view(&inner, scope, parsed.role)))
    }

    fn replace_fallback(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ReplaceFallbackInput = parse(input, "models.replaceFallback")?;
        require_active_override("models.replaceFallback", parsed.require_active_override)?;
        if parsed.fallback.key.trim().is_empty() {
            return Err(RpcError::bad_request(
                "models.replaceFallback: key is required",
            ));
        }
        let scope = scope_of(parsed.scope);
        let mut inner = self.lock();
        validate_choice(
            &inner,
            "models.replaceFallback",
            parsed.role,
            &parsed.fallback.choice,
            false,
        )?;
        let mut settings = role_settings(&inner, scope, parsed.role);
        let at = settings.backups.iter().position(|backup| {
            backup_choice_key(&backup.choice) == parsed.fallback.key
                || choice_key(backup) == parsed.fallback.key
        });
        match at {
            Some(index) => settings.backups[index] = parsed.fallback.choice,
            None => {
                return Err(entity_not_found(
                    "models.replaceFallback",
                    "backup",
                    &parsed.fallback.key,
                ));
            }
        }
        inner.roles.insert(role_key(scope, parsed.role), settings);
        Ok(to_value(ok_true()))
    }

    fn backups(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let settings = role_settings(&inner, SettingsScope::Space, ModelRole::Main);
        // TS `models.backups` strips the thinking level.
        let backups: Vec<ModelRoleChoice> = settings
            .backups
            .into_iter()
            .map(|mut backup| {
                backup.thinking_level = None;
                backup
            })
            .collect();
        Ok(to_value(backups))
    }

    fn set_backups(&self, input: &Value) -> Result<Value, RpcError> {
        let mut backups: Vec<ModelRoleChoice> = parse(input, "models.setBackups")?;
        let scope = SettingsScope::Space;
        let mut inner = self.lock();
        let previous = role_settings(&inner, scope, ModelRole::Main).backups;
        for backup in &mut backups {
            if backup.credential_id.is_some() || backup.credit_offering_id.is_some() {
                continue;
            }
            let key = backup_choice_key(&backup.choice);
            let matches: Vec<&ModelRoleChoice> = previous
                .iter()
                .filter(|saved| backup_choice_key(&saved.choice) == key)
                .collect();
            if matches.len() > 1 {
                return Err(conflict("Choose one funding connection"));
            }
            if let Some(saved) = matches.first() {
                backup.credential_id = saved.credential_id.clone();
                backup.credit_offering_id = saved.credit_offering_id.clone();
            }
        }
        validate_backup_list(
            &inner,
            "models.setBackups",
            ModelRole::Main,
            &backups,
            false,
        )?;
        let mut settings = role_settings(&inner, scope, ModelRole::Main);
        settings.backups = backups;
        inner
            .roles
            .insert(role_key(scope, ModelRole::Main), settings);
        Ok(to_value(ok_true()))
    }

    fn media_view(&self, inner: &Inner, scope: SettingsScope) -> MediaModelsView {
        let view_for = |role: MediaModelRole| {
            let mut options: Vec<MediaModelOption> = Vec::new();
            for cred in &inner.credentials {
                let Some(model_id) = &cred.model_id else {
                    continue;
                };
                let entry = catalog_entry(inner, &cred.provider, model_id);
                let label = entry
                    .map(|entry| entry.label.clone())
                    .unwrap_or_else(|| model_id.clone());
                options.push(MediaModelOption {
                    choice: MediaModelChoice {
                        credential_id: cred.id.clone(),
                        model_id: model_id.clone(),
                    },
                    label,
                    provider: cred.provider.clone(),
                    connection_label: cred.label.clone(),
                });
            }
            let selected = inner
                .media
                .get(&media_key(scope, role))
                .cloned()
                .filter(|choice| options.iter().any(|option| option.choice == *choice))
                .or_else(|| options.last().map(|option| option.choice.clone()));
            MediaModelRoleView { options, selected }
        };
        MediaModelsView {
            image: view_for(MediaModelRole::Image),
            video: view_for(MediaModelRole::Video),
        }
    }

    fn media(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MediaInput = parse(input, "models.media")?;
        let inner = self.lock();
        Ok(to_value(self.media_view(&inner, scope_of(parsed.scope))))
    }

    fn set_media(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetMediaInput = parse(input, "models.setMedia")?;
        require_active_override("models.setMedia", parsed.require_active_override)?;
        if parsed.choice.model_id.trim().is_empty() || parsed.choice.model_id.len() > 200 {
            return Err(RpcError::bad_request("models.setMedia: choose a model"));
        }
        let scope = scope_of(parsed.scope);
        let mut inner = self.lock();
        if !inner
            .credentials
            .iter()
            .any(|cred| cred.id == parsed.choice.credential_id)
        {
            return Err(entity_not_found(
                "models.setMedia",
                "connection",
                parsed.choice.credential_id.as_str(),
            ));
        }
        inner.media.insert(
            media_key(scope, parsed.role),
            MediaModelChoice {
                credential_id: parsed.choice.credential_id.clone(),
                model_id: parsed.choice.model_id.trim().to_owned(),
            },
        );
        Ok(to_value(self.media_view(&inner, scope)))
    }

    fn connect(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ConnectModelsInput = parse(input, "models.connect")?;
        let connect = &parsed.connect;
        validate_connect_input("models.connect", connect, false)?;
        let mut inner = self.lock();
        let target_index = resolve_connect_target(&inner, "models.connect", connect)?;
        let catalog_default = inner
            .catalog
            .iter()
            .find(|entry| {
                canonical_pi_provider_id(&entry.provider)
                    == canonical_pi_provider_id(&connect.provider)
            })
            .map(|entry| entry.id.clone());
        let make_default = connect.make_default.unwrap_or(true);
        let saved = upsert_credential(&mut inner, connect, target_index, catalog_default);
        if make_default {
            apply_default(&mut inner, &saved);
        }
        let saved = inner
            .credentials
            .iter()
            .find(|cred| cred.id == saved.id)
            .cloned()
            .unwrap_or(saved);
        Ok(to_value(&saved))
    }

    fn probe_openai_compatible(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ProbeOpenAiCompatibleInput = parse(input, "models.probeOpenAiCompatible")?;
        if parsed.base_url.trim().is_empty() {
            return Err(RpcError::bad_request(
                "models.probeOpenAiCompatible: Enter a server URL.",
            ));
        }
        let inner = self.lock();
        let cred = parsed.credential_id.as_ref().and_then(|cred_id| {
            inner
                .credentials
                .iter()
                .find(|cred| cred.id.as_str() == cred_id)
        });
        let fallback = inner
            .credentials
            .iter()
            .rev()
            .find(|cred| cred.provider == OPENAI_COMPATIBLE_PROVIDER_ID);
        let models = cred
            .or(fallback)
            .and_then(|cred| {
                cred.enabled_model_ids
                    .clone()
                    .or_else(|| cred.model_id.clone().map(|model_id| vec![model_id]))
            })
            .unwrap_or_else(|| vec!["offline-compatible-model".to_owned()]);
        Ok(to_value(ModelsListOutput { models }))
    }

    fn probe_catalog(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ProbeCatalogInput = parse(input, "models.probeCatalog")?;
        if parsed.provider.trim().is_empty() {
            return Err(RpcError::bad_request(
                "models.probeCatalog: provider is required",
            ));
        }
        if parsed.api_key.trim().len() < 8 {
            return Err(RpcError::bad_request(
                "models.probeCatalog: API key must contain at least 8 characters",
            ));
        }
        let inner = self.lock();
        let models: Vec<String> = inner
            .catalog
            .iter()
            .filter(|entry| {
                canonical_pi_provider_id(&entry.provider)
                    == canonical_pi_provider_id(parsed.provider.trim())
            })
            .map(|entry| entry.id.clone())
            .collect();
        if models.is_empty() {
            return Err(RpcError::bad_request(format!(
                "Could not list models for provider {}",
                parsed.provider.trim()
            )));
        }
        Ok(to_value(ModelsListOutput { models }))
    }

    fn probe_cli(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ProbeCliInput = parse(input, "models.probeCli")?;
        let provider = parsed.provider.trim();
        if provider.is_empty() {
            return Err(RpcError::bad_request(
                "models.probeCli: provider is required",
            ));
        }
        let inner = self.lock();
        let entries: Vec<&ModelCatalogEntry> = inner
            .catalog
            .iter()
            .filter(|entry| {
                canonical_pi_provider_id(&entry.provider) == canonical_pi_provider_id(provider)
            })
            .collect();
        if entries.is_empty() {
            return Err(RpcError::bad_request(format!(
                "Could not list models for provider {provider}"
            )));
        }
        let models = entries
            .iter()
            .map(|entry| rakazo_contracts::models::ProbeCliModel {
                id: entry.id.clone(),
                label: entry.label.clone(),
            })
            .collect();
        let default_model_id = entries
            .iter()
            .find(|entry| entry.recommended == Some(true))
            .or_else(|| entries.first())
            .map(|entry| entry.id.clone());
        Ok(to_value(ProbeCliOutput {
            models,
            default_model_id,
        }))
    }
}

/// TS `ModelConnectInputSchema.superRefine` (plus `connectablePersonalCli`
/// keylessness). `organization` adds the org-create required fields.
fn validate_connect_input(
    procedure: &str,
    connect: &ModelConnectInput,
    organization: bool,
) -> Result<(), RpcError> {
    let bad = |message: &str| RpcError::bad_request(format!("{procedure}: {message}"));
    if connect.provider.trim().is_empty() {
        return Err(bad("provider is required"));
    }
    let max_tokens = connect.max_tokens.flatten();
    if !model_output_leaves_input_room(max_tokens, connect.context_limits.context_window) {
        return Err(bad("Maximum output tokens must leave room for input"));
    }
    for (value, field) in [
        (&connect.account_id, "accountId"),
        (&connect.gateway_id, "gatewayId"),
        (&connect.project_id, "projectId"),
        (&connect.region, "region"),
    ] {
        if value.as_deref().is_some_and(|id| !id.trim().is_empty())
            && model_routing_id(value.as_deref()).is_none()
        {
            return Err(bad(&format!("{field}: {MODEL_ROUTING_ID_MESSAGE}")));
        }
    }
    if let Some(enabled) = &connect.enabled_model_ids
        && (enabled.len() > MAX_ENABLED_MODEL_IDS
            || enabled
                .iter()
                .any(|id| id.trim().is_empty() || id.len() > 512))
    {
        return Err(bad("enabledModelIds are invalid"));
    }
    if connect.provider == OPENAI_COMPATIBLE_PROVIDER_ID {
        if !connect
            .base_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
        {
            return Err(bad("Base URL is required for OpenAI-compatible models"));
        }
        if !connect
            .model_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        {
            return Err(bad("Model id is required for OpenAI-compatible models"));
        }
        return Ok(());
    }
    if connect.cli == Some(true) {
        if connect
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
        {
            return Err(bad(
                "CLI connections use the CLI's own sign-in, not an API key",
            ));
        }
        return Ok(());
    }
    let api_key = connect.api_key.as_deref().map(str::trim).unwrap_or("");
    if !api_key.is_empty() && api_key.len() < 8 {
        return Err(bad("API key must contain at least 8 characters"));
    }
    let has_target = matches!(connect.credential_id, Some(Some(_)));
    if api_key.is_empty() && max_tokens.is_none() && !has_target {
        return Err(bad("API key must contain at least 8 characters"));
    }
    if organization {
        if connect
            .model_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(bad("modelId is required"));
        }
        let label = connect.label.as_deref().map(str::trim).unwrap_or("");
        if label.is_empty() || label.len() > MAX_MODEL_CONNECTION_LABEL {
            return Err(bad("label is required"));
        }
    }
    Ok(())
}

/// TS `modelConnectionTarget`: `Some(Some(id))` must exist, explicit `null`
/// adds another, omitted updates the provider's newest connection.
fn resolve_connect_target(
    inner: &Inner,
    procedure: &str,
    connect: &ModelConnectInput,
) -> Result<Option<usize>, RpcError> {
    match &connect.credential_id {
        Some(Some(id)) => inner
            .credentials
            .iter()
            .position(|cred| &cred.id == id)
            .map(Some)
            .ok_or_else(|| entity_not_found(procedure, "connection", id.as_str())),
        Some(None) => Ok(None),
        None => Ok(inner.credentials.iter().rposition(|cred| {
            canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(&connect.provider)
        })),
    }
}

fn apply_default(inner: &mut Inner, saved: &ModelCredential) {
    let saved_id = saved.id.clone();
    for cred in &mut inner.credentials {
        cred.is_default = cred.id == saved_id;
    }
    let primary = ModelRoleChoice {
        choice: ModelBackupChoice {
            provider: saved.provider.clone(),
            model_id: saved.model_id.clone().unwrap_or_default(),
        },
        thinking_level: saved.thinking_level,
        credential_id: Some(saved_id),
        credit_offering_id: None,
    };
    let mut settings = role_settings(inner, SettingsScope::Space, ModelRole::Main);
    settings.primary = Some(primary);
    inner
        .roles
        .insert(role_key(SettingsScope::Space, ModelRole::Main), settings);
}

/// Create or update a credential from a connect input; the API key itself
/// is never stored on the contracts shape (only `hasKey`).
fn upsert_credential(
    inner: &mut Inner,
    connect: &ModelConnectInput,
    target: Option<usize>,
    catalog_default: Option<String>,
) -> ModelCredential {
    let provider = connect.provider.trim().to_owned();
    let is_cli = connect.cli == Some(true);
    let api_key_present = connect
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty());
    let model_id = connect
        .model_id
        .clone()
        .or_else(|| target.and_then(|index| inner.credentials[index].model_id.clone()))
        .or(catalog_default);
    let label = connect
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| provider.clone());
    if let Some(index) = target {
        let cred = &mut inner.credentials[index];
        cred.provider = provider.clone();
        cred.label = label;
        if is_cli {
            cred.has_key = false;
            cred.auth_kind = Some(ModelCredentialAuthKind::Cli);
        } else if api_key_present {
            cred.has_key = true;
            cred.auth_kind = Some(if provider == OPENAI_COMPATIBLE_PROVIDER_ID {
                ModelCredentialAuthKind::OpenaiCompatible
            } else {
                ModelCredentialAuthKind::ApiKey
            });
        }
        if connect.base_url.is_some() {
            cred.base_url = connect.base_url.clone();
        }
        if connect.api_protocol.is_some() {
            cred.api_protocol = connect.api_protocol;
        }
        if connect.account_id.is_some() {
            cred.account_id = connect.account_id.clone();
        }
        if connect.gateway_id.is_some() {
            cred.gateway_id = connect.gateway_id.clone();
        }
        if connect.project_id.is_some() {
            cred.project_id = connect.project_id.clone();
        }
        if connect.region.is_some() {
            cred.region = connect.region.clone();
        }
        if connect.zero_data_retention.is_some() {
            cred.zero_data_retention = connect.zero_data_retention;
        }
        if let Some(headers) = &connect.headers {
            cred.header_names = Some(headers.keys().cloned().collect());
        }
        if model_id.is_some() {
            cred.model_id = model_id;
        }
        if connect.reasoning.is_some() {
            cred.reasoning = connect.reasoning;
        }
        if connect.thinking_level.is_some() {
            cred.thinking_level = connect.thinking_level;
        }
        match connect.max_tokens {
            Some(Some(value)) => cred.max_tokens = Some(value),
            Some(None) => cred.max_tokens = None,
            None => {
                if connect.context_limits.context_window.is_some() {
                    cred.context_limits = connect.context_limits.clone();
                }
            }
        }
        if connect.supports_images.is_some() {
            cred.supports_images = connect.supports_images;
        }
        match connect.max_images_per_prompt {
            Some(Some(value)) => cred.max_images_per_prompt = Some(value),
            Some(None) => cred.max_images_per_prompt = None,
            None => {}
        }
        if let Some(enabled) = &connect.enabled_model_ids {
            cred.enabled_model_ids = Some(enabled.clone());
        }
        return cred.clone();
    }
    inner.next_credential += 1;
    let mut enabled = connect.enabled_model_ids.clone();
    if provider == OPENAI_COMPATIBLE_PROVIDER_ID
        && let Some(model_id) = &model_id
    {
        let ids = enabled.get_or_insert_with(Vec::new);
        if !ids.contains(model_id) {
            ids.push(model_id.clone());
        }
    }
    let cred = ModelCredential {
        preserve_model_order: None,
        preference_rank: None,
        context_limits: connect.context_limits.clone(),
        id: sid(&format!("cred_model_{}", inner.next_credential)),
        provider,
        label,
        has_key: !is_cli && api_key_present,
        is_default: false,
        header_names: connect
            .headers
            .as_ref()
            .map(|headers| headers.keys().cloned().collect()),
        base_url: connect.base_url.clone(),
        endpoint_name: None,
        api_protocol: connect.api_protocol,
        account_id: connect.account_id.clone(),
        gateway_id: connect.gateway_id.clone(),
        project_id: connect.project_id.clone(),
        region: connect.region.clone(),
        zero_data_retention: connect.zero_data_retention,
        model_id,
        reasoning: connect.reasoning,
        thinking_level: connect.thinking_level,
        max_tokens: connect.max_tokens.flatten(),
        supports_images: connect.supports_images,
        max_images_per_prompt: connect.max_images_per_prompt.flatten(),
        thinking_levels: None,
        enabled_model_ids: enabled,
        vision_model_ids: None,
        model_settings: None,
        model_defaults: None,
        auth_kind: Some(if is_cli {
            ModelCredentialAuthKind::Cli
        } else if connect.provider == OPENAI_COMPATIBLE_PROVIDER_ID {
            ModelCredentialAuthKind::OpenaiCompatible
        } else {
            ModelCredentialAuthKind::ApiKey
        }),
        reconnect_required: None,
    };
    inner.credentials.push(cred.clone());
    cred
}

impl Models2Store {
    fn oauth_login_index(inner: &Inner, login_id: &str) -> Option<usize> {
        inner
            .oauth_logins
            .iter()
            .position(|login| login.login_id == login_id)
    }

    fn begin_oauth(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BeginOAuthInput = parse(input, "models.beginOAuth")?;
        let provider = parsed.provider.trim().to_owned();
        if provider.is_empty() {
            return Err(RpcError::bad_request(
                "models.beginOAuth: provider is required",
            ));
        }
        let mut inner = self.lock();
        // TS `modelConnectionTarget`: an explicit id must exist, explicit
        // null adds another, omitted renews the provider's newest.
        let credential_id = match &parsed.credential_id {
            Some(Some(id)) => {
                if !inner.credentials.iter().any(|cred| &cred.id == id) {
                    return Err(entity_not_found(
                        "models.beginOAuth",
                        "connection",
                        id.as_str(),
                    ));
                }
                Some(id.clone())
            }
            Some(None) => None,
            None => inner
                .credentials
                .iter()
                .rev()
                .find(|cred| {
                    canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(&provider)
                })
                .map(|cred| cred.id.clone()),
        };
        let sign_in_mode = inner
            .catalog
            .iter()
            .find(|entry| {
                canonical_pi_provider_id(&entry.provider) == canonical_pi_provider_id(&provider)
            })
            .and_then(|entry| entry.sign_in);
        let device_code = match sign_in_mode {
            Some(rakazo_contracts::models::ModelOAuthSignInMode::DeviceCode) => true,
            Some(rakazo_contracts::models::ModelOAuthSignInMode::AuthUrl) => false,
            None => parsed.code_page != Some(false),
        };
        inner.next_login += 1;
        let login_id = format!("oauth_login_{}", inner.next_login);
        let host: String = provider
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let verification_uri = if device_code {
            format!("https://{host}.example/oauth/device")
        } else {
            format!("https://{host}.example/oauth/authorize")
        };
        inner.oauth_logins.push(OAuthLogin {
            login_id: login_id.clone(),
            provider: provider.clone(),
            credential_id,
            model_id: parsed.model_id.clone(),
            thinking_level: parsed.thinking_level,
            make_default: parsed.make_default,
            label: parsed.label.clone(),
            device_code,
            submitted: false,
            polls: 0,
            ready: false,
        });
        let begin = if device_code {
            ModelOAuthBegin::DeviceCode {
                login_id,
                provider,
                verification_uri,
                expires_in_seconds: 900,
                user_code: format!("WXYZ-{}", 1000 + inner.next_login),
            }
        } else {
            ModelOAuthBegin::AuthUrl {
                login_id,
                provider,
                verification_uri,
                expires_in_seconds: 900,
            }
        };
        Ok(to_value(&begin))
    }

    fn submit_oauth_code(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SubmitOAuthCodeInput = parse(input, "models.submitOAuthCode")?;
        let code = parsed.code.trim();
        if code.is_empty() || parsed.code.len() > 8192 {
            return Err(RpcError::bad_request(
                "models.submitOAuthCode: enter the code shown by the provider",
            ));
        }
        let mut inner = self.lock();
        let index = Self::oauth_login_index(&inner, &parsed.login_id).ok_or_else(|| {
            entity_not_found("models.submitOAuthCode", "sign-in", &parsed.login_id)
        })?;
        let login = &mut inner.oauth_logins[index];
        login.submitted = true;
        if !login.device_code {
            login.ready = true;
        }
        Ok(to_value(ok_true()))
    }

    fn complete_oauth(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: LoginIdInput = parse(input, "models.completeOAuth")?;
        let mut inner = self.lock();
        let Some(index) = Self::oauth_login_index(&inner, &parsed.login_id) else {
            return Ok(to_value(CompleteOAuthOutput::Error {
                error: MODEL_SIGN_IN_EXPIRED_ERROR.to_owned(),
            }));
        };
        let login = &mut inner.oauth_logins[index];
        if login.ready {
            return Ok(to_value(CompleteOAuthOutput::Ready));
        }
        if login.device_code {
            // Offline device-flow: the provider confirms on a later poll.
            login.polls += 1;
            if login.polls >= 2 {
                login.ready = true;
                return Ok(to_value(CompleteOAuthOutput::Ready));
            }
        } else if login.submitted {
            login.ready = true;
            return Ok(to_value(CompleteOAuthOutput::Ready));
        }
        Ok(to_value(CompleteOAuthOutput::Pending))
    }

    fn finish_oauth(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: LoginIdInput = parse(input, "models.finishOAuth")?;
        let mut inner = self.lock();
        let Some(index) = Self::oauth_login_index(&inner, &parsed.login_id) else {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: MODEL_SIGN_IN_EXPIRED_ERROR.to_owned(),
                status: client_error_status(ClientErrorKind::NotFound),
            });
        };
        let login = inner.oauth_logins[index].clone();
        if !login.ready {
            return Err(conflict("Sign-in has not finished yet."));
        }
        inner.oauth_logins.remove(index);
        let catalog_default = inner
            .catalog
            .iter()
            .find(|entry| {
                canonical_pi_provider_id(&entry.provider)
                    == canonical_pi_provider_id(&login.provider)
            })
            .map(|entry| entry.id.clone());
        let model_id = login
            .model_id
            .clone()
            .or(catalog_default)
            .unwrap_or_else(|| "gpt-5".to_owned());
        let provider_name = inner
            .catalog
            .iter()
            .find(|entry| {
                canonical_pi_provider_id(&entry.provider)
                    == canonical_pi_provider_id(&login.provider)
            })
            .and_then(|entry| entry.provider_name.clone())
            .unwrap_or_else(|| login.provider.clone());
        let saved = match login.credential_id.as_ref().and_then(|cred_id| {
            inner
                .credentials
                .iter()
                .position(|cred| &cred.id == cred_id)
        }) {
            Some(at) => {
                let cred = &mut inner.credentials[at];
                cred.has_key = true;
                cred.auth_kind = Some(ModelCredentialAuthKind::Oauth);
                cred.reconnect_required = None;
                cred.model_id = Some(model_id);
                if login.thinking_level.is_some() {
                    cred.thinking_level = login.thinking_level;
                }
                if let Some(label) = &login.label
                    && !label.trim().is_empty()
                {
                    cred.label = label.trim().to_owned();
                }
                cred.clone()
            }
            None => {
                inner.next_credential += 1;
                let cred = ModelCredential {
                    preserve_model_order: None,
                    preference_rank: None,
                    context_limits: rakazo_contracts::models::ModelContextLimits {
                        cache_capabilities: None,
                        context_window: None,
                    },
                    id: sid(&format!("cred_oauth_{}", inner.next_credential)),
                    provider: login.provider.clone(),
                    label: login
                        .label
                        .clone()
                        .filter(|label| !label.trim().is_empty())
                        .unwrap_or(provider_name),
                    has_key: true,
                    is_default: false,
                    header_names: None,
                    base_url: None,
                    endpoint_name: None,
                    api_protocol: None,
                    account_id: None,
                    gateway_id: None,
                    project_id: None,
                    region: None,
                    zero_data_retention: None,
                    model_id: Some(model_id),
                    reasoning: None,
                    thinking_level: login.thinking_level,
                    max_tokens: None,
                    supports_images: None,
                    max_images_per_prompt: None,
                    thinking_levels: None,
                    enabled_model_ids: None,
                    vision_model_ids: None,
                    model_settings: None,
                    model_defaults: None,
                    auth_kind: Some(ModelCredentialAuthKind::Oauth),
                    reconnect_required: None,
                };
                inner.credentials.push(cred.clone());
                cred
            }
        };
        if login.make_default.unwrap_or(true) {
            apply_default(&mut inner, &saved);
        }
        let saved = inner
            .credentials
            .iter()
            .find(|cred| cred.id == saved.id)
            .cloned()
            .unwrap_or(saved);
        Ok(to_value(&saved))
    }

    fn cancel_oauth(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: CancelOAuthInput = parse(input, "models.cancelOAuth")?;
        let mut inner = self.lock();
        if let Some(index) = Self::oauth_login_index(&inner, &parsed.login_id) {
            inner.oauth_logins.remove(index);
        }
        Ok(to_value(ok_true()))
    }

    fn cancel_oauth_for(&self, inner: &mut Inner, provider: &str, credential_id: Option<&Id>) {
        let provider = canonical_pi_provider_id(provider);
        inner.oauth_logins.retain(|login| {
            !(canonical_pi_provider_id(&login.provider) == provider
                && (credential_id.is_none()
                    || login.credential_id.as_ref() == Some(credential_id.unwrap())))
        });
    }

    fn set_default(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetDefaultModelInput = parse(input, "models.setDefault")?;
        let provider = parsed.provider.trim().to_owned();
        if provider.is_empty() {
            return Err(RpcError::bad_request(
                "models.setDefault: provider is required",
            ));
        }
        let Some(model_id) = rakazo_contracts::model_secret::usable_model_id(&parsed.model_id) else {
            return Err(RpcError::bad_request("Choose a model"));
        };
        let mut inner = self.lock();
        let Some(cred) = inner
            .credentials
            .iter()
            .rev()
            .find(|cred| {
                canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(&provider)
                    && (cred.model_id.as_deref() == Some(model_id.as_str())
                        || cred
                            .enabled_model_ids
                            .as_ref()
                            .is_some_and(|ids| ids.iter().any(|id| id == &model_id)))
            })
            .or_else(|| {
                inner.credentials.iter().rev().find(|cred| {
                    canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(&provider)
                })
            })
            .cloned()
        else {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: format!("No model credential is connected for {provider}."),
                status: client_error_status(ClientErrorKind::NotFound),
            });
        };
        let mut saved = cred.clone();
        saved.model_id = Some(model_id.clone());
        if parsed.thinking_level.is_some() {
            saved.thinking_level = parsed.thinking_level;
        }
        if let Some(at) = inner.credentials.iter().position(|item| item.id == cred.id) {
            inner.credentials[at] = saved.clone();
        }
        apply_default(&mut inner, &saved);
        Ok(to_value(ok_true()))
    }

    fn rename(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: RenameModelConnectionInput = parse(input, "models.rename")?;
        let label = parsed.label.trim();
        if label.is_empty() || label.len() > MAX_MODEL_CONNECTION_LABEL {
            return Err(RpcError::bad_request(format!(
                "models.rename: label must be 1..={MAX_MODEL_CONNECTION_LABEL} characters"
            )));
        }
        let mut inner = self.lock();
        let Some(cred) = inner
            .credentials
            .iter_mut()
            .find(|cred| cred.id == parsed.credential_id)
        else {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: "Connection not found".to_owned(),
                status: client_error_status(ClientErrorKind::NotFound),
            });
        };
        cred.label = label.to_owned();
        Ok(to_value(ok_true()))
    }

    fn save_model_settings(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: ModelSettingsSave = parse(input, "models.saveModelSettings")?;
        let model_id = parsed.model_id.trim().to_owned();
        if model_id.is_empty() || model_id.len() > 512 {
            return Err(RpcError::bad_request(
                "models.saveModelSettings: choose a model",
            ));
        }
        if !model_output_leaves_input_room(
            parsed.settings.max_tokens,
            parsed.settings.context_window,
        ) {
            return Err(RpcError::bad_request(
                "models.saveModelSettings: Maximum output tokens must leave room for input",
            ));
        }
        let mut inner = self.lock();
        let Some(cred) = inner
            .credentials
            .iter_mut()
            .find(|cred| cred.id == parsed.credential_id)
        else {
            return Err(entity_not_found(
                "models.saveModelSettings",
                "connection",
                parsed.credential_id.as_str(),
            ));
        };
        let settings = cred.model_settings.get_or_insert_with(Default::default);
        if !settings.contains_key(&model_id) && settings.len() >= MAX_MODEL_SETTINGS_PER_CONNECTION
        {
            return Err(conflict(format!(
                "models.saveModelSettings: at most {MAX_MODEL_SETTINGS_PER_CONNECTION} models per connection"
            )));
        }
        settings.insert(model_id, parsed.settings);
        Ok(to_value(ok_true()))
    }

    fn disconnect_preview(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: DisconnectPreviewInput = parse(input, "models.disconnectPreview")?;
        if parsed.provider.trim().is_empty() {
            return Err(RpcError::bad_request(
                "models.disconnectPreview: provider is required",
            ));
        }
        let inner = self.lock();
        let Some(cred) = inner
            .credentials
            .iter()
            .find(|cred| cred.id == parsed.credential_id)
        else {
            return Err(entity_not_found(
                "models.disconnectPreview",
                "connection",
                parsed.credential_id.as_str(),
            ));
        };
        let serves = |choice: &ModelRoleChoice| {
            choice.credential_id.as_ref() == Some(&cred.id)
                || (choice.credential_id.is_none()
                    && canonical_pi_provider_id(&choice.choice.provider)
                        == canonical_pi_provider_id(&cred.provider)
                    && choice.choice.model_id == cred.model_id.clone().unwrap_or_default())
        };
        let mut main_model = false;
        let mut other_choice = false;
        for settings in inner.roles.values() {
            if settings.primary.as_ref().is_some_and(serves) {
                main_model = true;
            }
            if settings.backups.iter().any(|backup| {
                backup.credential_id.as_ref() == Some(&cred.id)
                    || (backup.credential_id.is_none()
                        && canonical_pi_provider_id(&backup.choice.provider)
                            == canonical_pi_provider_id(&cred.provider))
            }) {
                other_choice = true;
            }
        }
        if role_settings(&inner, SettingsScope::Space, ModelRole::Main)
            .primary
            .as_ref()
            .is_some_and(&serves)
        {
            main_model = true;
        }
        if inner
            .media
            .values()
            .any(|choice| choice.credential_id == cred.id)
        {
            other_choice = true;
        }
        // Bot/routine provider pins live in the BTS store; offline the
        // preview names none (TODO(wave-8+): join across stores).
        Ok(to_value(ModelDisconnectPreview {
            main_model,
            other_choice,
            used_by: Vec::new(),
            used_by_total: 0,
        }))
    }

    fn disconnect(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: DisconnectInput = parse(input, "models.disconnect")?;
        if parsed.provider.trim().is_empty() {
            return Err(RpcError::bad_request(
                "models.disconnect: provider is required",
            ));
        }
        let mut inner = self.lock();
        self.cancel_oauth_for(&mut inner, &parsed.provider, parsed.credential_id.as_ref());
        let provider = canonical_pi_provider_id(parsed.provider.trim());
        let removed_ids: Vec<Id> = inner
            .credentials
            .iter()
            .filter(|cred| {
                canonical_pi_provider_id(&cred.provider) == provider
                    && parsed
                        .credential_id
                        .as_ref()
                        .is_none_or(|id| &cred.id == id)
            })
            .map(|cred| cred.id.clone())
            .collect();
        if removed_ids.is_empty() {
            return Ok(to_value(ok_true()));
        }
        let last_connection = inner
            .credentials
            .iter()
            .filter(|cred| canonical_pi_provider_id(&cred.provider) == provider)
            .count()
            == removed_ids.len();
        inner
            .credentials
            .retain(|cred| !removed_ids.contains(&cred.id));
        let dropped = |choice: &ModelRoleChoice| {
            choice
                .credential_id
                .as_ref()
                .is_some_and(|id| removed_ids.contains(id))
                || (last_connection
                    && canonical_pi_provider_id(&choice.choice.provider) == provider)
        };
        for settings in inner.roles.values_mut() {
            if settings.primary.as_ref().is_some_and(&dropped) {
                settings.primary = None;
            }
            settings.backups.retain(|backup| !dropped(backup));
        }
        inner
            .media
            .retain(|_, choice| !removed_ids.contains(&choice.credential_id));
        if !inner.credentials.iter().any(|cred| cred.is_default)
            && let Some(first) = inner.credentials.first_mut()
        {
            first.is_default = true;
        }
        Ok(to_value(ok_true()))
    }

    fn deployment_view(inner: &Inner) -> DeploymentModelSettings {
        let mut providers: Vec<rakazo_contracts::models::DeploymentProvider> = Vec::new();
        for entry in &inner.catalog {
            if let Some(found) = providers
                .iter_mut()
                .find(|provider| provider.id == entry.provider)
            {
                found
                    .models
                    .push(rakazo_contracts::models::DeploymentProviderModel {
                        id: entry.id.clone(),
                        label: entry.label.clone(),
                    });
            } else {
                providers.push(rakazo_contracts::models::DeploymentProvider {
                    id: entry.provider.clone(),
                    name: entry
                        .provider_name
                        .clone()
                        .unwrap_or_else(|| entry.provider.clone()),
                    models: vec![rakazo_contracts::models::DeploymentProviderModel {
                        id: entry.id.clone(),
                        label: entry.label.clone(),
                    }],
                });
            }
        }
        DeploymentModelSettings {
            provider: inner.deployment.provider.clone(),
            model_id: inner.deployment.model_id.clone(),
            key_saved: inner.deployment.key_saved,
            providers,
        }
    }

    fn deployment_get(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(Self::deployment_view(&inner)))
    }

    fn deployment_update(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeploymentModelUpdate = parse(input, "models.deployment.update")?;
        let mut inner = self.lock();
        match parsed {
            DeploymentModelUpdate::Clear { .. } => {
                inner.deployment = DeploymentState::default();
            }
            DeploymentModelUpdate::Set {
                provider,
                model_id,
                api_key,
            } => {
                let provider = provider.trim().to_owned();
                let model_id = model_id.trim().to_owned();
                if provider.is_empty() || provider.len() > 64 {
                    return Err(RpcError::bad_request(
                        "models.deployment.update: choose a provider",
                    ));
                }
                if model_id.is_empty() || model_id.len() > 256 {
                    return Err(RpcError::bad_request(
                        "models.deployment.update: choose a model",
                    ));
                }
                let view = Self::deployment_view(&inner);
                let Some(found) = view.providers.iter().find(|entry| {
                    canonical_pi_provider_id(&entry.id) == canonical_pi_provider_id(&provider)
                }) else {
                    return Err(RpcError::bad_request(
                        "Choose a provider that connects with a key",
                    ));
                };
                if !found.models.iter().any(|model| model.id == model_id) {
                    return Err(RpcError::bad_request("Unknown model for this provider"));
                }
                let same_provider = inner.deployment.provider.as_deref().is_some_and(|saved| {
                    canonical_pi_provider_id(saved) == canonical_pi_provider_id(&provider)
                });
                match &api_key {
                    Some(key) => {
                        if key.trim().len() < 8 {
                            return Err(RpcError::bad_request(
                                "models.deployment.update: API key must contain at least 8 characters",
                            ));
                        }
                        // The key is validated then discarded; only `keySaved` persists here.
                        inner.deployment.key_saved = true;
                    }
                    None => {
                        if !(same_provider && inner.deployment.key_saved) {
                            return Err(RpcError::bad_request(
                                "models.deployment.update: an API key is required",
                            ));
                        }
                    }
                }
                inner.deployment.provider = Some(found.id.clone());
                inner.deployment.model_id = Some(model_id);
            }
        }
        Ok(to_value(Self::deployment_view(&inner)))
    }

    fn org_available(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(OrgConnectionsAvailable {
            connections: inner
                .org_connections
                .iter()
                .map(|conn| OrgModelConnectionWithImages {
                    connection: conn.connection.clone(),
                    supports_images: Some(conn.supports_images),
                })
                .collect(),
            selected_id: inner.org_selected.clone(),
            can_manage: true,
        }))
    }

    fn org_select(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SelectOrgConnectionInput =
            parse(input, "models.organizationConnections.select")?;
        let mut inner = self.lock();
        if let Some(expected) = &parsed.expected_id
            && inner.org_selected.as_ref() != Some(expected)
        {
            return Err(conflict("The selected organization model changed."));
        }
        if let Some(id) = &parsed.id
            && !inner
                .org_connections
                .iter()
                .any(|conn| &conn.connection.id == id)
        {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: "Organization model connection not found".to_owned(),
                status: client_error_status(ClientErrorKind::NotFound),
            });
        }
        inner.org_selected = parsed.id;
        Ok(to_value(ok_true()))
    }

    fn org_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let connections: Vec<OrganizationModelConnection> = inner
            .org_connections
            .iter()
            .map(|conn| conn.connection.clone())
            .collect();
        Ok(to_value(connections))
    }

    fn org_create(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrganizationModelConnectInput =
            parse(input, "models.organizationConnections.create")?;
        let connect = ModelConnectInput {
            context_limits: parsed.context_limits.clone(),
            provider: parsed.provider.clone(),
            cli: parsed.cli,
            api_key: Some(parsed.api_key.clone()),
            account_id: parsed.account_id.clone(),
            gateway_id: parsed.gateway_id.clone(),
            project_id: parsed.project_id.clone(),
            region: parsed.region.clone(),
            zero_data_retention: parsed.zero_data_retention,
            headers: parsed.headers.clone(),
            base_url: parsed.base_url.clone(),
            api_protocol: parsed.api_protocol,
            label: Some(parsed.label.clone()),
            credential_id: None,
            model_id: Some(parsed.model_id.clone()),
            reasoning: parsed.reasoning,
            thinking_level: parsed.thinking_level,
            make_default: parsed.make_default,
            scope: parsed.scope,
            max_tokens: parsed.max_tokens,
            supports_images: parsed.supports_images,
            max_images_per_prompt: parsed.max_images_per_prompt,
            enabled_model_ids: parsed.enabled_model_ids.clone(),
        };
        validate_connect_input("models.organizationConnections.create", &connect, true)?;
        let mut inner = self.lock();
        inner.next_org += 1;
        let connection = OrganizationModelConnection {
            id: sid(&format!("orgconn_model_{}", inner.next_org)),
            provider: parsed.provider.trim().to_owned(),
            model_id: parsed.model_id.trim().to_owned(),
            label: parsed.label.trim().to_owned(),
        };
        inner.org_connections.push(OrgConnection {
            connection: connection.clone(),
            supports_images: parsed.supports_images.unwrap_or(false),
        });
        Ok(to_value(connection))
    }

    fn org_remove(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: IdInput = parse(input, "models.organizationConnections.remove")?;
        let mut inner = self.lock();
        let Some(at) = inner
            .org_connections
            .iter()
            .position(|conn| conn.connection.id == parsed.id)
        else {
            return Err(RpcError {
                code: "NOT_FOUND",
                message: "Organization model connection not found".to_owned(),
                status: client_error_status(ClientErrorKind::NotFound),
            });
        };
        inner.org_connections.remove(at);
        if inner.org_selected == Some(parsed.id.clone()) {
            inner.org_selected = None;
        }
        Ok(to_value(ok_true()))
    }
}

#[derive(Debug, serde::Deserialize)]
struct IdInput {
    id: Id,
}

fn seed_catalog() -> Vec<ModelCatalogEntry> {
    // Mirrors the rpc_rrsm seeded catalog, plus a decisions model and a
    // CLI model so role narrowing (`modelSupportsRole`) is exercisable.
    [
        json!({
            "provider": "openai",
            "providerName": "OpenAI",
            "id": "gpt-5",
            "label": "GPT-5",
            "billing": "included",
            "recommended": true,
            "reasoning": true,
            "images": true,
            "contextWindow": 400000,
            "signIn": "device-code"
        }),
        json!({
            "provider": "anthropic",
            "providerName": "Anthropic",
            "id": "claude-sonnet-4-5",
            "label": "Claude Sonnet 4.5",
            "billing": "metered",
            "reasoning": true,
            "images": true,
            "contextWindow": 1000000,
            "signIn": "auth-url"
        }),
        json!({
            "provider": "openai",
            "providerName": "OpenAI",
            "id": "gpt-5-decisions",
            "label": "GPT-5 Decisions",
            "billing": "included",
            "protocol": "decisions",
            "images": false,
            "contextWindow": 400000
        }),
        json!({
            "provider": "claude-code",
            "providerName": "Claude Code (CLI)",
            "id": "claude-sonnet-cli",
            "label": "Claude Sonnet (CLI)",
            "billing": "metered",
            "auth": "cli",
            "contextWindow": 200000
        }),
    ]
    .into_iter()
    .map(|value| serde_json::from_value(value).expect("seed catalog entry matches contracts"))
    .collect()
}

fn seed_credentials() -> Vec<ModelCredential> {
    vec![
        serde_json::from_value(json!({
            "id": "cred_fixture_openai",
            "provider": "openai",
            "label": "OpenAI",
            "hasKey": true,
            "isDefault": true,
            "modelId": "gpt-5"
        }))
        .expect("seed credential matches contracts"),
        serde_json::from_value(json!({
            "id": "cred_fixture_anthropic",
            "provider": "anthropic",
            "label": "Anthropic",
            "hasKey": true,
            "isDefault": false,
            "modelId": "claude-sonnet-4-5"
        }))
        .expect("seed credential matches contracts"),
    ]
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` param route in rpc.rs (matchit priority).
fn procedure_route(
    domain: &'static str,
    procedure: &'static str,
) -> MethodRouter<Arc<Models2Store>> {
    post(
        move |State(store): State<Arc<Models2Store>>, body: Bytes| async move {
            handle_envelope(&store, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Models2Store>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the models2 procedures with a freshly seeded store baked in.
pub fn router() -> Router {
    router_with_store(Arc::new(Models2Store::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
/// Router without the saved-paths procedures (connect, rename,
/// saveModelSettings, disconnect, disconnectPreview): in Postgres
/// mode `rpc_models_pg` serves them (MOD-4; connect's sign-in paths
/// arrive with MOD-6/MOD-7).
pub fn router_with_store_without_saved_paths(store: Arc<Models2Store>) -> Router {
    build_router_with_store(store, false)
}

pub fn router_with_store(store: Arc<Models2Store>) -> Router {
    build_router_with_store(store, true)
}

fn build_router_with_store(store: Arc<Models2Store>, include_saved_paths: bool) -> Router {
    let router = Router::new()
        .route("/rpc/models/role", procedure_route("models", "role"))
        .route("/rpc/models/setRole", procedure_route("models", "setRole"))
        .route(
            "/rpc/models/replaceFallback",
            procedure_route("models", "replaceFallback"),
        )
        .route("/rpc/models/media", procedure_route("models", "media"))
        .route(
            "/rpc/models/setMedia",
            procedure_route("models", "setMedia"),
        )
        .route("/rpc/models/backups", procedure_route("models", "backups"))
        .route(
            "/rpc/models/setBackups",
            procedure_route("models", "setBackups"),
        )
        .route(
            "/rpc/models/probeOpenAiCompatible",
            procedure_route("models", "probeOpenAiCompatible"),
        )
        .route(
            "/rpc/models/probeCatalog",
            procedure_route("models", "probeCatalog"),
        )
        .route(
            "/rpc/models/probeCli",
            procedure_route("models", "probeCli"),
        )
        .route(
            "/rpc/models/beginOAuth",
            procedure_route("models", "beginOAuth"),
        )
        .route(
            "/rpc/models/submitOAuthCode",
            procedure_route("models", "submitOAuthCode"),
        )
        .route(
            "/rpc/models/completeOAuth",
            procedure_route("models", "completeOAuth"),
        )
        .route(
            "/rpc/models/finishOAuth",
            procedure_route("models", "finishOAuth"),
        )
        .route(
            "/rpc/models/cancelOAuth",
            procedure_route("models", "cancelOAuth"),
        )
        .route(
            "/rpc/models/setDefault",
            procedure_route("models", "setDefault"),
        )
        .route(
            "/rpc/models/deployment/get",
            procedure_route("models", "deployment/get"),
        )
        .route(
            "/rpc/models/deployment/update",
            procedure_route("models", "deployment/update"),
        )
        .route(
            "/rpc/models/organizationConnections/available",
            procedure_route("models", "organizationConnections/available"),
        )
        .route(
            "/rpc/models/organizationConnections/select",
            procedure_route("models", "organizationConnections/select"),
        )
        .route(
            "/rpc/models/organizationConnections/list",
            procedure_route("models", "organizationConnections/list"),
        )
        .route(
            "/rpc/models/organizationConnections/create",
            procedure_route("models", "organizationConnections/create"),
        )
        .route(
            "/rpc/models/organizationConnections/remove",
            procedure_route("models", "organizationConnections/remove"),
        )
        ;
    let router = if include_saved_paths {
        router
            .route("/rpc/models/connect", procedure_route("models", "connect"))
            .route("/rpc/models/rename", procedure_route("models", "rename"))
            .route(
                "/rpc/models/saveModelSettings",
                procedure_route("models", "saveModelSettings"),
            )
            .route(
                "/rpc/models/disconnectPreview",
                procedure_route("models", "disconnectPreview"),
            )
            .route(
                "/rpc/models/disconnect",
                procedure_route("models", "disconnect"),
            )
    } else {
        router
    };
    router.with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> Models2Store {
        Models2Store::new_seeded()
    }

    fn call(store: &Models2Store, procedure: &str, input: Value) -> Result<Value, RpcError> {
        store.dispatch("models", procedure, &input)
    }

    #[test]
    fn connect_creates_without_echoing_key_and_sets_default() {
        let store = store();
        let out = call(
            &store,
            "connect",
            json!({
                "provider": "anthropic",
                "apiKey": "sk-ant-secret-value",
                "credentialId": null,
                "label": "Work",
                "modelId": "claude-sonnet-4-5"
            }),
        )
        .unwrap();
        let wire = out.to_string();
        assert!(!wire.contains("sk-ant-secret-value"), "key leaked: {wire}");
        assert!(!wire.contains("apiKey"), "apiKey echoed: {wire}");
        assert_eq!(out["hasKey"], true);
        assert_eq!(out["isDefault"], true);
        assert_eq!(out["label"], "Work");
        assert_eq!(out["authKind"], "api_key");
        let role = call(&store, "role", json!({"role": "main"})).unwrap();
        assert_eq!(role["primary"]["provider"], "anthropic");
        assert_eq!(role["primary"]["credentialId"], out["id"]);
    }

    #[test]
    fn connect_validation_and_target_resolution() {
        let store = store();
        // Short key, missing key, incompatible limits, bad routing id.
        for input in [
            json!({"provider": "openai", "apiKey": "short", "credentialId": null}),
            json!({"provider": "openai", "credentialId": null}),
            json!({"provider": "openai", "apiKey": "long-enough-key", "credentialId": null, "maxTokens": 100, "contextWindow": 100}),
            json!({"provider": "openai", "apiKey": "long-enough-key", "credentialId": null, "accountId": "bad id!"}),
            json!({"provider": "", "apiKey": "long-enough-key", "credentialId": null}),
            json!({"provider": "openai-compatible", "credentialId": null}),
            json!({"provider": "claude-code", "cli": true, "apiKey": "long-enough-key", "credentialId": null}),
        ] {
            let err = call(&store, "connect", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{err:?}");
            assert_eq!(err.status, 400);
        }
        // Unknown explicit target is a 404.
        let err = call(
            &store,
            "connect",
            json!({"provider": "openai", "apiKey": "long-enough-key", "credentialId": "cred_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Explicit target updates in place without a new key.
        let updated = call(
            &store,
            "connect",
            json!({"provider": "openai", "credentialId": "cred_fixture_openai", "label": "Renamed via connect", "maxTokens": 4096}),
        )
        .unwrap();
        assert_eq!(updated["id"], "cred_fixture_openai");
        assert_eq!(updated["label"], "Renamed via connect");
        assert_eq!(updated["maxTokens"], 4096);
        // Omitted target updates the provider's newest connection.
        let omitted = call(
            &store,
            "connect",
            json!({"provider": "anthropic", "apiKey": "long-enough-key", "label": "Newest"}),
        )
        .unwrap();
        assert_eq!(omitted["id"], "cred_fixture_anthropic");
    }

    #[test]
    fn role_narrowing_set_role_and_scopes() {
        let store = store();
        let role = call(&store, "role", json!({"role": "main"})).unwrap();
        assert_eq!(role["primary"]["modelId"], "gpt-5");
        assert_eq!(role["seesImages"], true);
        // Decisions models cannot be main/computer, but approval allows them.
        let err = call(
            &store,
            "setRole",
            json!({"role": "main", "primary": {"provider": "openai", "modelId": "gpt-5-decisions"}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let ok = call(
            &store,
            "setRole",
            json!({"role": "approval", "primary": {"provider": "openai", "modelId": "gpt-5-decisions"}}),
        )
        .unwrap();
        assert_eq!(ok["primary"]["modelId"], "gpt-5-decisions");
        // Unknown model, CLI backup, dual-funding choice, duplicate backups.
        for input in [
            json!({"role": "main", "primary": {"provider": "openai", "modelId": "nope"}}),
            json!({"role": "main", "backups": [{"provider": "claude-code", "modelId": "claude-sonnet-cli"}]}),
            json!({"role": "main", "primary": {"provider": "openai", "modelId": "gpt-5", "credentialId": "cred_fixture_openai", "creditOfferingId": "offering_1"}}),
            json!({"role": "main", "backups": [
                {"provider": "anthropic", "modelId": "claude-sonnet-4-5"},
                {"provider": "anthropic", "modelId": "claude-sonnet-4-5"}
            ]}),
        ] {
            let err = call(&store, "setRole", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{err:?}");
        }
        // Unknown pinned connection is a 404.
        let err = call(
            &store,
            "setRole",
            json!({"role": "main", "primary": {"provider": "openai", "modelId": "gpt-5", "credentialId": "cred_missing"}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Account scope is isolated from the default (space) scope.
        call(
            &store,
            "setRole",
            json!({"role": "main", "scope": "account", "primary": {"provider": "anthropic", "modelId": "claude-sonnet-4-5", "credentialId": "cred_fixture_anthropic"}}),
        )
        .unwrap();
        let account = call(&store, "role", json!({"role": "main", "scope": "account"})).unwrap();
        assert_eq!(account["primary"]["modelId"], "claude-sonnet-4-5");
        let space = call(&store, "role", json!({"role": "main"})).unwrap();
        assert_eq!(space["primary"]["modelId"], "gpt-5");
        // Clearing the primary with explicit null.
        let cleared = call(
            &store,
            "setRole",
            json!({"role": "main", "scope": "account", "primary": null}),
        )
        .unwrap();
        assert!(cleared["primary"].is_null());
        // Invalid role value fails contract parsing.
        let err = call(&store, "role", json!({"role": "bogus"})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn backups_set_backups_conflict_and_replace_fallback() {
        let store = store();
        // Enrichment: an unpinned backup inherits the saved connection.
        call(
            &store,
            "setRole",
            json!({"role": "main", "backups": [{"provider": "anthropic", "modelId": "claude-sonnet-4-5", "credentialId": "cred_fixture_anthropic", "thinkingLevel": "high"}]}),
        )
        .unwrap();
        let backups = call(&store, "backups", json!(null)).unwrap();
        assert_eq!(backups[0]["credentialId"], "cred_fixture_anthropic");
        assert!(backups[0].get("thinkingLevel").is_none_or(|v| v.is_null()));
        call(
            &store,
            "setBackups",
            json!([{"provider": "anthropic", "modelId": "claude-sonnet-4-5"}]),
        )
        .unwrap();
        let backups = call(&store, "backups", json!(null)).unwrap();
        assert_eq!(backups[0]["credentialId"], "cred_fixture_anthropic");
        // Ambiguous enrichment is a conflict.
        call(
            &store,
            "connect",
            json!({"provider": "openai", "apiKey": "long-enough-key", "credentialId": null, "modelId": "gpt-5", "makeDefault": false}),
        )
        .unwrap();
        let second = call(
            &store,
            "setRole",
            json!({"role": "main", "backups": [
                {"provider": "openai", "modelId": "gpt-5", "credentialId": "cred_fixture_openai"},
                {"provider": "openai", "modelId": "gpt-5", "credentialId": "cred_model_1"}
            ]}),
        )
        .unwrap();
        assert_eq!(second["backups"].as_array().unwrap().len(), 2);
        let err = call(
            &store,
            "setBackups",
            json!([{"provider": "openai", "modelId": "gpt-5"}]),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        assert_eq!(err.status, 409);
        // replaceFallback swaps the entry with the matching backup key.
        let key = backup_choice_key(&ModelBackupChoice {
            provider: "openai".into(),
            model_id: "gpt-5".into(),
        });
        call(
            &store,
            "replaceFallback",
            json!({"role": "main", "key": key, "choice": {"provider": "anthropic", "modelId": "claude-sonnet-4-5", "credentialId": "cred_fixture_anthropic"}}),
        )
        .unwrap();
        let err = call(
            &store,
            "replaceFallback",
            json!({"role": "main", "key": "[\"openai\",\"missing\"]", "choice": {"provider": "anthropic", "modelId": "claude-sonnet-4-5"}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn media_view_set_media_and_validation() {
        let store = store();
        let view = call(&store, "media", json!({})).unwrap();
        let image_options = view["image"]["options"].as_array().unwrap();
        assert_eq!(image_options.len(), 2);
        assert_eq!(
            view["image"]["selected"]["credentialId"],
            "cred_fixture_anthropic"
        );
        let set = call(
            &store,
            "setMedia",
            json!({"role": "video", "credentialId": "cred_fixture_openai", "modelId": "gpt-5"}),
        )
        .unwrap();
        assert_eq!(
            set["video"]["selected"]["credentialId"],
            "cred_fixture_openai"
        );
        let err = call(
            &store,
            "setMedia",
            json!({"role": "image", "credentialId": "cred_missing", "modelId": "gpt-5"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            "setMedia",
            json!({"role": "image", "credentialId": "cred_fixture_openai", "modelId": ""}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(&store, "media", json!({"scope": "bogus"})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn oauth_union_shapes_and_lifecycle() {
        let store = store();
        // Device-code union shape for openai.
        let begin = call(
            &store,
            "beginOAuth",
            json!({"provider": "openai", "credentialId": null, "modelId": "gpt-5"}),
        )
        .unwrap();
        assert_eq!(begin["mode"], "device-code");
        assert!(begin["userCode"].as_str().is_some_and(|c| !c.is_empty()));
        assert!(
            begin["verificationUri"]
                .as_str()
                .unwrap()
                .starts_with("https://")
        );
        let login_id = begin["loginId"].as_str().unwrap().to_owned();
        // finish before ready is a conflict; empty code is validation.
        let err = call(&store, "finishOAuth", json!({"loginId": login_id})).unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        let err = call(
            &store,
            "submitOAuthCode",
            json!({"loginId": login_id, "code": "  "}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Device flow: first poll pending, second ready.
        let first = call(&store, "completeOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(first["status"], "pending");
        let second = call(&store, "completeOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(second["status"], "ready");
        let saved = call(&store, "finishOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(saved["provider"], "openai");
        assert_eq!(saved["authKind"], "oauth");
        assert_eq!(saved["hasKey"], true);
        // Finish is one-shot.
        let err = call(&store, "finishOAuth", json!({"loginId": login_id})).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Auth-url union shape for anthropic: no userCode.
        let begin = call(
            &store,
            "beginOAuth",
            json!({"provider": "anthropic", "codePage": true}),
        )
        .unwrap();
        assert_eq!(begin["mode"], "auth-url");
        assert!(begin.get("userCode").is_none());
        let login_id = begin["loginId"].as_str().unwrap().to_owned();
        let pending = call(&store, "completeOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(pending["status"], "pending");
        call(
            &store,
            "submitOAuthCode",
            json!({"loginId": login_id, "code": "paste-code-123"}),
        )
        .unwrap();
        let ready = call(&store, "completeOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(ready["status"], "ready");
        let saved = call(&store, "finishOAuth", json!({"loginId": login_id})).unwrap();
        assert_eq!(saved["id"], "cred_fixture_anthropic");
        assert_eq!(saved["authKind"], "oauth");
        // Unknown logins: complete answers the error union, submit/finish 404.
        let unknown = call(&store, "completeOAuth", json!({"loginId": "nope"})).unwrap();
        assert_eq!(unknown["status"], "error");
        assert!(unknown["error"].as_str().is_some_and(|e| !e.is_empty()));
        let err = call(
            &store,
            "submitOAuthCode",
            json!({"loginId": "nope", "code": "x"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Cancel retires a login so it can no longer finish.
        let begin = call(&store, "beginOAuth", json!({"provider": "openai"})).unwrap();
        let login_id = begin["loginId"].as_str().unwrap().to_owned();
        let cancelled = call(
            &store,
            "cancelOAuth",
            json!({"loginId": login_id, "reason": "user_cancelled"}),
        )
        .unwrap();
        assert_eq!(cancelled["ok"], true);
        let err = call(&store, "finishOAuth", json!({"loginId": login_id})).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Blank provider and unknown explicit credential target.
        let err = call(&store, "beginOAuth", json!({"provider": " "})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            "beginOAuth",
            json!({"provider": "openai", "credentialId": "cred_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn rename_save_settings_disconnect_preview_and_disconnect() {
        let store = store();
        let err = call(
            &store,
            "rename",
            json!({"credentialId": "cred_missing", "label": "X"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Connection not found");
        let err = call(
            &store,
            "rename",
            json!({"credentialId": "cred_fixture_openai", "label": "   "}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        call(
            &store,
            "rename",
            json!({"credentialId": "cred_fixture_openai", "label": "Main key"}),
        )
        .unwrap();
        // saveModelSettings: unknown connection 404, limits leaving no room 400.
        let err = call(
            &store,
            "saveModelSettings",
            json!({"credentialId": "cred_missing", "modelId": "gpt-5", "settings": {}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            "saveModelSettings",
            json!({"credentialId": "cred_fixture_openai", "modelId": "gpt-5", "settings": {"maxTokens": 10, "contextWindow": 10}}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        call(
            &store,
            "saveModelSettings",
            json!({"credentialId": "cred_fixture_openai", "modelId": "gpt-5", "settings": {"maxTokens": 100, "contextWindow": 1000, "images": true}}),
        )
        .unwrap();
        // Preview: the seeded default runs the main model.
        let preview = call(
            &store,
            "disconnectPreview",
            json!({"provider": "openai", "credentialId": "cred_fixture_openai"}),
        )
        .unwrap();
        assert_eq!(preview["mainModel"], true);
        assert_eq!(preview["usedByTotal"], 0);
        let err = call(
            &store,
            "disconnectPreview",
            json!({"provider": "openai", "credentialId": "cred_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        // Disconnect removes it and clears the main primary.
        call(
            &store,
            "disconnect",
            json!({"provider": "openai", "credentialId": "cred_fixture_openai"}),
        )
        .unwrap();
        let role = call(&store, "role", json!({"role": "main"})).unwrap();
        assert!(role["primary"].is_null());
        // Disconnecting an unknown id is still ok (TS no-op).
        let again = call(
            &store,
            "disconnect",
            json!({"provider": "openai", "credentialId": "cred_fixture_openai"}),
        )
        .unwrap();
        assert_eq!(again["ok"], true);
        // Omitting credentialId removes every connection of the provider.
        call(&store, "disconnect", json!({"provider": "anthropic"})).unwrap();
        let err = call(
            &store,
            "rename",
            json!({"credentialId": "cred_fixture_anthropic", "label": "X"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn set_default_backups_and_probes() {
        let store = store();
        let err = call(
            &store,
            "setDefault",
            json!({"provider": "nope-provider", "modelId": "gpt-5"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            "setDefault",
            json!({"provider": "openai", "modelId": "null"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        call(
            &store,
            "setDefault",
            json!({"provider": "anthropic", "modelId": "claude-sonnet-4-5"}),
        )
        .unwrap();
        let role = call(&store, "role", json!({"role": "main"})).unwrap();
        assert_eq!(role["primary"]["provider"], "anthropic");
        // Probes.
        let cli = call(&store, "probeCli", json!({"provider": "openai"})).unwrap();
        assert!(
            cli["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "gpt-5")
        );
        assert_eq!(cli["defaultModelId"], "gpt-5");
        let err = call(&store, "probeCli", json!({"provider": "nope"})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(&store, "probeCli", json!({"provider": " "})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let compat = call(
            &store,
            "probeOpenAiCompatible",
            json!({"baseUrl": "https://ollama.local/v1", "apiKey": "long-enough-key"}),
        )
        .unwrap();
        assert!(!compat["models"].as_array().unwrap().is_empty());
        let err = call(&store, "probeOpenAiCompatible", json!({"baseUrl": " "})).unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let catalog = call(
            &store,
            "probeCatalog",
            json!({"provider": "openai", "apiKey": "long-enough-key"}),
        )
        .unwrap();
        assert!(
            catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m == "gpt-5")
        );
        let err = call(
            &store,
            "probeCatalog",
            json!({"provider": "openai", "apiKey": "short"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            "probeCatalog",
            json!({"provider": "nope", "apiKey": "long-enough-key"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn deployment_lifecycle_never_echoes_key() {
        let store = store();
        let initial = call(&store, "deployment/get", json!(null)).unwrap();
        assert!(initial["provider"].is_null());
        assert_eq!(initial["keySaved"], false);
        assert!(
            initial["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "openai")
        );
        let saved = call(
            &store,
            "deployment/update",
            json!({"provider": "openai", "modelId": "gpt-5", "apiKey": "sk-deployment-secret"}),
        )
        .unwrap();
        assert!(!saved.to_string().contains("sk-deployment-secret"));
        assert_eq!(saved["provider"], "openai");
        assert_eq!(saved["keySaved"], true);
        // Same provider without a key keeps the saved key.
        let kept = call(
            &store,
            "deployment/update",
            json!({"provider": "openai", "modelId": "gpt-5-decisions"}),
        )
        .unwrap();
        assert_eq!(kept["modelId"], "gpt-5-decisions");
        assert_eq!(kept["keySaved"], true);
        // Unknown model and short key are validation errors.
        for input in [
            json!({"provider": "openai", "modelId": "nope", "apiKey": "long-enough-key"}),
            json!({"provider": "openai", "modelId": "gpt-5", "apiKey": "short"}),
            json!({"provider": "no-such-provider", "modelId": "gpt-5", "apiKey": "long-enough-key"}),
        ] {
            let err = call(&store, "deployment/update", input).unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{err:?}");
        }
        // Role view surfaces the deployment primary.
        let role = call(&store, "role", json!({"role": "main"})).unwrap();
        assert_eq!(role["deploymentPrimary"]["modelId"], "gpt-5-decisions");
        // Clearing returns to the environment model and drops the key flag.
        let cleared = call(&store, "deployment/update", json!({"provider": null})).unwrap();
        assert!(cleared["provider"].is_null());
        assert_eq!(cleared["keySaved"], false);
        // A new provider now needs a key again.
        let err = call(
            &store,
            "deployment/update",
            json!({"provider": "anthropic", "modelId": "claude-sonnet-4-5"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn organization_connections_lifecycle() {
        let store = store();
        let available = call(&store, "organizationConnections/available", json!(null)).unwrap();
        assert_eq!(available["canManage"], true);
        assert!(available["selectedId"].is_null());
        assert_eq!(available["connections"][0]["id"], "orgconn_fixture_openai");
        assert_eq!(available["connections"][0]["supportsImages"], true);
        // Unknown selection is a 404; wrong expectedId is a conflict.
        let err = call(
            &store,
            "organizationConnections/select",
            json!({"id": "orgconn_missing"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            "organizationConnections/select",
            json!({"id": "orgconn_fixture_openai", "expectedId": "orgconn_other"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        call(
            &store,
            "organizationConnections/select",
            json!({"id": "orgconn_fixture_openai"}),
        )
        .unwrap();
        let available = call(&store, "organizationConnections/available", json!(null)).unwrap();
        assert_eq!(available["selectedId"], "orgconn_fixture_openai");
        // Clearing with the correct expectedId works.
        call(
            &store,
            "organizationConnections/select",
            json!({"id": null, "expectedId": "orgconn_fixture_openai"}),
        )
        .unwrap();
        // Create validates the key and never echoes it.
        let err = call(
            &store,
            "organizationConnections/create",
            json!({"provider": "openai", "apiKey": "short", "modelId": "gpt-5", "label": "Org"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let created = call(
            &store,
            "organizationConnections/create",
            json!({"provider": "anthropic", "apiKey": "sk-org-secret-value", "modelId": "claude-sonnet-4-5", "label": "Org Claude"}),
        )
        .unwrap();
        assert!(!created.to_string().contains("sk-org-secret-value"));
        let list = call(&store, "organizationConnections/list", json!({})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);
        let created_id = created["id"].as_str().unwrap().to_owned();
        call(
            &store,
            "organizationConnections/remove",
            json!({"id": created_id.clone()}),
        )
        .unwrap();
        let err = call(
            &store,
            "organizationConnections/remove",
            json!({"id": created_id}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn unknown_procedure_and_domain_are_typed_not_found() {
        let store = store();
        let err = store.dispatch("models", "bogus", &json!({})).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.status, 404);
        let err = store.dispatch("voice", "connect", &json!({})).unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router_with_store(Arc::new(store()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/models/deployment/get")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":null}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["keySaved"], false);

        let app = router_with_store(Arc::new(store()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/models/rename")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"credentialId":"cred_missing","label":"X"}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "NOT_FOUND");
        assert_eq!(body["status"], 404);
    }
}
