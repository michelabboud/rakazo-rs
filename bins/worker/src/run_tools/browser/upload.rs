//! Upload paths for `browser_act` (TOOL-19
//! T19-8): files only from the bot's folder and
//! the shared folder, after the workspace path
//! rules (TOOL-16). A path outside them is the
//! call's own mistake, settled before anything
//! runs.

use rakazo_core::workspace_paths::WorkspaceScope;

/// The trusted upload roots for one scope (TS
/// `uploadRoots`): a team computer confines
/// uploads to the bot's folder and `shared`; a
/// private computer's helper already confines
/// them to its home folder.
pub fn upload_roots(scope: &WorkspaceScope) -> Option<Vec<String>> {
    if !scope.is_team() {
        return None;
    }
    let bot_directory = scope.team_bot_directory().ok()?;
    Some(vec![bot_directory, "shared".to_owned()])
}

/// Map each requested path to its computer path
/// (TS `resolveUploadPath`). The error text is
/// the workspace path error's own words.
pub fn resolve_uploads(scope: &WorkspaceScope, paths: &[String]) -> Result<Vec<String>, String> {
    paths
        .iter()
        .map(|path| {
            scope
                .resolve_upload(path)
                .map_err(|error| error.to_string())
        })
        .collect()
}
