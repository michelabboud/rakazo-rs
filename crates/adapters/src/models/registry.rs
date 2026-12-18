//! Rakazo's own table of provider facts, beyond what the package says.
//!
//! TS source: `models/model-provider-registry.ts` (`modelProviders`).
//! Functions the TS rows carry (key checks, media creation) are small
//! enums here; their work lands with MOD-2 and the media area.

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::{ModelOAuthSignInMode, ModelRoutingField, ModelSignInSetup};

/// Which provider key check a provider supports (MOD-2 executes it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCheck {
    OpenRouter,
    Google,
    DeepSeek,
}

impl KeyCheck {
    /// The read-only endpoint that tells a rejected key from a valid one.
    pub fn url(&self) -> &'static str {
        match self {
            KeyCheck::OpenRouter => "https://openrouter.ai/api/v1/key",
            KeyCheck::Google => "https://generativelanguage.googleapis.com/v1beta/models",
            KeyCheck::DeepSeek => "https://api.deepseek.com/models",
        }
    }
}

/// Whether a key connection can also generate media of each kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaKinds {
    pub images: bool,
    pub video: bool,
}

/// Subscription sign-in a provider offers in the UI.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderSignIn {
    pub mode: ModelOAuthSignInMode,
    pub login_label: String,
    pub hint: String,
    pub billing: String,
    pub setup: Option<ModelSignInSetup>,
}

/// Host-local personal CLI connection offered in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliConnection {
    pub display_name: String,
    pub hint: String,
    pub billing: String,
    pub sign_in_command: String,
}

/// Credentials that live on the host rather than in a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCredentials {
    pub source: String,
    pub resolved_at_request: bool,
}

/// A deployment-wide key from the environment, and the model it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeploymentKey {
    pub key_env: &'static str,
    pub default_model: &'static str,
}

/// The model a subscription sign-in runs, with its thinking level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionModel {
    pub id: &'static str,
    pub thinking_level: ThinkingLevel,
}

/// One row of the provider table; absent fields mean "as the package says".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderFacts {
    pub preserve_model_order: bool,
    pub display_name: Option<&'static str>,
    pub subscription_name: Option<&'static str>,
    pub subscription_name_id: Option<&'static str>,
    pub recommended_model: Option<&'static str>,
    pub review_model: Option<&'static str>,
    pub subscription_model: Option<SubscriptionModel>,
    pub unserved_models: &'static [&'static str],
    pub key_check: Option<KeyCheck>,
    pub requires_host_configuration: bool,
    pub deployment: Option<DeploymentKey>,
    pub host_credentials: Option<HostCredentials>,
    pub cli_connection: Option<CliConnection>,
    pub sign_in: Option<ProviderSignIn>,
    pub routing_fields: Option<&'static [ModelRoutingField]>,
    pub data_retention_control: bool,
    pub media: MediaKinds,
}

fn sign_in(
    mode: ModelOAuthSignInMode,
    login_label: &str,
    hint: &str,
    billing: &str,
    setup: Option<ModelSignInSetup>,
) -> Option<ProviderSignIn> {
    Some(ProviderSignIn {
        mode,
        login_label: login_label.to_owned(),
        hint: hint.to_owned(),
        billing: billing.to_owned(),
        setup,
    })
}

fn subscription_model(id: &'static str, thinking_level: ThinkingLevel) -> Option<SubscriptionModel> {
    Some(SubscriptionModel {
        id,
        thinking_level,
    })
}

fn host(source: &str, resolved_at_request: bool) -> Option<HostCredentials> {
    Some(HostCredentials {
        source: source.to_owned(),
        resolved_at_request,
    })
}

/// Facts of one provider id, canonicalized first. `None` when the table
/// has no row: the provider is then used exactly as the package says.
pub fn provider_facts(id: &str) -> Option<&'static ProviderFacts> {
    let id = rakazo_contracts::models::canonical_pi_provider_id(id);
    provider_table().iter().find(|(provider_id, _)| *provider_id == id).map(|(_, facts)| facts)
}

/// The whole table, in TS row order.
pub fn provider_table() -> &'static [(&'static str, ProviderFacts)] {
    providers()
}

fn providers() -> &'static [(&'static str, ProviderFacts)] {
    static TABLE: std::sync::OnceLock<Vec<(&'static str, ProviderFacts)>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        vec![
    (
        "local",
        ProviderFacts {
            requires_host_configuration: true,
            ..ProviderFacts::default()
        },
    ),
    (
        "openai-compatible",
        ProviderFacts {
            preserve_model_order: true,
            ..ProviderFacts::default()
        },
    ),
    (
        "openai-codex",
        ProviderFacts {
            display_name: Some("OpenAI Codex"),
            subscription_name: Some("ChatGPT subscription"),
            subscription_name_id: Some("XrwIDk"),
            recommended_model: Some("gpt-6.2-sol"),
            review_model: Some("gpt-6-luna"),
            subscription_model: subscription_model("gpt-6.2-sol", ThinkingLevel::Low),
            sign_in: sign_in(
                ModelOAuthSignInMode::DeviceCode,
                "Sign in with ChatGPT",
                "ChatGPT Plus/Pro",
                "Sign in with ChatGPT Plus or Pro. Uses your OpenAI subscription. Rakazo does not pay.",
                Some(ModelSignInSetup {
                    label: "Turn on device code sign-in in ChatGPT security settings".to_owned(),
                    url: "https://chatgpt.com/#settings/Security".to_owned(),
                    note: Some("Workspace accounts need an admin to turn this on.".to_owned()),
                }),
            ),
            ..ProviderFacts::default()
        },
    ),
    (
        "openai",
        ProviderFacts {
            recommended_model: Some("gpt-6-luna"),
            review_model: Some("gpt-6-luna"),
            media: MediaKinds {
                images: true,
                video: false,
            },
            ..ProviderFacts::default()
        },
    ),
    (
        "openrouter",
        ProviderFacts {
            recommended_model: Some("anthropic/claude-haiku-5.5"),
            review_model: Some("anthropic/claude-haiku-5.5"),
            key_check: Some(KeyCheck::OpenRouter),
            deployment: Some(DeploymentKey {
                key_env: "OPENROUTER_API_KEY",
                default_model: "anthropic/claude-haiku-5.5",
            }),
            data_retention_control: true,
            media: MediaKinds {
                images: true,
                video: true,
            },
            ..ProviderFacts::default()
        },
    ),
    (
        "anthropic",
        ProviderFacts {
            recommended_model: Some("claude-haiku-5-5"),
            review_model: Some("claude-haiku-5-5"),
            subscription_model: subscription_model("claude-opus-5-5", ThinkingLevel::Low),
            subscription_name: Some("Claude subscription"),
            subscription_name_id: Some("oCbawp"),
            deployment: Some(DeploymentKey {
                key_env: "ANTHROPIC_API_KEY",
                default_model: "claude-sonnet-5-5",
            }),
            sign_in: sign_in(
                ModelOAuthSignInMode::AuthUrl,
                "Sign in with Claude",
                "Claude Pro/Max / key",
                "",
                None,
            ),
            ..ProviderFacts::default()
        },
    ),
    (
        "google",
        ProviderFacts {
            recommended_model: Some("gemini-4-hydrogen"),
            unserved_models: &["gemini-2.5-flash", "gemini-2.5-flash-lite", "gemini-2.5-pro"],
            key_check: Some(KeyCheck::Google),
            ..ProviderFacts::default()
        },
    ),
    (
        "google-vertex",
        ProviderFacts {
            recommended_model: Some("gemini-4-hydrogen"),
            host_credentials: host("Google Cloud", false),
            routing_fields: Some(&[ModelRoutingField::ProjectId, ModelRoutingField::Region]),
            ..ProviderFacts::default()
        },
    ),
    (
        "groq",
        ProviderFacts {
            recommended_model: Some("openai/gpt-oss-120b"),
            unserved_models: &["llama-3.1-8b-instant", "llama-3.3-70b-versatile"],
            ..ProviderFacts::default()
        },
    ),
    (
        "minimax",
        ProviderFacts {
            recommended_model: Some("MiniMax-M3"),
            unserved_models: &["MiniMax-M2.7"],
            ..ProviderFacts::default()
        },
    ),
    (
        "minimax-cn",
        ProviderFacts {
            recommended_model: Some("MiniMax-M3"),
            ..ProviderFacts::default()
        },
    ),
    (
        "mistral",
        ProviderFacts {
            recommended_model: Some("mistral-large-latest"),
            ..ProviderFacts::default()
        },
    ),
    (
        "moonshotai",
        ProviderFacts {
            recommended_model: Some("kimi-k3.1-pro"),
            ..ProviderFacts::default()
        },
    ),
    (
        "moonshotai-cn",
        ProviderFacts {
            recommended_model: Some("kimi-k3.1-pro"),
            ..ProviderFacts::default()
        },
    ),
    (
        "kimi-coding",
        ProviderFacts {
            recommended_model: Some("k3.1-pro"),
            ..ProviderFacts::default()
        },
    ),
    (
        "zai",
        ProviderFacts {
            recommended_model: Some("glm-5.4"),
            ..ProviderFacts::default()
        },
    ),
    (
        "zai-coding-cn",
        ProviderFacts {
            recommended_model: Some("glm-5.4"),
            ..ProviderFacts::default()
        },
    ),
    (
        "vercel-ai-gateway",
        ProviderFacts {
            recommended_model: Some("anthropic/claude-haiku-5.5"),
            ..ProviderFacts::default()
        },
    ),
    (
        "cloudflare-ai-gateway",
        ProviderFacts {
            recommended_model: Some("claude-haiku-5-5"),
            ..ProviderFacts::default()
        },
    ),
    (
        "opencode",
        ProviderFacts {
            recommended_model: Some("claude-haiku-5-5"),
            ..ProviderFacts::default()
        },
    ),
    (
        "opencode-go",
        ProviderFacts {
            recommended_model: Some("claude-haiku-5-5"),
            ..ProviderFacts::default()
        },
    ),
    (
        "huggingface",
        ProviderFacts {
            recommended_model: Some("deepseek-ai/DeepSeek-V4.1-Flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "baseten",
        ProviderFacts {
            recommended_model: Some("deepseek-ai/DeepSeek-V4.1-Flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "nvidia",
        ProviderFacts {
            recommended_model: Some("minimaxai/minimax-m3.1-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "qwen-token-plan",
        ProviderFacts {
            recommended_model: Some("deepseek-v4.1-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "qwen-token-plan-cn",
        ProviderFacts {
            recommended_model: Some("deepseek-v4.1-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "qwen-token-plan-individual",
        ProviderFacts {
            recommended_model: Some("deepseek-v4.1-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "qwen-token-plan-individual-cn",
        ProviderFacts {
            recommended_model: Some("deepseek-v4.1-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "github-copilot",
        ProviderFacts {
            recommended_model: Some("claude-sonnet-5.5"),
            unserved_models: &["gemini-3.7-flash", "grok-4.5", "mai-code-1-flash-picker"],
            sign_in: sign_in(
                ModelOAuthSignInMode::DeviceCode,
                "Sign in with GitHub Copilot",
                "Copilot",
                "Sign in with GitHub Copilot. Uses your Copilot subscription. Rakazo does not pay.",
                None,
            ),
            ..ProviderFacts::default()
        },
    ),
    (
        "xai",
        ProviderFacts {
            recommended_model: Some("grok-4.7"),
            sign_in: sign_in(
                ModelOAuthSignInMode::DeviceCode,
                "Sign in with SuperGrok or X Premium",
                "SuperGrok / key",
                "Sign in with SuperGrok or X Premium, or paste an xAI API key. Rakazo does not pay.",
                None,
            ),
            ..ProviderFacts::default()
        },
    ),
    (
        "deepseek",
        ProviderFacts {
            key_check: Some(KeyCheck::DeepSeek),
            deployment: Some(DeploymentKey {
                key_env: "DEEPSEEK_API_KEY",
                default_model: "deepseek-flash",
            }),
            review_model: Some("deepseek-flash"),
            ..ProviderFacts::default()
        },
    ),
    (
        "cloudflare-workers-ai",
        ProviderFacts {
            recommended_model: Some("@cf/openai/gpt-oss-20b"),
            ..ProviderFacts::default()
        },
    ),
    (
        "azure",
        ProviderFacts {
            display_name: Some("Azure OpenAI"),
            recommended_model: Some("gpt-6-luna"),
            ..ProviderFacts::default()
        },
    ),
    (
        "amazon-bedrock",
        ProviderFacts {
            recommended_model: Some("global.anthropic.claude-haiku-5-5"),
            host_credentials: host("AWS IAM", true),
            ..ProviderFacts::default()
        },
    ),
    (
        "claude-code",
        ProviderFacts {
            host_credentials: host("CLI", true),
            ..ProviderFacts::default()
        },
    ),
    (
        "opencode-cli",
        ProviderFacts {
            host_credentials: host("CLI", true),
            ..ProviderFacts::default()
        },
    ),
    (
        "antigravity-cli",
        ProviderFacts {
            host_credentials: host("CLI", true),
            cli_connection: Some(CliConnection {
                display_name: "Gemini (Antigravity CLI)".to_owned(),
                hint: "Gemini plan (local CLI)".to_owned(),
                billing: "Uses your local Antigravity CLI sign-in and Google plan. Rakazo does not pay."
                    .to_owned(),
                sign_in_command:
                    "agy acp --gemini-dir \"$HOME/.rakazo-antigravity\" --login".to_owned(),
            }),
            ..ProviderFacts::default()
        },
    ),
    (
        "kimi-code-cli",
        ProviderFacts {
            host_credentials: host("CLI", true),
            ..ProviderFacts::default()
        },
    ),
    ]
    })
}
