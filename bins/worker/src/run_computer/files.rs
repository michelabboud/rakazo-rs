//! The turn's files on the computer (TOOL-43): listing
//! the current and recent attachments, copying them
//! over, and the queue of earlier files history tools
//! surfaced. TS: `thread-artifacts.ts` and its prompt
//! lines.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rakazo_adapters::computers::{PortableFile, SandboxProvider};
use rakazo_adapters::types::AdapterContext;
use rakazo_computers::start::ComputerDeps;
use rakazo_contracts::threads_attachments::{
    attachment_extension_for_mime_type, attachment_max_bytes, attachment_max_count,
    attachment_size_label,
};
use rakazo_contracts::threads_message_blocks::MessageBlock;
use sqlx::PgPool;

use super::{ReadyComputer, RunComputerSpec, WorkspaceScope};
use crate::run_tools::reply::ToolError;

/// An attachment block reduced to what copying needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileBlockRef {
    pub artifact_id: String,
    pub mime_type: String,
    pub name: String,
}

/// One listed file (TS `MaterializedThreadFile`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedFile {
    pub name: String,
    pub mime_type: String,
    pub size: i64,
    pub path: String,
}

/// One artifact row the listings read (space-scoped).
struct ArtifactRow {
    name: String,
    mime_type: String,
    size: i64,
    storage_key: String,
}

/// The file and image blocks of a message (TS
/// `attachmentBlocks`).
pub fn attachment_blocks(blocks: &[MessageBlock]) -> Vec<FileBlockRef> {
    blocks
        .iter()
        .filter_map(|block| match block {
            MessageBlock::File {
                artifact_id,
                mime_type,
                name,
                ..
            }
            | MessageBlock::Image {
                artifact_id,
                mime_type,
                name,
                ..
            } => Some(FileBlockRef {
                artifact_id: artifact_id.clone(),
                mime_type: mime_type.clone(),
                name: name.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Where an attachment lands in the workspace (TS
/// `attachmentComputerPath`).
pub fn attachment_path(artifact_id: &str, mime_type: &str) -> String {
    format!(
        "attachments/{artifact_id}{}",
        attachment_extension_for_mime_type(mime_type)
    )
}

/// The listing metadata from blocks alone, without a
/// database look (image sizes read as zero here; the
/// database listings carry the real sizes).
pub fn listing_of(blocks: &[MessageBlock]) -> Vec<MaterializedFile> {
    blocks
        .iter()
        .filter_map(|block| match block {
            MessageBlock::File {
                artifact_id,
                mime_type,
                name,
                size,
            } => Some(MaterializedFile {
                name: name.clone(),
                mime_type: mime_type.clone(),
                size: *size,
                path: attachment_path(artifact_id, mime_type),
            }),
            MessageBlock::Image {
                artifact_id,
                mime_type,
                name,
                ..
            } => Some(MaterializedFile {
                name: name.clone(),
                mime_type: mime_type.clone(),
                size: 0,
                path: attachment_path(artifact_id, mime_type),
            }),
            _ => None,
        })
        .collect()
}

fn metadata(row: &ArtifactRow, artifact_id: &str) -> MaterializedFile {
    MaterializedFile {
        name: row.name.clone(),
        mime_type: row.mime_type.clone(),
        size: row.size,
        path: attachment_path(artifact_id, &row.mime_type),
    }
}

async fn attached_artifacts(
    pool: &PgPool,
    space_id: &str,
    refs: &[FileBlockRef],
) -> Result<HashMap<String, ArtifactRow>, ToolError> {
    if refs.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<String> = refs.iter().map(|r| r.artifact_id.clone()).collect();
    let rows: Vec<(String, String, String, i32, String)> = sqlx::query_as(
        r#"SELECT id, name, "mimeType", size, "storageKey"
           FROM artifacts WHERE id = ANY($1::text[]) AND "spaceId" = $2"#,
    )
    .bind(&ids)
    .bind(space_id)
    .fetch_all(pool)
    .await
    .map_err(|_| ToolError::Storage)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, mime_type, size, storage_key)| {
            (
                id,
                ArtifactRow {
                    name,
                    mime_type,
                    size: i64::from(size),
                    storage_key,
                },
            )
        })
        .collect())
}

/// Resolve the current turn's attachments to their
/// expected paths (T43-10, T43-12): a missing artifact
/// or an oversized one is an error naming the file.
pub async fn list_current(
    pool: &PgPool,
    space_id: &str,
    blocks: &[MessageBlock],
) -> Result<Vec<MaterializedFile>, ToolError> {
    let refs = attachment_blocks(blocks);
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let by_id = attached_artifacts(pool, space_id, &refs).await?;
    let limit = i64::try_from(attachment_max_bytes(None)).unwrap_or(i64::MAX);
    let mut listed = Vec::with_capacity(refs.len());
    for block in &refs {
        let Some(row) = by_id.get(&block.artifact_id) else {
            return Err(ToolError::Failed(format!(
                "Attached file is unavailable: {}",
                block.name
            )));
        };
        if row.size > limit {
            return Err(ToolError::Failed(format!(
                "Attached file exceeds the {} limit: {}",
                attachment_size_label(attachment_max_bytes(None)),
                row.name
            )));
        }
        listed.push(metadata(row, &block.artifact_id));
    }
    Ok(listed)
}

/// The newest attachments across the last `max_turns`
/// user turns (T43-11): each once, newest first.
pub fn recent_attachment_blocks(
    history: &[(Option<String>, String)],
    messages: &[(String, Vec<MessageBlock>)],
    skip_message_id: Option<&str>,
    max_turns: usize,
) -> Vec<FileBlockRef> {
    let by_id: HashMap<&str, &Vec<MessageBlock>> = messages
        .iter()
        .map(|(id, blocks)| (id.as_str(), blocks))
        .collect();
    let mut selected: Vec<FileBlockRef> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut turns = 0usize;
    for (id, role) in history.iter().rev() {
        if turns >= max_turns {
            break;
        }
        let Some(id) = id else { continue };
        if role != "user" || Some(id.as_str()) == skip_message_id {
            continue;
        }
        turns += 1;
        let Some(blocks) = by_id.get(id.as_str()) else {
            continue;
        };
        for block in attachment_blocks(blocks).into_iter().rev() {
            if seen.insert(block.artifact_id.clone()) {
                selected.push(block);
            }
        }
    }
    selected
}

/// List the recent files from rows alone (T43-11,
/// T43-12): missing or oversized ones drop out quietly.
pub async fn list_recent(
    pool: &PgPool,
    space_id: &str,
    history: &[(Option<String>, String)],
    messages: &[(String, Vec<MessageBlock>)],
    skip_message_id: Option<&str>,
    max_turns: usize,
) -> Result<Vec<MaterializedFile>, ToolError> {
    let refs = recent_attachment_blocks(history, messages, skip_message_id, max_turns);
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let by_id = attached_artifacts(pool, space_id, &refs).await?;
    let limit = i64::try_from(attachment_max_bytes(None)).unwrap_or(i64::MAX);
    let listed: Vec<MaterializedFile> = refs
        .iter()
        .filter_map(|block| {
            let row = by_id.get(&block.artifact_id)?;
            (row.size <= limit).then(|| metadata(row, &block.artifact_id))
        })
        .collect();
    Ok(listed
        .into_iter()
        .take(attachment_max_count(None))
        .collect())
}

fn file_line(file: &MaterializedFile) -> String {
    format!(
        "- {} ({}, {} bytes): {}",
        serde_json::to_string(&file.name).unwrap_or_default(),
        file.mime_type,
        file.size,
        serde_json::to_string(&file.path).unwrap_or_default()
    )
}

/// The prompt lines for the current turn's files
/// (T43-12): empty when there are none.
pub fn current_turn_instruction(files: &[MaterializedFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "Attachments will be copied to these paths when a tool needs the computer. If an image is visible directly in your input, answer from that image without starting the computer. Inspect files not visible in your input with file tools before answering questions about their contents:".to_owned(),
    ];
    lines.extend(files.iter().map(file_line));
    lines.join("\n")
}

/// The prompt lines for recent files (T43-12).
pub fn recent_instruction(files: &[MaterializedFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut lines =
        vec!["Files attached earlier in this conversation are also on your computer:".to_owned()];
    lines.extend(files.iter().map(file_line));
    lines.join("\n")
}

/// Normalize a workspace path (TS `normalizeWorkspacePath`):
/// backslashes read as slashes, leading slashes and `.`
/// segments drop, and `..` is refused.
pub fn normalize_workspace_path(value: &str) -> Result<String, String> {
    let normalized = value.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err("Path escapes the computer workspace".to_owned());
        }
        segments.push(segment);
    }
    Ok(segments.join("/"))
}

fn expand_home_prefix(value: &str) -> String {
    for prefix in ["~", "/home/rakazo"] {
        if value == prefix {
            return "/".to_owned();
        }
        if let Some(rest) = value.strip_prefix(prefix)
            && (rest.starts_with('/') || rest.starts_with('\\'))
        {
            return rest.to_owned();
        }
    }
    value.to_owned()
}

fn strip_virtual_workspace_root(value: &str) -> Option<String> {
    let portable = value.replace('\\', "/");
    if portable == "/" {
        return Some(String::new());
    }
    portable.strip_prefix('/').map(str::to_owned)
}

fn is_team_root_path(value: &str) -> bool {
    value == "shared"
        || value.starts_with("shared/")
        || value == "bots"
        || value.starts_with("bots/")
}

/// Where a bot's file lands (TS `resolveBotWorkspacePath`):
/// on a team computer under the bot's folder unless the
/// path already names a root.
pub fn resolve_bot_workspace_path(
    scope: WorkspaceScope,
    bot_id: &str,
    raw_path: &str,
) -> Result<String, String> {
    let requested = expand_home_prefix(raw_path);
    if !scope.is_team() {
        return Ok(requested);
    }
    let explicit = strip_virtual_workspace_root(&requested);
    let normalized = normalize_workspace_path(explicit.as_deref().unwrap_or(&requested))?;
    if explicit.is_some() || is_team_root_path(&normalized) {
        return Ok(normalized);
    }
    let bot_dir = rakazo_computers::layout::team_bot_workspace_directory(bot_id);
    Ok(if normalized.is_empty() {
        bot_dir
    } else {
        format!("{bot_dir}/{normalized}")
    })
}

fn adapter_for(spec: &RunComputerSpec, ready: &ReadyComputer) -> AdapterContext {
    let mut adapter = AdapterContext::new(
        format!("{}:computer", spec.run_id),
        spec.space_id.clone(),
        spec.user_id.clone(),
    );
    adapter.bot_id = Some(spec.bot_id.clone());
    adapter.run_id = Some(spec.run_id.clone());
    adapter.screen_lease_id = ready
        .lease
        .as_ref()
        .map(|lease| format!("{}:{}", lease.run_id, lease.fence));
    adapter.signal = spec.signal.clone();
    adapter
}

/// Copy blocks onto the started computer (T43-10/11):
/// with `preserve_existing` a copy already there stays.
/// A new copy marks the workspace dirty.
async fn materialize(
    spec: &RunComputerSpec,
    deps: &Arc<ComputerDeps>,
    ready: &ReadyComputer,
    refs: &[FileBlockRef],
    preserve_existing: bool,
    dirty: &AtomicBool,
) -> Result<Vec<MaterializedFile>, ToolError> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let by_id = attached_artifacts(&deps.pool, &spec.space_id, refs).await?;
    let adapter = adapter_for(spec, ready);
    let limit = attachment_max_bytes(None);
    let mut materialized = Vec::with_capacity(refs.len());
    for block in refs {
        let Some(row) = by_id.get(&block.artifact_id) else {
            return Err(ToolError::Failed(format!(
                "Attached file is unavailable: {}",
                block.name
            )));
        };
        let meta = metadata(row, &block.artifact_id);
        let workspace_path = resolve_bot_workspace_path(ready.scope, &spec.bot_id, &meta.path)
            .map_err(ToolError::Failed)?;
        let exists = preserve_existing
            && deps
                .sandbox
                .read_file(&ready.reference, &workspace_path, &adapter, None)
                .await
                .is_ok();
        if !exists {
            let bytes = spec
                .artifacts
                .read_bytes(
                    &deps.pool,
                    deps.ring.as_deref(),
                    &spec.space_id,
                    &row.storage_key,
                )
                .await
                .map_err(|_| ToolError::Storage)?;
            if bytes.len() > limit {
                return Err(ToolError::Failed(format!(
                    "Attached file exceeds the {} limit: {}",
                    attachment_size_label(limit),
                    row.name
                )));
            }
            dirty.store(true, Ordering::SeqCst);
            deps.sandbox
                .write_file(
                    &ready.reference,
                    PortableFile {
                        path: workspace_path,
                        content: bytes,
                        executable: false,
                    },
                    &adapter,
                )
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?;
        }
        materialized.push(meta);
    }
    Ok(materialized)
}

/// Copy the current turn's files (T43-10): every one,
/// errors reported.
pub async fn materialize_current(
    spec: &RunComputerSpec,
    deps: &Arc<ComputerDeps>,
    ready: &ReadyComputer,
    blocks: &[MessageBlock],
    dirty: &AtomicBool,
) -> Result<Vec<MaterializedFile>, ToolError> {
    let refs = attachment_blocks(blocks);
    materialize(spec, deps, ready, &refs, false, dirty).await
}

/// Copy earlier files (T43-11, T43-13): existing copies
/// stay, each failure logs and skips, and no copy marks
/// the workspace dirty unless the caller passes the cell
/// with copying enabled by using `materialize_earlier`.
pub async fn materialize_earlier(
    spec: &RunComputerSpec,
    deps: &Arc<ComputerDeps>,
    ready: &ReadyComputer,
    refs: &[FileBlockRef],
    limit: usize,
    dirty: &AtomicBool,
) -> Result<Vec<MaterializedFile>, ToolError> {
    let mut materialized = Vec::new();
    for block in refs {
        if materialized.len() >= limit {
            break;
        }
        match materialize(spec, deps, ready, std::slice::from_ref(block), true, dirty).await {
            Ok(mut files) => materialized.append(&mut files),
            Err(error) => {
                if spec.signal.is_aborted() {
                    return Err(ToolError::Failed(
                        rakazo_contracts::runs::COMPUTER_START_FAILED_ERROR.to_owned(),
                    ));
                }
                tracing::warn!(reason = %error, "earlier thread attachment was not copied to the computer");
            }
        }
    }
    Ok(materialized)
}

/// Copy the recent files at a start (T43-11): earlier
/// semantics without marking the workspace dirty, so a
/// throwaway cell absorbs the marks.
pub async fn materialize_recent(
    spec: &RunComputerSpec,
    deps: &Arc<ComputerDeps>,
    ready: &ReadyComputer,
    refs: &[FileBlockRef],
) -> Vec<MaterializedFile> {
    let sink = AtomicBool::new(false);
    materialize_earlier(spec, deps, ready, refs, usize::MAX, &sink)
        .await
        .unwrap_or_default()
}

/// Files history tools listed since the last computer
/// tool (T43-13): newest kept up to the limit, copies
/// already made are not queued again, a fresh machine
/// forgets its copies.
#[derive(Default)]
pub struct EarlierFileQueue {
    pending: Vec<FileBlockRef>,
    copied: HashSet<String>,
}

impl EarlierFileQueue {
    /// How many listed files wait at once (TS
    /// `EARLIER_FILES_PENDING`, one history response).
    pub const LIMIT: usize = rakazo_contracts::threads_history::HISTORY_ATTACHMENTS_PER_RESPONSE;

    pub fn add(&mut self, files: &[FileBlockRef]) {
        for file in files {
            if self.copied.contains(&file.artifact_id) {
                continue;
            }
            self.pending
                .retain(|queued| queued.artifact_id != file.artifact_id);
            self.pending.push(file.clone());
        }
        if self.pending.len() > Self::LIMIT {
            tracing::warn!("earlier files not copied: newer listings replaced them");
            let excess = self.pending.len() - Self::LIMIT;
            self.pending.drain(0..excess);
        }
    }

    pub fn take(&mut self) -> Vec<FileBlockRef> {
        std::mem::take(&mut self.pending)
    }

    /// Record which taken files reached the computer, by
    /// the paths the copy returned.
    pub fn copied_to(&mut self, taken: &[FileBlockRef], files: &[MaterializedFile]) {
        for block in taken {
            let path = attachment_path(&block.artifact_id, &block.mime_type);
            if files.iter().any(|file| file.path == path) {
                self.copied.insert(block.artifact_id.clone());
            }
        }
    }

    /// A newly started computer has none of the earlier copies.
    pub fn computer_started(&mut self) {
        self.copied.clear();
    }
}
