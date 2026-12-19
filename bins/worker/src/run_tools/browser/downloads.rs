//! Where a page's downloads land and how their
//! paths are shown (TOOL-19 T19-9): the folder
//! in the computer's home the helper saves to,
//! and the bot's own path for a file there.

use rakazo_core::workspace_paths::WorkspaceScope;
use serde_json::Value;

/// The downloads folder for one computer scope.
#[derive(Clone)]
pub struct Downloads {
    folder: String,
    scope: WorkspaceScope,
}

impl Downloads {
    /// The folder in the computer's home (TS
    /// `resolveBotWorkspacePath(mode, bot, "Downloads")`).
    pub fn new(scope: &WorkspaceScope) -> Self {
        Self {
            folder: scope
                .resolve("Downloads")
                .unwrap_or_else(|_| "Downloads".to_owned()),
            scope: scope.clone(),
        }
    }

    /// The folder path the helper saves into.
    pub fn folder(&self) -> &str {
        &self.folder
    }

    /// The bot's own path for a stored file (TS
    /// `displayBotWorkspacePath(mode, bot, "Downloads", path)`).
    pub fn bot_path(&self, stored: &str) -> String {
        self.scope
            .display("Downloads", stored)
            .unwrap_or_else(|_| stored.to_owned())
    }
}

/// Rewrite a result's download paths to the
/// bot's own (TS `withBotPaths`): entries without
/// a string path pass through as they are.
pub fn with_bot_paths(result: &mut Value, downloads: &Downloads) {
    let Some(files) = result.get_mut("downloads").and_then(Value::as_array_mut) else {
        return;
    };
    for file in files.iter_mut() {
        let stored = file.get("path").and_then(Value::as_str).map(str::to_owned);
        if let Some(stored) = stored {
            let shown = downloads.bot_path(&stored);
            file["path"] = Value::String(shown);
        }
    }
}
