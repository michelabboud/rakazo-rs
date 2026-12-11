//! TS source: ~/projects/rakazo/packages/core/src/deployment/compose-update.ts
//!
//! Image-tag grammar, release selection, Compose argv construction and the
//! ordered update plan. These helpers live in `@rakazo/core` upstream; the
//! updater binary carries its own copy until a `deployment` module lands in
//! `crates/core` (recorded in this wave's unresolved list).
//!
//! Migrations are deliberately absent from the plan: the `api` service
//! depends on the one-shot `migrate` service, so a recreate already orders
//! them correctly.

use crate::errors::UpdaterError;
use crate::validation::{DEFAULT_UPDATE_REMOTE, normalize_update_branch};

/// The namespace the publish workflow pushes to; kept beside the image
/// constant it derives from.
#[allow(dead_code)]
pub const PUBLISHED_IMAGE_REPO: &str = "elie222/rakazo";
pub const OFFICIAL_SERVER_IMAGE: &str = concat!("ghcr.io/", "elie222/rakazo", "/app");
pub const LOCAL_IMAGE_TAG: &str = "local";
pub const DEFAULT_IMAGE_TAG: &str = LOCAL_IMAGE_TAG;
pub const IMAGE_TAG_ENV: &str = "RAKAZO_IMAGE_TAG";
pub const PREVIOUS_IMAGE_TAG_ENV: &str = "RAKAZO_IMAGE_TAG_PREVIOUS";
pub const DEFAULT_COMPOSE_PROJECT_NAME: &str = "rakazo-prod";
pub const COMPOSE_PROJECT_NAME_ENV: &str = "COMPOSE_PROJECT_NAME";
pub const COMPOSE_PROJECT_NAME_OVERRIDE_ENV: &str = "RAKAZO_COMPOSE_PROJECT_NAME";
pub const RECREATED_SERVICES: &[&str] = &["api", "worker", "web"];

fn is_image_tag(value: &str) -> bool {
    let mut chars = value.chars();
    let first = match chars.next() {
        Some(ch) => ch,
        None => return false,
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    value.chars().count() <= 128
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

pub fn is_valid_image_tag(tag: &str) -> bool {
    is_image_tag(tag)
}

fn is_image_name_segment(segment: &str) -> bool {
    // ^[a-z0-9]+(?:[._-][a-z0-9]+)*$
    if segment.is_empty() {
        return false;
    }
    let mut expect_alnum = true;
    for ch in segment.chars() {
        if expect_alnum {
            if !(ch.is_ascii_lowercase() || ch.is_ascii_digit()) {
                return false;
            }
            expect_alnum = false;
        } else if matches!(ch, '.' | '_' | '-') {
            expect_alnum = true;
        } else if !(ch.is_ascii_lowercase() || ch.is_ascii_digit()) {
            return false;
        }
    }
    !expect_alnum
}

fn is_image_host(host: &str) -> bool {
    // ^[a-z0-9]+(?:[.-][a-z0-9]+)*(?::[0-9]{1,5})?$
    let (host_part, port) = match host.rsplit_once(':') {
        Some((host_part, port))
            if (1..=5).contains(&port.len()) && port.chars().all(|ch| ch.is_ascii_digit()) =>
        {
            (host_part, true)
        }
        _ => (host, false),
    };
    let _ = port;
    if host_part.is_empty() {
        return false;
    }
    let mut expect_alnum = true;
    for ch in host_part.chars() {
        if expect_alnum {
            if !(ch.is_ascii_lowercase() || ch.is_ascii_digit()) {
                return false;
            }
            expect_alnum = false;
        } else if matches!(ch, '.' | '-') {
            expect_alnum = true;
        } else if !(ch.is_ascii_lowercase() || ch.is_ascii_digit()) {
            return false;
        }
    }
    !expect_alnum
}

pub fn is_valid_image_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 200 {
        return false;
    }
    let segments: Vec<&str> = name.split('/').collect();
    let first = segments.first().copied().unwrap_or("");
    let has_host = segments.len() > 1 && (first.contains('.') || first.contains(':'));
    if has_host && !is_image_host(first) {
        return false;
    }
    segments[(has_host as usize)..]
        .iter()
        .all(|segment| is_image_name_segment(segment))
}

pub fn is_valid_compose_project_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphanumeric())
        && name.chars().count() <= 64
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
}

pub fn resolve_compose_project_name(
    env: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    let injected = env
        .get(COMPOSE_PROJECT_NAME_ENV)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let override_value = env
        .get(COMPOSE_PROJECT_NAME_OVERRIDE_ENV)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let candidate = if injected.is_empty() {
        override_value
    } else {
        injected
    };
    if candidate.is_empty() {
        return Ok(DEFAULT_COMPOSE_PROJECT_NAME.to_string());
    }
    if !is_valid_compose_project_name(&candidate) {
        return Err(format!(
            "Refusing an unusable Compose project name: {candidate}"
        ));
    }
    Ok(candidate)
}

pub fn image_ref(name: &str, tag: &str) -> Result<String, String> {
    if !is_valid_image_name(name) {
        return Err(format!("Refusing an unusable image name: {name}"));
    }
    if !is_valid_image_tag(tag) {
        return Err(format!("Refusing an unusable image tag: {tag}"));
    }
    Ok(format!("{name}:{tag}"))
}

fn is_commit(value: &str) -> bool {
    (40..=64).contains(&value.chars().count())
        && value
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

pub fn fork_image_tag(commit: &str) -> Result<String, UpdaterError> {
    if !is_commit(commit) {
        return Err(UpdaterError::Internal(
            "A fork build needs a resolved commit to tag.".to_string(),
        ));
    }
    Ok(format!("local-{commit}"))
}

// Ported for parity with the TS core; the checkout-mode engine (a later
// wave) is its caller.
#[allow(dead_code)]
pub fn is_local_image_tag(tag: &str) -> bool {
    tag == LOCAL_IMAGE_TAG || tag.starts_with("local-")
}

/// The source-addressed per-commit tag the publish workflow pushes
/// (`sha-<full commit>`), matching the metadata action at length 40.
pub fn commit_image_tag(commit: &str) -> Result<String, UpdaterError> {
    if !is_commit(commit) {
        return Err(UpdaterError::Internal(
            "A commit tag needs a resolved commit.".to_string(),
        ));
    }
    Ok(format!("sha-{commit}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseTag {
    pub tag: String,
    pub major: String,
    pub minor: String,
    pub patch: String,
    pub prerelease: Option<String>,
}

pub fn parse_release_tag(tag: &str) -> Option<ReleaseTag> {
    let body = tag.strip_prefix('v')?;
    let (core, prerelease) = match body.split_once('-') {
        Some((core, pre)) => {
            if pre.is_empty()
                || !pre
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-'))
            {
                return None;
            }
            (core, Some(pre.to_string()))
        }
        None => (body, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    for part in [major, minor, patch] {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
    }
    Some(ReleaseTag {
        tag: tag.to_string(),
        major: major.to_string(),
        minor: minor.to_string(),
        patch: patch.to_string(),
        prerelease,
    })
}

fn compare_numeric_str(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    let a = if a.is_empty() { "0" } else { a };
    let b = if b.is_empty() { "0" } else { b };
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

pub fn compare_release_tags(a: &ReleaseTag, b: &ReleaseTag) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for ordering in [
        compare_numeric_str(&a.major, &b.major),
        compare_numeric_str(&a.minor, &b.minor),
        compare_numeric_str(&a.patch, &b.patch),
    ] {
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    match (&a.prerelease, &b.prerelease) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => x.cmp(y),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRelease {
    pub tag: String,
    pub commit: String,
}

/// Reads the source commit for each release. Annotated tags have two
/// `ls-remote` rows; the peeled `^{}` row wins.
pub fn parse_ls_remote_releases(stdout: &str) -> Vec<RemoteRelease> {
    let mut order: Vec<String> = Vec::new();
    let mut by_tag: std::collections::BTreeMap<String, (Option<String>, Option<String>)> =
        std::collections::BTreeMap::new();
    for line in stdout.split('\n') {
        let mut fields = line.trim().splitn(2, |ch: char| ch.is_whitespace());
        let commit = fields.next().unwrap_or("");
        let raw_ref = fields.next().unwrap_or("").trim();
        if !is_commit(commit) || !raw_ref.starts_with("refs/tags/") {
            continue;
        }
        let peeled = raw_ref.ends_with("^{}");
        let tag = raw_ref["refs/tags/".len()..]
            .strip_suffix("^{}")
            .unwrap_or(&raw_ref["refs/tags/".len()..]);
        if tag.is_empty() || !is_valid_image_tag(tag) {
            continue;
        }
        if !by_tag.contains_key(tag) {
            order.push(tag.to_string());
            by_tag.insert(tag.to_string(), (None, None));
        }
        let entry = by_tag.get_mut(tag).expect("inserted above");
        if peeled {
            entry.1 = Some(commit.to_string());
        } else {
            entry.0 = Some(commit.to_string());
        }
    }
    order
        .iter()
        .filter_map(|tag| {
            let (direct, peeled) = by_tag.get(tag)?;
            peeled
                .clone()
                .or_else(|| direct.clone())
                .map(|commit| RemoteRelease {
                    tag: tag.clone(),
                    commit,
                })
        })
        .collect()
}

/// The newest stable release. Pre-releases are skipped.
pub fn select_latest_release(releases: &[RemoteRelease]) -> Option<RemoteRelease> {
    let mut best: Option<(ReleaseTag, String)> = None;
    for candidate in releases {
        let Some(parsed) = parse_release_tag(&candidate.tag) else {
            continue;
        };
        if parsed.prerelease.is_some() {
            continue;
        }
        let replace = match &best {
            None => true,
            Some((current, _)) => {
                compare_release_tags(&parsed, current) == std::cmp::Ordering::Greater
            }
        };
        if replace {
            best = Some((parsed, candidate.commit.clone()));
        }
    }
    best.map(|(release, commit)| RemoteRelease {
        tag: release.tag,
        commit,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStrategy {
    Pull,
    Build,
}

impl UpdateStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            UpdateStrategy::Pull => "pull",
            UpdateStrategy::Build => "build",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrategyDecision {
    pub strategy: UpdateStrategy,
    pub reason: String,
}

/// Only the official repository has published images; a fork builds locally.
pub fn choose_update_strategy(official: bool) -> StrategyDecision {
    if official {
        StrategyDecision {
            strategy: UpdateStrategy::Pull,
            reason: "Official releases are published as images, so the update is a download and restart.".to_string(),
        }
    } else {
        StrategyDecision {
            strategy: UpdateStrategy::Build,
            reason: "A fork has no published images, so the server builds this update itself. Expect minutes, not seconds.".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ComposeTarget {
    pub compose_files: Vec<String>,
    pub env_files: Vec<String>,
    pub project_name: String,
    pub services: Vec<String>,
}

impl ComposeTarget {
    fn target_services(&self) -> Vec<String> {
        if self.services.is_empty() {
            RECREATED_SERVICES.iter().map(|s| s.to_string()).collect()
        } else {
            self.services.clone()
        }
    }

    fn base(&self) -> Result<Vec<String>, UpdaterError> {
        if !is_valid_compose_project_name(&self.project_name) {
            return Err(UpdaterError::Internal(format!(
                "Refusing an unusable Compose project name: {}",
                self.project_name
            )));
        }
        if self.compose_files.is_empty() {
            return Err(UpdaterError::Internal(
                "Refusing a Compose target with no Compose file.".to_string(),
            ));
        }
        let mut args = vec![
            "compose".to_string(),
            "-p".to_string(),
            self.project_name.clone(),
        ];
        for env_file in &self.env_files {
            args.push("--env-file".to_string());
            args.push(env_file.clone());
        }
        for compose_file in &self.compose_files {
            args.push("--file".to_string());
            args.push(compose_file.clone());
        }
        Ok(args)
    }

    pub fn pull_argv(&self) -> Result<ComposeInvocation, UpdaterError> {
        let mut args = self.base()?;
        args.push("pull".to_string());
        args.extend(self.target_services());
        Ok(ComposeInvocation {
            command: "docker".to_string(),
            args,
        })
    }

    pub fn up_argv(&self, build: bool) -> Result<ComposeInvocation, UpdaterError> {
        let mut args = self.base()?;
        args.extend(
            [
                "up",
                "--detach",
                "--wait",
                "--wait-timeout",
                "300",
                "--pull",
                "never",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.push(if build { "--build" } else { "--no-build" }.to_string());
        args.extend(self.target_services());
        Ok(ComposeInvocation {
            command: "docker".to_string(),
            args,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeInvocation {
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeUpdateStep {
    pub id: String,
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
}

pub struct ComposeUpdatePlanInput {
    pub strategy: UpdateStrategy,
    pub target: ComposeTarget,
    pub repo_url: Option<String>,
    pub branch: Option<String>,
    pub repoint_remote: bool,
}

/// Ordered work for one Compose update (migrations run inside the new `api`
/// container via the `migrate` service dependency; see module header).
pub fn compose_update_plan(
    input: ComposeUpdatePlanInput,
) -> Result<Vec<ComposeUpdateStep>, UpdaterError> {
    let mut steps = Vec::new();
    if input.strategy == UpdateStrategy::Build {
        let branch = input.branch.as_deref().unwrap_or("main");
        if input.repoint_remote
            && let Some(repo_url) = &input.repo_url
        {
            steps.push(ComposeUpdateStep {
                id: "remote".to_string(),
                label: "Point the checkout at the chosen repository".to_string(),
                command: "git".to_string(),
                args: vec![
                    "remote".to_string(),
                    "set-url".to_string(),
                    DEFAULT_UPDATE_REMOTE.to_string(),
                    repo_url.clone(),
                ],
            });
        }
        steps.push(ComposeUpdateStep {
            id: "fetch".to_string(),
            label: "Fetch the latest commits".to_string(),
            command: "git".to_string(),
            args: vec![
                "fetch".to_string(),
                DEFAULT_UPDATE_REMOTE.to_string(),
                branch.to_string(),
            ],
        });
        steps.push(ComposeUpdateStep {
            id: "checkout".to_string(),
            label: format!("Check out {branch}"),
            command: "git".to_string(),
            args: vec!["checkout".to_string(), branch.to_string()],
        });
        steps.push(ComposeUpdateStep {
            id: "merge".to_string(),
            label: "Fast-forward to the fetched commit".to_string(),
            command: "git".to_string(),
            args: vec![
                "merge".to_string(),
                "--ff-only".to_string(),
                format!("{DEFAULT_UPDATE_REMOTE}/{branch}"),
            ],
        });
        let up = input.target.up_argv(true)?;
        steps.push(ComposeUpdateStep {
            id: "recreate".to_string(),
            label: "Build the new images and recreate the services".to_string(),
            command: up.command,
            args: up.args,
        });
        return Ok(steps);
    }

    let pull = input.target.pull_argv()?;
    let up = input.target.up_argv(false)?;
    steps.push(ComposeUpdateStep {
        id: "pull".to_string(),
        label: "Download the new images".to_string(),
        command: pull.command,
        args: pull.args,
    });
    steps.push(ComposeUpdateStep {
        id: "recreate".to_string(),
        label: "Recreate the services".to_string(),
        command: up.command,
        args: up.args,
    });
    Ok(steps)
}

pub enum RollbackDecision {
    Tag(String),
    Error(String),
}

/// Rollback is "deploy the tag that was running before the last update".
pub fn rollback_target(current_tag: Option<&str>, previous_tag: Option<&str>) -> RollbackDecision {
    let Some(previous) = previous_tag else {
        return RollbackDecision::Error(
            "No previous image tag was recorded, so there is nothing to roll back to.".to_string(),
        );
    };
    if !is_valid_image_tag(previous) {
        return RollbackDecision::Error(
            "The recorded previous image tag is not a usable tag.".to_string(),
        );
    }
    if Some(previous) == current_tag {
        return RollbackDecision::Error(
            "The previous image tag is the one already running.".to_string(),
        );
    }
    RollbackDecision::Tag(previous.to_string())
}

pub fn git_status_argv() -> Vec<String> {
    [
        "--no-optional-locks",
        "-c",
        "core.autocrlf=true",
        "status",
        "--porcelain",
        "--untracked-files=no",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn git_worktree_content_diff_argv() -> Vec<String> {
    [
        "--no-optional-locks",
        "-c",
        "core.autocrlf=true",
        "diff",
        "--name-only",
        "--ignore-cr-at-eol",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn git_index_content_diff_argv() -> Vec<String> {
    [
        "--no-optional-locks",
        "-c",
        "core.autocrlf=true",
        "diff",
        "--cached",
        "--name-only",
        "--ignore-cr-at-eol",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn git_untracked_files_argv() -> Vec<String> {
    [
        "--no-optional-locks",
        "ls-files",
        "--others",
        "--exclude-standard",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn parse_git_name_only(stdout: &str) -> Vec<String> {
    stdout
        .split('\n')
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .map(|line| line.to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedDirtyDecision {
    pub dirty: bool,
    pub dirty_paths: Vec<String>,
}

/// Porcelain-only paths (CRLF noise) are dropped when the content diffs
/// could be read; when they could not, porcelain is the last word.
pub fn resolve_tracked_dirty_paths(
    porcelain_changed: &[String],
    content_changed: &[String],
    content_diff_ok: bool,
    untracked_paths: &[String],
) -> TrackedDirtyDecision {
    let mut combined: Vec<String> = Vec::new();
    if content_diff_ok {
        combined.extend(content_changed.iter().cloned());
    } else {
        combined.extend(porcelain_changed.iter().cloned());
    }
    combined.extend(untracked_paths.iter().cloned());
    let mut seen = std::collections::HashSet::new();
    let mut dirty_paths = Vec::new();
    for path in combined {
        if !path.is_empty() && seen.insert(path.clone()) {
            dirty_paths.push(path);
        }
    }
    TrackedDirtyDecision {
        dirty: !dirty_paths.is_empty(),
        dirty_paths,
    }
}

/// Put the worktree back on the pre-update branch and commit. `checkout -B`
/// restores a named branch; detached checkouts must use `--detach` so
/// recovery cannot attach to the update target branch.
pub fn restore_checkout_argv(
    from_branch: Option<&str>,
    from_commit: &str,
) -> Result<Vec<String>, UpdaterError> {
    if !crate::validation::is_git_commit(from_commit) {
        return Err(UpdaterError::Internal(
            "Checkout restore needs a resolved commit.".to_string(),
        ));
    }
    if let Some(branch) = from_branch
        && branch != "HEAD"
        && let Ok(branch) = normalize_update_branch(branch)
    {
        return Ok(vec![
            "checkout".to_string(),
            "-B".to_string(),
            branch,
            from_commit.to_string(),
        ]);
    }
    Ok(vec![
        "checkout".to_string(),
        "--detach".to_string(),
        from_commit.to_string(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> ComposeTarget {
        ComposeTarget {
            compose_files: vec!["/deploy/infra/compose/docker-compose.prod.yml".to_string()],
            env_files: vec!["/deploy/.env".to_string()],
            project_name: "rakazo-prod".to_string(),
            services: vec!["api".to_string(), "worker".to_string(), "web".to_string()],
        }
    }

    #[test]
    fn image_grammar_matches_the_ts_regexes() {
        assert!(is_valid_image_tag("v1.0.0"));
        assert!(is_valid_image_tag(&format!("sha-{}", "a".repeat(40))));
        assert!(!is_valid_image_tag("-rm"));
        assert!(!is_valid_image_tag(""));
        assert!(!is_valid_image_tag(&"a".repeat(129)));
        assert!(is_valid_image_name(OFFICIAL_SERVER_IMAGE));
        assert!(is_valid_image_name("ghcr.io/elie222/rakazo/app"));
        assert!(!is_valid_image_name("BAD NAME"));
        assert!(!is_valid_image_name("UPPER/repo"));
        assert_eq!(
            image_ref(OFFICIAL_SERVER_IMAGE, "v1.0.0").unwrap(),
            "ghcr.io/elie222/rakazo/app:v1.0.0"
        );
        assert!(image_ref(OFFICIAL_SERVER_IMAGE, "-rm").is_err());
        assert!(image_ref("BAD NAME", DEFAULT_IMAGE_TAG).is_err());
    }

    #[test]
    fn commit_tags_need_full_commits() {
        let commit = "a".repeat(40);
        assert_eq!(commit_image_tag(&commit).unwrap(), format!("sha-{commit}"));
        assert_eq!(fork_image_tag(&commit).unwrap(), format!("local-{commit}"));
        assert!(commit_image_tag("abc1234").is_err());
        assert!(is_local_image_tag("local"));
        assert!(is_local_image_tag(&fork_image_tag(&commit).unwrap()));
        assert!(!RECREATED_SERVICES.contains(&"updater"));
    }

    #[test]
    fn latest_stable_skips_prereleases_and_prefers_peeled() {
        let stdout = format!(
            "{}\trefs/tags/v1.0.0\n{}\trefs/tags/v1.1.0^{{}}\n{}\trefs/tags/v1.1.0\n{}\trefs/tags/v2.0.0-beta.1\n",
            "1".repeat(40),
            "3".repeat(40),
            "2".repeat(40),
            "4".repeat(40),
        );
        let releases = parse_ls_remote_releases(&stdout);
        let latest = select_latest_release(&releases).unwrap();
        assert_eq!(latest.tag, "v1.1.0");
        assert_eq!(latest.commit, "3".repeat(40)); // peeled row wins

        assert!(select_latest_release(&[]).is_none());
        let only_pre =
            parse_ls_remote_releases(&format!("{}\trefs/tags/v2.0.0-rc.1\n", "5".repeat(40)));
        assert!(select_latest_release(&only_pre).is_none());
    }

    #[test]
    fn pull_and_build_plans_carry_expected_steps() {
        let pull = compose_update_plan(ComposeUpdatePlanInput {
            strategy: UpdateStrategy::Pull,
            target: target(),
            repo_url: None,
            branch: None,
            repoint_remote: false,
        })
        .unwrap();
        assert_eq!(
            pull.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["pull", "recreate"]
        );
        assert!(pull[1].args.contains(&"--no-build".to_string()));
        assert!(pull[1].args.contains(&"--pull".to_string()));
        assert!(pull[0].args.contains(&"--file".to_string()));

        let build = compose_update_plan(ComposeUpdatePlanInput {
            strategy: UpdateStrategy::Build,
            target: target(),
            repo_url: Some("https://github.com/example/fork".to_string()),
            branch: Some("main".to_string()),
            repoint_remote: true,
        })
        .unwrap();
        assert_eq!(
            build.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["remote", "fetch", "checkout", "merge", "recreate"]
        );
        assert!(build[4].args.contains(&"--build".to_string()));
    }

    #[test]
    fn rollback_target_decisions() {
        assert!(matches!(
            rollback_target(Some("v1"), Some("v0")),
            RollbackDecision::Tag(tag) if tag == "v0"
        ));
        assert!(matches!(
            rollback_target(Some("v1"), None),
            RollbackDecision::Error(msg) if msg.contains("nothing to roll back")
        ));
        assert!(matches!(
            rollback_target(Some("v1"), Some("-bad")),
            RollbackDecision::Error(msg) if msg.contains("not a usable tag")
        ));
        assert!(matches!(
            rollback_target(Some("v1"), Some("v1")),
            RollbackDecision::Error(msg) if msg.contains("already running")
        ));
    }

    #[test]
    fn restore_argv_prefers_named_branch_else_detached() {
        let commit = "a".repeat(40);
        assert_eq!(
            restore_checkout_argv(Some("deploy"), &commit).unwrap(),
            vec!["checkout", "-B", "deploy", &commit]
        );
        assert_eq!(
            restore_checkout_argv(Some("HEAD"), &commit).unwrap(),
            vec!["checkout", "--detach", &commit]
        );
        assert_eq!(
            restore_checkout_argv(None, &commit).unwrap(),
            vec!["checkout", "--detach", &commit]
        );
        assert!(restore_checkout_argv(Some("deploy"), "nope").is_err());
    }

    #[test]
    fn dirty_resolution_drops_porcelain_only_noise() {
        let decision = resolve_tracked_dirty_paths(&["crlf-only.ts".to_string()], &[], true, &[]);
        assert!(!decision.dirty);
        let decision = resolve_tracked_dirty_paths(
            &["real.ts".to_string()],
            &[],
            false,
            &["new.ts".to_string()],
        );
        assert!(decision.dirty);
        assert_eq!(decision.dirty_paths, vec!["real.ts", "new.ts"]);
    }

    #[test]
    fn project_name_resolution_prefers_injected_then_override() {
        let env: std::collections::BTreeMap<String, String> = [
            ("COMPOSE_PROJECT_NAME", "stack-a"),
            ("RAKAZO_COMPOSE_PROJECT_NAME", "stack-b"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(resolve_compose_project_name(&env).unwrap(), "stack-a");
        assert_eq!(
            resolve_compose_project_name(&std::collections::BTreeMap::new()).unwrap(),
            DEFAULT_COMPOSE_PROJECT_NAME
        );
        let bad: std::collections::BTreeMap<String, String> = [("COMPOSE_PROJECT_NAME", "-nope")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert!(resolve_compose_project_name(&bad).is_err());
    }
}
