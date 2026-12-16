//! The voice and memory sources (S9, S10). Split from
//! `ai_recipients` along source responsibilities (ACC-7 ratchet).

use super::*;
use sqlx::FromRow;

// -- The voice source (S9) -------------------------------------------

pub(super) struct VoiceSource;

#[derive(FromRow)]
struct VoiceRow {
    provider: String,
    #[sqlx(rename = "secretId")]
    secret_id: String,
    #[sqlx(rename = "isDefault")]
    is_default: bool,
}

async fn voice_preferences(
    tx: &mut PgConnection,
    ctx: &ListContext,
    scope: SettingsScope,
    default_only: bool,
) -> Result<Vec<VoiceRow>, RpcError> {
    let (table, owner_sql) = match scope {
        SettingsScope::Account => ("user_voice_preferences", r#"p."userId" = $1"#),
        SettingsScope::Space => (
            "space_voice_preferences",
            r#"p."spaceId" = $1 AND p."userId" = $2"#,
        ),
    };
    let sql = format!(
        r#"SELECT c.provider, c."secretId", p."isDefault"
           FROM {table} p JOIN user_voice_credentials c ON c.id = p."credentialId"
           WHERE {owner_sql} {default_clause}
           ORDER BY p."isDefault" DESC, p."updatedAt" DESC, p."credentialId" DESC"#,
        default_clause = if default_only {
            r#"AND p."isDefault""#
        } else {
            ""
        }
    );
    let mut query = sqlx::query_as::<_, VoiceRow>(sqlx::AssertSqlSafe(sql));
    query = match scope {
        SettingsScope::Account => query.bind(&ctx.user_id),
        SettingsScope::Space => query.bind(&ctx.space_id).bind(&ctx.user_id),
    };
    query
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))
}

struct DeploymentVoice {
    provider: String,
    base_url: Option<String>,
    stt_base_url: Option<String>,
}

/// Lenient read of `DEPLOYMENT_VOICE`: TS validates the whole shape
/// at startup and treats a bad value as absent; recipients need
/// only the provider and its two endpoints.
fn deployment_voice() -> Option<DeploymentVoice> {
    let raw = std::env::var("DEPLOYMENT_VOICE").ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let provider = value.get("provider")?.as_str()?.to_owned();
    let connection = value.get("connection")?;
    let text = |key: &str| {
        connection
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|v| !v.is_empty())
    };
    Some(DeploymentVoice {
        provider,
        base_url: text("baseUrl"),
        stt_base_url: text("sttBaseUrl"),
    })
}

async fn voice_recipients(
    tx: &mut PgConnection,
    ctx: &ListContext,
) -> Result<Vec<Found>, RpcError> {
    if !ctx.uses.contains(&AiDataUse::Voice) {
        return Ok(Vec::new());
    }
    let scope = settings_target(
        tx,
        &ctx.space_id,
        &ctx.user_id,
        SpaceSetting::Voice,
        ctx.query.settings_scope,
    )
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let narrowed = ctx.query.uses.is_some() || ctx.query.voice_operation.is_some();
    let mut voices = voice_preferences(tx, ctx, scope, narrowed).await?;
    if narrowed {
        voices.retain(|voice| voice.is_default);
    }
    let transcribe_only = ctx.query.voice_operation == Some(VoiceOperation::Transcribe);
    let synthesize_only = ctx.query.voice_operation == Some(VoiceOperation::Synthesize);
    let mut found = Vec::new();
    // The deployment's voice, when no default connection is chosen
    // and its allowance affords the operations (S9). The allowance
    // plan is billing's; with credits off it is unlimited, and with
    // them on this reads as unlimited until billing lands.
    if !voices.iter().any(|voice| voice.is_default)
        && scope == SettingsScope::Account
        && let Some(deployment) = deployment_voice()
    {
        let transcribe =
            rakazo_adapters::voice_providers::voice_provider_definition(&deployment.provider)
                .is_some_and(|def| def.catalog.transcribe);
        let synthesize_flag = !transcribe_only;
        let transcribe_flag = transcribe && !synthesize_only;
        if synthesize_flag || (transcribe_flag && deployment.stt_base_url.is_none()) {
            found.push(Found {
                provider: deployment.provider.clone(),
                data_use: "voice",
                base_url: deployment.base_url.clone(),
                optional: false,
            });
        }
        if transcribe_flag && deployment.stt_base_url.is_some() {
            found.push(Found {
                provider: deployment.provider.clone(),
                data_use: "voice",
                base_url: deployment.stt_base_url.clone(),
                optional: false,
            });
        }
    }
    for voice in &voices {
        let server = if voice.provider == "openai-compatible" {
            match secret_plaintext(tx, ctx, &voice.secret_id, &ctx.user_id).await {
                Some(plaintext) => serde_json::from_str::<Value>(&plaintext).ok(),
                None => None,
            }
        } else {
            None
        };
        let endpoint = server
            .as_ref()
            .and_then(|s| s.get("endpoint"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let stt_endpoint = server
            .as_ref()
            .and_then(|s| s.get("sttEndpoint"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let base_url = if transcribe_only {
            stt_endpoint.clone().or_else(|| endpoint.clone())
        } else {
            endpoint.clone()
        };
        found.push(Found {
            provider: voice.provider.clone(),
            data_use: "voice",
            base_url,
            optional: false,
        });
        if ctx.query.voice_operation.is_none() && stt_endpoint.is_some() {
            found.push(Found {
                provider: voice.provider.clone(),
                data_use: "voice",
                base_url: stt_endpoint,
                optional: false,
            });
        }
    }
    Ok(found)
}

impl RecipientSource for VoiceSource {
    fn name(&self) -> &'static str {
        "voice"
    }
    fn recipients<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    > {
        Box::pin(voice_recipients(tx, ctx))
    }
}

// -- The memory source (S10) ------------------------------------------

pub(super) struct MemorySource;

async fn memory_recipients(
    tx: &mut PgConnection,
    ctx: &ListContext,
) -> Result<Vec<Found>, RpcError> {
    if !ctx.uses.contains(&AiDataUse::Memory) {
        return Ok(Vec::new());
    }
    let own: Option<(String, Value)> = sqlx::query_as(
        r#"SELECT provider, settings FROM space_memory_configs WHERE "spaceId" = $1"#,
    )
    .bind(&ctx.space_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    if let Some((provider, settings)) = own {
        return Ok(vec![Found {
            provider,
            data_use: "memory",
            base_url: settings
                .get("baseUrl")
                .and_then(Value::as_str)
                .map(str::to_owned),
            optional: false,
        }]);
    }
    // The space owner's account provider, as Settings shows it.
    let owners: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT "userId", role FROM space_members
           WHERE "spaceId" = $1 ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(&ctx.space_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let Some(owner_id) = owners
        .iter()
        .find(|(_, role)| {
            role.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("owner"))
        })
        .map(|(user, _)| user.clone())
    else {
        return Ok(Vec::new());
    };
    let row: Option<(String, String)> = sqlx::query_as(
        r#"SELECT id, ciphertext FROM secrets
           WHERE "userId" = $1 AND "spaceId" IS NULL AND "organizationId" IS NULL
             AND kind = 'memory-provider-account'
           ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(&owner_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let Some((secret_id, ciphertext)) = row else {
        return Ok(Vec::new());
    };
    let Some(plaintext) = open_secret(ctx, &secret_id, &ciphertext).await else {
        return Ok(Vec::new());
    };
    let Ok(value) = serde_json::from_str::<Value>(&plaintext) else {
        return Ok(Vec::new());
    };
    let Some(provider) = value.get("provider").and_then(Value::as_str) else {
        return Ok(Vec::new());
    };
    Ok(vec![Found {
        provider: provider.to_owned(),
        data_use: "memory",
        base_url: value
            .get("settings")
            .and_then(|s| s.get("baseUrl"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        optional: false,
    }])
}

impl RecipientSource for MemorySource {
    fn name(&self) -> &'static str {
        "memory"
    }
    fn recipients<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    > {
        Box::pin(memory_recipients(tx, ctx))
    }
}
