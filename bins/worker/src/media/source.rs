//! Where a run's media comes from (PAG-16 O2/O3, PAG-17 Q3): the
//! member's chosen model for the role while its connection remains
//! and makes that media, else their newest connection that does
//! with its default model, else the deployment's provider. The key
//! is read only at first use; a failed read is not remembered, so a
//! later call in the same turn tries again (TS `media-sources.ts`).
//!
//! The provider media definitions here are the slice of TS
//! `model-provider-registry.ts` media makes/lists (MOD-19 owns the
//! full registry): `openai` images and `openrouter` images+video,
//! each with the registry's default model.

use std::fmt;
use std::sync::{Arc, Mutex};

use rakazo_adapters::media::openai::{OPENAI_IMAGE_MODELS, OpenAiMediaProvider};
use rakazo_adapters::media::openrouter::OpenRouterMediaProvider;
use rakazo_adapters::media::{MediaProvider, MediaTransport};
use rakazo_auth::secret_seal::{SecretSealError, open_secret};
use rakazo_contracts::models::canonical_pi_provider_id;
use rakazo_contracts::spaces::SpaceSetting;
use rakazo_db::media_jobs::MediaJobSource;
use rakazo_db::settings_scope::{SettingsScope, settings_target};
use sqlx::{PgPool, Row};

#[derive(Clone)]
pub struct MediaSourceDeps {
    pub pool: PgPool,
    pub secret_key: Option<String>,
    pub transport: Arc<dyn MediaTransport>,
    pub hosted: Option<Arc<dyn MediaProvider>>,
}

/// Why a source could not be settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// The secret store cannot be reached (TS
    /// `SecretStoreUnavailableError`): the tool answers
    /// "Media generation is unavailable." (PAG-16 O5).
    Unavailable,
    Other(String),
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceError::Unavailable => write!(f, "secret store unavailable"),
            SourceError::Other(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for SourceError {}

type SourceResult<T> = Result<T, SourceError>;

fn other(message: impl std::fmt::Display) -> SourceError {
    SourceError::Other(message.to_string())
}

/// A connection provider's media kinds and default models (TS
/// registry `media`): a missing kind means it makes none of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionMedia {
    pub images_default: Option<String>,
    pub video_default: Option<String>,
}

/// The deployment allowlist (TS `modelProviderAllowlist`, read from
/// the environment the API and worker share on every call): unset
/// or blank admits every provider.
fn model_provider_allowed(provider: &str) -> bool {
    let raw = std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST").unwrap_or_default();
    let raw = raw.trim();
    if raw.is_empty() {
        return true;
    }
    let allowed: Vec<String> = raw
        .split(',')
        .map(|id| canonical_pi_provider_id(id.trim().to_ascii_lowercase().as_str()).to_owned())
        .filter(|id| !id.is_empty())
        .collect();
    allowed.is_empty() || allowed.iter().any(|id| id == canonical_pi_provider_id(provider))
}

/// What a provider's connections can make (TS `connectionMedia`):
/// undefined for providers the deployment forbids or that make no
/// media.
pub fn connection_media(provider: &str) -> Option<ConnectionMedia> {
    if !model_provider_allowed(provider) {
        return None;
    }
    match canonical_pi_provider_id(provider) {
        "openai" => Some(ConnectionMedia {
            images_default: Some(OPENAI_IMAGE_MODELS[0].0.to_owned()),
            video_default: None,
        }),
        "openrouter" => Some(ConnectionMedia {
            images_default: Some("openai/gpt-image-2".to_owned()),
            video_default: Some("google/veo-3.1-lite".to_owned()),
        }),
        _ => None,
    }
}

/// One of the owner's connections whose provider makes some media.
#[derive(Clone, Debug)]
pub struct MediaConnection {
    pub id: String,
    pub provider: String,
    #[allow(dead_code)]
    pub label: String,
    pub media: ConnectionMedia,
}

/// The owner's media-making connections, newest first (updated,
/// then created, then id — TS `newestModelCredentialOrder`).
pub async fn media_connections(
    pool: &PgPool,
    user_id: &str,
) -> SourceResult<Vec<MediaConnection>> {
    let mut conn = pool.acquire().await.map_err(other)?;
    media_connections_on(&mut conn, user_id).await
}

pub async fn media_connections_on(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
) -> SourceResult<Vec<MediaConnection>> {
    let providers: Vec<&str> = ["openai", "openrouter"]
        .into_iter()
        .filter(|provider| connection_media(provider).is_some())
        .collect();
    if providers.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, provider, label FROM user_model_credentials
           WHERE "userId" = $1 AND provider = ANY($2)
           ORDER BY "updatedAt" DESC, "createdAt" DESC, id DESC"#,
    )
    .bind(user_id)
    .bind(&providers)
    .fetch_all(&mut *conn)
    .await
    .map_err(other)?;
    let mut connections = Vec::new();
    for row in rows {
        let provider: String = row.try_get("provider").map_err(other)?;
        if let Some(media) = connection_media(&provider) {
            connections.push(MediaConnection {
                id: row.try_get("id").map_err(other)?,
                provider,
                label: row.try_get("label").unwrap_or_default(),
                media,
            });
        }
    }
    Ok(connections)
}

/// A media role (TS `MediaModelRole`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaRole {
    Image,
    Video,
}

impl MediaRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaRole::Image => "image",
            MediaRole::Video => "video",
        }
    }

    fn capability(&self, capabilities: &rakazo_adapters::media::Capabilities) -> bool {
        match self {
            MediaRole::Image => capabilities.images,
            MediaRole::Video => capabilities.video,
        }
    }

    /// The default model making this role, when the connection
    /// makes it at all.
    fn default_model<'a>(&self, media: &'a ConnectionMedia) -> Option<&'a str> {
        match self {
            MediaRole::Image => media.images_default.as_deref(),
            MediaRole::Video => media.video_default.as_deref(),
        }
    }
}

/// The stored primary choice for a role (TS `ModelRoleChoice` read
/// down to what media resolution uses).
#[derive(Clone, Debug)]
pub struct RoleChoice {
    pub credential_id: Option<String>,
    pub model_id: String,
}

/// The member's applied primary for a media role (TS
/// `appliedModelRole`): the Space's copy when it overrides models,
/// else the account's; only the primary counts for media.
pub async fn applied_model_role(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    role: MediaRole,
) -> SourceResult<Option<RoleChoice>> {
    let mut tx = rakazo_db::system_tx::begin(
        pool,
        "read the applied media model role",
        rakazo_db::system_tx::Isolation::ReadCommitted,
    )
    .await
    .map_err(other)?;
    let choice = applied_model_role_on(&mut tx, space_id, user_id, role).await;
    tx.rollback().await.map_err(other)?;
    choice
}

pub async fn applied_model_role_on(
    conn: &mut sqlx::PgConnection,
    space_id: &str,
    user_id: &str,
    role: MediaRole,
) -> SourceResult<Option<RoleChoice>> {
    let target = settings_target(conn, space_id, user_id, SpaceSetting::Models, None)
        .await
        .map_err(other)?;
    let row = match target {
        SettingsScope::Space => sqlx::query(
            r#"SELECT "modelId" AS model_id, "credentialId" AS credential_id
               FROM space_model_role_choices
               WHERE "spaceId" = $1 AND "userId" = $2 AND role = $3 AND position = 0"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(role.as_str())
        .fetch_optional(&mut *conn)
        .await,
        SettingsScope::Account => sqlx::query(
            r#"SELECT "modelId" AS model_id, "credentialId" AS credential_id
               FROM user_model_role_choices
               WHERE "userId" = $1 AND role = $2 AND position = 0"#,
        )
        .bind(user_id)
        .bind(role.as_str())
        .fetch_optional(&mut *conn)
        .await,
    }
    .map_err(other)?;
    row.map(|row| {
        Ok(RoleChoice {
            credential_id: row.try_get("credential_id").map_err(other)?,
            model_id: row.try_get("model_id").map_err(other)?,
        })
    })
    .transpose()
}

/// The connection and model a kind of media runs on (TS
/// `mediaChoice`): the chosen connection while it remains and
/// makes the media, else the newest connection that does with its
/// default model.
pub fn media_choice(
    role: MediaRole,
    connections: &[MediaConnection],
    chosen: Option<&RoleChoice>,
) -> Option<(MediaConnection, String)> {
    if let Some(chosen) = chosen
        && let Some(pinned) = chosen
            .credential_id
            .as_ref()
            .and_then(|id| connections.iter().find(|item| &item.id == id))
        && role.default_model(&pinned.media).is_some()
    {
        return Some((pinned.clone(), chosen.model_id.clone()));
    }
    let newest = connections
        .iter()
        .find(|item| role.default_model(&item.media).is_some())?;
    Some((
        newest.clone(),
        role.default_model(&newest.media)?.to_owned(),
    ))
}

enum MediaSecret {
    ApiKey { key: String, zero_data_retention: bool },
    /// A non-API-key stored secret: media never builds from it.
    Other,
    /// Decrypts but does not parse (TS throws; the caller logs and
    /// treats the connection as gone).
    Unreadable,
}

/// The media slice of TS `parseModelSecret`: a bare key, an
/// `api_key` JSON body, or anything else.
fn parse_media_secret(plaintext: &str) -> MediaSecret {
    let trimmed = plaintext.trim();
    if !trimmed.starts_with('{') {
        return MediaSecret::ApiKey {
            key: plaintext.to_owned(),
            zero_data_retention: false,
        };
    }
    let parsed: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
            return MediaSecret::ApiKey {
                key: plaintext.to_owned(),
                zero_data_retention: false,
            };
        }
    };
    match parsed.get("kind").and_then(serde_json::Value::as_str) {
        Some("api_key") => match parsed.get("key").and_then(serde_json::Value::as_str) {
            Some(key) if !key.is_empty() => MediaSecret::ApiKey {
                key: key.to_owned(),
                zero_data_retention: parsed.get("zeroDataRetention").and_then(serde_json::Value::as_bool) == Some(true),
            },
            _ => MediaSecret::Unreadable,
        },
        Some("openai_compatible") => {
            match parsed.get("baseUrl").and_then(serde_json::Value::as_str) {
                Some(url) if !url.trim().is_empty() => MediaSecret::Other,
                _ => MediaSecret::Unreadable,
            }
        }
        Some("oauth") => {
            let credential = parsed.get("credential").filter(|value| {
                value.get("type").and_then(serde_json::Value::as_str) == Some("oauth")
                    && value.get("access").and_then(serde_json::Value::as_str).is_some()
                    && value.get("refresh").and_then(serde_json::Value::as_str).is_some()
                    && value.get("expires").and_then(serde_json::Value::as_f64).is_some()
            });
            if parsed.get("reconnectRequired").and_then(serde_json::Value::as_bool) == Some(true)
                || credential.is_some()
            {
                MediaSecret::Other
            } else {
                MediaSecret::Unreadable
            }
        }
        Some("cli") => MediaSecret::Other,
        _ => {
            if parsed.get("type").and_then(serde_json::Value::as_str) == Some("oauth")
                && parsed.get("access").and_then(serde_json::Value::as_str).is_some()
                && parsed.get("refresh").and_then(serde_json::Value::as_str).is_some()
                && parsed.get("expires").and_then(serde_json::Value::as_f64).is_some()
            {
                MediaSecret::Other
            } else {
                MediaSecret::ApiKey {
                    key: plaintext.to_owned(),
                    zero_data_retention: false,
                }
            }
        }
    }
}

async fn open_connection_secret(
    deps: &MediaSourceDeps,
    secret_id: &str,
    ciphertext: &str,
) -> SourceResult<String> {
    let key = deps.secret_key.clone().unwrap_or_default();
    let id = secret_id.to_owned();
    let stored = ciphertext.to_owned();
    let opened = tokio::task::spawn_blocking(move || open_secret(&key, &id, &stored))
        .await
        .map_err(|error| other(format!("secret load failed: {error}")))?;
    opened.map_err(|error| match error {
        SecretSealError::RemoteReference => SourceError::Unavailable,
        error => other(error.to_string()),
    })
}

/// Builds a connection's media provider from its stored key;
/// undefined once the connection is gone, unreadable, or holds no
/// API key (TS `connectionProvider`, O3).
pub async fn connection_provider(
    deps: &MediaSourceDeps,
    user_id: &str,
    connection_id: &str,
    image_model: Option<&str>,
    video_model: Option<&str>,
) -> SourceResult<Option<Arc<dyn MediaProvider>>> {
    let row = sqlx::query(
        r#"SELECT provider, "secretId" AS secret_id FROM user_model_credentials
           WHERE id = $1 AND "userId" = $2"#,
    )
    .bind(connection_id)
    .bind(user_id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(other)?;
    let Some(row) = row else { return Ok(None) };
    let provider: String = row.try_get("provider").map_err(other)?;
    let secret_id: String = row.try_get("secret_id").map_err(other)?;
    let canonical = canonical_pi_provider_id(&provider).to_owned();
    let Some(media) = connection_media(&provider) else {
        return Ok(None);
    };
    let ciphertext: Option<String> = sqlx::query_scalar(
        r#"SELECT ciphertext FROM secrets
           WHERE id = $1 AND "userId" = $2 AND "spaceId" IS NULL"#,
    )
    .bind(&secret_id)
    .bind(user_id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(other)?;
    let Some(ciphertext) = ciphertext else {
        return Ok(None);
    };
    let plaintext = open_connection_secret(deps, &secret_id, &ciphertext).await?;
    let (api_key, zero_data_retention) = match parse_media_secret(&plaintext) {
        MediaSecret::ApiKey {
            key,
            zero_data_retention,
        } => (key, zero_data_retention),
        MediaSecret::Other => return Ok(None),
        MediaSecret::Unreadable => {
            tracing::warn!(connection_id = %connection_id, "media.connection_secret_unreadable");
            return Ok(None);
        }
    };
    let built: SourceResult<Arc<dyn MediaProvider>> = match canonical.as_str() {
        "openai" => OpenAiMediaProvider::new(
            api_key,
            image_model
                .map(str::to_owned)
                .or_else(|| media.images_default.clone())
                .unwrap_or_default(),
            None,
            Arc::clone(&deps.transport),
        )
        .map(|provider| Arc::new(provider) as Arc<dyn MediaProvider>)
        .map_err(other),
        "openrouter" => OpenRouterMediaProvider::new(
            api_key,
            image_model.map(str::to_owned).or_else(|| media.images_default.clone()),
            video_model.map(str::to_owned).or_else(|| media.video_default.clone()),
            zero_data_retention,
            None,
            Arc::clone(&deps.transport),
        )
        .map(|provider| Arc::new(provider) as Arc<dyn MediaProvider>)
        .map_err(other),
        _ => return Ok(None),
    };
    built.map(Some)
}

/// The provider that made, or will keep checking, a video job saved
/// with this source (TS `mediaVideoProviderForSource`, Q3).
pub async fn media_video_provider_for_source(
    deps: &MediaSourceDeps,
    user_id: &str,
    source: &MediaJobSource,
) -> SourceResult<Option<Arc<dyn MediaProvider>>> {
    match source {
        MediaJobSource::Hosted => Ok(deps.hosted.clone()),
        MediaJobSource::Connection {
            connection_id,
            model,
        } => connection_provider(deps, user_id, connection_id, None, Some(model)).await,
    }
}

/// A settled source: what is saved on the job, and the provider
/// that makes the media.
#[derive(Clone)]
pub struct ResolvedMediaSource {
    pub record: MediaJobSource,
    pub provider: Arc<dyn MediaProvider>,
}

/// Where one kind of a run's media comes from, settled only when a
/// tool first uses it (TS `MediaSource`): the connection provider
/// is built at most once, and a failed key lookup is not kept.
pub struct MediaSource {
    deps: MediaSourceDeps,
    user_id: String,
    role: MediaRole,
    connection: Option<(MediaConnection, String)>,
    fallback: Option<ResolvedMediaSource>,
    cached: Mutex<Option<Option<ResolvedMediaSource>>>,
}

impl MediaSource {
    pub async fn resolve(&self) -> SourceResult<Option<ResolvedMediaSource>> {
        if let Some(cached) = self.cached.lock().expect("media source cache poisoned").clone() {
            return Ok(cached);
        }
        let resolved = match &self.connection {
            None => self.fallback.clone(),
            Some((connection, model)) => {
                let (image_model, video_model) = match self.role {
                    MediaRole::Image => (Some(model.as_str()), None),
                    MediaRole::Video => (None, Some(model.as_str())),
                };
                let provider = connection_provider(
                    &self.deps,
                    &self.user_id,
                    &connection.id,
                    image_model,
                    video_model,
                )
                .await?;
                // A connection removed or left unreadable since
                // leaves the media to the deployment.
                provider
                    .map(|provider| ResolvedMediaSource {
                        record: MediaJobSource::Connection {
                            connection_id: connection.id.clone(),
                            model: model.clone(),
                        },
                        provider,
                    })
                    .or_else(|| self.fallback.clone())
            }
        };
        *self.cached.lock().expect("media source cache poisoned") = Some(resolved.clone());
        Ok(resolved)
    }
}

/// Where a run's images and videos come from (TS
/// `resolveRunMediaSources`).
pub struct RunMediaSources {
    pub image: Option<MediaSource>,
    pub video: Option<MediaSource>,
}

pub async fn resolve_run_media_sources(
    deps: &MediaSourceDeps,
    user_id: &str,
    space_id: &str,
) -> SourceResult<RunMediaSources> {
    let connections = media_connections(&deps.pool, user_id).await?;
    let (image_role, video_role) = if connections.is_empty() {
        (None, None)
    } else {
        (
            applied_model_role(&deps.pool, space_id, user_id, MediaRole::Image).await?,
            applied_model_role(&deps.pool, space_id, user_id, MediaRole::Video).await?,
        )
    };
    let build = |role: MediaRole, chosen: Option<RoleChoice>| -> Option<MediaSource> {
        let fallback = deps.hosted.as_ref().filter(|hosted| role.capability(&hosted.capabilities())).map(|hosted| {
            ResolvedMediaSource {
                record: MediaJobSource::Hosted,
                provider: Arc::clone(hosted),
            }
        });
        let choice = media_choice(role, &connections, chosen.as_ref());
        match choice {
            None => fallback.map(|fallback| MediaSource {
                deps: deps.clone(),
                user_id: user_id.to_owned(),
                role,
                connection: None,
                fallback: Some(fallback),
                cached: Mutex::new(None),
            }),
            Some((connection, model)) => Some(MediaSource {
                deps: deps.clone(),
                user_id: user_id.to_owned(),
                role,
                connection: Some((connection, model)),
                fallback,
                cached: Mutex::new(None),
            }),
        }
    };
    Ok(RunMediaSources {
        image: build(MediaRole::Image, image_role),
        video: build(MediaRole::Video, video_role),
    })
}

/// Whether each media kind is offered to this run (TS selection:
/// the source exists, and a hosted kind is within the deployment
/// allowance when billing meters): a chosen or newest connection
/// making the kind, or a hosted provider offering it. Reads no
/// secret — existence only, like the TS assembly (O1/O4).
pub async fn media_kinds_enabled_on(
    conn: &mut sqlx::PgConnection,
    hosted: Option<&Arc<dyn MediaProvider>>,
    user_id: &str,
    space_id: &str,
) -> SourceResult<(bool, bool)> {
    let (mut images, mut video) = (false, false);
    if let Some(hosted) = hosted {
        let capabilities = hosted.capabilities();
        let prices = hosted.prices();
        let fitted = rakazo_db::billing::media_within_allowance(
            &rakazo_db::billing::MediaPrices {
                image_micros: prices.image_micros,
                video_micros: prices.video_micros,
            },
            capabilities.images,
            capabilities.video,
        );
        let any_over = (capabilities.images && !fitted.0) || (capabilities.video && !fitted.1);
        let credits: Option<bool> = sqlx::query_scalar(
            r#"SELECT "modelCreditsEnabled" FROM deployment_settings WHERE id = 'default'"#,
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(other)?
        .flatten();
        if any_over && credits == Some(true) {
            (images, video) = fitted;
        } else {
            (images, video) = (capabilities.images, capabilities.video);
        }
    }
    if images && video {
        return Ok((images, video));
    }
    let connections = media_connections_on(conn, user_id).await?;
    if connections.is_empty() {
        return Ok((images, video));
    }
    if !images {
        let chosen = applied_model_role_on(conn, space_id, user_id, MediaRole::Image).await?;
        images = media_choice(MediaRole::Image, &connections, chosen.as_ref()).is_some();
    }
    if !video {
        let chosen = applied_model_role_on(conn, space_id, user_id, MediaRole::Video).await?;
        video = media_choice(MediaRole::Video, &connections, chosen.as_ref()).is_some();
    }
    Ok((images, video))
}

/// [`media_kinds_enabled_on`] with the deployment's hosted
/// provider from the shared env names (the turn loader's form).
pub async fn media_kinds_enabled_env(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    space_id: &str,
) -> SourceResult<(bool, bool)> {
    let hosted = rakazo_adapters::media::factory::create_media_generation_provider(
        &std::collections::HashMap::from_iter(std::env::vars()),
    )
    .ok()
    .flatten();
    media_kinds_enabled_on(conn, hosted.as_ref(), user_id, space_id).await
}
