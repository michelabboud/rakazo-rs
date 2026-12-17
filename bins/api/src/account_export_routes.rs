//! The account export download (ACC-17, L1-L6) and its token
//! procedure. The route is NOT mounted and the procedure NOT
//! dispatched until TOOL-40's HomeStore lands (plan step 5):
//! an archive without workspace files would look complete.
//! Tests mount it with fakes.
//! TS sources: apps/api/src/account/account-export.ts,
//! apps/api/src/routes/content.ts (`export.accountToken`).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use chrono::{Datelike, NaiveDateTime, Timelike, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::account::{
    ACCOUNT_EXPORT_FORMAT, ACCOUNT_EXPORT_MANIFEST_PATH, ACCOUNT_EXPORT_VERSION,
    account_export_artifact_path, account_export_executables_path, account_export_home_file_path,
    account_export_records_path,
};
use rakazo_core::zip_write::{DosTime, ZipError, ZipLimits, ZipSink, ZipWriter};
use rakazo_db::account_export::{HomeRef, PreparedExport, prepare, space_records};

use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_routes::AuthStore;
use crate::export_links;
use crate::rpc::RpcError;

/// `ACCOUNT_EXPORT_MAX_HOME_FILE_BYTES` (TS contracts): larger
/// workspace files stay behind.
pub const MAX_HOME_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Why an artifact's bytes could not be read: `Unreadable`
/// skips the file with a warning; `Unavailable` (storage does
/// not answer at all) ends the export.
#[derive(Clone, Debug, PartialEq)]
pub enum ArtifactReadError {
    Unreadable(String),
    Unavailable(String),
}

/// Artifact bytes for the archive (TS `stores.artifacts.get`).
pub trait ArtifactBytes: Send + Sync {
    fn get<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ArtifactReadError>> + Send + 'a>>;
}

/// The local-disk artifact store behind the trait.
pub struct LocalArtifactBytes {
    storage: LocalArtifactStorage,
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
}

impl LocalArtifactBytes {
    pub fn new(
        storage: LocalArtifactStorage,
        pool: PgPool,
        ring: Option<Arc<ContentKeyRing>>,
    ) -> Self {
        Self {
            storage,
            pool,
            ring,
        }
    }
}

impl ArtifactBytes for LocalArtifactBytes {
    fn get<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ArtifactReadError>> + Send + 'a>> {
        Box::pin(async move {
            if !self.storage.object_exists(space_id, storage_key).await {
                return Err(ArtifactReadError::Unreadable(format!(
                    "artifact object missing: {storage_key}"
                )));
            }
            self.storage
                .read_bytes(&self.pool, self.ring.as_deref(), space_id, storage_key)
                .await
                .map_err(|error| ArtifactReadError::Unavailable(error.message))
        })
    }
}

/// One workspace file of a bot home.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceFile {
    pub path: String,
    pub content: Vec<u8>,
    pub executable: bool,
}

/// Workspace export limits handed to the implementation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkspaceLimits {
    pub max_file_bytes: u64,
}

/// A bot home's files (TOOL-40's `HomeStore::export` seam).
/// The implementation skips hidden entries; files over
/// `max_file_bytes` are left out and reported through
/// `on_oversized` with a size the file is at least.
pub trait WorkspaceFiles: Send + Sync {
    fn export<'a>(
        &'a self,
        home_key: &'a str,
        folder: &'a str,
        limits: WorkspaceLimits,
        on_oversized: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = Result<Vec<WorkspaceFile>, String>> + Send + 'a>>;
}

/// Everything the download needs.
pub struct ExportDeps {
    pub pool: PgPool,
    pub auth: AuthStore,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub artifacts: Arc<dyn ArtifactBytes>,
    pub workspace: Arc<dyn WorkspaceFiles>,
}

/// `isAccountHomePath` (account-home-path.ts, POSIX host):
/// no NUL, no Windows root, no empty, `.` or `..` segments.
pub fn is_account_home_path(value: &str) -> bool {
    if value.contains('\0') || value.starts_with('\\') {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    if !value.split('/').all(|part| !part.is_empty()) {
        return false;
    }
    !value
        .split(['/', '\\'])
        .any(|part| part == "." || part == "..")
}

/// The export folder for one bot home (`resolveBotWorkspacePath`
/// with an empty request): the whole dedicated home, or the
/// bot's team directory.
fn export_folder(home: &HomeRef) -> String {
    if home.computer_scope == "team" {
        format!("bots/{}", home.bot_id)
    } else {
        String::new()
    }
}

fn dos(at: &NaiveDateTime) -> DosTime {
    DosTime::from_ymdhms(
        i64::from(at.year()),
        at.month(),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
    )
}

fn iso_ms(at: &NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The channel sink: a bounded channel, so a client that stops
/// reading stops the producer; a closed receiver is the client
/// stopping. A failed archive ends the body with an error item.
struct ChannelSink(tokio::sync::mpsc::Sender<Result<Vec<u8>, std::io::Error>>);

impl ChannelSink {
    async fn fail(&mut self, message: String) {
        let _ = self
            .0
            .send(Err(std::io::Error::other(message)))
            .await;
    }
}

impl ZipSink for ChannelSink {
    fn emit<'a>(
        &'a mut self,
        bytes: &'a [u8],
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), ZipError>> + Send + 'a>> {
        Box::pin(async move {
            self.0
                .send(Ok(bytes.to_vec()))
                .await
                .map_err(|_| ZipError::Aborted)
        })
    }
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn expired() -> Response {
    no_store((StatusCode::GONE, "Export link expired").into_response())
}

use axum::response::IntoResponse;

#[derive(Deserialize)]
pub struct DownloadQuery {
    pub token: Option<String>,
}

/// The download (L3-L6): read the token, prepare the manifest
/// source, spend the token, then stream the archive. Every
/// answer before the archive starts is no-store (L5).
pub async fn download(
    State(deps): State<Arc<ExportDeps>>,
    Query(query): Query<DownloadQuery>,
) -> Response {
    let token = query.token.unwrap_or_default();
    let owner = match export_links::read_token(&deps.auth, &token).await {
        Ok(Some(user_id)) => user_id,
        _ => return expired(),
    };
    let deactivated: Option<Option<NaiveDateTime>> =
        sqlx::query_scalar(r#"SELECT "deactivatedAt" FROM "user" WHERE id = $1"#)
            .bind(&owner)
            .fetch_optional(&deps.pool)
            .await
            .ok()
            .flatten();
    if deactivated.flatten().is_some() {
        return expired();
    }
    let prepared = match prepare(&deps.pool, &owner).await {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::error!(%error, "account export prepare failed");
            return no_store(
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
            );
        }
    };
    match export_links::spend_token(&deps.auth, &token).await {
        Ok(Some(spent)) if spent == owner => {}
        _ => return expired(),
    }

    let exported_at = Utc::now().naive_utc();
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    let producer_deps = deps.clone();
    tokio::spawn(async move {
        produce(producer_deps, prepared, exported_at, ChannelSink(sender)).await;
    });
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|chunk| (chunk.map(axum::body::Bytes::from), receiver))
    });
    let filename = format!("rakazo-export-{}.zip", exported_at.format("%Y-%m-%d"));
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/zip"),
    );
    if let Ok(disposition) =
        header::HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, disposition);
    }
    no_store(response)
}

async fn write_records_lines(
    zip: &mut ZipWriter,
    sink: &mut ChannelSink,
    path: &str,
    at: DosTime,
    lines: &[String],
) -> Result<(), ZipError> {
    // jsonLines: batch lines until the batch reaches ~64 KiB.
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut batch = String::new();
    for line in lines {
        batch.push_str(line);
        batch.push('\n');
        if batch.len() >= 64 * 1024 {
            chunks.push(std::mem::take(&mut batch).into_bytes());
        }
    }
    if !batch.is_empty() {
        chunks.push(batch.into_bytes());
    }
    zip.file(sink, path, at, &chunks).await
}

async fn produce(
    deps: Arc<ExportDeps>,
    prepared: PreparedExport,
    exported_at: NaiveDateTime,
    mut sink: ChannelSink,
) {
    let at = dos(&exported_at);
    let mut zip = ZipWriter::new(ZipLimits::EXPORT);
    let outcome = write_archive(&deps, &prepared, exported_at, at, &mut zip, &mut sink).await;
    match outcome {
        Ok(()) => {
            if let Err(error) = zip.finish(&mut sink).await {
                report_zip_error(&error, None);
                if !matches!(error, ZipError::Aborted) {
                    sink.fail(error.to_string()).await;
                }
            }
        }
        Err(error) => {
            report_zip_error(&error, None);
            if !matches!(error, ZipError::Aborted) {
                sink.fail(error.to_string()).await;
            }
        }
    }

    fn report_zip_error(error: &ZipError, _space: Option<&str>) {
        match error {
            ZipError::Aborted => {
                tracing::warn!("account.export.aborted");
            }
            ZipError::FileTooLarge { path, limit } => {
                tracing::warn!(path, limit, "account.export.file_too_large");
                tracing::error!("account.export.failed");
            }
            ZipError::TotalTooLarge { limit } => {
                tracing::warn!(limit, "account.export.too_large");
                tracing::error!("account.export.failed");
            }
            ZipError::TooManyEntries => {
                tracing::error!("account.export.failed");
            }
            other => {
                tracing::error!(error = %other, "account.export.failed");
            }
        }
    }
}

async fn write_archive(
    deps: &ExportDeps,
    prepared: &PreparedExport,
    exported_at: NaiveDateTime,
    at: DosTime,
    zip: &mut ZipWriter,
    sink: &mut ChannelSink,
) -> Result<(), ZipError> {
    let manifest = json!({
        "format": ACCOUNT_EXPORT_FORMAT,
        "version": ACCOUNT_EXPORT_VERSION,
        "exportedAt": iso_ms(&exported_at),
        "user": {
            "name": prepared.user.name,
            "email": prepared.user.email,
            "timezone": prepared.user.timezone,
        },
        "spaces": prepared.spaces.iter().map(|space| json!({
            "id": space.id,
            "name": space.name,
            "createdAt": iso_ms(&space.created_at),
        })).collect::<Vec<_>>(),
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap_or_default();
    zip.file(sink, ACCOUNT_EXPORT_MANIFEST_PATH, at, &[manifest_bytes])
        .await?;

    for space in &prepared.spaces {
        let records = space_records(&deps.pool, deps.ring.as_deref(), &prepared.user_id, space)
            .await
            .map_err(|error| {
                tracing::error!(%error, space_id = %space.id, "account.export.failed");
                ZipError::Broken
            })?;
        let lines: Vec<String> = records
            .records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap_or_default())
            .collect();
        write_records_lines(
            zip,
            sink,
            &account_export_records_path(&space.id),
            at,
            &lines,
        )
        .await?;

        for artifact_ref in &records.artifacts {
            match deps
                .artifacts
                .get(&space.id, &artifact_ref.storage_key)
                .await
            {
                Ok(bytes) => {
                    zip.file(
                        sink,
                        &account_export_artifact_path(&space.id, &artifact_ref.id),
                        at,
                        &[bytes],
                    )
                    .await?;
                }
                Err(ArtifactReadError::Unreadable(message)) => {
                    tracing::warn!(
                        artifact_id = %artifact_ref.id,
                        space_id = %space.id,
                        "account.export.artifact_unreadable: {message}"
                    );
                }
                Err(ArtifactReadError::Unavailable(message)) => {
                    tracing::warn!(
                        artifact_id = %artifact_ref.id,
                        space_id = %space.id,
                        "account.export.artifact_unreadable: {message}"
                    );
                    return Err(ZipError::Broken);
                }
            }
        }

        let mut executables: Vec<Value> = Vec::new();
        for home in &records.homes {
            let folder = export_folder(home);
            let bot_id = home.bot_id.clone();
            let space_id = space.id.clone();
            let on_oversized: &(dyn Fn(u64) + Send + Sync) = &|size_at_least: u64| {
                tracing::warn!(
                    bot_id = %bot_id,
                    space_id = %space_id,
                    size_at_least,
                    "account.export.home_file_too_large"
                );
            };
            let files = deps
                .workspace
                .export(
                    &home.home_key,
                    &folder,
                    WorkspaceLimits {
                        max_file_bytes: MAX_HOME_FILE_BYTES,
                    },
                    on_oversized,
                )
                .await
                .map_err(|message| {
                    tracing::error!(error = %message, "account.export.failed");
                    ZipError::Broken
                })?;
            for file in files {
                let path = file.path.clone();
                if !is_account_home_path(&path) {
                    tracing::warn!(
                        bot_id = %home.bot_id,
                        space_id = %space.id,
                        path = %path,
                        "account.export.home_path_unsupported"
                    );
                    continue;
                }
                zip.file(
                    sink,
                    &account_export_home_file_path(&space.id, &home.bot_id, &path),
                    at,
                    &[file.content],
                )
                .await?;
                if file.executable {
                    executables.push(json!({ "botId": home.bot_id, "path": path }));
                }
            }
        }
        if !executables.is_empty() {
            let body = serde_json::to_vec(&json!(executables)).unwrap_or_default();
            zip.file(
                sink,
                &account_export_executables_path(&space.id),
                at,
                &[body],
            )
            .await?;
        }
    }
    Ok(())
}

/// The download route (mounted by tests until TOOL-40; see the
/// module note). One-time token only, no session guard (L3).
pub fn mounted(deps: Arc<ExportDeps>) -> Router {
    Router::new()
        .route("/api/account/export", get(download))
        .with_state(deps)
}

/// `export/accountToken`: identity-confirmed, then a one-time
/// token (L2). The RPC dispatch wraps this once TOOL-40 lands.
pub async fn issue_account_token(
    auth: &AuthStore,
    session_id: &str,
    user_id: &str,
) -> Result<Value, RpcError> {
    let confirmed = auth
        .has_recent_identity_confirmation(
            session_id,
            user_id,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .map_err(|_| RpcError::service_unavailable("storage unavailable"))?;
    if !confirmed {
        return Err(RpcError {
            code: "IDENTITY_CONFIRMATION_REQUIRED",
            message: "Confirm it's you".into(),
            status: 403,
        });
    }
    let token = export_links::issue(auth, user_id)
        .await
        .map_err(|_| RpcError::service_unavailable("storage unavailable"))?;
    Ok(json!({ "token": token }))
}
