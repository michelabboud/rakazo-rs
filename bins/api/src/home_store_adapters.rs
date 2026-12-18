//! Production adapters over the local-disk home store
//! (TOOL-40): ACC-17 export's `WorkspaceFiles` and
//! ACC-19 import's `HomeStaging`, backed by
//! `rakazo_computers::LocalHomeStore` under the
//! deployment data directory.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::http::HeaderMap;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_computers::home::{ExportOptions, HomeError, HomeStore};
use rakazo_computers::LocalHomeStore;
use rakazo_contracts::ids::Actor;
use rakazo_db::account_import::{HomeStaging, ImportFailure};
use sqlx::PgPool;

use crate::account_export_routes::{
    ArtifactBytes, ExportDeps, LocalArtifactBytes, WorkspaceFile, WorkspaceFiles, WorkspaceLimits,
};
use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_guard::{ActorResolver, RequestAuthShape};
use crate::bot_export_pg::{BotExportDeps, SessionActor};
use crate::bot_teardown;

/// The deployment home store: data directory from
/// `DATA_DIR` (default `./data`), save limits from
/// `WORKSPACE_SAVE_MAX_GB` — an invalid value is an
/// error at start, as TS requires.
pub fn production_home_store() -> Result<Arc<LocalHomeStore>, HomeError> {
    Ok(Arc::new(LocalHomeStore::from_env(bot_teardown::data_dir())?))
}

/// The one process-wide local home store, so every
/// adapter shares the same per-home write locks. An
/// invalid `WORKSPACE_SAVE_MAX_GB` refuses startup.
pub fn shared_home_store() -> Arc<LocalHomeStore> {
    static STORE: std::sync::OnceLock<Arc<LocalHomeStore>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| {
            production_home_store().expect("invalid WORKSPACE_SAVE_MAX_GB for the home store")
        })
        .clone()
}

/// The production session-actor resolver for the bot
/// export POST route: the guard's own resolver, reading
/// the presented credential and selected space from the
/// request headers exactly as the guard does.
pub struct PgSessionActor {
    resolver: ActorResolver,
}

impl PgSessionActor {
    pub fn new(resolver: ActorResolver) -> Self {
        Self { resolver }
    }
}

impl SessionActor for PgSessionActor {
    fn actor<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> Pin<Box<dyn Future<Output = Option<Actor>> + Send + 'a>> {
        let shape = RequestAuthShape::from_headers(headers);
        let resolver = self.resolver.clone();
        Box::pin(async move {
            resolver
                .resolve(shape)
                .await
                .ok()
                .flatten()
                .map(|context| context.actor)
        })
    }
}

/// The ACC-17/18 HTTP routes in Postgres mode (empty
/// router otherwise): `GET /api/account/export` and
/// `GET|POST /api/bots/export` over the local stores.
pub fn export_mounted(
    pool: &Option<PgPool>,
    auth: crate::auth_routes::AuthStore,
    resolver: ActorResolver,
) -> Router {
    let Some(pool) = pool else {
        return Router::new();
    };
    let ring = ContentKeyRing::from_process_env().map(Arc::new);
    let workspace: Arc<dyn WorkspaceFiles> =
        Arc::new(LocalWorkspaceFiles::new(shared_home_store()));
    let artifacts: Arc<dyn ArtifactBytes> = Arc::new(LocalArtifactBytes::new(
        LocalArtifactStorage::from_env(),
        pool.clone(),
        ring.clone(),
    ));
    let account = crate::account_export_routes::mounted(Arc::new(ExportDeps {
        pool: pool.clone(),
        auth: auth.clone(),
        ring: ring.clone(),
        artifacts,
        workspace: workspace.clone(),
    }));
    let bots = crate::bot_export_pg::mounted(Arc::new(BotExportDeps {
        pool: pool.clone(),
        auth,
        ring,
        workspace,
        session_actor: Arc::new(PgSessionActor::new(resolver)),
    }));
    account.merge(bots)
}

/// ACC-17 export over the local store: hidden entries
/// skipped, files over the limit reported and left out.
pub struct LocalWorkspaceFiles {
    store: Arc<LocalHomeStore>,
}

impl LocalWorkspaceFiles {
    pub fn new(store: Arc<LocalHomeStore>) -> Self {
        Self { store }
    }
}

impl WorkspaceFiles for LocalWorkspaceFiles {
    fn export<'a>(
        &'a self,
        home_key: &'a str,
        folder: &'a str,
        limits: WorkspaceLimits,
        on_oversized: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = Result<Vec<WorkspaceFile>, String>> + Send + 'a>> {
        Box::pin(async move {
            let opts = ExportOptions {
                skip_hidden: true,
                max_file_bytes: Some(limits.max_file_bytes),
                on_oversized: Some(on_oversized),
            };
            let files = self
                .store
                .export(home_key, folder, opts)
                .await
                .map_err(|error| error.to_string())?;
            Ok(files
                .into_iter()
                .map(|file| WorkspaceFile {
                    path: file.path,
                    content: file.content,
                    executable: file.executable,
                })
                .collect())
        })
    }
}

/// ACC-19 import staging over the local store: checkout
/// copies the bot home into the importer's staging
/// folder; commit saves the folder back as the home.
pub struct LocalHomeStaging {
    store: Arc<LocalHomeStore>,
}

impl LocalHomeStaging {
    pub fn new(store: Arc<LocalHomeStore>) -> Self {
        Self { store }
    }
}

impl HomeStaging for LocalHomeStaging {
    fn checkout<'a>(
        &'a self,
        home_key: &'a str,
        staging: &'a Path,
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            self.store
                .checkout(home_key, staging)
                .await
                .map_err(ImportFailure::internal)
                .map(|_| ())
        })
    }

    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staging: &'a Path,
    ) -> rakazo_db::account_import::BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            self.store
                .commit_path(home_key, staging)
                .await
                .map_err(ImportFailure::internal)
                .map(|_| ())
        })
    }
}
