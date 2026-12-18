//! Watched-path resolution against a bot computer's folder
//! (MEM-26 V1; the runtime half is MEM-20's `readComputer`).
//! TS sources: `resolveWatchPath` and `watchFolder` in
//! `routine-watch.ts`, `teamBotWorkspaceDirectory` and
//! `normalizeWorkspacePath` in `computer-support.ts`, and
//! `parseComputerMode` in db `computers.ts`. The worker keeps
//! its own copies for the check itself; this module is the
//! save-time half both the API validation agrees with.

/// TS `WORKSPACE` in `routine-watch.ts`.
pub const WATCH_WORKSPACE: &str = "/home/rakazo";

/// The refusal a team path outside the bot's folder earns, at
/// save time and at check time alike.
pub const WATCH_PATH_REFUSAL: &str = "The watched path must stay inside the bot's folder.";

/// TS `ComputerMode`: a shared team computer, or the member's
/// own dedicated one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WatchComputerMode {
    Team,
    Dedicated,
}

/// TS `parseComputerMode`: `team` and `dedicated` pass through,
/// `member` means dedicated, anything else is unknown.
pub fn parse_watch_computer_mode(scope: &str) -> Result<WatchComputerMode, String> {
    match scope {
        "team" => Ok(WatchComputerMode::Team),
        "dedicated" | "member" => Ok(WatchComputerMode::Dedicated),
        _ => Err(format!("Unknown computer scope: {scope}")),
    }
}

/// TS `normalizeWorkspacePath`: `\` becomes `/`, leading slashes
/// and `.` segments drop, and a `..` segment can leave, so it
/// is refused.
pub fn normalize_workspace_path(value: &str) -> Result<String, String> {
    let normalized = value.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.contains(&"..") {
        return Err("Path escapes the computer workspace".to_owned());
    }
    Ok(segments.join("/"))
}

/// TS `teamBotWorkspaceDirectory`: `bots/<normalized bot id>`.
pub fn team_bot_workspace_directory(bot_id: &str) -> Result<String, String> {
    let normalized = normalize_workspace_path(bot_id)?;
    if normalized.is_empty() {
        Ok("bots".to_owned())
    } else {
        Ok(format!("bots/{normalized}"))
    }
}

/// TS `watchFolder`: where a bot's relative paths start.
pub fn watch_folder(mode: WatchComputerMode, bot_id: &str) -> Result<String, String> {
    match mode {
        WatchComputerMode::Team => {
            Ok(format!("{WATCH_WORKSPACE}/{}", team_bot_workspace_directory(bot_id)?))
        }
        WatchComputerMode::Dedicated => Ok(WATCH_WORKSPACE.to_owned()),
    }
}

fn normalize_absolute(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}

/// TS `resolveWatchPath`: resolve inside the bot's folder; on a
/// team computer a path that lands outside it is refused,
/// absolute paths included.
pub fn resolve_watch_path(
    mode: WatchComputerMode,
    bot_id: &str,
    path: &str,
) -> Result<String, String> {
    let folder = watch_folder(mode, bot_id)?;
    let resolved = if path.starts_with('/') {
        normalize_absolute(path)
    } else {
        normalize_absolute(&format!("{folder}/{path}"))
    };
    if mode == WatchComputerMode::Team
        && resolved != folder
        && !resolved.starts_with(&format!("{folder}/"))
    {
        return Err(WATCH_PATH_REFUSAL.to_owned());
    }
    Ok(resolved)
}

/// The save-time half of TS `validateRoutineWatch` for `files`
/// watches: every path must resolve inside the folder. Returns
/// the refusal text, or the unknown-scope error.
pub fn watch_paths_refusal(
    scope: &str,
    bot_id: &str,
    paths: &[String],
) -> Result<Option<String>, String> {
    let mode = parse_watch_computer_mode(scope)?;
    for path in paths {
        if let Err(refusal) = resolve_watch_path(mode, bot_id, path) {
            return Ok(Some(refusal));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_paths_stay_in_the_bot_folder() {
        let mode = WatchComputerMode::Team;
        assert_eq!(
            resolve_watch_path(mode, "bot1", "notes/today.md").unwrap(),
            "/home/rakazo/bots/bot1/notes/today.md"
        );
        assert_eq!(
            resolve_watch_path(mode, "bot1", "../other").unwrap_err(),
            WATCH_PATH_REFUSAL
        );
        assert_eq!(
            resolve_watch_path(mode, "bot1", "/home/rakazo/bots/bot2/x").unwrap_err(),
            WATCH_PATH_REFUSAL
        );
        assert_eq!(
            resolve_watch_path(mode, "bot1", "/home/rakazo/bots/bot1/x").unwrap(),
            "/home/rakazo/bots/bot1/x"
        );
    }

    #[test]
    fn dedicated_paths_may_leave() {
        let mode = parse_watch_computer_mode("member").unwrap();
        assert_eq!(mode, WatchComputerMode::Dedicated);
        assert_eq!(
            resolve_watch_path(mode, "bot1", "../other").unwrap(),
            "/home/other"
        );
        assert!(parse_watch_computer_mode("team").is_ok());
        assert_eq!(
            parse_watch_computer_mode("weird").unwrap_err(),
            "Unknown computer scope: weird"
        );
    }
}
