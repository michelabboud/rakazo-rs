//! The models a Space offers: the bundled catalog narrowed by the
//! member's connections, merged with live lists and saved choices,
//! with the serving connections named where accounts differ
//! (MOD-5 M5-M17).
//!
//! TS sources: `catalogForSpace`, `chatCatalog`,
//! `modelRoleCatalog` and `withServingConnections` in
//! `apps/api/src/routes/context.ts`; `withLiveModelSettings` and
//! `modelCredentialAuthKindsForSpace` in
//! `packages/adapters/src/models/model-selection.ts`. The whole
//! read is one async fn so the handler future stays shallow (the
//! MOD-4 handlers sit one level above their leaf reads). Local CLI
//! entries join at the marked point with MOD-17; credit offerings
//! stay empty until the billing funding port lands.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::catalog::CatalogAuthKind;
use rakazo_adapters::models::codex_catalog::apply_codex_live_catalog;
use rakazo_adapters::models::decision::decision_model_catalog;
use rakazo_adapters::models::live_catalog::apply_provider_live_catalog;
use rakazo_contracts::model_secret::{parse_model_secret, usable_model_id, StoredModelSecret};
use rakazo_contracts::models::{
    canonical_pi_provider_id, ModelCatalogAuth, ModelCatalogEntry, ModelCatalogProtocol,
    ModelDefaultCapabilities, ModelRole, ModelSettings,
};
use rakazo_db::model_connections::choose::{choose_model_credential, ModelChoice, OrderedPreference};
use rakazo_db::model_connections::rows::{credentials_of_user, preferences_for_user, secret_ciphertext};

use super::credential_handlers::ActorIds;
use super::funding::{ApprovedOffering, ModelFunding, NoFunding};
use super::live_lists::{
    codex_live_catalogs_for_space, connection_serves_model, provider_live_catalogs_for_space,
    saved_catalog_selections, LiveDeps, SecretCache,
};
use super::space_auth::{kind_of, SpaceAuth};
use super::{db_error, ModelsPgState};
use crate::rpc::RpcError;

/// One chosen slot before its secret is opened.
struct Selection {
    provider: String,
    model_id: String,
    secret_id: String,
    model_specific: bool,
}

/// The deterministic fixture entry appended only under the scripted
/// runtime (M14).
fn scripted_entry() -> ModelCatalogEntry {
    ModelCatalogEntry {
        protocol: None,
        recommended: None,
        credential_ids: None,
        managed: None,
        credit_offering_id: None,
        offering_label: None,
        provider: "scripted".to_owned(),
        provider_name: Some("Scripted".to_owned()),
        subscription_name: None,
        subscription_name_id: None,
        id: "scripted".to_owned(),
        label: "Scripted runtime (local verification)".to_owned(),
        billing: "No model charges. Deterministic fixture for tests.".to_owned(),
        auth: Some(ModelCatalogAuth::ApiKey),
        oauth_label: None,
        auth_hint: None,
        subscription: Some(false),
        sign_in: None,
        sign_in_setup: None,
        cli_setup: None,
        reasoning: None,
        thinking_levels: None,
        default_capabilities: None,
        images: None,
        context_window: None,
        max_tokens: None,
        placeholder: None,
        catalog_probe: None,
        routing_fields: None,
        data_retention_control: None,
        endpoint_presets: None,
        live: None,
    }
}

/// Whether an entry suits a role (M15, TS `modelSupportsRole`).
pub fn model_supports_role(entry: &ModelCatalogEntry, role: ModelRole) -> bool {
    if role == ModelRole::Approval {
        return true;
    }
    entry.protocol != Some(ModelCatalogProtocol::Decisions)
        && (role != ModelRole::Computer || entry.images != Some(false))
}

/// Listed-only models as the settings saved on the connection that
/// serves each describe them (M8). Bundled and ChatGPT entries keep
/// the catalog's answer.
fn with_live_model_settings(
    model_catalog: &rakazo_adapters::models::catalog::Catalog,
    auth: &SpaceAuth,
    catalog: Vec<ModelCatalogEntry>,
) -> Vec<ModelCatalogEntry> {
    catalog
        .into_iter()
        .map(|entry| {
            if entry.live != Some(true) || entry.provider == "openai-codex" {
                return entry;
            }
            let secret_id = auth
                .secret_id_by_model
                .get(&entry.provider)
                .and_then(|models| models.get(&entry.id))
                .or_else(|| auth.secret_id_by_provider.get(&entry.provider));
            let saved = secret_id.and_then(|secret_id| {
                auth.settings_by_secret
                    .get(secret_id)
                    .and_then(|models| models.get(&entry.id))
            });
            let mut effective = saved.cloned().unwrap_or_default();
            if effective.images.is_none() {
                effective.images = entry.images;
            }
            if effective.reasoning.is_none() {
                effective.reasoning = entry.reasoning;
            }
            let Some(described) = model_catalog.live_entry(&entry.provider, &entry.id, &effective)
            else {
                return entry;
            };
            let default_levels = model_catalog
                .live_entry(
                    &entry.provider,
                    &entry.id,
                    &ModelSettings {
                        reasoning: Some(true),
                        ..ModelSettings::default()
                    },
                )
                .and_then(|described| described.thinking_levels);
            ModelCatalogEntry {
                default_capabilities: Some(ModelDefaultCapabilities {
                    images: entry.images,
                    reasoning: entry.reasoning,
                    thinking_levels: default_levels,
                }),
                reasoning: described.reasoning,
                thinking_levels: described.thinking_levels,
                images: described.images,
                ..entry
            }
        })
        .collect()
}

/// The Space catalog for one role with serving connections named
/// (M1-M17). `filter_by_role` narrows to the entries that suit the
/// role (the `forRole` read); `models.list` passes the main role
/// unfiltered. Local CLI entries join at the marked point with
/// MOD-17.
pub async fn catalog(
    state: ModelsPgState,
    actor: ActorIds,
    role: ModelRole,
    filter_by_role: bool,
) -> Result<Vec<ModelCatalogEntry>, RpcError> {
    let funding = NoFunding;
    let allowlist = ProviderAllowlist::from_raw(
        std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST").ok().as_deref(),
    );
    let funded: HashSet<String> = funding
        .funded_providers(&actor.user_id)
        .into_iter()
        .filter(|provider| allowlist.allowed(provider))
        .collect();
    let approved: Vec<ApprovedOffering> = if funded.is_empty() {
        Vec::new()
    } else {
        funding.approved_offerings(&funded.iter().cloned().collect::<Vec<_>>())
    };

    // Which connection governs each slot, and what its secret says
    // (M1-M4). Refused providers leave before any secret opens; a
    // store that does not answer fails the call with 503.
    let hosted_provider = funding.hosted_provider();
    let managed_providers: Vec<String> = funding
        .funded_providers(&actor.user_id)
        .into_iter()
        .filter(|provider| allowlist.allowed(provider))
        .collect();
    let hosted = hosted_provider
        .as_deref()
        .is_some_and(|hosted| managed_providers.iter().any(|owner| owner == hosted));

    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let account_rows = credentials_of_user(&mut tx, &actor.user_id)
        .await
        .map_err(db_error)?;
    let preference_rows = preferences_for_user(&mut tx, &actor.user_id)
        .await
        .map_err(db_error)?;

    let credentials: Vec<_> = account_rows
        .into_iter()
        .filter(|row| allowlist.allowed(&row.provider))
        .collect();
    let preferences: Vec<OrderedPreference<'_, rakazo_db::model_connections::CredentialRow>> =
        preference_rows
            .iter()
            .filter_map(|pref| {
                credentials
                    .iter()
                    .find(|row| row.id == pref.credential_id)
                    .map(|row| OrderedPreference {
                        credential: row,
                        model_id: pref.model_id.clone(),
                        updated_ms: pref.updated_at.and_utc().timestamp_millis(),
                    })
            })
            .collect();
    let connected_providers: HashSet<String> = credentials
        .iter()
        .map(|row| canonical_pi_provider_id(&row.provider).to_owned())
        .collect();

    let mut slots: Vec<(String, String)> = state
        .catalog
        .entries(&ProviderAllowlist::unrestricted())
        .into_iter()
        .map(|entry| (entry.provider, entry.id))
        .collect();
    for pref in &preferences {
        if let Some(model_id) = pref.model_id.as_deref().and_then(usable_model_id) {
            slots.push((
                canonical_pi_provider_id(&pref.credential.provider).to_owned(),
                model_id,
            ));
        }
    }

    let mut selections: Vec<Selection> = Vec::new();
    for (provider, model_id) in &slots {
        if !connected_providers.contains(provider) {
            continue;
        }
        let Some(choice) =
            choose_model_credential(provider, Some(model_id), &preferences, &credentials)
        else {
            continue;
        };
        let (secret_id, model_specific) = match choice {
            ModelChoice::Preference(pref) => {
                let specific = usable_model_id(model_id).is_some_and(|requested| {
                    pref.model_id.as_deref() == Some(requested.as_str())
                });
                (pref.credential.secret_id.clone(), specific)
            }
            ModelChoice::Credential(row) => (row.secret_id.clone(), false),
        };
        selections.push(Selection {
            provider: provider.clone(),
            model_id: model_id.clone(),
            secret_id,
            model_specific,
        });
    }

    let mut ciphertexts: HashMap<String, String> = HashMap::new();
    let wanted: HashSet<&str> = selections.iter().map(|s| s.secret_id.as_str()).collect();
    for secret_id in wanted {
        if let Some(ciphertext) = secret_ciphertext(&mut tx, secret_id, &actor.user_id)
            .await
            .map_err(db_error)?
        {
            ciphertexts.insert(secret_id.to_owned(), ciphertext);
        }
    }
    tx.rollback().await.map_err(db_error)?;

    let mut auth = SpaceAuth {
        managed_provider: if hosted { hosted_provider.clone() } else { None },
        managed_providers: managed_providers.clone(),
        credits_configured: hosted_provider.is_some(),
        ciphertexts: ciphertexts.clone(),
        ..SpaceAuth::default()
    };
    for provider in &managed_providers {
        auth.by_provider.insert(provider.clone(), CatalogAuthKind::ApiKey);
    }

    let mut opened: HashMap<String, StoredModelSecret> = HashMap::new();
    for selection in &selections {
        if !opened.contains_key(&selection.secret_id)
            && let Some(ciphertext) = ciphertexts.get(&selection.secret_id)
        {
            match super::open_for(&selection.secret_id, ciphertext).await {
                Ok(plaintext) => {
                    if let Ok(secret) = parse_model_secret(&plaintext) {
                        opened.insert(selection.secret_id.clone(), secret);
                    }
                }
                Err(error) if error.status == 503 => return Err(error),
                Err(_) => {}
            }
        }
    }

    for (secret_id, secret) in &opened {
        if let Some(models) = secret.models() {
            auth.settings_by_secret
                .insert(secret_id.clone(), models.iter().cloned().collect());
        }
    }

    for selection in &selections {
        let kind = opened.get(&selection.secret_id).map(kind_of);
        if selection.model_specific {
            auth.by_model
                .entry(selection.provider.clone())
                .or_default()
                .insert(
                    selection.model_id.clone(),
                    kind.unwrap_or(CatalogAuthKind::Disconnected),
                );
            auth.secret_id_by_model
                .entry(selection.provider.clone())
                .or_default()
                .insert(selection.model_id.clone(), selection.secret_id.clone());
            continue;
        }
        if let Some(kind) = kind {
            auth.by_provider.insert(selection.provider.clone(), kind);
        }
        auth.secret_id_by_provider
            .insert(selection.provider.clone(), selection.secret_id.clone());
    }
    if hosted
        && let Some(hosted) = &hosted_provider
        && !auth.by_provider.contains_key(hosted)
    {
        auth.by_provider.insert(hosted.clone(), CatalogAuthKind::ApiKey);
    }
    auth.opened = opened;
    let auth = Arc::new(auth);

    let available = state.catalog.available_for(
        &ProviderAllowlist::unrestricted(),
        &auth.by_provider,
        &auth.by_model,
    );
    let cache = Arc::new(SecretCache::from_auth(&auth));
    let deps = Arc::new(LiveDeps::from_state(&state));
    let (codex_live, provider_live) = tokio::join!(
        codex_live_catalogs_for_space(deps.clone(), actor.user_id.clone(), auth.clone(), cache.clone()),
        provider_live_catalogs_for_space(deps.clone(), auth.clone()),
    );
    let codex_live = codex_live?;
    let catalog_auth = auth.catalog_auth();
    let codex_merged = if codex_live.is_empty() {
        available
    } else {
        apply_codex_live_catalog(&state.catalog, &available, &catalog_auth, &codex_live)
    };

    let mut selected: Option<HashSet<String>> = if provider_live.is_empty() {
        None
    } else {
        Some(
            saved_catalog_selections(
                state.pool.clone(),
                actor.user_id.clone(),
                actor.space_id.clone(),
            )
            .await?,
        )
    };
    let empty_selected: HashSet<String> = HashSet::new();
    let mut merged = with_live_model_settings(
        &state.catalog,
        &auth,
        apply_provider_live_catalog(
            &state.catalog,
            &codex_merged,
            &catalog_auth,
            &provider_live,
            selected.as_ref().unwrap_or(&empty_selected),
        ),
    );
    // Local CLI connection entries arrive with MOD-17 at this point.
    if role == ModelRole::Approval {
        merged.extend(
            decision_model_catalog()
                .into_iter()
                .filter(|entry| allowlist.allowed(&entry.provider)),
        );
    }
    for offering in &approved {
        if !allowlist.allowed(&offering.provider)
            || !funded.contains(&offering.provider)
            || merged
                .iter()
                .any(|entry| entry.provider == offering.provider && entry.id == offering.model_id)
        {
            continue;
        }
        let single = HashMap::from([(offering.provider.clone(), CatalogAuthKind::ApiKey)]);
        if let Some(entry) = state
            .catalog
            .available_for(&ProviderAllowlist::unrestricted(), &single, &HashMap::new())
            .into_iter()
            .find(|entry| entry.provider == offering.provider && entry.id == offering.model_id)
        {
            merged.push(entry);
        }
    }

    let can_run = |entry: &ModelCatalogEntry| -> bool {
        (entry.protocol == Some(ModelCatalogProtocol::Decisions) && !auth.credits_configured)
            || !auth.runs_on_hosted_credits(&entry.provider, &entry.id)
            || state.catalog.credits_can_price(&entry.provider, &entry.id, None)
    };
    if selected.is_none()
        && merged.iter().any(|entry| {
            (auth.by_provider.contains_key(&entry.provider)
                || auth.by_model.contains_key(&entry.provider)
                || auth.managed_provider.as_deref() == Some(entry.provider.as_str())
                || auth
                    .managed_providers
                    .iter()
                    .any(|owner| owner == &entry.provider))
                && (state.catalog.hidden(&entry.provider, &entry.id) || !can_run(entry))
        })
    {
        selected = Some(
            saved_catalog_selections(
                state.pool.clone(),
                actor.user_id.clone(),
                actor.space_id.clone(),
            )
            .await?,
        );
    }
    let selected_ref = selected.as_ref().unwrap_or(&empty_selected);
    let offered = state.catalog.offered(&merged, selected_ref);
    let mut out: Vec<ModelCatalogEntry> = offered
        .into_iter()
        .filter(|entry| {
            let key = format!("{}:{}", entry.provider, entry.id);
            (can_run(entry)
                && (!auth.credits_configured
                    || !auth.runs_on_hosted_credits(&entry.provider, &entry.id)
                    || approved
                        .iter()
                        .any(|o| o.provider == entry.provider && o.model_id == entry.id)))
                || selected_ref.contains(&key)
        })
        .map(|mut entry| {
            if let Some(offering) = approved.iter().find(|offering| {
                offering.provider == entry.provider
                    && offering.model_id == entry.id
                    && funded.contains(&entry.provider)
            }) {
                entry.credit_offering_id = Some(offering.id.clone());
                if let Some(label) = &offering.label {
                    entry.offering_label = Some(label.clone());
                }
            }
            entry
        })
        .map(|mut entry| {
            let managed_now = if auth.credits_configured {
                entry.credit_offering_id.is_some()
            } else {
                auth.managed_provider.as_deref() == Some(entry.provider.as_str())
                    || auth
                        .managed_providers
                        .iter()
                        .any(|owner| owner == &entry.provider)
            };
            if managed_now {
                entry.managed = Some(true);
                if auth.runs_on_hosted_credits(&entry.provider, &entry.id) {
                    entry.billing = "Uses Rakazo credits".to_owned();
                }
            }
            entry
        })
        .collect();

    if std::env::var("AGENT_RUNTIME").ok().as_deref() == Some("scripted") {
        out.push(scripted_entry());
    }
    if filter_by_role {
        out.retain(|entry| model_supports_role(entry, role));
    }

    // Name the serving connections where accounts differ (M16):
    // with two or more connections of a provider (or a credit
    // offering), an entry carries `credentialIds` for those that
    // can run it, unless that is all of them.
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let connections = credentials_of_user(&mut tx, &actor.user_id)
        .await
        .map_err(db_error)?;
    tx.rollback().await.map_err(db_error)?;
    let mut by_provider: HashMap<String, Vec<rakazo_db::model_connections::CredentialRow>> =
        HashMap::new();
    for connection in connections {
        by_provider
            .entry(canonical_pi_provider_id(&connection.provider).to_owned())
            .or_default()
            .push(connection);
    }
    let mut serving_selections: Option<Arc<HashSet<String>>> = None;
    let mut final_entries: Vec<ModelCatalogEntry> = Vec::with_capacity(out.len());
    for entry in out {
        let canonical = canonical_pi_provider_id(&entry.provider).to_owned();
        let owners: Vec<rakazo_db::model_connections::CredentialRow> = by_provider
            .get(&canonical)
            .cloned()
            .unwrap_or_default();
        let skip = (owners.len() < 2 && entry.credit_offering_id.is_none())
            || entry.placeholder == Some(true)
            || entry.protocol == Some(ModelCatalogProtocol::Decisions)
            || (entry.managed == Some(true) && entry.credit_offering_id.is_none());
        if skip {
            final_entries.push(entry);
            continue;
        }
        if serving_selections.is_none() {
            serving_selections = Some(Arc::new(
                saved_catalog_selections(
                    state.pool.clone(),
                    actor.user_id.clone(),
                    actor.space_id.clone(),
                )
                .await?,
            ));
        }
        let mut serving: Vec<String> = Vec::new();
        let mut owner_index = 0;
        while owner_index < owners.len() {
            let owner = owners[owner_index].clone();
            owner_index += 1;
            if connection_serves_model(
                deps.clone(),
                actor.user_id.clone(),
                owner.clone(),
                entry.provider.clone(),
                entry.id.clone(),
                cache.clone(),
                serving_selections.clone(),
            )
            .await?
            {
                serving.push(owner.id.clone());
            }
        }
        if serving.len() == owners.len() {
            final_entries.push(entry);
        } else {
            final_entries.push(ModelCatalogEntry {
                credential_ids: Some(serving),
                ..entry
            });
        }
    }
    Ok(final_entries)
}
