//! TS sources:
//! - ~/projects/rakazo/.github/workflows/publish-server-image.yml (matrix)
//! - ~/projects/rakazo/.github/actions/publish-image/action.yml (tags)
//!
//! Tag-to-image build-plan derivation (workflow F1). Pure planning only:
//! given a git ref, commit SHA, and `owner/name` repository, this derives
//! the three published images (app / updater / computer), their
//! Dockerfile and context, per-architecture native runners, the tags the
//! publish step applies to the combined manifest, and whether the legacy
//! mirror image receives the same tags. Building, scanning, attesting,
//! and pushing stay in the GitHub workflow; nothing here runs Docker.

/// One architecture leg of an image build. Each arch builds natively on
/// its own runner and pushes by digest only (no QEMU emulation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchLeg {
    pub arch: &'static str,
    pub runner: &'static str,
    pub platform: String,
}

/// One image in the publish matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePlan {
    pub name: &'static str,
    pub dockerfile: &'static str,
    pub context: &'static str,
    /// `ghcr.io/<lowercased owner/name>/<name>` — image names must be
    /// lowercase even when the repository owner or name is not.
    pub image: String,
    pub legs: Vec<ArchLeg>,
    /// Only the app image receives `GIT_SHA=<full sha>` so `/health` can
    /// report the exact source commit.
    pub git_sha_build_arg: bool,
    /// Only the app image is published with OCI mediatypes and zstd
    /// layers; the other images keep the default compression.
    pub oci_zstd: bool,
    /// Only the app image is checked for shipped credentials before any
    /// tag points at it.
    pub credential_scan: bool,
    /// Legacy personal-account mirror, present only for main pushes and
    /// `v*` tags on the canonical repository.
    pub mirror_image: Option<String>,
}

/// The derived build plan for one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPlan {
    pub images: Vec<ImagePlan>,
    /// Tags applied to every image's combined manifest, in publish order.
    pub tags: Vec<String>,
    /// Pull-request validation builds push nothing: no provenance, no
    /// SBOM, no tags beyond the local `sha-` validation tag.
    pub publish: bool,
}

/// Errors that keep a plan from being derived at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPlanError {
    /// The commit SHA is not 40 lowercase-or-uppercase hex characters;
    /// `sha-` tags and `GIT_SHA` need the full commit.
    InvalidSha(String),
}

impl std::fmt::Display for BuildPlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildPlanError::InvalidSha(sha) => {
                write!(f, "commit SHA must be 40 hex characters: {sha}")
            }
        }
    }
}

impl std::error::Error for BuildPlanError {}

/// Matrix rows from publish-server-image.yml: name, Dockerfile, context.
const MATRIX: [(&str, &str, &str); 3] = [
    ("app", "infra/compose/Dockerfile", "."),
    ("updater", "infra/updater/Dockerfile", "."),
    (
        "computer",
        "infra/sandboxes/computer/Dockerfile",
        "infra/sandboxes/computer",
    ),
];

/// The repository whose main pushes and `v*` tags also mirror to the
/// legacy personal GHCR namespace installs made before the move pull.
const CANONICAL_REPO: &str = "rakazobot/rakazo";
const LEGACY_MIRROR_REPO: &str = "ghcr.io/elie222/rakazo";

fn arch_legs() -> Vec<ArchLeg> {
    vec![
        ArchLeg {
            arch: "amd64",
            runner: "ubuntu-latest",
            platform: "linux/amd64".to_owned(),
        },
        ArchLeg {
            arch: "arm64",
            runner: "ubuntu-24.04-arm",
            platform: "linux/arm64".to_owned(),
        },
    ]
}

/// Parses `vMAJOR.MINOR.PATCH` with an optional `-prerelease` suffix into
/// its parts. Returns `None` for anything else (a non-`v*` tag publishes
/// only its `sha-` tag, exactly as docker/metadata-action does).
fn parse_version_tag(tag: &str) -> Option<(u64, u64, u64, bool)> {
    let rest = tag.strip_prefix('v')?;
    let (stable, prerelease) = match rest.split_once('-') {
        Some((stable, suffix)) if !suffix.is_empty() => (stable, true),
        Some(_) => return None,
        None => (rest, false),
    };
    let mut parts = stable.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, prerelease))
}

/// The tags the publish step applies for a ref, mirroring
/// publish-image/action.yml: full semver always on a version tag,
/// `vMAJOR.MINOR` only for stable tags, `latest` only for stable `v*`
/// tags, `edge` only on main, and `sha-<full commit>` on every publish.
fn image_tags(git_ref: &str, sha: &str) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(tag) = git_ref.strip_prefix("refs/tags/")
        && let Some((major, minor, _, prerelease)) = parse_version_tag(tag)
    {
        tags.push(tag.to_owned());
        if !prerelease {
            tags.push(format!("v{major}.{minor}"));
        }
    }
    tags.push(format!("sha-{sha}"));
    if git_ref == "refs/heads/main" {
        tags.push("edge".to_owned());
    }
    let is_stable_tag = git_ref
        .strip_prefix("refs/tags/")
        .and_then(parse_version_tag)
        .is_some_and(|(_, _, _, prerelease)| !prerelease);
    if is_stable_tag {
        tags.push("latest".to_owned());
    }
    tags
}

/// Derives the full build plan. `git_ref` is a full ref such as
/// `refs/tags/v1.2.3`, `refs/heads/main`, or a pull-request merge ref;
/// `is_pull_request` selects the validate-only shape (no publish).
/// `repo` is `owner/name` in its original case.
pub fn build_plan(
    git_ref: &str,
    sha: &str,
    repo: &str,
    is_pull_request: bool,
) -> Result<BuildPlan, BuildPlanError> {
    if sha.len() != 40 || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(BuildPlanError::InvalidSha(sha.to_owned()));
    }
    let base = format!("ghcr.io/{}/", repo.to_lowercase());
    let mirror_base = if repo == CANONICAL_REPO
        && (git_ref == "refs/heads/main" || git_ref.starts_with("refs/tags/v"))
    {
        Some(format!("{LEGACY_MIRROR_REPO}/"))
    } else {
        None
    };
    let is_app = |name: &str| name == "app";
    let images = MATRIX
        .iter()
        .map(|(name, dockerfile, context)| ImagePlan {
            name,
            dockerfile,
            context,
            image: format!("{base}{name}"),
            legs: arch_legs(),
            git_sha_build_arg: is_app(name),
            oci_zstd: is_app(name),
            credential_scan: is_app(name),
            mirror_image: mirror_base.as_ref().map(|prefix| format!("{prefix}{name}")),
        })
        .collect();
    Ok(BuildPlan {
        images,
        tags: if is_pull_request {
            vec![format!("sha-{sha}")]
        } else {
            image_tags(git_ref, sha)
        },
        publish: !is_pull_request,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const CANONICAL: &str = "rakazobot/rakazo";

    fn image<'a>(plan: &'a BuildPlan, name: &str) -> &'a ImagePlan {
        plan.images.iter().find(|img| img.name == name).unwrap()
    }

    #[test]
    fn stable_tag_plan_matches_publish_workflow() {
        let plan = build_plan("refs/tags/v1.2.3", SHA, CANONICAL, false).unwrap();
        assert!(plan.publish);
        assert_eq!(
            plan.tags,
            vec![
                "v1.2.3".to_owned(),
                "v1.2".to_owned(),
                format!("sha-{SHA}"),
                "latest".to_owned(),
            ]
        );
        assert_eq!(plan.images.len(), 3);

        let app = image(&plan, "app");
        assert_eq!(app.image, "ghcr.io/rakazobot/rakazo/app");
        assert_eq!(app.dockerfile, "infra/compose/Dockerfile");
        assert_eq!(app.context, ".");
        assert!(app.git_sha_build_arg && app.oci_zstd && app.credential_scan);
        assert_eq!(
            app.mirror_image.as_deref(),
            Some("ghcr.io/elie222/rakazo/app")
        );

        let updater = image(&plan, "updater");
        assert_eq!(updater.dockerfile, "infra/updater/Dockerfile");
        assert!(!updater.git_sha_build_arg && !updater.oci_zstd && !updater.credential_scan);

        let computer = image(&plan, "computer");
        assert_eq!(computer.dockerfile, "infra/sandboxes/computer/Dockerfile");
        assert_eq!(computer.context, "infra/sandboxes/computer");
        assert_eq!(
            computer.mirror_image.as_deref(),
            Some("ghcr.io/elie222/rakazo/computer")
        );

        // Native per-arch runners, digest-only legs.
        assert_eq!(
            app.legs
                .iter()
                .map(|leg| (leg.arch, leg.runner, leg.platform.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("amd64", "ubuntu-latest", "linux/amd64"),
                ("arm64", "ubuntu-24.04-arm", "linux/arm64"),
            ]
        );
    }

    #[test]
    fn prerelease_tag_gets_no_minor_or_latest_tag() {
        let plan = build_plan("refs/tags/v1.2.3-rc.1", SHA, CANONICAL, false).unwrap();
        assert_eq!(
            plan.tags,
            vec!["v1.2.3-rc.1".to_owned(), format!("sha-{SHA}")]
        );
        // A v* tag still mirrors on the canonical repository.
        assert!(image(&plan, "app").mirror_image.is_some());
    }

    #[test]
    fn main_push_gets_edge_and_sha_tags() {
        let plan = build_plan("refs/heads/main", SHA, CANONICAL, false).unwrap();
        assert_eq!(plan.tags, vec![format!("sha-{SHA}"), "edge".to_owned()]);
        assert!(image(&plan, "app").mirror_image.is_some());
    }

    #[test]
    fn fork_and_other_refs_never_mirror() {
        let fork_tag = build_plan("refs/tags/v1.2.3", SHA, "somefork/rakazo", false).unwrap();
        assert!(fork_tag.images.iter().all(|img| img.mirror_image.is_none()));

        let feature = build_plan("refs/heads/feat/x", SHA, CANONICAL, false).unwrap();
        assert_eq!(feature.tags, vec![format!("sha-{SHA}")]);
        assert!(feature.images.iter().all(|img| img.mirror_image.is_none()));

        let plain_tag = build_plan("refs/tags/nightly-2026", SHA, CANONICAL, false).unwrap();
        assert_eq!(plain_tag.tags, vec![format!("sha-{SHA}")]);
        assert!(
            plain_tag
                .images
                .iter()
                .all(|img| img.mirror_image.is_none())
        );
    }

    #[test]
    fn pull_request_plan_validates_only() {
        let plan = build_plan("refs/pull/42/merge", SHA, CANONICAL, true).unwrap();
        assert!(!plan.publish);
        assert_eq!(plan.tags, vec![format!("sha-{SHA}")]);
    }

    #[test]
    fn repository_case_is_lowercased_for_images_only() {
        let plan = build_plan("refs/tags/v0.1.0", SHA, "RakaZoBot/RakaZo", false).unwrap();
        assert_eq!(image(&plan, "app").image, "ghcr.io/rakazobot/rakazo/app");
        // The mirror gate compares the repository exactly, as the
        // workflow expression does, so mixed case does not mirror.
        assert!(image(&plan, "app").mirror_image.is_none());
    }

    #[test]
    fn malformed_sha_is_refused() {
        for bad in ["", "abc123", "0123456789abcdef0123456789abcdef0123456g"] {
            assert_eq!(
                build_plan("refs/tags/v1.2.3", bad, CANONICAL, false),
                Err(BuildPlanError::InvalidSha(bad.to_owned()))
            );
        }
    }
}
