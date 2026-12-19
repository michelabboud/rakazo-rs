//! TOOL-41 acceptance 1-3: every case of TS
//! `home-archive.test.ts` carried over. The TS module
//! cannot run here (its `node_modules` tree is pruned), so
//! the expected archive bytes are hand-built from the
//! format beside the code, exactly as the TS test builds
//! its unpack inputs; pack output is asserted byte for
//! byte against them, and unpacking them is asserted to
//! give the same trees the TS cases expect.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rakazo_computers::home::archive::{
    ArchiveSource, DEFAULT_HOME_ARCHIVE_LIMITS, HomeArchiveLimits, check_home_archive,
    is_archive_path_on, pack_home, unpack_home,
};
use rakazo_computers::home::policy::WORKSPACE_SAVE_LIMITS;
use rakazo_computers::{HomeError, WorkspaceExportLimits};

struct TempDir(PathBuf);

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rakazo-archive-{tag}-{}-{n}", std::process::id()));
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
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
}

/// Every file under a directory with its contents (TS
/// `tree`): directories appear as `name/`.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = fs::read_dir(root.join(prefix))
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                out.insert(format!("{relative}/"), String::new());
                walk(root, &relative, out);
            } else {
                out.insert(
                    relative.clone(),
                    fs::read_to_string(root.join(&relative)).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn pack(root: &Path, limits: HomeArchiveLimits, save: WorkspaceExportLimits) -> Vec<u8> {
    let mut bytes = Vec::new();
    pack_home(root, limits, save, &mut |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })
    .unwrap();
    bytes
}

/// One chunk source over fixed bytes, in the given slice
/// size (1 to exercise the reader's refill).
struct Chunks {
    bytes: Vec<u8>,
    pos: usize,
    size: usize,
}

impl ArchiveSource for Chunks {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HomeError> {
        if self.pos >= self.bytes.len() {
            return Ok(None);
        }
        let end = (self.pos + self.size).min(self.bytes.len());
        let chunk = self.bytes[self.pos..end].to_vec();
        self.pos = end;
        Ok(Some(chunk))
    }
}

fn whole(bytes: Vec<u8>) -> Chunks {
    Chunks {
        bytes,
        pos: 0,
        size: usize::MAX,
    }
}

fn sliced(bytes: Vec<u8>, size: usize) -> Chunks {
    Chunks {
        bytes,
        pos: 0,
        size,
    }
}

/// Hand-built archive entries (TS test `entry`).
fn entry(kind: u8, name: &str, content: Option<&str>, mode: u16) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend_from_slice(&(name.len() as u16).to_be_bytes());
    out.extend_from_slice(name.as_bytes());
    if let Some(content) = content {
        out.extend_from_slice(&mode.to_be_bytes());
        out.extend_from_slice(&(content.len() as u64).to_be_bytes());
        out.extend_from_slice(content.as_bytes());
    }
    out
}

fn entry_dir(name: &str) -> Vec<u8> {
    entry(1, name, None, 0)
}

fn entry_file(name: &str, content: &str) -> Vec<u8> {
    entry(2, name, Some(content), 0o600)
}

fn archive(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"RKZH\x01".to_vec();
    for entry in entries {
        out.extend_from_slice(entry);
    }
    out.push(0);
    out
}

fn expected(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn round_trips_files_empty_directories_hidden_files_and_permissions() {
    let source = TempDir::new("roundtrip-src");
    fs::create_dir_all(source.path().join(".browser-profiles/default")).unwrap();
    fs::create_dir_all(source.path().join("empty")).unwrap();
    write(
        source.path(),
        ".browser-profiles/default/Cookies",
        "session",
    );
    write(source.path(), "notes.txt", "hello");
    write(source.path(), "run.sh", "#!/bin/sh\n");
    fs::set_permissions(
        source.path().join("run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    let bytes = pack(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WORKSPACE_SAVE_LIMITS,
    );
    let dest = TempDir::new("roundtrip-dst");
    let home = dest.path().join("home");
    fs::create_dir_all(&home).unwrap();
    // One-byte chunks: the reader refills across every boundary.
    unpack_home(&mut sliced(bytes, 1), &home, DEFAULT_HOME_ARCHIVE_LIMITS).unwrap();

    assert_eq!(tree(&home), tree(source.path()));
    assert_eq!(
        fs::metadata(home.join("run.sh")).unwrap().mode() & 0o777,
        0o755
    );
}

#[test]
fn pack_is_byte_exact_and_hand_built_bytes_unpack() {
    let source = TempDir::new("exact-src");
    write(source.path(), "b.txt", "B");
    write(source.path(), "a/x.txt", "X");
    fs::set_permissions(
        source.path().join("a/x.txt"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    fs::set_permissions(
        source.path().join("b.txt"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::create_dir_all(source.path().join("empty")).unwrap();

    // Sorted per directory, directories before their contents.
    let expected_bytes = archive(&[
        entry_dir("a"),
        entry(2, "a/x.txt", Some("X"), 0o640),
        entry_file("b.txt", "B"),
        entry_dir("empty"),
    ]);

    let packed = pack(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WORKSPACE_SAVE_LIMITS,
    );
    assert_eq!(packed, expected_bytes);

    // The hand-built bytes unpack to the same tree.
    let dest = TempDir::new("exact-dst");
    unpack_home(
        &mut whole(expected_bytes),
        dest.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
    .unwrap();
    assert_eq!(tree(dest.path()), tree(source.path()));
    assert_eq!(
        fs::metadata(dest.path().join("a/x.txt")).unwrap().mode() & 0o777,
        0o640
    );
}

#[test]
fn packs_only_durable_files_and_leaves_excluded_files_on_the_live_home() {
    let source = TempDir::new("durable-src");
    for name in [
        "node_modules/lib/index.js",
        ".cache/uv/data",
        ".yarn/cache/archive",
        "packages/core/notes.txt",
        ".browser-profiles/chromium/Cache/data",
        ".browser-profiles/chromium/Default/Cookies",
        "run.log",
        "core.123",
    ] {
        write(source.path(), name, "ok");
    }
    let before = tree(source.path());
    let dest = TempDir::new("durable-dst");

    let bytes = pack(
        source.path(),
        HomeArchiveLimits {
            max_bytes: 4,
            max_entries: 10,
        },
        WORKSPACE_SAVE_LIMITS,
    );
    unpack_home(&mut whole(bytes), dest.path(), DEFAULT_HOME_ARCHIVE_LIMITS).unwrap();

    assert_eq!(
        tree(dest.path()),
        expected(&[
            (".browser-profiles/", ""),
            (".browser-profiles/chromium/", ""),
            (".browser-profiles/chromium/Default/", ""),
            (".browser-profiles/chromium/Default/Cookies", "ok"),
            (".yarn/", ""),
            ("packages/", ""),
            ("packages/core/", ""),
            ("packages/core/notes.txt", "ok"),
        ])
    );
    assert_eq!(tree(source.path()), before);
}

#[test]
fn leaves_out_directories_tagged_as_caches() {
    let source = TempDir::new("tagged-src");
    write(source.path(), "app/src/main.rs", "fn main() {}");
    write(
        source.path(),
        "app/target/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55",
    );
    write(source.path(), "app/target/debug/app", "binary");
    write(source.path(), "notes/CACHEDIR.TAG", "not a tag");
    let dest = TempDir::new("tagged-dst");

    let bytes = pack(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WORKSPACE_SAVE_LIMITS,
    );
    unpack_home(&mut whole(bytes), dest.path(), DEFAULT_HOME_ARCHIVE_LIMITS).unwrap();

    assert_eq!(
        tree(dest.path()),
        expected(&[
            ("app/", ""),
            ("app/src/", ""),
            ("app/src/main.rs", "fn main() {}"),
            ("notes/", ""),
            ("notes/CACHEDIR.TAG", "not a tag"),
        ])
    );
}

#[test]
fn ignores_excluded_entries_in_older_archives_when_restoring() {
    let dest = TempDir::new("older-dst");
    unpack_home(
        &mut whole(archive(&[
            entry_dir("node_modules"),
            entry_file("node_modules/lib.js", "cache"),
            entry_file("core.123", "dump"),
            entry_file("keep", "ok"),
        ])),
        dest.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
    .unwrap();
    assert_eq!(tree(dest.path()), expected(&[("keep", "ok")]));
}

#[test]
fn copies_links_that_stay_in_the_home_and_leaves_out_the_rest() {
    let outside = TempDir::new("links-outside");
    write(outside.path(), "secret.txt", "host secret");
    let source = TempDir::new("links-src");
    write(source.path(), "real.txt", "inside");
    symlink(
        source.path().join("real.txt"),
        source.path().join("inside-link"),
    )
    .unwrap();
    symlink(
        outside.path().join("secret.txt"),
        source.path().join("escape-link"),
    )
    .unwrap();
    symlink(outside.path(), source.path().join("escape-dir")).unwrap();
    symlink("..", source.path().join("parent")).unwrap();
    // A fifo: opening it must not block, and it is left out.
    let fifo = source.path().join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let dest = TempDir::new("links-dst");
    let home = dest.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let bytes = pack(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WORKSPACE_SAVE_LIMITS,
    );
    unpack_home(
        &mut whole(bytes.clone()),
        &home,
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
    .unwrap();

    assert_eq!(
        tree(&home),
        expected(&[("inside-link", "inside"), ("real.txt", "inside")])
    );
    assert!(!bytes.windows(11).any(|w| w == b"host secret"));
}

fn running_as_root() -> bool {
    // The unreadable-file case cannot bite root (TS skips it
    // there too).
    fs::read_to_string("/proc/self/status")
        .map(|status| {
            status
                .lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .map(|uid| uid == "0")
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

#[test]
fn fails_instead_of_leaving_out_a_file_it_cannot_read() {
    if running_as_root() {
        return;
    }
    let source = TempDir::new("unreadable-src");
    write(source.path(), "unreadable", "x");
    fs::set_permissions(
        source.path().join("unreadable"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let mut sink = Vec::new();
    let outcome = pack_home(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WORKSPACE_SAVE_LIMITS,
        &mut |chunk| {
            sink.extend_from_slice(chunk);
            Ok(())
        },
    );
    // Restore readability so the temp tree can be dropped.
    fs::set_permissions(
        source.path().join("unreadable"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let error = outcome.unwrap_err();
    assert!(
        error.to_string().contains("Permission denied"),
        "unexpected error: {error}"
    );
}

#[test]
fn refuses_to_pack_a_home_over_the_size_or_entry_limit() {
    let source = TempDir::new("limits-src");
    write(source.path(), "a", "12345");
    write(source.path(), "b", "1");
    let mut sink = Vec::new();
    let by_bytes = pack_home(
        source.path(),
        HomeArchiveLimits {
            max_bytes: 5,
            max_entries: 10,
        },
        WORKSPACE_SAVE_LIMITS,
        &mut |chunk| {
            sink.extend_from_slice(chunk);
            Ok(())
        },
    );
    assert!(matches!(by_bytes, Err(HomeError::TooLargeBytes)));
    let by_entries = pack_home(
        source.path(),
        HomeArchiveLimits {
            max_bytes: 100,
            max_entries: 1,
        },
        WORKSPACE_SAVE_LIMITS,
        &mut |chunk| {
            sink.extend_from_slice(chunk);
            Ok(())
        },
    );
    assert!(matches!(by_entries, Err(HomeError::TooLargeFiles)));
    let by_files = pack_home(
        source.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
        WorkspaceExportLimits {
            max_bytes: 1024,
            max_files: 1,
        },
        &mut |chunk| {
            sink.extend_from_slice(chunk);
            Ok(())
        },
    );
    assert!(matches!(by_files, Err(HomeError::TooLargeFiles)));
}

#[test]
fn rejects_malformed_archives_when_restoring() {
    let valid = archive(&[entry_file("a", "x")]);
    let mut trailing = valid.clone();
    trailing.extend_from_slice(b"more");
    let mut truncated_body = valid.clone();
    truncated_body.truncate(12);
    let mut missing_end = valid.clone();
    missing_end.pop();
    let cases: Vec<Vec<u8>> = vec![
        archive(&[entry_file("../escape.txt", "x")]),
        archive(&[entry_dir("a"), entry_file("a/../../escape.txt", "x")]),
        archive(&[entry_file("/etc/escape", "x")]),
        archive(&[entry_file("a//b", "x")]),
        archive(&[entry_file("./a", "x")]),
        archive(&[entry_file("", "x")]),
        archive(&[entry_file("a\0b", "x")]),
        archive(&[entry(3, "link", Some("/etc/passwd"), 0o600)]),
        archive(&[entry_file("a", "x"), entry_file("a", "y")]),
        archive(&[entry_file("a", "x"), entry_file("a/b", "y")]),
        trailing,
        truncated_body,
        missing_end,
        b"PK\x03\x04 not a home".to_vec(),
    ];
    for (index, bytes) in cases.iter().enumerate() {
        let parent = TempDir::new(&format!("reject-{index}"));
        let dest = parent.path().join("home");
        fs::create_dir_all(&dest).unwrap();
        let outcome = unpack_home(
            &mut whole(bytes.clone()),
            &dest,
            DEFAULT_HOME_ARCHIVE_LIMITS,
        );
        assert!(outcome.is_err(), "case {index} must be rejected");
        // Nothing escaped the destination directory.
        let siblings: Vec<String> = fs::read_dir(parent.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, ["home"], "case {index}");
    }
}

#[test]
fn rejects_a_long_path_and_segment_when_restoring() {
    let long_segment = "s".repeat(256);
    let bytes = archive(&[entry_file(&long_segment, "x")]);
    let dest = TempDir::new("longseg-dst");
    assert!(unpack_home(&mut whole(bytes), dest.path(), DEFAULT_HOME_ARCHIVE_LIMITS).is_err());
    // 21 segments of 200 bytes plus separators: 4,220 bytes.
    let long_path = vec!["p".repeat(200); 21].join("/");
    let bytes = archive(&[entry_file(&long_path, "x")]);
    let dest = TempDir::new("longpath-dst");
    assert!(unpack_home(&mut whole(bytes), dest.path(), DEFAULT_HOME_ARCHIVE_LIMITS).is_err());
}

#[test]
fn enforces_size_and_entry_limits_when_restoring() {
    let dest = TempDir::new("restore-limits-dst");
    let error = unpack_home(
        &mut whole(archive(&[entry_file("big", "123456")])),
        dest.path(),
        HomeArchiveLimits {
            max_bytes: 5,
            max_entries: 10,
        },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The computer's files are too large to save"
    );

    let error = check_home_archive(
        &mut whole(archive(&[entry_dir("a"), entry_dir("b")])),
        HomeArchiveLimits {
            max_bytes: 10,
            max_entries: 1,
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "The computer has too many files to save");
}

#[test]
fn refuses_the_names_a_windows_host_would_read_as_a_directory_climb() {
    for name in ["..\\..\\escaped", "a\\..\\b", ".. ", "...", "a/.. ."] {
        assert!(!is_archive_path_on(name, true), "{name:?}");
    }
    assert!(is_archive_path_on("dir\\file.", true));
    // Where "/" is the only separator these are ordinary
    // names, so such a home still restores.
    assert!(is_archive_path_on("..\\..\\escaped", false));
    assert!(is_archive_path_on(".. ", false));
}

#[test]
fn restores_permission_bits_only_keeping_files_readable_by_their_owner() {
    let dest = TempDir::new("perm-dst");
    unpack_home(
        &mut whole(archive(&[entry(2, "locked", Some("x"), 0o4000)])),
        dest.path(),
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
    .unwrap();
    assert_eq!(
        fs::metadata(dest.path().join("locked")).unwrap().mode() & 0o7777,
        0o600
    );
}

#[test]
fn check_counts_entries_and_bytes() {
    let counts = check_home_archive(
        &mut sliced(archive(&[entry_dir("a"), entry_file("a/b", "hello")]), 3),
        DEFAULT_HOME_ARCHIVE_LIMITS,
    )
    .unwrap();
    assert_eq!(counts.entries, 2);
    assert_eq!(counts.bytes, 5);
}
