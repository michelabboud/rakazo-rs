//! Read model limits from the resolved run's saved connection.

use rakazo_adapters::AgentRunModel;
use rakazo_adapters::pi_runtime::OPENAI_COMPATIBLE_PROVIDER_ID;
use rakazo_auth::secret_seal::open_secret;
use rakazo_contracts::models::{MAX_MODEL_CONTEXT_WINDOW, MAX_MODEL_MAX_TOKENS};
use serde_json::Value;
use sqlx::PgConnection;

use super::ContextError;

const ORGANIZATION_PREFIX: &str = "organization:";
const CREDIT_OFFERINGS_ENV: &str = "MODEL_CREDIT_OFFERINGS";

#[derive(Default)]
pub(super) struct Limits {
    context_window: Option<u64>,
    max_tokens: Option<u32>,
    reasoning: Option<bool>,
}

impl Limits {
    pub(super) fn apply(self, model: &mut AgentRunModel) {
        model.context_window = model.context_window.or(self.context_window);
        model.max_tokens = model.max_tokens.or(self.max_tokens);
        model.reasoning = model.reasoning.or(self.reasoning);
    }
}

pub(super) async fn load(
    conn: &mut PgConnection,
    (provider, model_id): (&str, &str),
    user_id: &str,
    space_id: &str,
    preferred: Option<&str>,
    key: Option<&str>,
) -> Result<Limits, ContextError> {
    if matches!(provider, "local" | "scripted") {
        return Ok(Limits::default());
    }
    let organization = preferred.and_then(|id| id.strip_prefix(ORGANIZATION_PREFIX));
    let mut selected: Option<(String, String, Option<String>)> = None;
    if preferred.is_none() || organization.is_some() {
        selected = sqlx::query_as(
            r#"SELECT c.id, c."secretId", c.ciphertext
               FROM space_members sm
               JOIN spaces s ON s.id = sm."spaceId"
               JOIN "member" m ON m."organizationId" = s."organizationId"
                   AND m."userId" = sm."userId" AND m.role <> 'guest'
               JOIN organization_model_connections c ON c.id = sm."organizationModelConnectionId"
                   AND c."organizationId" = s."organizationId"
               WHERE sm."spaceId" = $1 AND sm."userId" = $2 AND c.provider = $3 AND c."modelId" = $4
                 AND ($5::text IS NULL OR c.id = $5)
                 AND EXISTS (SELECT FROM spaces home WHERE home."organizationId" = s."organizationId"
                     AND home."isDefault" AND home."deletingAt" IS NULL)"#,
        )
        .bind(space_id).bind(user_id).bind(provider).bind(model_id).bind(organization)
        .fetch_optional(&mut *conn).await?;
    }
    if selected.is_none() {
        if organization.is_some() {
            return Err(ContextError::ModelSettings);
        }
        selected = sqlx::query_as(
            r#"SELECT c.id, c."secretId", s.ciphertext
               FROM user_model_credentials c
               LEFT JOIN user_model_preferences p ON p."credentialId" = c.id AND p."userId" = c."userId"
               LEFT JOIN secrets s ON s.id = c."secretId" AND s."userId" = c."userId"
                   AND s."spaceId" IS NULL AND s."organizationId" IS NULL
               WHERE c."userId" = $1 AND c.provider = $2
               ORDER BY (c.id = $4) DESC NULLS LAST,
                   (p."modelId" = $3) DESC NULLS LAST, p."updatedAt" DESC NULLS LAST,
                   c."updatedAt" DESC, c."createdAt" DESC, c.id DESC LIMIT 1"#,
        )
        .bind(user_id).bind(provider).bind(model_id).bind(preferred)
        .fetch_optional(&mut *conn).await?;
    }
    let Some((credential_id, id, ciphertext)) = selected else {
        return Ok(Limits::default());
    };
    let Some(ciphertext) = ciphertext else {
        if preferred == Some(credential_id.as_str()) || provider == OPENAI_COMPATIBLE_PROVIDER_ID
            || std::env::var_os(CREDIT_OFFERINGS_ENV).is_some()
            || sqlx::query_scalar::<_, bool>(
                r#"SELECT EXISTS (SELECT FROM deployment_settings WHERE id = 'default' AND "modelCreditsEnabled")"#,
            ).fetch_one(&mut *conn).await?
        {
            return Err(ContextError::ModelSettings);
        }
        // The runtime can use operator auth for a missing unpinned personal secret.
        tracing::debug!(provider, model = model_id, class = "model_secret_missing", "saved model limits unavailable");
        return Ok(Limits::default());
    };
    let key = key.filter(|key| !key.is_empty()).ok_or(ContextError::ModelSettings)?.to_owned();
    let model_id = model_id.to_owned();
    // The credential codec uses scrypt. Keep that work off the async executor.
    tokio::task::spawn_blocking(move || {
        let plaintext = open_secret(&key, &id, &ciphertext).map_err(|_| ContextError::ModelSettings)?;
        Ok(parse_limits(&plaintext, &model_id))
    })
    .await
    .map_err(|_| ContextError::ModelSettings)?
}

fn parse_limits(plaintext: &str, model_id: &str) -> Limits {
    if !plaintext.trim_start().starts_with('{') {
        // Legacy credentials store just the API key.
        return Limits::default();
    }
    let Ok(secret) = serde_json::from_str::<Value>(plaintext.trim()) else {
        // Older credentials can contain a literal key starting with a brace.
        return Limits::default();
    };
    let saved = secret.get("models").and_then(|models| models.get(model_id.trim()))
        .filter(|settings| settings.is_object()).unwrap_or(&secret);
    let mut window = token_limit(saved, "contextWindow", MAX_MODEL_CONTEXT_WINDOW);
    if window.is_none() && secret["kind"] == "openai_compatible"
        && let Some(listed) = secret.get("listedModels").and_then(|models| models.get(model_id.trim()))
    {
        window = token_limit(listed, "contextWindow", MAX_MODEL_CONTEXT_WINDOW);
    }
    Limits {
        context_window: window.map(|window| window as u64),
        max_tokens: token_limit(saved, "maxTokens", MAX_MODEL_MAX_TOKENS).map(|cap| cap as u32),
        reasoning: saved.get("reasoning").and_then(Value::as_bool),
    }
}

fn token_limit(settings: &Value, field: &str, max: i64) -> Option<i64> {
    let value = settings.get(field)?;
    let class = match value.as_f64() {
        Some(tokens) if !(1.0..=max as f64).contains(&tokens) => "out_of_range",
        Some(tokens) if tokens.fract() != 0.0 => "not_integer",
        Some(tokens) => return Some(tokens as i64),
        None if value.is_null() => "null",
        None => "wrong_type",
    };
    tracing::warn!(setting = field, class, "ignoring invalid saved model limit");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_model_settings_replace_connection_defaults_and_can_use_a_listed_window() {
        let mut model = AgentRunModel::default();
        parse_limits(
            r#"{"kind":"openai_compatible","contextWindow":8000,"maxTokens":400,
                 "models":{"specific":{"maxTokens":700},"card":{}},
                 "listedModels":{"specific":{"contextWindow":64000},"card":{"contextWindow":32000,"maxTokens":1000}}}"#,
            "specific",
        ).apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (Some(64_000), Some(700)));
        let mut model = AgentRunModel::default();
        parse_limits(
            r#"{"kind":"openai_compatible","contextWindow":8000,"maxTokens":400,
                 "models":{"card":{}},"listedModels":{"card":{"contextWindow":32000,"maxTokens":1000}}}"#,
            "card",
        ).apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (Some(32_000), None));
    }

    #[test]
    fn literal_keys_and_invalid_saved_limits_leave_other_settings_usable() {
        for key in ["fixture-key", "  {legacy-key"] {
            let mut model = AgentRunModel::default();
            parse_limits(key, "test").apply(&mut model);
            assert_eq!((model.context_window, model.max_tokens, model.reasoning), (None, None, None));
        }
        for invalid in [Value::Null, Value::Bool(true), Value::String("32".into()),
            0.into(), (-1).into(), (MAX_MODEL_MAX_TOKENS + 1).into(), 3.5.into(),
        ] {
            let mut model = AgentRunModel::default();
            parse_limits(&serde_json::json!({
                "kind": "openai_compatible",
                "contextWindow": invalid, "maxTokens": invalid, "reasoning": true,
                "listedModels": {"test": {"contextWindow": 8192}},
            }).to_string(), "test").apply(&mut model);
            assert_eq!((model.context_window, model.max_tokens, model.reasoning), (Some(8192), None, Some(true)));
        }
        let mut model = AgentRunModel::default();
        parse_limits(r#"{"contextWindow":4096.0,"maxTokens":128e0}"#, "test").apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (Some(4096), Some(128)));
    }
}
