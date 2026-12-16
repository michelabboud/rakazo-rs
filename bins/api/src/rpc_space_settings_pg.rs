//! Space settings overrides and the owner's policy on Postgres
//! (ACC-6): the four procedures in the account area mount.
//! TS sources: apps/api/src/routes/spaces.ts (`spaceSettings.*`,
//! `spacePolicy.*`), apps/api/src/spaces/space-policy.ts (view,
//! own-tools filter, lockable model).

use serde_json::Value;
use sqlx::ConnectOptions;

use rakazo_contracts::spaces::{
    SetSpaceSettingOverrideInput, SpaceChangeKind, SpacePolicy, SpacePolicyModel, SpacePolicyView,
};
use rakazo_db::{
    space_overrides::{self, SpaceOverrideError},
    space_policy::{self, SpacePolicyError},
    system_tx::{Isolation, begin as system_begin},
    tenant::{Tenant, TenantError},
};

use crate::{
    rpc::RpcError,
    rpc_account_pg::{AccountPg, Call, preferences_changed},
};

fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Space settings storage failed".into(),
        status: 500,
    }
}

pub(crate) fn tenant_error(error: &TenantError) -> RpcError {
    match error {
        TenantError::NoMembership => RpcError::unauthorized(),
        TenantError::Paused => RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".into(),
            status: 403,
        },
        TenantError::Deleting => RpcError {
            code: "CONFLICT",
            message: "This space is being deleted".into(),
            status: 409,
        },
        TenantError::Database(_) => storage_error(),
    }
}

fn policy_error(error: &SpacePolicyError) -> RpcError {
    match error {
        SpacePolicyError::NotOwner => RpcError {
            code: "FORBIDDEN",
            message: "Only the space owner can do that".into(),
            status: 403,
        },
        SpacePolicyError::BotCreationLocked => RpcError {
            code: "FORBIDDEN",
            message: "Only this Space's owner can create bots here".into(),
            status: 403,
        },
        SpacePolicyError::ModelLocked => RpcError {
            code: "FORBIDDEN",
            message: "This Space's owner chose the model for every bot".into(),
            status: 403,
        },
        SpacePolicyError::ToolNotAllowed(message) => RpcError {
            code: "FORBIDDEN",
            message: message.clone(),
            status: 403,
        },
        SpacePolicyError::Storage(_) => storage_error(),
    }
}

fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_output<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| storage_error())
}

fn bypass_key(pg: &AccountPg) -> String {
    rakazo_db::rls_bypass_key(Some(pg.pool.connect_options().to_url_lossy().as_str()))
}

/// `spaceSettings/overrides` (O1).
pub(crate) async fn overrides(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let mut conn = pg.pool.acquire().await.map_err(|_| storage_error())?;
    let list = space_overrides::list(
        &mut conn,
        call.context.actor.space_id.as_str(),
        call.context.actor.user_id.as_str(),
    )
    .await
    .map_err(|_| storage_error())?;
    to_output(list)
}

/// `spaceSettings/setOverride` (O2-O6). The preferences signal
/// goes out after the transaction, also when nothing changed.
pub(crate) async fn set_override(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let parsed: SetSpaceSettingOverrideInput = parse(call.input, "spaceSettings.setOverride")?;
    let list = space_overrides::set(
        &pg.pool,
        call.context.actor.space_id.as_str(),
        call.context.actor.user_id.as_str(),
        parsed.setting,
        parsed.enabled,
    )
    .await
    .map_err(|error| match error {
        SpaceOverrideError::NotMember => RpcError::unauthorized(),
        SpaceOverrideError::Tenant(ref tenant) => tenant_error(tenant),
        SpaceOverrideError::Storage(_) => storage_error(),
    })?;
    preferences_changed(pg, call.context.actor.user_id.as_str());
    to_output(list)
}

/// The policy as this member sees it (P2).
async fn policy_view(pg: &AccountPg, call: &Call<'_>) -> Result<SpacePolicyView, RpcError> {
    let space_id = call.context.actor.space_id.as_str();
    let user_id = call.context.actor.user_id.as_str();
    let mut conn = pg.pool.acquire().await.map_err(|_| storage_error())?;
    let policy = space_policy::read(&mut conn, space_id)
        .await
        .map_err(|e| policy_error(&e))?;
    if !space_policy::is_owner(&mut conn, space_id, user_id)
        .await
        .map_err(|e| policy_error(&e))?
    {
        return Ok(SpacePolicyView {
            policy,
            can_edit: false,
            tools: None,
        });
    }
    let sharing_org = space_policy::sharing_organization_id(&mut conn, space_id, user_id)
        .await
        .map_err(|e| policy_error(&e))?;
    let mut tx = system_begin(
        &pg.pool,
        "list the tools in use in a Space for its owner's policy",
        Isolation::ReadCommitted,
    )
    .await
    .map_err(|_| storage_error())?;
    let tools = space_policy::tools_in_space(
        &mut tx,
        space_id,
        sharing_org.as_deref(),
        policy.allowed_tools.as_deref(),
    )
    .await
    .map_err(|e| policy_error(&e))?;
    Ok(SpacePolicyView {
        policy,
        can_edit: true,
        tools: Some(tools),
    })
}

/// `spacePolicy/get` (P2).
pub(crate) async fn policy_get(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    to_output(policy_view(pg, call).await?)
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// P6: models the deployment runs for every member. The env-only
/// version knows the deployment's own default model; the models
/// plan replaces it with the catalog.
pub trait SharedModels {
    fn find(&self, provider: &str, model_id: &str) -> Option<(String, String)>;
}

pub struct DeploymentDefaultSharedModels;

impl SharedModels for DeploymentDefaultSharedModels {
    fn find(&self, provider: &str, model_id: &str) -> Option<(String, String)> {
        let configured_provider = std::env::var("PI_DEFAULT_PROVIDER")
            .map(|v| v.trim().to_owned())
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "openrouter".to_owned());
        let configured_model = std::env::var("PI_DEFAULT_MODEL")
            .map(|v| v.trim().to_owned())
            .ok()
            .filter(|v| !v.is_empty())?;
        if configured_provider == provider && configured_model == model_id {
            Some((configured_provider, configured_model))
        } else {
            None
        }
    }
}

/// P5 validation (the messages the memory twin already sends).
fn validate_policy_input(policy: &SpacePolicy) -> Result<(), RpcError> {
    if let Some(model) = &policy.model {
        let provider = model.provider.trim();
        if provider.is_empty()
            || utf16_len(provider) > 100
            || model.model_id.is_empty()
            || utf16_len(&model.model_id) > 300
        {
            return Err(RpcError::bad_request(
                "spacePolicy.save input is invalid: model",
            ));
        }
    }
    if let Some(keys) = &policy.allowed_tools {
        if keys.len() > space_policy::SPACE_ALLOWED_TOOLS_MAX {
            return Err(RpcError::bad_request(
                "spacePolicy.save input is invalid: allowedTools",
            ));
        }
        for key in keys {
            let valid = utf16_len(key) <= 240
                && key.split_once(':').is_some_and(|(kind, id)| {
                    matches!(kind, "app" | "mcp" | "capability")
                        && !id.is_empty()
                        && !id.chars().any(char::is_whitespace)
                });
            if !valid {
                return Err(RpcError::bad_request(
                    "spacePolicy.save input is invalid: tool key",
                ));
            }
        }
    }
    Ok(())
}

/// P7: drop mcp:/capability: keys that are not in the space (read
/// in the system context, before any lock).
async fn own_tools_filter(
    pg: &AccountPg,
    call: &Call<'_>,
    policy: SpacePolicy,
) -> Result<SpacePolicy, RpcError> {
    let Some(allowed) = &policy.allowed_tools else {
        return Ok(policy);
    };
    let mcp_ids = rakazo_contracts::spaces::allowed_space_tool_ids(
        allowed,
        rakazo_contracts::spaces::SpaceToolKind::Mcp,
    );
    let capability_ids = rakazo_contracts::spaces::allowed_space_tool_ids(
        allowed,
        rakazo_contracts::spaces::SpaceToolKind::Capability,
    );
    if mcp_ids.is_empty() && capability_ids.is_empty() {
        return Ok(policy);
    }
    let space_id = call.context.actor.space_id.as_str();
    let user_id = call.context.actor.user_id.as_str();
    let mut conn = pg.pool.acquire().await.map_err(|_| storage_error())?;
    let sharing_org = space_policy::sharing_organization_id(&mut conn, space_id, user_id)
        .await
        .map_err(|e| policy_error(&e))?;
    drop(conn);
    let mut tx = system_begin(
        &pg.pool,
        "check the tools a Space policy allows",
        Isolation::ReadCommitted,
    )
    .await
    .map_err(|_| storage_error())?;
    let usable = space_policy::in_space_tool_keys(
        &mut tx,
        space_id,
        sharing_org.as_deref(),
        &mcp_ids,
        &capability_ids,
    )
    .await
    .map_err(|e| policy_error(&e))?;
    let kept: Vec<String> = allowed
        .iter()
        .filter(|key| key.starts_with("app:") || usable.contains(*key))
        .cloned()
        .collect();
    Ok(SpacePolicy {
        model: policy.model,
        members_create_bots: policy.members_create_bots,
        allowed_tools: Some(kept),
    })
}

/// P6: a newly locked model must be one everyone can use; the
/// saved model stays without a check.
async fn lockable(
    pg: &AccountPg,
    call: &Call<'_>,
    policy: SpacePolicy,
) -> Result<SpacePolicy, RpcError> {
    let Some(model) = &policy.model else {
        return Ok(policy);
    };
    let space_id = call.context.actor.space_id.as_str();
    let user_id = call.context.actor.user_id.as_str();
    let mut conn = pg.pool.acquire().await.map_err(|_| storage_error())?;
    if !space_policy::is_owner(&mut conn, space_id, user_id)
        .await
        .map_err(|e| policy_error(&e))?
    {
        return Ok(policy);
    }
    let current = space_policy::read(&mut conn, space_id)
        .await
        .map_err(|e| policy_error(&e))?;
    if current.model.as_ref() == Some(model) {
        return Ok(policy);
    }
    let Some((provider, model_id)) =
        DeploymentDefaultSharedModels.find(&model.provider, &model.model_id)
    else {
        return Err(RpcError::bad_request(
            "Choose a model everyone in this Space can use",
        ));
    };
    Ok(SpacePolicy {
        model: Some(SpacePolicyModel { provider, model_id }),
        members_create_bots: policy.members_create_bots,
        allowed_tools: policy.allowed_tools,
    })
}

/// `spacePolicy/save` (P5-P9): validate, filter, model check, then
/// the locked save; the capabilities signal goes out after commit.
pub(crate) async fn policy_save(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let parsed: SpacePolicy = parse(call.input, "spacePolicy.save")?;
    validate_policy_input(&parsed)?;
    let mut policy = parsed;
    if let Some(model) = &mut policy.model {
        model.provider = model.provider.trim().to_owned();
    }
    let policy = own_tools_filter(pg, call, policy).await?;
    let policy = lockable(pg, call, policy).await?;
    let space_id = call.context.actor.space_id.as_str();
    let user_id = call.context.actor.user_id.as_str();
    let tenant = Tenant { space_id, user_id };
    let (mut tx, _membership) = tenant
        .begin(&pg.pool, Isolation::ReadCommitted)
        .await
        .map_err(|e| tenant_error(&e))?;
    space_policy::save(&mut tx, &bypass_key(pg), space_id, user_id, &policy)
        .await
        .map_err(|e| policy_error(&e))?;
    tx.commit().await.map_err(|_| storage_error())?;
    rakazo_db::space_changes::publish(&pg.pool, space_id, SpaceChangeKind::Capabilities).await;
    to_output(policy_view(pg, call).await?)
}
