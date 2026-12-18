//! `POST /api/account/import` (ACC-19, Q1–Q4): the
//! signed-in person uploads an export ZIP; it spools to
//! a private file, entries inflate within their limits
//! to spill files, and the db importer writes them into
//! new spaces or refuses with rollback. TS source:
//! `apps/api/src/account/account-import.ts` (route at the
//! foot, `importArchive` above it).
//!
//! Not mounted in production yet: the home-staging
//! (TOOL-40) and page-checker (PAG-5) seams have no
//! production implementations, and mounting without them
//! would drop workspace files or miscompile pages while
//! looking complete — the same call ACC-17's export made.
//! Tests mount the router with fakes. The production
//! adapters below cover the seams that do exist.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt as _;
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_contracts::ids::Actor;
use rakazo_contracts::threads_attachments::attachment_size_label;
use rakazo_core::account_archive::{ArchiveEntry, ArchiveRefusal, parse_entry_name};
use rakazo_core::zip_read::{InflateFailure, ZipEntry, inflate_entry, parse_archive};
use rakazo_db::account_import::{
    AccountImporter, ArtifactStore, BotCreate, BotFactory, CreatedBot, HomeStaging, IMPORT_BODY_BYTES,
    IMPORT_EXECUTABLES_BYTES, IMPORT_HOME_FILE_BYTES, IMPORT_MANIFEST_BYTES,
    IMPORT_UNPACKED_BYTES, ImportActor, ImportDeps as DbImportDeps, ImportFailure, PageChecker,
    SpaceDeleter, too_large,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_routes::AuthStore;
use crate::rpc_computer2::ComputerSupervisor;
use crate::store_pg::PgStore;

/// What the route reaches: the database, the sign-in
/// store, the unified key ring (ACC-21 layout on
/// export; here sealing and space keys), and the seams.
pub struct ImportDeps {
    pub pool: PgPool,
    pub auth: AuthStore,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub masters: Option<Vec<MasterKey>>,
    pub bots: Arc<dyn BotFactory>,
    pub artifacts: Arc<dyn ArtifactStore>,
    pub homes: Arc<dyn HomeStaging>,
    pub pages: Arc<dyn PageChecker>,
    pub deleter: Arc<dyn SpaceDeleter>,
    pub spool_dir: PathBuf,
    pub max_artifact_bytes: u64,
}

/// The import route (Q1), without the general body limit:
/// it streams its own bounded spool instead.
pub fn mounted(deps: Arc<ImportDeps>) -> Router {
    Router::new()
        .route("/api/account/import", post(import_account))
        .with_state(deps)
}

struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn random_suffix() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn failure_response(failure: &ImportFailure) -> Response {
    if let ImportFailure::Internal(detail) = failure {
        tracing::error!(error = %detail, "account import failed");
    }
    (
        StatusCode::from_u16(failure.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(json!({ "error": failure.client_text() })),
    )
        .into_response()
}

fn plain_error(status: StatusCode, text: &str) -> Response {
    (status, axum::Json(json!({ "error": text }))).into_response()
}

async fn import_account(
    State(deps): State<Arc<ImportDeps>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Q1: a signed-in person, acting from a space they
    // belong to; the upload itself is the credential.
    let (user, _session) = match crate::auth_routes::require_session(&deps.auth, &headers).await {
        Ok(pair) => pair,
        Err(_) => return plain_error(StatusCode::UNAUTHORIZED, "Unauthorized"),
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if !media_type.eq_ignore_ascii_case("application/zip") {
        return plain_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Send the export as application/zip.");
    }
    if let Some(declared) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        && declared > IMPORT_BODY_BYTES
    {
        return failure_response(&too_large());
    }
    let current_space: Option<String> = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM "space_members" WHERE "userId" = $1
           ORDER BY "createdAt" ASC LIMIT 1"#,
    )
    .bind(&user.id)
    .fetch_optional(&deps.pool)
    .await
    .ok()
    .flatten();
    let Some(current_space_id) = current_space else {
        return plain_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };

    let db_deps = DbImportDeps {
        pool: &deps.pool,
        masters: deps.masters.as_deref(),
        ring: deps.ring.as_deref(),
        bots: deps.bots.as_ref(),
        artifacts: deps.artifacts.as_ref(),
        spool_dir: deps.spool_dir.clone(),
        homes: deps.homes.as_ref(),
        pages: deps.pages.as_ref(),
        deleter: deps.deleter.as_ref(),
        max_artifact_bytes: deps.max_artifact_bytes,
    };
    let mut importer = AccountImporter::new(
        &db_deps,
        ImportActor {
            user_id: user.id.clone(),
            current_space_id,
        },
    );
    match drive(&deps, &mut importer, body).await {
        Ok(spaces) => {
            // Q4: the roster signal for the person.
            if !spaces.is_empty() {
                let user_id = user.id.clone();
                rakazo_db::change_signals::roster(&deps.pool, &[], &[&user_id]);
            }
            let spaces: Vec<Value> = spaces
                .iter()
                .map(|(id, name)| json!({ "id": id, "name": name }))
                .collect();
            (StatusCode::OK, axum::Json(json!({ "spaces": spaces }))).into_response()
        }
        Err(failure) => {
            importer.rollback().await;
            failure_response(&failure)
        }
    }
}

/// Spools, parses, inflates and feeds the importer;
/// every refusal leaves rollback to the caller.
async fn drive(
    deps: &ImportDeps,
    importer: &mut AccountImporter<'_>,
    body: Body,
) -> Result<Vec<(String, String)>, ImportFailure> {
    let spool_path = deps
        .spool_dir
        .join(format!("rakazo-import-upload-{}.zip", random_suffix()));
    let _spool_guard = TempPath(spool_path.clone());
    let mut spool = tokio::fs::File::create(&spool_path)
        .await
        .map_err(ImportFailure::internal)?;
    use tokio::io::AsyncWriteExt as _;
    let mut total = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(frame) = stream.next().await {
        let data = frame.map_err(|_| ImportFailure::internal("the upload stopped early"))?;
        total += data.len() as u64;
        if total > IMPORT_BODY_BYTES {
            return Err(too_large());
        }
        spool
            .write_all(&data)
            .await
            .map_err(ImportFailure::internal)?;
    }
    spool.flush().await.map_err(ImportFailure::internal)?;
    drop(spool);

    let mut file = std::fs::File::open(&spool_path).map_err(ImportFailure::internal)?;
    let entries =
        parse_archive(&mut file).map_err(|_| ImportFailure::Refusal(ArchiveRefusal::Unreadable))?;
    let mut unpacked_total = 0u64;
    for (index, entry) in entries.iter().enumerate() {
        let parsed = parse_entry_name(&entry.name, index)?;
        importer.open(parsed.clone()).await?;
        let limit = entry_limit(&parsed, deps, unpacked_total)?;
        let limit_failure = limit_error(&parsed, deps);
        let spill_path = deps
            .spool_dir
            .join(format!("rakazo-import-entry-{}.bin", random_suffix()));
        let _spill_guard = TempPath(spill_path.clone());
        let mut spill = std::fs::File::create(&spill_path).map_err(ImportFailure::internal)?;
        inflate_into_spill(&mut file, entry, limit, &limit_failure, &mut spill, &mut unpacked_total)?;
        drop(spill);
        feed_spill(importer, &spill_path).await?;
        let _ = std::fs::remove_file(&spill_path);
        importer.close().await?;
    }
    importer.finish().await
}

fn entry_limit(
    entry: &ArchiveEntry,
    deps: &ImportDeps,
    unpacked_so_far: u64,
) -> Result<u64, ImportFailure> {
    Ok(match entry {
        ArchiveEntry::Manifest => IMPORT_MANIFEST_BYTES,
        ArchiveEntry::Executables { .. } => IMPORT_EXECUTABLES_BYTES,
        ArchiveEntry::Records { .. } => IMPORT_UNPACKED_BYTES.saturating_sub(unpacked_so_far),
        ArchiveEntry::Artifact { .. } => deps.max_artifact_bytes,
        ArchiveEntry::Home { .. } => IMPORT_HOME_FILE_BYTES,
    })
}

fn limit_error(entry: &ArchiveEntry, deps: &ImportDeps) -> ImportFailure {
    match entry {
        ArchiveEntry::Artifact { .. } => ImportFailure::BadRequest(format!(
            "An artifact in the export exceeds the {} limit.",
            attachment_size_label(deps.max_artifact_bytes as usize)
        )),
        ArchiveEntry::Home { .. } => ImportFailure::BadRequest(format!(
            "A workspace file in the export exceeds the {} limit.",
            attachment_size_label(IMPORT_HOME_FILE_BYTES as usize)
        )),
        _ => too_large(),
    }
}

fn inflate_into_spill(
    file: &mut std::fs::File,
    entry: &ZipEntry,
    limit: u64,
    limit_failure: &ImportFailure,
    spill: &mut std::fs::File,
    unpacked_total: &mut u64,
) -> Result<(), ImportFailure> {
    let mut entry_bytes = 0u64;
    let failure = limit_failure.clone();
    inflate_entry(file, entry, &mut |chunk: &[u8]| {
        entry_bytes += chunk.len() as u64;
        if entry_bytes > limit {
            return Err(failure.clone());
        }
        if *unpacked_total + entry_bytes > IMPORT_UNPACKED_BYTES {
            return Err(too_large());
        }
        spill
            .write_all(chunk)
            .map_err(ImportFailure::internal)?;
        Ok(())
    })
    .map_err(|failure| match failure {
        InflateFailure::Callback(error) => error,
        InflateFailure::Format => ImportFailure::Refusal(ArchiveRefusal::Unreadable),
    })?;
    *unpacked_total += entry_bytes;
    Ok(())
}

async fn feed_spill(
    importer: &mut AccountImporter<'_>,
    path: &Path,
) -> Result<(), ImportFailure> {
    let mut file = std::fs::File::open(path).map_err(ImportFailure::internal)?;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(ImportFailure::internal)?;
        if read == 0 {
            break;
        }
        importer.write(&buffer[..read]).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Production adapters for the seams that exist today. The
// route stays unmounted until HomeStaging (TOOL-40) and
// PageChecker (PAG-5) have production implementations.
// ---------------------------------------------------------------------------

/// The normal bot creation through the PgStore (S4).
pub struct PgStoreBotFactory {
    store: PgStore,
    pool: PgPool,
}

impl PgStoreBotFactory {
    pub fn new(pool: PgPool) -> Self {
        Self {
            store: PgStore::new(pool.clone()),
            pool,
        }
    }
}

impl BotFactory for PgStoreBotFactory {
    fn create_bot<'a>(
        &'a self,
        actor: &'a ImportActor,
        space_id: &'a str,
        input: &'a BotCreate,
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<CreatedBot, ImportFailure>> {
        Box::pin(async move {
            let email: String =
                sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
                    .bind(&actor.user_id)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(ImportFailure::internal)?;
            let actor = Actor {
                user_id: rakazo_contracts::ids::Id::new(actor.user_id.clone())
                    .map_err(ImportFailure::internal)?,
                space_id: rakazo_contracts::ids::Id::new(space_id.to_owned())
                    .map_err(ImportFailure::internal)?,
                email,
                is_deployment_owner: false,
            };
            let bot = self
                .store
                .create_bot(
                    &actor,
                    &rakazo_contracts::bots::CreateBotInput {
                        name: input.name.clone(),
                        description: input.description.clone(),
                        instructions: input.instructions.clone(),
                        notify_on_finish: input.notify_on_finish,
                        fleet_management: input.fleet_management,
                        color: input.color.clone(),
                        avatar_set: input
                            .avatar_set
                            .as_deref()
                            .map(|value| rakazo_contracts::bots_avatar::resolve_bot_avatar_set(Some(value))),
                        avatar_family: Some(input.avatar_family),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| ImportFailure::internal(error.to_string()))?;
            let thread_id: String = sqlx::query_scalar(
                r#"SELECT id FROM "threads"
                   WHERE "botId" = $1 AND "groupId" IS NULL
                     AND "helperBotId" IS NULL AND "memberBotId" IS NULL
                   ORDER BY "createdAt" ASC LIMIT 1"#,
            )
            .bind(&bot.id)
            .fetch_one(&self.pool)
            .await
            .map_err(ImportFailure::internal)?;
            let computer: Option<(String, String)> = sqlx::query_as(
                r#"SELECT c."homeKey", c.scope FROM "bots" b
                   JOIN "computers" c ON c.id = b."computerId" WHERE b.id = $1"#,
            )
            .bind(&bot.id)
            .fetch_optional(&self.pool)
            .await
            .map_err(ImportFailure::internal)?;
            let (home_key, directory) = match computer {
                Some((home_key, scope)) => {
                    let directory = if scope == "team" {
                        format!("bots/{}", bot.id)
                    } else {
                        String::new()
                    };
                    (home_key, directory)
                }
                // Rust bot creation links its computer on
                // first use (TS inside creation); ensure a
                // dedicated one here, as the switch does.
                None => {
                    let computer_id = format!("cmp-{}", random_suffix());
                    let kind = crate::store_pg::new_computer_kind(
                        None,
                        None,
                        std::env::var("RAKAZO_COMPUTER_KIND").ok().as_deref(),
                    );
                    sqlx::query(crate::store_pg::INSERT_COMPUTER_SQL)
                        .bind(&computer_id)
                        .bind(space_id)
                        .bind(actor.user_id.as_str())
                        .bind("dedicated")
                        .bind(crate::store_pg::computer_scope_key(
                            rakazo_contracts::ids::ComputerMode::Dedicated,
                            space_id,
                            actor.user_id.as_str(),
                            &bot.id,
                        ))
                        .bind(&bot.id)
                        .bind(&kind)
                        .bind(chrono::Utc::now())
                        .execute(&self.pool)
                        .await
                        .map_err(ImportFailure::internal)?;
                    sqlx::query(crate::store_pg::LINK_BOT_COMPUTER_SQL)
                        .bind(&bot.id)
                        .bind(space_id)
                        .bind(&computer_id)
                        .bind(chrono::Utc::now())
                        .execute(&self.pool)
                        .await
                        .map_err(ImportFailure::internal)?;
                    (bot.id.clone(), String::new())
                }
            };
            Ok(CreatedBot {
                id: bot.id,
                thread_id,
                home_key,
                directory,
            })
        })
    }
}

/// Artifact bytes through the local (or configured)
/// object storage, sealed as ordinary uploads are.
pub struct LocalArtifactSeam {
    storage: LocalArtifactStorage,
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
}

impl LocalArtifactSeam {
    pub fn new(storage: LocalArtifactStorage, pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Self {
        Self {
            storage,
            pool,
            ring,
        }
    }
}

impl ArtifactStore for LocalArtifactSeam {
    fn put<'a>(
        &'a self,
        space_id: &'a str,
        _bot_id: Option<&'a str>,
        _name: &'a str,
        _mime_type: &'a str,
        bytes: &'a [u8],
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<String, ImportFailure>> {
        Box::pin(async move {
            let key = format!("art-{}", random_suffix());
            self.storage
                .write_bytes(&self.pool, self.ring.as_deref(), space_id, &key, bytes)
                .await
                .map_err(|_| {
                    ImportFailure::StorageUnavailable(
                        "File storage is not responding. Try again in a moment.".to_owned(),
                    )
                })?;
            Ok(key)
        })
    }

    fn remove<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            self.storage.remove_bytes(space_id, storage_key).await;
            Ok(())
        })
    }
}

/// Space deletion with content for rollback (S2).
pub struct PgSpaceDeleter {
    pool: PgPool,
    supervisor: Arc<dyn ComputerSupervisor>,
}

impl PgSpaceDeleter {
    pub fn new(pool: PgPool, supervisor: Arc<dyn ComputerSupervisor>) -> Self {
        Self { pool, supervisor }
    }
}

impl SpaceDeleter for PgSpaceDeleter {
    fn delete_space<'a>(
        &'a self,
        user_id: &'a str,
        current_space_id: &'a str,
        space_id: &'a str,
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            crate::space_deletion::delete_space(
                &crate::space_deletion::SpaceDeletionDeps {
                    pool: &self.pool,
                    supervisor: &*self.supervisor,
                },
                user_id,
                current_space_id,
                space_id,
            )
            .await
            .map(|_| ())
            .map_err(|error| ImportFailure::internal(error.to_string()))
        })
    }
}

