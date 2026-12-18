//! MOD-4 pure-layer acceptance: stored-secret parse and serialize
//! byte cases, the values hidden from logs, the settings kept across
//! a renewal, billing kinds, and the connect validation order.

use std::collections::BTreeMap;

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::model_secret::{
    kept_settings, model_billing, parse_model_secret, serialize_model_secret, usable_model_id,
    validate_connect_input, ConnectValidationInput, OAuthCredential, StoredModelSecret,
};
use rakazo_contracts::models::{ModelContextLimits, ModelSettings, OPENAI_COMPATIBLE_PROVIDER_ID};

fn empty_limits() -> ModelContextLimits {
    ModelContextLimits {
        cache_capabilities: None,
        context_window: None,
    }
}

fn api_key_secret() -> StoredModelSecret {
    StoredModelSecret::ApiKey {
        key: "sk-test-1234".to_owned(),
        zero_data_retention: false,
        max_tokens: Some(4096),
        account_id: Some("acc-1".to_owned()),
        gateway_id: None,
        project_id: None,
        region: None,
        limits: ModelContextLimits {
            cache_capabilities: None,
            context_window: Some(128_000),
        },
        models: Some(vec![(
            "gpt-5.5".to_owned(),
            ModelSettings {
                max_tokens: Some(1024),
                ..ModelSettings::default()
            },
        )]),
    }
}

fn bare_key() -> StoredModelSecret {
    StoredModelSecret::ApiKey {
        key: "sk-plain-123456".to_owned(),
        zero_data_retention: false,
        max_tokens: None,
        account_id: None,
        gateway_id: None,
        project_id: None,
        region: None,
        limits: empty_limits(),
        models: None,
    }
}

#[test]
fn bare_key_parses_and_serializes_verbatim() {
    let parsed = parse_model_secret("sk-plain-123456").expect("bare key parses");
    assert_eq!(parsed, bare_key());
    assert_eq!(serialize_model_secret(&parsed), "sk-plain-123456");
}

#[test]
fn malformed_json_reads_as_bare_key() {
    let parsed = parse_model_secret("{not json").expect("malformed reads bare");
    assert_eq!(parsed.kind(), "api_key");
    assert_eq!(serialize_model_secret(&parsed), "{not json");
}

#[test]
fn api_key_secret_roundtrips_byte_exact() {
    let secret = api_key_secret();
    let text = serialize_model_secret(&secret);
    assert_eq!(
        text,
        "{\"kind\":\"api_key\",\"key\":\"sk-test-1234\",\"maxTokens\":4096,\
         \"accountId\":\"acc-1\",\"contextWindow\":128000,\
         \"models\":{\"gpt-5.5\":{\"maxTokens\":1024}}}"
    );
    assert_eq!(parse_model_secret(&text).expect("roundtrip parses"), secret);
}

#[test]
fn api_key_kind_without_key_is_corrupt() {
    assert!(parse_model_secret("{\"kind\":\"api_key\"}").is_err());
}

#[test]
fn compatible_without_base_url_is_corrupt() {
    assert!(
        parse_model_secret("{\"kind\":\"openai_compatible\",\"apiKey\":\"k12345678\"}").is_err()
    );
}

#[test]
fn compatible_secret_roundtrips() {
    let text = "{\"kind\":\"openai_compatible\",\"baseUrl\":\"https://api.example.test/v1\",\
                \"apiKey\":\"k12345678\",\"enabledModelIds\":[\"m1\",\"m2\"]}";
    let parsed = parse_model_secret(text).expect("compatible parses");
    match &parsed {
        StoredModelSecret::OpenAiCompatible {
            base_url,
            api_key,
            enabled_model_ids,
            ..
        } => {
            assert_eq!(base_url, "https://api.example.test/v1");
            assert_eq!(api_key.as_deref(), Some("k12345678"));
            assert_eq!(
                enabled_model_ids.as_deref(),
                Some(["m1".to_owned(), "m2".to_owned()].as_slice())
            );
        }
        other => panic!("wrong kind {other:?}"),
    }
    assert_eq!(parse_model_secret(&serialize_model_secret(&parsed)).expect("rt"), parsed);
}

#[test]
fn oauth_reconnect_serializes_without_credential() {
    let parsed = parse_model_secret("{\"kind\":\"oauth\",\"reconnectRequired\":true}")
        .expect("reconnect parses");
    assert_eq!(
        parsed,
        StoredModelSecret::Oauth {
            credential: None,
            reconnect_required: true,
            max_tokens: None,
            models: None,
        }
    );
    assert_eq!(
        serialize_model_secret(&parsed),
        "{\"kind\":\"oauth\",\"reconnectRequired\":true}"
    );
}

#[test]
fn oauth_credential_roundtrips_and_hides_tokens() {
    let secret = StoredModelSecret::Oauth {
        credential: Some(OAuthCredential::new(
            "acc-token".to_owned(),
            "ref-token".to_owned(),
            123.0,
            Vec::new(),
        )),
        reconnect_required: false,
        max_tokens: None,
        models: None,
    };
    let text = serialize_model_secret(&secret);
    assert!(text.contains("\"access\":\"acc-token\""));
    assert_eq!(parse_model_secret(&text).expect("oauth rt"), secret);
    assert_eq!(
        rakazo_contracts::model_secret::values_to_hide(&secret),
        vec!["acc-token".to_owned(), "ref-token".to_owned()]
    );
}

#[test]
fn debug_output_never_prints_the_key() {
    let shown = format!("{:?}", api_key_secret());
    assert!(!shown.contains("sk-test-1234"));
    assert!(shown.contains("api_key"));
}

#[test]
fn values_to_hide_covers_key_and_long_headers_only() {
    assert_eq!(
        rakazo_contracts::model_secret::values_to_hide(&api_key_secret()),
        vec!["sk-test-1234".to_owned()]
    );
    let mut headers = BTreeMap::new();
    headers.insert("X-Long".to_owned(), "12345678".to_owned());
    headers.insert("X-Short".to_owned(), "short".to_owned());
    let compatible = StoredModelSecret::OpenAiCompatible {
        base_url: "https://api.example.test/v1".to_owned(),
        api_protocol: None,
        headers: Some(headers),
        api_key: Some("k12345678".to_owned()),
        reasoning: None,
        thinking_level: None,
        max_tokens: None,
        vision_model_ids: None,
        enabled_model_ids: None,
        max_images_per_prompt: None,
        listed_models: None,
        limits: empty_limits(),
        models: None,
    };
    assert_eq!(
        rakazo_contracts::model_secret::values_to_hide(&compatible),
        vec!["k12345678".to_owned(), "12345678".to_owned()]
    );
    let cli = StoredModelSecret::Cli {
        max_tokens: None,
        enabled_model_ids: None,
        limits: empty_limits(),
        models: None,
    };
    assert!(rakazo_contracts::model_secret::values_to_hide(&cli).is_empty());
    let reconnect = StoredModelSecret::Oauth {
        credential: None,
        reconnect_required: true,
        max_tokens: None,
        models: None,
    };
    assert!(rakazo_contracts::model_secret::values_to_hide(&reconnect).is_empty());
}

#[test]
fn kept_settings_drops_invalid_model_settings() {
    assert_eq!(
        kept_settings(None),
        rakazo_contracts::model_secret::KeptModelSettings::default()
    );
    let mut secret = bare_key();
    if let StoredModelSecret::ApiKey {
        max_tokens, models, ..
    } = &mut secret
    {
        *max_tokens = Some(777);
        *models = Some(vec![
            (
                "bad".to_owned(),
                ModelSettings {
                    max_tokens: Some(0),
                    ..ModelSettings::default()
                },
            ),
            (
                "good".to_owned(),
                ModelSettings {
                    max_tokens: Some(5),
                    ..ModelSettings::default()
                },
            ),
        ]);
    }
    let kept = kept_settings(Some(&secret));
    assert_eq!(kept.max_tokens, Some(777));
    let models = kept.models.expect("models kept");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].0, "good");
    assert_eq!(models[0].1.max_tokens, Some(5));
}

#[test]
fn billing_kinds() {
    assert_eq!(model_billing(true, Some("oauth")), "credits");
    assert_eq!(model_billing(false, Some("oauth")), "subscription");
    assert_eq!(model_billing(false, Some("cli")), "subscription");
    assert_eq!(model_billing(false, Some("api_key")), "api_key");
    assert_eq!(model_billing(false, Some("openai_compatible")), "custom_endpoint");
    assert_eq!(model_billing(false, None), "deployment");
    assert_eq!(model_billing(false, Some("bogus")), "deployment");
}

#[test]
fn usable_model_id_rules() {
    assert_eq!(usable_model_id(" gpt-5.5 "), Some("gpt-5.5".to_owned()));
    assert_eq!(usable_model_id(""), None);
    assert_eq!(usable_model_id("   "), None);
    assert_eq!(usable_model_id("null"), None);
    assert_eq!(usable_model_id("undefined"), None);
    assert_eq!(usable_model_id("gpt-5.5"), Some("gpt-5.5".to_owned()));
}

fn validation_base() -> ConnectValidationInput {
    ConnectValidationInput {
        provider: "openai".to_owned(),
        api_key: Some("12345678".to_owned()),
        ..ConnectValidationInput::default()
    }
}

#[test]
fn validation_order_provider_first() {
    let mut input = validation_base();
    input.provider = String::new();
    input.max_tokens = Some(2000);
    input.context_window = Some(1000);
    assert_eq!(validate_connect_input(&input), Err("provider is required".to_owned()));
}

#[test]
fn validation_room_rule() {
    let mut input = validation_base();
    input.max_tokens = Some(2000);
    input.context_window = Some(1000);
    assert_eq!(
        validate_connect_input(&input),
        Err("Maximum output tokens must leave room for input".to_owned())
    );
}

#[test]
fn validation_routing_id_names_the_field() {
    let mut input = validation_base();
    input.account_id = Some("bad id".to_owned());
    let message = validate_connect_input(&input).expect_err("routing id rejected");
    assert!(message.starts_with("accountId: "), "{message}");
}

#[test]
fn validation_enabled_ids() {
    let mut input = validation_base();
    input.enabled_model_ids = Some(vec![String::new()]);
    assert_eq!(
        validate_connect_input(&input),
        Err("enabledModelIds are invalid".to_owned())
    );
}

#[test]
fn validation_compatible_rules_run_before_key_rules() {
    let mut input = validation_base();
    input.provider = OPENAI_COMPATIBLE_PROVIDER_ID.to_owned();
    input.api_key = Some("abc".to_owned());
    assert_eq!(
        validate_connect_input(&input),
        Err("Base URL is required for OpenAI-compatible models".to_owned())
    );
    input.base_url = Some("https://api.example.test/v1".to_owned());
    assert_eq!(
        validate_connect_input(&input),
        Err("Model id is required for OpenAI-compatible models".to_owned())
    );
    input.model_id = Some("m1".to_owned());
    assert_eq!(validate_connect_input(&input), Ok(()));
}

#[test]
fn validation_cli_and_key_rules() {
    let mut input = validation_base();
    input.cli = true;
    assert_eq!(
        validate_connect_input(&input),
        Err("CLI connections use the CLI's own sign-in, not an API key".to_owned())
    );
    let mut input = validation_base();
    input.api_key = Some("abc".to_owned());
    assert_eq!(
        validate_connect_input(&input),
        Err("API key must contain at least 8 characters".to_owned())
    );
    let mut input = validation_base();
    input.api_key = None;
    assert_eq!(
        validate_connect_input(&input),
        Err("API key must contain at least 8 characters".to_owned())
    );
    input.credential_id = Some(Some("cred-1".to_owned()));
    assert_eq!(validate_connect_input(&input), Ok(()));
}

#[test]
fn validation_organization_rules() {
    let mut input = validation_base();
    input.organization = true;
    assert_eq!(validate_connect_input(&input), Err("modelId is required".to_owned()));
    input.model_id = Some("gpt-5.5".to_owned());
    assert_eq!(validate_connect_input(&input), Err("label is required".to_owned()));
    input.label = Some("Team key".to_owned());
    assert_eq!(validate_connect_input(&input), Ok(()));
}

#[test]
fn thinking_level_wire_values_are_snake_case() {
    assert_eq!(
        serde_json::to_value(ThinkingLevel::Medium).expect("level"),
        serde_json::Value::String("medium".to_owned())
    );
    assert_eq!(
        serde_json::from_value::<ThinkingLevel>(serde_json::Value::String(
            "xhigh".to_owned()
        ))
        .expect("level"),
        ThinkingLevel::Xhigh
    );
}
