//! The saved-paths procedures over a member's connections (P2-P5):
//! list, rename, save one model's settings, disconnect.

use std::collections::HashMap;

use rakazo_adapters::models::card::ModelCard;
use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::model_secret::{parse_model_secret, StoredModelSecret};
use rakazo_contracts::models::{
    canonical_pi_provider_id, ModelSettings, RenameModelConnectionInput,
    MAX_MODEL_CONNECTION_LABEL, MAX_MODEL_SETTINGS_PER_CONNECTION,
};
use rakazo_contracts::models::ModelSettingsSave;
use rakazo_db::model_connections::rows::{
    applied_role_primary, credential_by_id, credentials_of_user, delete_credentials,
    delete_role_choices_for_credentials, delete_secret_if_unreferenced, preference_for,
    preferences_for_user, secret_ciphertext, update_credential_label, update_secret_ciphertext,
    RoleChoiceRow,
};
use serde::Deserialize;
use serde_json::Value;

use super::{
    bad_request, credential_dto, db_error, enabled_compatible_ids, not_found, parse,
    publish_preferences, ModelsPgState,
};
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;

/// Everything one handler needs from the signed-in guard.
#[derive(Clone)]
pub struct ActorIds {
    pub user_id: String,
    pub space_id: String,
}

pub fn actor_ids(actor: &ActorContext) -> ActorIds {
    ActorIds {
        user_id: actor.actor.user_id.as_str().to_owned(),
        space_id: actor.actor.space_id.as_str().to_owned(),
    }
}

async fn open_sealed(ciphertext: &str, secret_id: &str) -> Result<String, RpcError> {
    super::open_for(secret_id, ciphertext).await
}

/// `models.credentials` (P2): every connection, newest first, with the
/// applied main model shown on the connection that runs it.
pub async fn credentials(state: &ModelsPgState, actor: &ActorIds) -> Result<Value, RpcError> {
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let rows = credentials_of_user(&mut tx, &actor.user_id).await.map_err(db_error)?;
    let preferences = preferences_for_user(&mut tx, &actor.user_id).await.map_err(db_error)?;
    let main = applied_role_primary(&mut tx, &actor.space_id, &actor.user_id, "main")
        .await
        .map_err(db_error)?;
    tx.rollback().await.map_err(db_error)?;

    // Preference ranks: preferences sorted by updatedAt desc, id desc.
    let mut ranked: Vec<&rakazo_db::model_connections::rows::PreferenceRow> =
        preferences.iter().collect();
    ranked.sort_by(|left, right| {
        right
            .updated_at
            .and_utc()
            .timestamp_millis()
            .cmp(&left.updated_at.and_utc().timestamp_millis())
            .then_with(|| right.credential_id.cmp(&left.credential_id))
    });
    let ranks: HashMap<&str, usize> = ranked
        .iter()
        .enumerate()
        .map(|(index, row)| (row.credential_id.as_str(), index))
        .collect();
    let pref_by_credential: HashMap<&str, &rakazo_db::model_connections::rows::PreferenceRow> =
        preferences
            .iter()
            .map(|row| (row.credential_id.as_str(), row))
            .collect();

    // The connection serving the applied main model, when it resolves.
    let main_credential_id = match &main {
        Some(choice) => {
            let mut tx = state.pool.begin().await.map_err(db_error)?;
            let candidates = credentials_of_user(&mut tx, &actor.user_id).await.map_err(db_error)?;
            tx.rollback().await.map_err(db_error)?;
            choose_for_main(&candidates, &preferences, choice)
        }
        None => None,
    };

    let mut out: Vec<Value> = Vec::new();
    for row in &rows {
        let preference = pref_by_credential.get(row.id.as_str()).copied();
        let own_model = preference.and_then(|pref| pref.model_id.as_deref());
        let own_thinking = preference.and_then(|pref| {
            pref.thinking_level.as_deref().and_then(|level| {
                serde_json::from_value::<ThinkingLevel>(Value::String(level.to_owned())).ok()
            })
        });
        let runs_main = main_credential_id.as_deref() == Some(row.id.as_str());
        let (shown_model, shown_thinking, is_default) = if runs_main {
            (
                main.as_ref().map(|choice| choice.model_id.as_str()),
                main.as_ref().and_then(|choice| choice.thinking_level),
                true,
            )
        } else {
            (own_model, own_thinking, false)
        };
        let mut tx = state.pool.begin().await.map_err(db_error)?;
        let ciphertext = secret_ciphertext(&mut tx, &row.secret_id, &actor.user_id)
            .await
            .map_err(db_error)?;
        tx.rollback().await.map_err(db_error)?;
        let secret = match ciphertext {
            None => None,
            Some(ciphertext) => match open_sealed(&ciphertext, &row.secret_id).await {
                Ok(plaintext) => parse_model_secret(&plaintext).ok(),
                Err(error) if error.status == 503 => return Err(error),
                Err(_) => None,
            },
        };
        let mut dto = credential_dto(
            row,
            secret.as_ref(),
            shown_model,
            shown_thinking,
            is_default,
            &state.catalog,
        );
        if runs_main && !is_default {
            // unreachable; kept for shape parity with the TS merge below
        }
        if runs_main
            && let (Some(obj), Some(listed)) = (dto.as_object_mut(), {
                let listed_dto = credential_dto(
                    row,
                    secret.as_ref(),
                    own_model,
                    own_thinking,
                    false,
                    &state.catalog,
                );
                listed_dto.as_object().cloned()
            })
            && let Some(listed_ids) = listed.get("enabledModelIds").and_then(Value::as_array)
        {
            let current: Vec<String> = obj
                .get("enabledModelIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut merged = current;
            for id in listed_ids.iter().filter_map(Value::as_str) {
                if !merged.contains(&id.to_owned()) {
                    merged.push(id.to_owned());
                }
            }
            obj.insert(
                "enabledModelIds".into(),
                Value::Array(merged.into_iter().map(Value::String).collect()),
            );
        }
        if let (Some(obj), Some(preference)) = (dto.as_object_mut(), preference)
            && let Some(rank) = ranks.get(preference.credential_id.as_str())
        {
            obj.insert("preferenceRank".into(), Value::from(*rank));
        }
        out.push(dto);
    }
    Ok(Value::Array(out))
}

fn choose_for_main(
    rows: &[rakazo_db::model_connections::CredentialRow],
    preferences: &[rakazo_db::model_connections::rows::PreferenceRow],
    choice: &RoleChoiceRow,
) -> Option<String> {
    use rakazo_db::model_connections::choose::{
        choose_model_credential, ModelChoice, OrderedPreference,
    };
    // A credits choice runs on no saved connection; a pinned
    // credential resolves by id alone (TS `findConnectedModelCredential`
    // with the choice's credentialId), never by preference.
    if choice.credit_offering_id.is_some() {
        return None;
    }
    if let Some(pinned) = &choice.credential_id {
        let filter = provider_filter_ids(&choice.provider);
        return rows
            .iter()
            .find(|row| &row.id == pinned && filter.contains(&row.provider))
            .map(|row| row.id.clone());
    }
    let ordered: Vec<OrderedPreference<'_, rakazo_db::model_connections::CredentialRow>> =
        preferences
            .iter()
            .filter_map(|pref| {
                rows.iter().find(|row| row.id == pref.credential_id).map(|row| {
                    OrderedPreference {
                        credential: row,
                        model_id: pref.model_id.clone(),
                        updated_ms: pref.updated_at.and_utc().timestamp_millis(),
                    }
                })
            })
            .collect();
    match choose_model_credential(&choice.provider, Some(&choice.model_id), &ordered, rows) {
        Some(ModelChoice::Preference(pref)) => Some(pref.credential.id.clone()),
        Some(ModelChoice::Credential(row)) => Some(row.id.clone()),
        None => None,
    }
}

/// `models.rename` (P3).
pub async fn rename(
    state: &ModelsPgState,
    actor: &ActorIds,
    input: &Value,
) -> Result<Value, RpcError> {
    let parsed: RenameModelConnectionInput = parse(input, "models.rename")?;
    let label = parsed.label.trim();
    if label.is_empty() || label.chars().count() > MAX_MODEL_CONNECTION_LABEL {
        return Err(bad_request(format!(
            "models.rename: label must be 1..={MAX_MODEL_CONNECTION_LABEL} characters"
        )));
    }
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let changed = update_credential_label(&mut tx, parsed.credential_id.as_str(), &actor.user_id, label)
        .await
        .map_err(db_error)?;
    if !changed {
        tx.rollback().await.map_err(db_error)?;
        return Err(not_found("Connection not found"));
    }
    tx.commit().await.map_err(db_error)?;
    publish_preferences(&state.pool, &actor.user_id).await;
    Ok(serde_json::json!({ "ok": true }))
}

/// `models.saveModelSettings` (P4).
pub async fn save_model_settings(
    state: &ModelsPgState,
    actor: &ActorIds,
    input: &Value,
) -> Result<Value, RpcError> {
    let parsed: ModelSettingsSave = parse(input, "models.saveModelSettings")?;
    let model_id = parsed.model_id.trim().to_owned();
    if model_id.is_empty() {
        return Err(bad_request("models.saveModelSettings: choose a model"));
    }
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let row = credential_by_id(&mut tx, parsed.credential_id.as_str(), &actor.user_id)
        .await
        .map_err(db_error)
        .and_then(|row| row.ok_or_else(|| not_found("Connection not found")))?;
    let preference = preference_for(&mut tx, &actor.user_id, &row.id)
        .await
        .map_err(db_error)?;
    let ciphertext = secret_ciphertext(&mut tx, &row.secret_id, &actor.user_id)
        .await
        .map_err(db_error)?
        .ok_or_else(|| not_found("Connection not found"))?;
    let plaintext = open_sealed(&ciphertext, &row.secret_id).await?;
    let secret = parse_model_secret(&plaintext).map_err(|_| RpcError {
        code: "INTERNAL",
        message: "Internal server error".to_owned(),
        status: 500,
    })?;

    let settings_nonempty = parsed.settings.context_window.is_some()
        || parsed.settings.max_tokens.is_some()
        || parsed.settings.images.is_some()
        || parsed.settings.max_images_per_prompt.is_some()
        || parsed.settings.reasoning.is_some()
        || parsed.settings.thinking_level.is_some();
    if settings_nonempty
        && let StoredModelSecret::OpenAiCompatible {
            enabled_model_ids: Some(_),
            ..
        } = &secret
    {
            let enabled = enabled_compatible_ids(
                match &secret {
                    StoredModelSecret::OpenAiCompatible {
                        enabled_model_ids,
                        ..
                    } => enabled_model_ids.as_deref(),
                    _ => None,
                },
                preference.as_ref().and_then(|pref| pref.model_id.as_deref()),
            );
            if !enabled.contains(&model_id) {
                tx.rollback().await.map_err(db_error)?;
                return Err(bad_request("Unknown model for that connection"));
            }
    }

    let entry = state
        .catalog
        .card(&row.provider, &model_id)
        .or_else(|| state.catalog.live_entry(&row.provider, &model_id, &Default::default()).and_then(|entry| {
            // live_entry returns a catalog entry, not a card; defaults
            // below read entry fields directly when present.
            let _ = entry;
            state.catalog.card(&row.provider, &model_id)
        }));
    let (default_context, default_max) = model_settings_defaults(&row.provider, entry);
    if (parsed.settings.max_tokens.is_some() || parsed.settings.context_window.is_some())
        && !rakazo_contracts::models::model_output_leaves_input_room(
            parsed.settings.max_tokens.or(default_max),
            parsed.settings.context_window.or(default_context),
        )
    {
        tx.rollback().await.map_err(db_error)?;
        return Err(bad_request(
            "Maximum output tokens must be below the context limit.",
        ));
    }

    let next = with_model_settings(&secret, &model_id, &parsed.settings);
    let old_count = secret.models().map(|models| models.len()).unwrap_or(0);
    let new_count = next.models().map(|models| models.len()).unwrap_or(0);
    if new_count > MAX_MODEL_SETTINGS_PER_CONNECTION && new_count > old_count {
        tx.rollback().await.map_err(db_error)?;
        return Err(bad_request(
            "Too many models on this connection have their own settings",
        ));
    }
    let serialized = rakazo_contracts::model_secret::serialize_model_secret(&next);
    let sealed = super::seal_for(&row.secret_id, &serialized).await?;
    let saved = update_secret_ciphertext(
        &mut tx,
        &row.secret_id,
        &actor.user_id,
        Some(&ciphertext),
        &sealed,
    )
    .await
    .map_err(db_error)?;
    if !saved {
        tx.rollback().await.map_err(db_error)?;
        return Err(not_found("Connection not found"));
    }
    tx.commit().await.map_err(db_error)?;
    publish_preferences(&state.pool, &actor.user_id).await;
    Ok(serde_json::json!({ "ok": true }))
}


fn model_settings_defaults(
    provider: &str,
    entry: Option<&ModelCard>,
) -> (Option<i64>, Option<i64>) {
    if provider == "openai-compatible" {
        return (
            Some(rakazo_contracts::models::DEFAULT_MODEL_CONTEXT_WINDOW),
            Some(rakazo_contracts::models::DEFAULT_MODEL_MAX_TOKENS),
        );
    }
    match entry {
        Some(card) => (Some(card.context_window), Some(card.max_tokens)),
        None => (None, None),
    }
}

/// The secret with one model's settings merged in, that model last
/// (TS `withModelSettings`).
pub fn with_model_settings(
    secret: &StoredModelSecret,
    model_id: &str,
    settings: &ModelSettings,
) -> StoredModelSecret {
    let mut models: Vec<(String, ModelSettings)> = secret
        .models()
        .map(|models| {
            models
                .iter()
                .filter(|(id, _)| id != model_id)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let previous = secret
        .models()
        .and_then(|models| models.iter().find(|(id, _)| id == model_id))
        .map(|(_, settings)| settings.clone())
        .unwrap_or_default();
    models.push((model_id.to_owned(), merge_settings(&previous, settings)));
    let models = if models.is_empty() { None } else { Some(models) };
    match secret.clone() {
        StoredModelSecret::ApiKey { .. } => {
            let mut next = secret.clone();
            if let StoredModelSecret::ApiKey { models: target, .. } = &mut next {
                *target = models;
            }
            next
        }
        StoredModelSecret::Oauth { .. } => {
            let mut next = secret.clone();
            if let StoredModelSecret::Oauth { models: target, .. } = &mut next {
                *target = models;
            }
            next
        }
        StoredModelSecret::OpenAiCompatible { .. } => {
            let mut next = secret.clone();
            if let StoredModelSecret::OpenAiCompatible { models: target, .. } = &mut next {
                *target = models;
            }
            next
        }
        StoredModelSecret::Cli { .. } => {
            let mut next = secret.clone();
            if let StoredModelSecret::Cli { models: target, .. } = &mut next {
                *target = models;
            }
            next
        }
    }
}

fn merge_settings(base: &ModelSettings, patch: &ModelSettings) -> ModelSettings {
    ModelSettings {
        context_window: patch.context_window.or(base.context_window),
        max_tokens: patch.max_tokens.or(base.max_tokens),
        images: patch.images.or(base.images),
        max_images_per_prompt: patch.max_images_per_prompt.or(base.max_images_per_prompt),
        reasoning: patch.reasoning.or(base.reasoning),
        thinking_level: patch.thinking_level.or(base.thinking_level),
    }
}

#[derive(Deserialize)]
pub struct DisconnectInput {
    pub provider: String,
    #[serde(default, rename = "credentialId")]
    pub credential_id: Option<String>,
}

/// `models.disconnect` (P5): delete the named connection, or every
/// connection of the provider for older apps. Role choices for those
/// connections (and unpinned provider rows on a last-connection
/// disconnect) leave every copy; secret rows go when unreferenced.
pub async fn disconnect(
    state: &ModelsPgState,
    actor: &ActorIds,
    input: &Value,
) -> Result<Value, RpcError> {
    let parsed: DisconnectInput = parse(input, "models.disconnect")?;
    // Pending sign-ins are retired by MOD-7's port; until it lands the
    // hook is a no-op here.
    let filter_ids = provider_filter_ids(&parsed.provider);
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let all = rakazo_db::model_connections::rows::credentials_for_provider(
        &mut tx,
        &actor.user_id,
        &parsed.provider,
    )
    .await
    .map_err(db_error)?;
    let existing: Vec<&rakazo_db::model_connections::CredentialRow> = match &parsed.credential_id {
        Some(id) => all.iter().filter(|row| row.id == *id).collect(),
        None => all.iter().collect(),
    };
    if parsed.credential_id.is_some() && existing.is_empty() {
        tx.rollback().await.map_err(db_error)?;
        publish_preferences(&state.pool, &actor.user_id).await;
        return Ok(serde_json::json!({ "ok": true }));
    }
    let ids: Vec<String> = existing.iter().map(|row| row.id.clone()).collect();
    let last_connection = existing.len() == all.len();
    delete_role_choices_for_credentials(
        &mut tx,
        &actor.user_id,
        &ids,
        &filter_ids,
        last_connection,
    )
    .await
    .map_err(db_error)?;
    if !existing.is_empty() {
        let secrets: Vec<(String, String)> = existing
            .iter()
            .map(|row| (row.id.clone(), row.secret_id.clone()))
            .collect();
        delete_credentials(&mut tx, &actor.user_id, &ids)
            .await
            .map_err(db_error)?;
        for (credential_id, secret_id) in &secrets {
            delete_secret_if_unreferenced(&mut tx, secret_id, Some(credential_id))
                .await
                .map_err(db_error)?;
        }
    }
    tx.commit().await.map_err(db_error)?;
    state
        .provider_catalog
        .invalidate(canonical_pi_provider_id(&parsed.provider));
    publish_preferences(&state.pool, &actor.user_id).await;
    Ok(serde_json::json!({ "ok": true }))
}

fn provider_filter_ids(provider: &str) -> Vec<String> {
    rakazo_db::model_connections::choose::provider_filter_ids(provider)
}
