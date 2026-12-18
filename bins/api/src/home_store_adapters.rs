//! Production adapters over the local-disk home store
//! (TOOL-40): ACC-17 export's `WorkspaceFiles` and
//! ACC-19 import's `HomeStaging`, backed by
//! `rakazo_computers::LocalHomeStore` under the
//! deployment data directory.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use rakazo_computers::home::{ExportOptions, HomeError, HomeStore};
use rakazo_computers::LocalHomeStore;
use rakazo_db::account_import::{HomeStaging, ImportFailure};

use crate::account_export_routes::{WorkspaceFile, WorkspaceFiles, WorkspaceLimits};
use crate::bot_teardown;

/// The deployment home store: data directory from
/// `DATA_DIR` (default `./data`), save limits from
/// `WORKSPACE_SAVE_MAX_GB` — an invalid value is an
/// error at start, as TS requires.
pub fn production_home_store() -> Result<Arc<LocalHomeStore>, HomeError> {
    Ok(Arc::new(LocalHomeStore::from_env(bot_teardown::data_dir())?))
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
