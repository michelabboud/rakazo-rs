//! Reading an account ZIP into new spaces (ACC-19 run 2):
//! the importer the route drives entry by entry. Records
//! are many small tenant writes, not one transaction —
//! `rollback` (delete every created space, files first)
//! is what makes it all or nothing, as in TS. TS source:
//! `apps/api/src/account/account-import.ts`.
//!
//! Production seams are traits because the owning areas
//! live outside this crate: bot creation (the API's
//! PgStore), artifact byte storage, bot-home staging
//! (TOOL-40) and the page checker (PAG-5). The route is
//! not mounted in production until those land, as with
//! ACC-17's export; tests mount it with fakes.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_contracts::account::{
    ACCOUNT_EXPORT_FORMAT, ACCOUNT_EXPORT_VERSION, AccountExportManifest,
};
use rakazo_core::account_archive::{ArchiveEntry, ArchiveRefusal, EntrySequencer};
use sqlx::PgPool;

pub mod files;
pub mod messages;
pub mod records;
pub mod records_more;

/// Q1/A1 bounds (TS `ACCOUNT_IMPORT_LIMITS`).
pub const IMPORT_BODY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const IMPORT_UNPACKED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const IMPORT_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const IMPORT_EXECUTABLES_BYTES: u64 = 64 * 1024 * 1024;
/// A3: a record line over this many characters refuses.
pub const IMPORT_RECORD_LINE_CHARS: usize = 64 * 1024 * 1024;
/// `ACCOUNT_EXPORT_MAX_HOME_FILE_BYTES` (TS contracts).
pub const IMPORT_HOME_FILE_BYTES: u64 = 8 * 1024 * 1024;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why an import stopped, with the route's status and text.
#[derive(Clone, Debug, PartialEq)]
pub enum ImportFailure {
    /// A refusal of the archive's shape (400, its text).
    Refusal(ArchiveRefusal),
    /// A required reference has no record (400).
    Missing,
    /// A named refusal text (400): sized artifact and
    /// workspace limits, space name and limit texts.
    BadRequest(String),
    /// The export is too large (413).
    TooLarge(String),
    /// Storage does not answer (503, its text).
    StorageUnavailable(String),
    /// Anything else (500 generic at the route; the
    /// detail is for the log only).
    Internal(String),
}

impl ImportFailure {
    pub fn status(&self) -> u16 {
        match self {
            Self::Refusal(_) | Self::Missing | Self::BadRequest(_) => 400,
            Self::TooLarge(_) => 413,
            Self::StorageUnavailable(_) => 503,
            Self::Internal(_) => 500,
        }
    }

    pub fn client_text(&self) -> String {
        match self {
            Self::Refusal(refusal) => refusal.text().to_owned(),
            Self::Missing => "The export refers to a missing record.".to_owned(),
            Self::BadRequest(text) | Self::TooLarge(text) | Self::StorageUnavailable(text) => {
                text.clone()
            }
            Self::Internal(_) => "The import failed.".to_owned(),
        }
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<ArchiveRefusal> for ImportFailure {
    fn from(refusal: ArchiveRefusal) -> Self {
        Self::Refusal(refusal)
    }
}

impl From<sqlx::Error> for ImportFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<crate::error::DbError> for ImportFailure {
    fn from(error: crate::error::DbError) -> Self {
        Self::Internal(error.to_string())
    }
}

pub fn unreadable() -> ImportFailure {
    ImportFailure::Refusal(ArchiveRefusal::Unreadable)
}

pub fn unexpected() -> ImportFailure {
    ImportFailure::Refusal(ArchiveRefusal::Unexpected)
}

pub fn out_of_order() -> ImportFailure {
    ImportFailure::Refusal(ArchiveRefusal::OutOfOrder)
}

pub fn missing() -> ImportFailure {
    ImportFailure::Missing
}

pub fn too_large() -> ImportFailure {
    ImportFailure::TooLarge("The export is too large.".to_owned())
}

/// The signed-in person importing, and the space they
/// act from (space creation lands in its organization).
#[derive(Clone, Debug)]
pub struct ImportActor {
    pub user_id: String,
    pub current_space_id: String,
}

/// What bot creation is asked for (S4): the normal
/// creation path's inputs; the carried model pin is
/// applied by the importer after, as TS spreads it in.
#[derive(Clone, Debug)]
pub struct BotCreate {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub notify_on_finish: bool,
    pub fleet_management: Option<bool>,
    pub color: Option<String>,
    pub avatar_set: Option<String>,
    pub avatar_family: i64,
    pub disabled_builtin_tools: Vec<String>,
}

/// What the normal creation made (S4).
#[derive(Clone, Debug)]
pub struct CreatedBot {
    pub id: String,
    pub thread_id: String,
    pub home_key: String,
    /// The bot's workspace directory inside its home.
    pub directory: String,
}

/// The normal bot creation (thread, computer and memory
/// seeded), as TS `repos.createBot`.
pub trait BotFactory: Send + Sync {
    fn create_bot<'a>(
        &'a self,
        actor: &'a ImportActor,
        space_id: &'a str,
        input: &'a BotCreate,
    ) -> BoxFuture<'a, Result<CreatedBot, ImportFailure>>;
}

/// Artifact byte storage (TS `deps.artifacts`): `put`
/// seals and returns the storage key; `remove` takes a
/// stored file back out (rollback, dropped versions).
pub trait ArtifactStore: Send + Sync {
    fn put<'a>(
        &'a self,
        space_id: &'a str,
        bot_id: Option<&'a str>,
        name: &'a str,
        mime_type: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<String, ImportFailure>>;

    fn remove<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> BoxFuture<'a, Result<(), ImportFailure>>;
}

/// Bot-home staging (TS `deps.home`, TOOL-40):
/// `checkout` copies a bot's home into a private staging
/// folder the importer writes workspace files into;
/// `commit` saves the folder back as the home's state.
pub trait HomeStaging: Send + Sync {
    fn checkout<'a>(
        &'a self,
        home_key: &'a str,
        staging: &'a Path,
    ) -> BoxFuture<'a, Result<(), ImportFailure>>;

    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staging: &'a Path,
    ) -> BoxFuture<'a, Result<(), ImportFailure>>;
}

/// The page checker (S7, PAG-5): the compiled `code` and
/// `abilities` for a version's source. A checker that
/// refuses a source falls back to the viewer code and
/// abilities, exactly as TS stores them.
pub trait PageChecker: Send + Sync {
    fn check(&self, source: &str) -> (String, Vec<String>);
}

/// Deleting a created space with its content (S2
/// rollback; TS `deleteSpaceWithContent`).
pub trait SpaceDeleter: Send + Sync {
    fn delete_space<'a>(
        &'a self,
        user_id: &'a str,
        current_space_id: &'a str,
        space_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ImportFailure>>;
}

/// Everything the import reaches beyond its own tables.
pub struct ImportDeps<'a> {
    pub pool: &'a PgPool,
    /// Space-key masters for creating spaces (the ring's).
    pub masters: Option<&'a [MasterKey]>,
    /// Content key ring for sealing messages; unsealed
    /// without one, as a keyless deployment runs.
    pub ring: Option<&'a ContentKeyRing>,
    pub bots: &'a dyn BotFactory,
    pub artifacts: &'a dyn ArtifactStore,
    /// Spool temp directory for per-space private folders.
    pub spool_dir: PathBuf,
    pub homes: &'a dyn HomeStaging,
    pub pages: &'a dyn PageChecker,
    pub deleter: &'a dyn SpaceDeleter,
    /// The deployment's per-artifact byte cap (A3).
    pub max_artifact_bytes: u64,
}

/// One artifact record held until its files come (S12).
#[derive(Clone, Debug)]
pub struct PendingArtifact {
    pub source_id: String,
    pub new_id: String,
    pub bot_id: Option<String>,
    pub group_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: String,
    pub root_artifact_id: Option<String>,
    pub version: i64,
    pub standalone: bool,
    pub created_at: rakazo_contracts::ids::IsoDate,
    pub stored: Option<StoredArtifact>,
}

#[derive(Clone, Debug)]
pub struct StoredArtifact {
    pub storage_key: String,
    pub hash: String,
    pub size: u64,
}

/// One bot as created, by its archive id.
#[derive(Clone, Debug)]
pub struct BotRef {
    pub id: String,
    pub thread_id: String,
    pub home_key: String,
    pub directory: String,
}

/// One source space being written into a new space (TS
/// `SpaceImport`).
pub struct SpaceImport {
    pub source_id: String,
    pub space_id: String,
    pub ids: HashMap<String, String>,
    pub left_out: HashSet<String>,
    pub bots: HashMap<String, BotRef>,
    pub group_threads: HashMap<String, String>,
    pub thread_seqs: HashMap<String, i64>,
    pub page_versions: HashMap<String, i64>,
    pub seen_page_versions: HashSet<String>,
    /// Insertion order matters at file finish (roots first).
    pub artifacts: Vec<PendingArtifact>,
    pub artifact_index: HashMap<String, usize>,
    pub parent_links: Vec<(String, String)>,
    pub private_bots: Vec<String>,
    pub homes: HashMap<String, PathBuf>,
    pub received_artifacts: HashSet<String>,
    pub received_home_files: HashSet<String>,
    pub board_id: Option<String>,
    pub max_ticket_number: i64,
    pub temp_dir: PathBuf,
    pub messages_path: Option<PathBuf>,
}

impl SpaceImport {
    /// Whether an archive id was already used, by a
    /// record imported or one left out (S3).
    pub fn taken(&self, id: &str) -> bool {
        self.ids.contains_key(id) || self.left_out.contains(id)
    }

    pub fn leave_out(&mut self, id: &str) -> Result<(), ImportFailure> {
        if self.taken(id) {
            return Err(unreadable());
        }
        self.left_out.insert(id.to_owned());
        Ok(())
    }

    /// A required reference's new id (S3).
    pub fn mapped(&self, id: &str) -> Result<String, ImportFailure> {
        self.ids.get(id).cloned().ok_or_else(missing)
    }

    /// An optional reference's new id, or null (S3).
    pub fn optional(&self, id: Option<&str>) -> Option<String> {
        id.and_then(|id| self.ids.get(id).cloned())
    }

    /// A fresh id for a record, refusing a reused one.
    pub fn new_id(&mut self, source_id: &str) -> Result<String, ImportFailure> {
        if self.taken(source_id) {
            return Err(unreadable());
        }
        let id = crate::chat_blocks::new_id("");
        self.ids.insert(source_id.to_owned(), id.clone());
        Ok(id)
    }
}

struct CreatedSpace {
    source_id: String,
    id: String,
    name: String,
}

/// The importer (TS `AccountImporter`): the sink the
/// route feeds inflated entries to, in archive order.
pub struct AccountImporter<'a> {
    deps: &'a ImportDeps<'a>,
    actor: ImportActor,
    manifest: Option<AccountExportManifest>,
    sequencer: Option<EntrySequencer>,
    created: Vec<CreatedSpace>,
    current: Option<Box<SpaceImport>>,
    entry: Option<ArchiveEntry>,
    /// Buffered bytes of a non-records entry.
    chunks: Vec<u8>,
    /// The current partial records line.
    line_buf: Vec<u8>,
}

impl<'a> AccountImporter<'a> {
    pub fn new(deps: &'a ImportDeps<'a>, actor: ImportActor) -> Self {
        Self {
            deps,
            actor,
            manifest: None,
            sequencer: None,
            created: Vec::new(),
            current: None,
            entry: None,
            chunks: Vec::new(),
            line_buf: Vec::new(),
        }
    }

    fn space(&self) -> Result<&SpaceImport, ImportFailure> {
        self.current.as_deref().ok_or_else(out_of_order)
    }

    fn space_mut(&mut self) -> Result<&mut SpaceImport, ImportFailure> {
        self.current.as_deref_mut().ok_or_else(out_of_order)
    }

    /// Opens one entry (TS `open`): the sequencer's order
    /// rules plus the record-derived membership checks.
    pub async fn open(&mut self, entry: ArchiveEntry) -> Result<(), ImportFailure> {
        self.entry = Some(entry.clone());
        self.chunks.clear();
        if matches!(entry, ArchiveEntry::Manifest) {
            return Ok(());
        }
        if self.manifest.is_none() {
            return Err(unreadable());
        }
        match &entry {
            ArchiveEntry::Records { space_id } => {
                if self.current.is_some() {
                    self.finish_current_space().await?;
                }
                let space_id = space_id.clone();
                let manifest = self.manifest.clone().ok_or_else(unreadable)?;
                let known = manifest
                    .spaces
                    .iter()
                    .find(|space| space.id.as_str() == space_id)
                    // The sequencer answers unknown with Unexpected;
                    // keep its word.
                    .ok_or(ImportFailure::Refusal(ArchiveRefusal::Unexpected))?
                    .clone();
                self.sequencer
                    .as_mut()
                    .ok_or_else(unreadable)?
                    .records_opened(&space_id)?;
                self.current = Some(Box::new(self.start_space(&known).await?));
                self.line_buf.clear();
                Ok(())
            }
            ArchiveEntry::Executables { .. }
            | ArchiveEntry::Artifact { .. }
            | ArchiveEntry::Home { .. } => {
                self.sequencer
                    .as_mut()
                    .ok_or_else(unreadable)?
                    .space_entry(&entry)?;
                match &entry {
                    ArchiveEntry::Artifact {
                        artifact_id,
                        ..
                    } => {
                        let space = self.space()?;
                        if !space.artifact_index.contains_key(artifact_id)
                            || space.received_artifacts.contains(artifact_id)
                        {
                            return Err(unexpected());
                        }
                        self.space_mut()?
                            .received_artifacts
                            .insert(artifact_id.clone());
                    }
                    ArchiveEntry::Home { bot_id, path, .. } => {
                        let key = format!("{bot_id}/{path}");
                        let space = self.space()?;
                        if !space.bots.contains_key(bot_id)
                            || space.received_home_files.contains(&key)
                        {
                            return Err(unexpected());
                        }
                        self.space_mut()?.received_home_files.insert(key);
                    }
                    _ => {}
                }
                Ok(())
            }
            ArchiveEntry::Manifest => unreachable!("handled above"),
        }
    }

    /// Feeds one inflated chunk of the open entry.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<(), ImportFailure> {
        if !matches!(self.entry, Some(ArchiveEntry::Records { .. })) {
            self.chunks.extend_from_slice(chunk);
            return Ok(());
        }
        self.line_buf.extend_from_slice(chunk);
        // A line of more than the limit in UTF-16 units
        // holds at most four times as many bytes; past
        // that it cannot become legal by continuing.
        if self.line_buf.len() > IMPORT_RECORD_LINE_CHARS * 4 {
            return Err(too_large());
        }
        while let Some(at) = self.line_buf.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=at).collect();
            let line = &line[..line.len() - 1];
            self.record_line(line).await?;
        }
        Ok(())
    }

    /// Closes the open entry (TS `close`).
    pub async fn close(&mut self) -> Result<(), ImportFailure> {
        let Some(entry) = self.entry.take() else {
            return Ok(());
        };
        let bytes = std::mem::take(&mut self.chunks);
        match entry {
            ArchiveEntry::Manifest => {
                let manifest = parse_manifest(&bytes)?;
                self.sequencer = Some(EntrySequencer::new(
                    manifest.spaces.iter().map(|space| space.id.as_str().to_owned()),
                ));
                self.manifest = Some(manifest);
                Ok(())
            }
            ArchiveEntry::Records { .. } => self.close_records().await,
            ArchiveEntry::Artifact { artifact_id, .. } => {
                files::store_artifact(self.deps, self.space_mut()?, &artifact_id, &bytes).await
            }
            ArchiveEntry::Home { bot_id, path, .. } => {
                files::stage_home_file(self.deps, self.space_mut()?, &bot_id, &path, &bytes)
                    .await
            }
            ArchiveEntry::Executables { .. } => {
                files::mark_executables(self.space_mut()?, &bytes)
            }
        }
    }

    /// The manifest-ordered result (TS `finish`): spaces
    /// the archive never opened are created empty, last.
    /// Takes `&mut self` so the caller can still roll
    /// back when finishing itself fails.
    pub async fn finish(&mut self) -> Result<Vec<(String, String)>, ImportFailure> {
        let manifest = self.manifest.clone().ok_or_else(unreadable)?;
        if self.entry.is_some() {
            return Err(unreadable());
        }
        self.finish_current_space().await?;
        let manifest_ids: Vec<String> =
            manifest.spaces.iter().map(|space| space.id.as_str().to_owned()).collect();
        let unopened = self
            .sequencer
            .as_ref()
            .ok_or_else(unreadable)?
            .unopened(&manifest_ids);
        for source_id in unopened {
            let known = manifest
                .spaces
                .iter()
                .find(|space| space.id.as_str() == source_id)
                .ok_or_else(unreadable)?
                .clone();
            self.current = Some(Box::new(self.start_space(&known).await?));
            self.sequencer
                .as_mut()
                .ok_or_else(unreadable)?
                .records_closed();
            self.finish_current_space().await?;
        }
        let created = std::mem::take(&mut self.created);
        Ok(manifest
            .spaces
            .iter()
            .filter_map(|space| {
                created
                    .iter()
                    .find(|made| made.source_id == space.id.as_str())
                    .map(|made| (made.id.clone(), made.name.clone()))
            })
            .collect())
    }

    /// All or nothing (S2): the open space's stored files
    /// and temp folder go, then every created space,
    /// last one first; failures are logged by the caller.
    pub async fn rollback(mut self) {
        if let Some(space) = self.current.take() {
            for artifact in &space.artifacts {
                if let Some(stored) = &artifact.stored {
                    let _ = self
                        .deps
                        .artifacts
                        .remove(&space.space_id, &stored.storage_key)
                        .await;
                }
            }
            remove_temp_dir(&space.temp_dir).await;
        }
        for created in self.created.iter().rev() {
            let result = self
                .deps
                .deleter
                .delete_space(
                    &self.actor.user_id,
                    &self.actor.current_space_id,
                    &created.id,
                )
                .await;
            if let Err(error) = result {
                tracing::error!(
                    space_id = %created.id,
                    error = %error.client_text(),
                    "account import rollback failed"
                );
            }
        }
    }

    async fn start_space(
        &mut self,
        space: &rakazo_contracts::account::AccountExportSpace,
    ) -> Result<SpaceImport, ImportFailure> {
        let created = crate::spaces::create_for_member(
            self.deps.pool,
            &crate::spaces::NewSpace {
                user_id: &self.actor.user_id,
                current_space_id: &self.actor.current_space_id,
                name: &space.name,
            },
            self.deps.masters,
        )
        .await
        .map_err(|error| match error {
            crate::spaces::SpaceError::LimitReached | crate::spaces::SpaceError::Name => {
                ImportFailure::BadRequest(error.to_string())
            }
            other => ImportFailure::internal(other),
        })?;
        self.created.push(CreatedSpace {
            source_id: space.id.as_str().to_owned(),
            id: created.id.clone(),
            name: created.name.clone(),
        });
        let temp_dir = make_temp_dir(&self.deps.spool_dir)?;
        Ok(SpaceImport {
            source_id: space.id.as_str().to_owned(),
            space_id: created.id,
            ids: HashMap::new(),
            left_out: HashSet::new(),
            bots: HashMap::new(),
            group_threads: HashMap::new(),
            thread_seqs: HashMap::new(),
            page_versions: HashMap::new(),
            seen_page_versions: HashSet::new(),
            artifacts: Vec::new(),
            artifact_index: HashMap::new(),
            parent_links: Vec::new(),
            private_bots: Vec::new(),
            homes: HashMap::new(),
            received_artifacts: HashSet::new(),
            received_home_files: HashSet::new(),
            board_id: None,
            max_ticket_number: 0,
            temp_dir,
            messages_path: None,
        })
    }

    async fn finish_current_space(&mut self) -> Result<(), ImportFailure> {
        if self.current.is_none() {
            return Ok(());
        }
        let user_id = self.actor.user_id.clone();
        files::finish_space(self.deps, &user_id, self.space_mut()?).await?;
        let space = self.current.take().ok_or_else(out_of_order)?;
        if let Some(sequencer) = self.sequencer.as_mut() {
            sequencer.finish_space()?;
        }
        remove_temp_dir(&space.temp_dir).await;
        Ok(())
    }

    async fn record_line(&mut self, line: &[u8]) -> Result<(), ImportFailure> {
        if line.is_empty() {
            return Err(unreadable());
        }
        let text = std::str::from_utf8(line).map_err(|_| unreadable())?;
        if text.encode_utf16().count() > IMPORT_RECORD_LINE_CHARS {
            return Err(too_large());
        }
        let record: rakazo_contracts::account::AccountExportRecord =
            serde_json::from_str(text).map_err(|_| unreadable())?;
        let mut space = self.current.take().ok_or_else(out_of_order)?;
        let result = records::import_record(self.deps, &self.actor, &mut space, record, line).await;
        self.current = Some(space);
        result
    }

    async fn close_records(&mut self) -> Result<(), ImportFailure> {
        if !self.line_buf.is_empty() {
            let tail = std::mem::take(&mut self.line_buf);
            self.record_line(&tail).await?;
        }
        let space_id = self.space()?.space_id.clone();
        {
            let space = self.space()?;
            // A page without a version could never open.
            if space.page_versions.values().any(|version| *version == 0) {
                return Err(missing());
            }
        }
        let user_id = self.actor.user_id.clone();
        messages::write_messages(self.deps, &user_id, self.space_mut()?).await?;
        let mut tx = tenant_write(self.deps.pool, &space_id, &self.actor.user_id).await?;
        let space = self.space()?;
        for (source_id, current_version) in &space.page_versions {
            let page_id = space.mapped(source_id)?;
            sqlx::query(
                r#"UPDATE "pages" SET "currentVersion" = $2 WHERE id = $1"#,
            )
            .bind(&page_id)
            .bind(current_version)
            .execute(&mut *tx)
            .await?;
        }
        for (bot_id, old_parent_id) in &space.parent_links {
            if let Some(parent_bot_id) = space.ids.get(old_parent_id) {
                sqlx::query(r#"UPDATE "bots" SET "parentBotId" = $2 WHERE id = $1"#)
                    .bind(bot_id)
                    .bind(parent_bot_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if !space.private_bots.is_empty() {
            sqlx::query(
                r#"UPDATE "bots" SET "conversationMode" = 'private' WHERE id = ANY($1)"#,
            )
            .bind(&space.private_bots)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(board_id) = &space.board_id {
            sqlx::query(r#"UPDATE "boards" SET "nextNumber" = $2 WHERE id = $1"#)
                .bind(board_id)
                .bind(space.max_ticket_number + 1)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(sequencer) = self.sequencer.as_mut() {
            sequencer.records_closed();
        }
        Ok(())
    }
}

/// One tenant transaction for a record write (TS
/// `runAsTenant` per record).
pub(crate) async fn tenant_write<'c>(
    pool: &'c PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<sqlx::Transaction<'c, sqlx::Postgres>, ImportFailure> {
    let tenant = crate::tenant::Tenant {
        space_id,
        user_id,
    };
    let (tx, _membership) = tenant
        .begin_write(pool, crate::system_tx::Isolation::ReadCommitted)
        .await
        .map_err(ImportFailure::internal)?;
    Ok(tx)
}

fn parse_manifest(bytes: &[u8]) -> Result<AccountExportManifest, ImportFailure> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| unreadable())?;
    if value.get("format").and_then(serde_json::Value::as_str) != Some(ACCOUNT_EXPORT_FORMAT) {
        return Err(unreadable());
    }
    // TS: the version schema is not liberal; anything but
    // the current version is a newer export's (S1).
    if value.get("version").and_then(serde_json::Value::as_i64) != Some(ACCOUNT_EXPORT_VERSION) {
        return Err(ImportFailure::BadRequest(
            "This export is from a newer version of Rakazo.".to_owned(),
        ));
    }
    serde_json::from_value::<AccountExportManifest>(value).map_err(|_| unreadable())
}

fn make_temp_dir(spool_dir: &Path) -> Result<PathBuf, ImportFailure> {
    for _ in 0..16 {
        let path = spool_dir.join(format!(
            "rakazo-account-import-{}",
            crate::chat_blocks::new_id("")
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(ImportFailure::internal(error)),
        }
    }
    Err(ImportFailure::internal("could not create import temp directory"))
}

async fn remove_temp_dir(path: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(path).await {
        tracing::warn!(path = %path.display(), error = %error, "delete import temp directory failed");
    }
}

