//! TOOL-40 acceptance: every case of TS
//! `home.test.ts`, `home-races.test.ts`, and
//! `workspace-save-policy.test.ts` carried over by name,
//! plus the plan extras. The TS race cases driven by
//! filesystem mock hooks (`beforeOpen`/`afterOpen`
//! swaps, the descriptor-failure injection, the
//! chmod spy) have no Rust equivalent hook and are not
//! ported: "rejects an opened file reached through a
//! swapped parent even after the parent is restored",
//! "pins the root during traversal and open" (3 phases ×
//! 2 components × 2 directories), "propagates directory
//! read and descendant resolution errors" (hook errors),
//! "only makes directories writable that are not"
//! (outcome kept), "stops at a directory swapped for a
//! link while it makes the tree writable" (guard kept,
//! swap dropped), and all of `home-races.test.ts`
//! ("rejects a file/parent/root replaced after
//! validation" × export/checkout/commit, "reads the held
//! safe file when its pathname changes after open",
//! "fails before reading when descriptor containment
//! cannot be established", the Windows descriptor case).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rakazo_computers::home::policy::{
    WORKSPACE_SAVE_LIMITS, is_tagged_cache_directory, should_skip_portable_workspace_file,
    workspace_save_find_command, workspace_save_limits_from_value,
};
use rakazo_computers::{
    ExportOptions, HomeError, HomeStore, LocalHomeStore, WorkspaceExportLimits,
};

struct TempDir(PathBuf);

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rakazo-home-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        force_remove(&self.0);
    }
}

/// Removes even read-only trees (the module-cache cases).
fn force_remove(path: &Path) {
    let Ok(info) = fs::symlink_metadata(path) else {
        return;
    };
    if info.file_type().is_symlink() || !info.is_dir() {
        let _ = fs::remove_file(path);
        return;
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            force_remove(&entry.path());
        }
    }
    let _ = fs::remove_dir_all(path);
}

fn write(path: &Path, content: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn fixture() -> (TempDir, LocalHomeStore, PathBuf) {
    let root = TempDir::new("test");
    let store = LocalHomeStore::new(root.path().to_path_buf());
    let home = store.path_for("bot-1").unwrap();
    fs::create_dir_all(&home).unwrap();
    (root, store, home)
}

async fn exported(
    store: &LocalHomeStore,
    directory: &str,
    opts: ExportOptions<'_>,
) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = store
        .export("bot-1", directory, opts)
        .await
        .unwrap()
        .into_iter()
        .map(|f| (f.path, String::from_utf8_lossy(&f.content).into_owned()))
        .collect();
    files.sort();
    files
}

fn skip_hidden() -> ExportOptions<'static> {
    ExportOptions {
        skip_hidden: true,
        ..ExportOptions::default()
    }
}

/// TS "excludes caches from commits without descending
/// into them (staged: false)".
#[tokio::test]
async fn commit_excludes_caches_unstaged() {
    let (root, store, _home) = fixture();
    let source = root.path().join("source");
    for name in [
        "project/node_modules/pkg/index.js",
        ".cache/uv/data",
        ".yarn/cache/pkg",
        "packages/core/keep.txt",
        ".yarn/patches/fix.patch",
        "debug.log",
    ] {
        write(&source.join(name), "ok");
    }
    store.commit_path("bot-1", &source).await.unwrap();
    let home = store.path_for("bot-1").unwrap();
    assert_eq!(
        fs::read_to_string(home.join("packages/core/keep.txt")).unwrap(),
        "ok"
    );
    assert_eq!(
        fs::read_to_string(home.join(".yarn/patches/fix.patch")).unwrap(),
        "ok"
    );
    for name in ["project/node_modules", ".cache", ".yarn/cache", "debug.log"] {
        assert!(
            fs::symlink_metadata(home.join(name)).is_err(),
            "{name} should be excluded"
        );
    }
    // Unstaged: the source keeps its excluded files.
    assert_eq!(
        fs::read_to_string(source.join(".cache/uv/data")).unwrap(),
        "ok"
    );
}

/// TS "excludes caches from commits without descending
/// into them (staged: true)".
#[tokio::test]
async fn commit_excludes_caches_staged() {
    let (_root, store, _home) = fixture();
    let staging = store.create_staging().await.unwrap();
    let source = staging.path().to_path_buf();
    for name in [
        "project/node_modules/pkg/index.js",
        ".cache/uv/data",
        ".yarn/cache/pkg",
        "packages/core/keep.txt",
        ".yarn/patches/fix.patch",
        "debug.log",
    ] {
        write(&source.join(name), "ok");
    }
    let revision = store.commit("bot-1", staging).await.unwrap();
    assert!(revision.starts_with("rev-"));
    let home = store.path_for("bot-1").unwrap();
    assert_eq!(
        fs::read_to_string(home.join("packages/core/keep.txt")).unwrap(),
        "ok"
    );
    for name in ["project/node_modules", ".cache", ".yarn/cache", "debug.log"] {
        assert!(
            fs::symlink_metadata(home.join(name)).is_err(),
            "{name} should be pruned from the staged move"
        );
    }
}

/// TS "keeps revision metadata external without reserving
/// a workspace file name".
#[tokio::test]
async fn revision_metadata_stays_external() {
    let (root, store, _home) = fixture();
    let source = root.path().join("checkpoint-source");
    write(&source.join("result.txt"), "durable");
    write(&source.join(".revision"), "belongs to the user");
    let revision = store.commit_path("bot-1", &source).await.unwrap();
    assert!(revision.starts_with("rev-"));
    assert!(!store.describe().revisions);
    let files = exported(&store, "", ExportOptions::default()).await;
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, [".revision", "result.txt"]);
    assert_eq!(
        store.local_revision("bot-1").unwrap().as_deref(),
        Some(revision.as_str())
    );
}

/// TS "rejects lexical traversal and sibling-prefix paths".
#[tokio::test]
async fn rejects_lexical_traversal() {
    let (root, store, _home) = fixture();
    write(&root.path().join("homes-other/secret"), "secret");
    let err = store
        .read_file("bot-1", "../../homes-other/secret", None)
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
    let err = store
        .read_file("bot-1", "../homes-other/secret", None)
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
}

/// TS "rejects oversized reads before loading their
/// contents" (plan extra 5: `FileTooLarge`).
#[tokio::test]
async fn rejects_oversized_reads() {
    let (_root, store, home) = fixture();
    write(&home.join("large.txt"), "12345");
    let err = store
        .read_file("bot-1", "large.txt", Some(4))
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::FileTooLarge(4)), "{err:?}");
}

/// TS "allows symlinks whose resolved target stays
/// inside the bot home".
#[tokio::test]
async fn allows_internal_symlinks() {
    let (_root, store, home) = fixture();
    write(&home.join("target.txt"), "before");
    symlink("target.txt", home.join("link.txt")).unwrap();
    assert_eq!(
        store.read_file("bot-1", "link.txt", None).await.unwrap(),
        b"before"
    );
    store
        .write_file("bot-1", "link.txt", b"after")
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(home.join("target.txt")).unwrap(), "after");
}

/// TS "allows directory symlinks that remain inside the
/// bot home".
#[tokio::test]
async fn allows_internal_directory_symlinks() {
    let (_root, store, home) = fixture();
    fs::create_dir_all(home.join("target-dir")).unwrap();
    symlink(home.join("target-dir"), home.join("linked-dir")).unwrap();
    store
        .write_file("bot-1", "linked-dir/result.txt", b"safe")
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(home.join("target-dir/result.txt")).unwrap(),
        "safe"
    );
    let listed = store.list("bot-1", "linked-dir").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, "linked-dir/result.txt");
    assert_eq!(listed[0].size, 4.0);
}

/// TS "rejects reads and writes through symlinks outside
/// the bot home".
#[tokio::test]
async fn rejects_external_symlink_reads_and_writes() {
    let (root, store, home) = fixture();
    let outside = root.path().join("outside.txt");
    write(&outside, "secret");
    symlink(&outside, home.join("escape.txt")).unwrap();
    let err = store
        .read_file("bot-1", "escape.txt", None)
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
    let err = store
        .write_file("bot-1", "escape.txt", b"changed")
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
}

/// TS "does not create directories through an external
/// symlink".
#[tokio::test]
async fn does_not_create_through_external_symlink() {
    let (root, store, home) = fixture();
    let outside = root.path().join("outside-dir");
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, home.join("escape-dir")).unwrap();
    let err = store
        .write_file("bot-1", "escape-dir/new/result.txt", b"changed")
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
    assert!(fs::symlink_metadata(outside.join("new/result.txt")).is_err());
}

/// TS "hides external symlinks from listings and exports".
#[tokio::test]
async fn hides_external_symlinks_from_list_and_export() {
    let (root, store, home) = fixture();
    write(&home.join("safe.txt"), "safe");
    write(&root.path().join("outside"), "secret");
    symlink(root.path().join("outside"), home.join("external")).unwrap();
    let listed = store.list("bot-1", "").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, "safe.txt");
    let files = exported(&store, "", ExportOptions::default()).await;
    assert_eq!(files, [("safe.txt".to_owned(), "safe".to_owned())]);
}

/// TS "exports a directory with containment checked
/// against the directory itself".
#[tokio::test]
async fn export_directory_containment_against_itself() {
    let (_root, store, home) = fixture();
    write(&home.join("bots/bot-a/notes/result.txt"), "mine");
    write(&home.join("bots/bot-b/secret.txt"), "other");
    symlink("../bot-b", home.join("bots/bot-a/peer-dir")).unwrap();
    symlink("../bot-b/secret.txt", home.join("bots/bot-a/peer-file")).unwrap();
    symlink("bot-b", home.join("bots/bot-c")).unwrap();
    symlink("notes/result.txt", home.join("bots/bot-a/latest.txt")).unwrap();
    let own = exported(&store, "bots/bot-a", ExportOptions::default()).await;
    let paths: Vec<&str> = own.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["latest.txt", "notes/result.txt"]);
    assert!(exported(&store, "bots/bot-c", ExportOptions::default())
        .await
        .is_empty());
    assert!(exported(&store, "bots/missing", ExportOptions::default())
        .await
        .is_empty());
    let err = store
        .export("bot-1", "../outside", ExportOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, HomeError::Escapes), "{err:?}");
}

/// TS "skips hidden top-level entries, also behind
/// visible links".
#[tokio::test]
async fn skips_hidden_top_level_entries() {
    let (_root, store, home) = fixture();
    write(&home.join(".bash_history"), "history");
    write(&home.join(".config/token"), "token");
    write(&home.join("project/.gitignore"), "dist");
    symlink(".bash_history", home.join("history.txt")).unwrap();
    symlink(".config/token", home.join("token.txt")).unwrap();
    symlink(".config", home.join("config")).unwrap();
    symlink(".gitignore", home.join("project/ignore.txt")).unwrap();
    let files = exported(&store, "", skip_hidden()).await;
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, ["project/.gitignore", "project/ignore.txt"]);
}

/// TS "exports only workspace files at or below the
/// requested byte limit".
#[tokio::test]
async fn exports_only_files_at_or_below_the_byte_limit() {
    let (_root, store, home) = fixture();
    write(&home.join("within.txt"), "1234");
    write(&home.join("over.txt"), "12345");
    let oversized = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = oversized.clone();
    let record = move |size: u64| seen.lock().unwrap().push(size);
    let opts = ExportOptions {
        max_file_bytes: Some(4),
        on_oversized: Some(&record),
        ..ExportOptions::default()
    };
    let files = exported(&store, "", opts).await;
    assert_eq!(files, [("within.txt".to_owned(), "1234".to_owned())]);
    assert_eq!(*oversized.lock().unwrap(), [5]);
}

/// TS "skips hidden top-level links to visible entries
/// without hiding their targets".
#[tokio::test]
async fn skips_hidden_links_without_hiding_targets() {
    let (_root, store, home) = fixture();
    write(&home.join("settings/theme.txt"), "dark");
    symlink("settings", home.join(".config")).unwrap();
    symlink("settings/theme.txt", home.join(".theme")).unwrap();
    let files = exported(&store, "", skip_hidden()).await;
    assert_eq!(files, [("settings/theme.txt".to_owned(), "dark".to_owned())]);
}

/// TS "fails an export whose directory cannot be read
/// instead of returning nothing" (skipped for root).
#[tokio::test]
async fn unreadable_export_directory_fails() {
    if libc_geteuid() == 0 {
        return;
    }
    let (_root, store, home) = fixture();
    write(&home.join("bots/bot-a/secret.txt"), "secret");
    fs::set_permissions(home.join("bots"), fs::Permissions::from_mode(0o000)).unwrap();
    let result = store
        .export("bot-1", "bots/bot-a", ExportOptions::default())
        .await;
    fs::set_permissions(home.join("bots"), fs::Permissions::from_mode(0o755)).unwrap();
    let err = result.unwrap_err();
    assert!(
        matches!(err, HomeError::Io(ref e) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{err:?}"
    );
}

#[allow(unsafe_code)]
fn libc_geteuid() -> u32 {
    unsafe { libc::geteuid() }
}

/// TS "rejects a workspace root or parent linked to %s".
#[tokio::test]
async fn rejects_linked_workspace_root_or_parent() {
    for target_kind in ["peer", "shared", "home", "outside"] {
        for component in ["bots/bot-a", "bots"] {
            let (root, store, home) = fixture();
            let target = match target_kind {
                "peer" => home.join("peer"),
                "shared" => home.join("shared"),
                "home" => home.clone(),
                _ => root.path().join("outside"),
            };
            write(&target.join("bot-a/secret.txt"), "secret");
            write(&target.join("secret.txt"), "secret");
            fs::create_dir_all(home.join(component).parent().unwrap()).unwrap();
            symlink(&target, home.join(component)).unwrap();
            assert!(
                exported(&store, "bots/bot-a", skip_hidden())
                    .await
                    .is_empty(),
                "{target_kind} linked at {component} must export nothing"
            );
        }
    }
}

/// TS "rejects a linked home or homes parent for %s".
#[tokio::test]
async fn rejects_linked_home_or_homes_parent() {
    for directory in ["", "bots/bot-a"] {
        for component in ["home", "homes"] {
            for target_kind in ["peer", "shared", "home", "outside"] {
                let (root, store, home) = fixture();
                let target = match (component, target_kind) {
                    ("home", "peer") => root.path().join("homes/bot-2"),
                    ("home", "shared") => root.path().join("shared"),
                    ("home", "home") => root.path().to_path_buf(),
                    ("home", _) => root.path().join("outside"),
                    (_, "peer") => root.path().join("peer-homes"),
                    (_, "shared") => root.path().join("shared"),
                    (_, "home") => root.path().to_path_buf(),
                    (_, _) => root.path().join("outside"),
                };
                let linked = if component == "home" {
                    home.clone()
                } else {
                    home.parent().unwrap().to_path_buf()
                };
                let target_home = if component == "home" {
                    target.clone()
                } else {
                    target.join("bot-1")
                };
                write(&target_home.join("bots/bot-a/secret.txt"), "secret");
                write(&target_home.join("secret.txt"), "secret");
                force_remove(&linked);
                symlink(&target, &linked).unwrap();
                assert!(
                    exported(&store, directory, skip_hidden()).await.is_empty(),
                    "{target_kind} {component} linked ({directory}) must export nothing"
                );
            }
        }
    }
}

/// TS "exports nothing for a missing root (%s)".
#[tokio::test]
async fn exports_nothing_for_missing_root() {
    for directory in ["", "bots/bot-a"] {
        let (_root, store, home) = fixture();
        assert!(exported(&store, directory, skip_hidden()).await.is_empty());
        force_remove(&home);
        assert!(exported(&store, directory, skip_hidden()).await.is_empty());
    }
}

/// TS "exports nothing for dangling and looping workspace
/// roots and parents".
#[tokio::test]
async fn exports_nothing_for_dangling_and_looping_roots() {
    for component in ["bots/bot-a", "bots"] {
        for target in ["missing", component.rsplit('/').next().unwrap()] {
            let (_root, store, home) = fixture();
            fs::create_dir_all(home.join(component).parent().unwrap()).unwrap();
            symlink(target, home.join(component)).unwrap();
            assert!(exported(&store, "bots/bot-a", skip_hidden()).await.is_empty());
        }
    }
}

/// TS "rejects a looping home for %s".
#[tokio::test]
async fn rejects_looping_home() {
    for directory in ["", "bots/bot-a"] {
        let (_root, store, home) = fixture();
        force_remove(&home);
        symlink("bot-1", &home).unwrap();
        assert!(exported(&store, directory, skip_hidden()).await.is_empty());
    }
}

/// TS "does not rewalk root aliases for %s".
#[tokio::test]
async fn does_not_rewalk_root_aliases() {
    for directory in ["", "bots/bot-a"] {
        let (_root, store, home) = fixture();
        let root = home.join(directory);
        write(&root.join(".config/token"), "secret");
        write(&root.join(".bash_history"), "secret");
        write(&root.join("mine.txt"), "mine");
        write(&root.parent().unwrap().join("sibling.txt"), "secret");
        symlink(".", root.join("a-self")).unwrap();
        symlink("..", root.join("b-parent")).unwrap();
        symlink(&home, root.join("c-home")).unwrap();
        assert_eq!(
            exported(&store, directory, skip_hidden()).await,
            [("mine.txt".to_owned(), "mine".to_owned())]
        );
    }
}

/// TS "visits visible directory aliases once (%s)".
#[tokio::test]
async fn visits_visible_directory_aliases_once() {
    for link in ["a-link", "z-link"] {
        let (_root, store, home) = fixture();
        write(&home.join("middle/.gitignore"), "dist");
        symlink("middle", home.join(link)).unwrap();
        symlink("middle", home.join(".hidden")).unwrap();
        let files = exported(&store, "", skip_hidden()).await;
        assert_eq!(files.len(), 1, "{link}");
        assert_eq!(files[0].1, "dist");
    }
}

/// TS "lists a folder another request creates at the same
/// moment" (outcome: listing a missing folder creates and
/// lists it empty).
#[tokio::test]
async fn lists_a_folder_created_at_the_same_moment() {
    let (_root, store, home) = fixture();
    let listed = store.list("bot-1", "shared").await.unwrap();
    assert!(listed.is_empty());
    assert!(home.join("shared").is_dir());
}

/// TS "still refuses a dangling link where a folder would
/// be made".
#[tokio::test]
async fn refuses_dangling_link_where_a_folder_would_be_made() {
    let (root, store, home) = fixture();
    symlink(root.path().join("outside"), home.join("shared")).unwrap();
    let err = store.list("bot-1", "shared").await.unwrap_err();
    assert!(
        matches!(err, HomeError::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound),
        "{err:?}"
    );
    assert!(fs::symlink_metadata(root.path().join("outside")).is_err());
}

/// TS "skips hidden names before resolving their targets"
/// (outcome: a dangling hidden link does not disturb the
/// export).
#[tokio::test]
async fn skips_hidden_names_before_resolving() {
    let (_root, store, home) = fixture();
    write(&home.join("mine.txt"), "mine");
    symlink("mine.txt", home.join(".hidden")).unwrap();
    assert_eq!(
        exported(&store, "", skip_hidden()).await,
        [("mine.txt".to_owned(), "mine".to_owned())]
    );
}

/// TS "exports and copies internal links, bytes, empty
/// directories, and file modes".
#[tokio::test]
async fn exports_and_copies_links_bytes_empty_dirs_and_modes() {
    let (root, store, home) = fixture();
    let bytes = [0u8, 255, 127, 10];
    fs::create_dir_all(home.join("nested/empty")).unwrap();
    write(&home.join("nested/run"), bytes);
    fs::set_permissions(home.join("nested/run"), fs::Permissions::from_mode(0o750)).unwrap();
    symlink("nested/run", home.join("linked")).unwrap();
    symlink(&home, home.join("nested/loop")).unwrap();

    let files = store
        .export("bot-1", "", ExportOptions::default())
        .await
        .unwrap();
    let mut paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["linked", "nested/run"]);
    for file in &files {
        assert_eq!(file.content, bytes);
        assert!(file.executable, "{} should be executable", file.path);
    }
    let dest = root.path().join("checkout");
    store.checkout("bot-1", &dest).await.unwrap();
    assert_eq!(fs::read(dest.join("linked")).unwrap(), bytes);
    assert!(dest.join("nested/empty").is_dir());
    let mode = fs::metadata(dest.join("nested/run"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o750);
    store.commit_path("bot-2", &dest).await.unwrap();
    assert_eq!(
        fs::read(store.path_for("bot-2").unwrap().join("nested/run")).unwrap(),
        bytes
    );
}

/// Go makes module directories 0555 and their files 0444.
fn seed_module_cache(dir: &Path, outside: &Path) {
    let module = dir.join("go/pkg/mod/example.com/m@v1.0.0");
    fs::create_dir_all(&module).unwrap();
    write(&module.join("go.mod"), "module example.com/m\n");
    symlink(outside, module.join("outside")).unwrap();
    fs::set_permissions(module.join("go.mod"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&module, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(module.parent().unwrap(), fs::Permissions::from_mode(0o555)).unwrap();
}

/// TS "removes the cache when deleting the computer".
#[tokio::test]
async fn removes_module_cache_when_deleting_the_computer() {
    let (root, store, _home) = fixture();
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
    for dir in ["bot-1", "bot-1.previous"] {
        seed_module_cache(&root.path().join("homes").join(dir), &outside);
    }
    store.remove("bot-1").await.unwrap();
    for dir in ["bot-1", "bot-1.previous"] {
        assert!(
            fs::symlink_metadata(root.path().join("homes").join(dir)).is_err(),
            "{dir} should be gone"
        );
    }
    let mode = fs::metadata(&outside).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
}

/// TS "removes the cache when deleting it through another
/// store" (`removeAgentHome`).
#[tokio::test]
async fn removes_module_cache_through_remove_agent_home() {
    let (root, _store, _home) = fixture();
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
    seed_module_cache(&root.path().join("homes/bot-1"), &outside);
    rakazo_computers::remove_agent_home_at(root.path(), "bot-1").unwrap();
    assert!(fs::symlink_metadata(root.path().join("homes/bot-1")).is_err());
    let mode = fs::metadata(&outside).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
}

/// TS "removes the cache when removing a Team bot's folder".
#[tokio::test]
async fn removes_module_cache_when_removing_a_team_bots_folder() {
    let (root, store, _home) = fixture();
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
    seed_module_cache(&root.path().join("homes/bot-1/bots/gone"), &outside);
    let removed = store
        .remove_folders("bot-1", "bots", &["gone".to_owned()])
        .await
        .unwrap();
    assert!(removed);
    assert!(fs::symlink_metadata(root.path().join("homes/bot-1/bots/gone")).is_err());
    let mode = fs::metadata(&outside).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o555);
}

/// TS "replaces a home that holds the module cache"
/// (an interrupted save's previous copy included).
#[tokio::test]
async fn replaces_a_home_holding_the_module_cache() {
    let (root, store, home) = fixture();
    seed_module_cache(&PathBuf::from(format!("{}.previous", home.display())), root.path());
    seed_module_cache(&home, root.path());
    let source = root.path().join("source");
    write(&source.join("new.txt"), "new");
    store.commit_path("bot-1", &source).await.unwrap();
    assert_eq!(fs::read_to_string(home.join("new.txt")).unwrap(), "new");
    assert!(fs::symlink_metadata(format!("{}.previous", home.display())).is_err());
}

/// Plan extra 1: a folder written with the TypeScript
/// layout is read with the same revision marker.
#[test]
fn reads_a_typescript_layout_home() {
    let (root, store, home) = fixture();
    write(&home.join("notes.txt"), "from ts");
    let revisions = root.path().join("home-revisions");
    fs::create_dir_all(&revisions).unwrap();
    fs::write(revisions.join("bot-1.txt"), "rev-1700000000000-abcd1234").unwrap();
    assert_eq!(
        store.local_revision("bot-1").unwrap().as_deref(),
        Some("rev-1700000000000-abcd1234")
    );
}

/// Plan extra 2: killed between the two renames — the
/// old home is back at the next access.
#[tokio::test]
async fn interrupted_commit_recovers_the_previous_home() {
    let (_root, store, home) = fixture();
    force_remove(&home);
    let previous = PathBuf::from(format!("{}.previous", home.display()));
    write(&previous.join("kept.txt"), "kept");
    let files = exported(&store, "", ExportOptions::default()).await;
    assert_eq!(files, [("kept.txt".to_owned(), "kept".to_owned())]);
    assert!(home.is_dir());
}

/// TS "prunes %s directories at any depth".
#[test]
fn policy_prunes_directories_at_any_depth() {
    for name in [
        ".cache",
        ".npm",
        ".pnpm-store",
        ".local/share/pnpm/store",
        ".yarn/cache",
        "node_modules",
        ".venv",
        "__pycache__",
        ".next",
        ".turbo",
    ] {
        for prefix in ["", "project/nested/"] {
            let path = format!("{prefix}{name}");
            assert!(should_skip_portable_workspace_file(&path, true), "{path} dir");
            assert!(
                should_skip_portable_workspace_file(&format!("{path}/huge/data"), false),
                "{path} below"
            );
            assert!(
                !should_skip_portable_workspace_file(&path, false),
                "{path} as file"
            );
        }
    }
}

/// TS "prunes go/pkg/mod only at the home root".
#[test]
fn policy_prunes_go_pkg_mod_only_at_root() {
    assert!(should_skip_portable_workspace_file("go/pkg/mod", true));
    assert!(should_skip_portable_workspace_file(
        "go/pkg/mod/example.com/m@v1.0.0/go.mod",
        false
    ));
    assert!(!should_skip_portable_workspace_file("go/pkg/mod", false));
    assert!(!should_skip_portable_workspace_file("project/go/pkg/mod", true));
    assert!(!should_skip_portable_workspace_file(
        "project/go/pkg/mod/file.go",
        false
    ));
}

/// TS "excludes %s only as a regular file".
#[test]
fn policy_file_rules_only_match_files() {
    for name in ["core", "core.123", "debug.log", "nested/output.log"] {
        assert!(should_skip_portable_workspace_file(name, false), "{name}");
        assert!(!should_skip_portable_workspace_file(name, true), "{name} dir");
        assert!(
            !should_skip_portable_workspace_file(&format!("{name}/notes.txt"), false),
            "{name}/notes.txt"
        );
    }
}

/// TS "keeps %s".
#[test]
fn policy_keeps_listed_paths() {
    for name in [
        "packages/core/notes.txt",
        "core.txt",
        "core.abc",
        "a.log.txt",
        ".yarn/patches/fix.patch",
        ".yarn/releases/yarn.cjs",
        "project/Cache/data",
        "project/lock",
        "project/WidevineCdm/notes.txt",
    ] {
        assert!(!should_skip_portable_workspace_file(name, false), "{name}");
        assert!(!should_skip_portable_workspace_file(name, true), "{name} dir");
    }
}

/// TS "retains the existing browser profile name matching".
#[test]
fn policy_retains_browser_profile_matching() {
    for name in ["Cache", "Code Cache", "WidevineCdm"] {
        assert!(should_skip_portable_workspace_file(
            &format!(".browser-profiles/chromium/{name}"),
            true
        ));
        assert!(should_skip_portable_workspace_file(
            &format!(".browser-profiles/chromium/{name}/data"),
            false
        ));
    }
    for name in ["SingletonLock", "lock", ".parentlock", "BrowserMetrics"] {
        assert!(should_skip_portable_workspace_file(
            &format!(".browser-profiles/chromium/{name}"),
            false
        ));
    }
    assert!(!should_skip_portable_workspace_file(
        ".browser-profiles/chromium/Default/Cookies",
        false
    ));
}

const CACHE_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by a build tool\n";

/// TS "recognizes only a tag that starts with the
/// signature".
#[test]
fn tagged_cache_directory_recognition() {
    let root = TempDir::new("cachedir");
    let scratch = root.path();
    let check = |dir: &str, content: Option<&str>| -> bool {
        let path = scratch.join(dir);
        fs::create_dir_all(&path).unwrap();
        if let Some(content) = content {
            fs::write(path.join("CACHEDIR.TAG"), content).unwrap();
        }
        is_tagged_cache_directory(&path)
    };
    assert!(check("tagged", Some(CACHE_TAG)));
    assert!(!check("unsigned", Some("my notes")));
    assert!(!check("short", Some(&CACHE_TAG[..20])));
    assert!(!check("missing", None));
    assert!(!check("oversized", Some(&format!("{CACHE_TAG}{}", "x".repeat(1024)))));
    let linked = scratch.join("linked");
    fs::create_dir_all(&linked).unwrap();
    symlink(
        scratch.join("tagged/CACHEDIR.TAG"),
        linked.join("CACHEDIR.TAG"),
    )
    .unwrap();
    assert!(!is_tagged_cache_directory(&linked));
    let pipe = scratch.join("pipe");
    fs::create_dir_all(&pipe).unwrap();
    let status = std::process::Command::new("mkfifo")
        .arg(pipe.join("CACHEDIR.TAG"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!is_tagged_cache_directory(&pipe));
}

/// TS "reads the byte limit from WORKSPACE_SAVE_MAX_GB
/// and keeps the file limit".
#[test]
fn save_limits_from_env_values() {
    assert_eq!(
        workspace_save_limits_from_value(None).unwrap(),
        WORKSPACE_SAVE_LIMITS
    );
    assert_eq!(
        workspace_save_limits_from_value(Some("  ")).unwrap(),
        WORKSPACE_SAVE_LIMITS
    );
    assert_eq!(
        workspace_save_limits_from_value(Some("20")).unwrap(),
        WorkspaceExportLimits {
            max_bytes: 20 * 1024 * 1024 * 1024,
            max_files: 1_000_000,
        }
    );
    assert_eq!(
        workspace_save_limits_from_value(Some(" 0.5 ")).unwrap().max_bytes,
        1024 * 1024 * 1024 / 2
    );
}

/// TS "accepts 100 GiB, the most a saved home can be read
/// back at, and rejects more".
#[test]
fn save_limits_accept_100_gib_reject_more() {
    assert_eq!(
        workspace_save_limits_from_value(Some("100")).unwrap().max_bytes,
        100 * 1024 * 1024 * 1024
    );
    let err = workspace_save_limits_from_value(Some("101")).unwrap_err();
    assert!(err.to_string().contains("between 0 and 100"), "{err}");
}

/// TS "rejects the save limit %s, naming the setting".
#[test]
fn save_limits_reject_invalid_values() {
    for value in ["0", "0.0", "-5", "abc", "5GB", "1e3", "NaN", "Infinity", "9007199254740991"] {
        let err = workspace_save_limits_from_value(Some(value)).unwrap_err();
        assert!(
            err.to_string().contains("WORKSPACE_SAVE_MAX_GB"),
            "{value}: {err}"
        );
    }
}

/// Plan extra 3: two commits at once — the later one wins
/// whole.
#[tokio::test]
async fn concurrent_commits_the_later_one_wins_whole() {
    let (root, store, _home) = fixture();
    let source_a = root.path().join("source-a");
    let source_b = root.path().join("source-b");
    write(&source_a.join("who.txt"), "a");
    write(&source_a.join("only-a.txt"), "a");
    write(&source_b.join("who.txt"), "b");
    write(&source_b.join("only-b.txt"), "b");
    let store = Arc::new(store);
    let (first, second) = tokio::join!(
        store.commit_path("bot-1", &source_a),
        store.commit_path("bot-1", &source_b),
    );
    first.unwrap();
    second.unwrap();
    let files = exported(&store, "", ExportOptions::default()).await;
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    let who = files.iter().find(|(p, _)| p == "who.txt").unwrap().1.clone();
    assert!(
        (paths == ["only-a.txt", "who.txt"] && who == "a")
            || (paths == ["only-b.txt", "who.txt"] && who == "b"),
        "home must be one whole commit, got {paths:?} who={who}"
    );
}

fn gnu_find_available() -> bool {
    match std::process::Command::new("find").arg("--version").output() {
        Ok(out) => {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("GNU")
        }
        Err(_) => false,
    }
}

/// TS "prints regular files and prunes excluded
/// directories for %s" (Kubernetes, Boat, Railway, Boxd
/// actions), over `workspaceSaveFindCommand`.
#[test]
fn find_command_prints_and_prunes() {
    if !gnu_find_available() {
        return;
    }
    let root = TempDir::new("find");
    let scratch = root.path();
    let home = scratch.join("home with 'quotes'");
    let mut kept: Vec<String> = [
        "notes.txt",
        "café/notes.txt",
        "nested/with space/new\nline.txt",
        "packages/core/notes.txt",
        "debug.log/notes.txt",
        ".yarn/patches/fix.patch",
        ".browser-profiles/chromium/Default/Cookies",
        "project/Cache/data",
        "untagged/CACHEDIR.TAG",
        "untagged/data",
        // A tag in the home itself never prunes the home.
        "CACHEDIR.TAG",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let pruned = [
        ".cache",
        "project/node_modules",
        "project/.yarn/cache",
        ".browser-profiles/chromium/Default/Code Cache",
        "rust/target",
        "café/cache",
        "odd [dir]*?/target",
    ];
    let excluded: Vec<String> = pruned
        .iter()
        .map(|dir| format!("{dir}/unvisited/data"))
        .chain([
            "nested/debug.log".to_owned(),
            "nested/core.123".to_owned(),
            ".browser-profiles/chromium/SingletonLock".to_owned(),
        ])
        .collect();
    for name in kept.iter().chain(excluded.iter()) {
        let content = if name == "CACHEDIR.TAG" { CACHE_TAG } else { "data" };
        let target = home.join(name);
        write(&target, content);
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    }
    for dir in ["rust/target", "café/cache", "odd [dir]*?/target"] {
        write(&home.join(dir).join("CACHEDIR.TAG"), CACHE_TAG);
    }
    // The signature counts only at the start of the tag,
    // as the in-process walkers read it.
    write(
        &home.join("untagged/CACHEDIR.TAG"),
        format!("note\n{CACHE_TAG}"),
    );
    // Without the glob escaping, "odd [dir]*?/target"
    // would also match this one.
    write(&home.join("odd d!/target/kept.txt"), "data");
    fs::set_permissions(
        home.join("odd d!/target/kept.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    kept.push("odd d!/target/kept.txt".to_owned());
    symlink("notes.txt", home.join("linked")).unwrap();
    let is_root = unsafe { libc::geteuid() } == 0;
    if !is_root {
        for dir in pruned {
            fs::set_permissions(
                home.join(dir).join("unvisited"),
                fs::Permissions::from_mode(0o000),
            )
            .unwrap();
        }
    }
    let mut sorted_kept = kept.clone();
    sorted_kept.sort();
    for (action, fields) in [
        ("-printf '%P\\0'", 1usize),
        ("-fprintf \"$2.sizes\" '%s\\n' -printf '%p\\0'", 1),
        ("-print0", 1),
        ("-printf '%P\\0%m\\0%s\\0'", 3),
    ] {
        let script = format!(
            "cd \"$1\" && {} {action}",
            workspace_save_find_command()
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .arg("workspace-save-test")
            .arg(&home)
            .arg(scratch.join("out"))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "action {action} stderr"
        );
        assert!(out.status.success(), "action {action} status");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let records: Vec<&str> = stdout.split('\0').collect();
        let records = &records[..records.len().saturating_sub(1)];
        let mut names: Vec<String> = records
            .iter()
            .enumerate()
            .filter(|(index, _)| index % fields == 0)
            .map(|(_, name)| name.strip_prefix("./").unwrap_or(name).to_owned())
            .collect();
        names.sort();
        assert_eq!(names, sorted_kept, "action {action}");
        if fields == 3 {
            let modes: Vec<&str> = records
                .iter()
                .enumerate()
                .filter(|(index, _)| index % fields == 1)
                .map(|(_, record)| *record)
                .collect();
            assert!(modes.iter().all(|mode| *mode == "600"), "{modes:?}");
        }
        if action.contains("-fprintf") {
            let sizes = fs::read_to_string(scratch.join("out.sizes")).unwrap();
            assert_eq!(sizes.trim().split('\n').count(), kept.len());
        }
    }
    if !is_root {
        for dir in pruned {
            let _ = fs::set_permissions(
                home.join(dir).join("unvisited"),
                fs::Permissions::from_mode(0o700),
            );
        }
    }
}

/// TS "keeps the arguments bounded and saves the tagged
/// directories past the cap".
#[test]
fn find_command_keeps_arguments_bounded_past_the_tag_cap() {
    if !gnu_find_available() {
        return;
    }
    let root = TempDir::new("find-many");
    let home = root.path().to_path_buf();
    let count = 3_000usize;
    for i in 0..count {
        let dir = home
            .join(format!("{}{}", i, "a".repeat(250)))
            .join("b".repeat(250))
            .join("c".repeat(250));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), CACHE_TAG).unwrap();
    }
    let script = format!("cd \"$1\" && {} -print", workspace_save_find_command());
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .arg("many-tags")
        .arg(&home)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let tags = stdout
        .trim()
        .split('\n')
        .filter(|name| name.ends_with("/CACHEDIR.TAG"))
        .count();
    assert_eq!(tags, count - 1000);
}
