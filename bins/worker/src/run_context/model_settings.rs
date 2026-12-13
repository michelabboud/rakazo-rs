//! Read model limits from the resolved run's saved connection.

use rakazo_adapters::AgentRunModel;
use rakazo_auth::secret_seal::open_secret;
use rakazo_contracts::models::{MAX_MODEL_CONTEXT_WINDOW, MAX_MODEL_MAX_TOKENS};
use serde_json::Value;
use sqlx::PgConnection;

use super::ContextError;

const ORGANIZATION_PREFIX: &str = "organization:";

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
    let mut selected: Option<(String, Option<String>)> = None;
    if preferred.is_none() || organization.is_some() {
        selected = sqlx::query_as(
            r#"SELECT c."secretId", c.ciphertext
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
        selected = sqlx::query_as(
            r#"SELECT c."secretId", s.ciphertext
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
    let Some((id, ciphertext)) = selected else {
        return Ok(Limits::default());
    };
    let ciphertext = ciphertext.ok_or(ContextError::ModelSettings)?;
    let key = key.filter(|key| !key.is_empty()).ok_or(ContextError::ModelSettings)?.to_owned();
    let model_id = model_id.to_owned();
    // The credential codec uses scrypt. Keep that work off the async executor.
    tokio::task::spawn_blocking(move || {
        let plaintext = open_secret(&key, &id, &ciphertext).map_err(|_| ContextError::ModelSettings)?;
        parse_limits(&plaintext, &model_id)
    })
    .await
    .map_err(|_| ContextError::ModelSettings)?
}

fn parse_limits(plaintext: &str, model_id: &str) -> Result<Limits, ContextError> {
    if !plaintext.trim_start().starts_with('{') {
        // Legacy credentials store just the API key.
        return Ok(Limits::default());
    }
    let secret: Value = serde_json::from_str(plaintext).map_err(|_| ContextError::ModelSettings)?;
    let saved = secret.get("models").and_then(|models| models.get(model_id.trim())).unwrap_or(&secret);
    if !saved.is_object() {
        return Err(ContextError::ModelSettings);
    }
    let mut window = token_limit(saved, "contextWindow", MAX_MODEL_CONTEXT_WINDOW)?;
    if window.is_none() && secret["kind"] == "openai_compatible"
        && let Some(listed) = secret.get("listedModels").and_then(|models| models.get(model_id.trim()))
    {
        window = token_limit(listed, "contextWindow", MAX_MODEL_CONTEXT_WINDOW)?;
    }
    Ok(Limits {
        context_window: window.map(|window| window as u64),
        max_tokens: token_limit(saved, "maxTokens", MAX_MODEL_MAX_TOKENS)?.map(|cap| cap as u32),
        reasoning: saved.get("reasoning").and_then(Value::as_bool),
    })
}

fn token_limit(settings: &Value, field: &str, max: i64) -> Result<Option<i64>, ContextError> {
    settings.get(field).map(|value| {
        value.as_i64().filter(|tokens| (1..=max).contains(tokens)).ok_or(ContextError::ModelSettings)
    }).transpose()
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
        ).unwrap().apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (Some(64_000), Some(700)));
        let mut model = AgentRunModel::default();
        parse_limits(
            r#"{"kind":"openai_compatible","contextWindow":8000,"maxTokens":400,
                 "models":{"card":{}},"listedModels":{"card":{"contextWindow":32000,"maxTokens":1000}}}"#,
            "card",
        ).unwrap().apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (Some(32_000), None));
    }

    #[test]
    fn legacy_keys_have_no_limits_and_bad_limits_fail() {
        let mut model = AgentRunModel::default();
        parse_limits("fixture-key", "test").unwrap().apply(&mut model);
        assert_eq!((model.context_window, model.max_tokens), (None, None));
        assert!(matches!(parse_limits(r#"{"contextWindow":0}"#, "test"), Err(ContextError::ModelSettings)));
    }
}
