//! TS sources:
//! - ~/projects/rakazo/scripts/checks/ratchets.mjs (engine)
//! - ~/projects/rakazo/scripts/checks/ratchets/max-file-lines.mjs
//! - ~/projects/rakazo/scripts/checks/ratchets/no-hedge-comments.mjs
//! - ~/projects/rakazo/scripts/checks/README.md (ratchet semantics)
//!
//! Rust ratchet runner (workflow E8). A ratchet freezes today's
//! violations per file in a JSON baseline beside the rules under
//! `bins/devops/ratchets/`; a file above its frozen count fails the
//! check, and a file missing from the baseline is allowed none, so new
//! code obeys the rule at once and old code is cleaned up later.
//! `--freeze` writes a rule's first baseline, `--tighten` lowers counts
//! to current ones (never raises, never adds), and the `fmt` producer
//! counts `cargo fmt --check` hunks per file against its own baseline.
//! Clippy and test outcomes remain the plain cargo gates (E3/E4); this
//! runner covers source-text hygiene and formatting, the offline part
//! of the TS `pnpm checks` ratchets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One located violation: 1-based line plus a short excerpt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub line: usize,
    pub text: String,
}

/// Violations grouped by repo-relative file. Only files with at least
/// one hit appear.
pub type FoundMap = BTreeMap<PathBuf, Vec<Hit>>;

/// Frozen per-file allowances: file -> hits permitted there.
pub type Baseline = BTreeMap<PathBuf, usize>;

/// How a rule counts hits in one file's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleKind {
    /// One hit when the file has more than the limit in lines.
    MaxFileLines(usize),
    /// One hit per comment line carrying a hedge marker.
    HedgeComments,
}

/// A named source-text rule with glob include/exclude lists over
/// repo-relative paths, using TS glob semantics (`**`, `*`, `?`,
/// `{a,b}` alternation).
#[derive(Debug, Clone)]
pub struct Rule {
    pub name: &'static str,
    pub message: &'static str,
    pub include: &'static [&'static str],
    pub exclude: &'static [&'static str],
    pub kind: RuleKind,
}

/// The Rust-native rules, mirroring the TS ratchets of the same name.
/// The hedge rule exempts this crate (bins/devops) the way TS exempts
/// scripts/checks/ratchets, so test fixtures naming the markers do not
/// trip the rule that defines them.
pub fn builtin_rules() -> Vec<Rule> {
    vec![
        Rule {
            name: "max-file-lines",
            message: "A new source file may not exceed 1000 lines. Tests are exempt. \
                      Split the file along its responsibilities; do not add it to the \
                      frozen list.",
            include: &["**/*.rs"],
            exclude: &[],
            kind: RuleKind::MaxFileLines(1000),
        },
        Rule {
            name: "no-hedge-comments",
            message: "A comment may not excuse a shortcut (workaround, hack, TODO, \
                      FIXME, XXX). Do the real fix in this change, or open an issue \
                      and leave no marker in the code.",
            include: &["**/*.rs"],
            exclude: &["**/tests/**", "bins/devops/**"],
            kind: RuleKind::HedgeComments,
        },
    ]
}

/// Whether a repo-relative path (forward slashes) matches one glob.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    glob_match_here(pattern.as_bytes(), path.as_bytes())
}

fn glob_match_here(pattern: &[u8], path: &[u8]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern.starts_with(b"**/") {
        // Zero or more whole directories.
        if glob_match_here(&pattern[3..], path) {
            return true;
        }
        return path
            .iter()
            .position(|&b| b == b'/')
            .is_some_and(|idx| glob_match_here(pattern, &path[idx + 1..]));
    }
    if pattern.starts_with(b"**") {
        return (0..=path.len()).any(|n| glob_match_here(&pattern[2..], &path[n..]));
    }
    match pattern[0] {
        b'*' => (0..=path.len())
            .take_while(|&n| n == 0 || path[n - 1] != b'/')
            .any(|n| glob_match_here(&pattern[1..], &path[n..])),
        b'?' => !path.is_empty() && path[0] != b'/' && glob_match_here(&pattern[1..], &path[1..]),
        b'{' => {
            let Some(close) = find_alternation_end(pattern) else {
                return false;
            };
            let inner = &pattern[1..close];
            for alternative in split_alternatives(inner) {
                let mut combined = alternative;
                combined.extend_from_slice(&pattern[close + 1..]);
                if glob_match_here(&combined, path) {
                    return true;
                }
            }
            false
        }
        literal => {
            !path.is_empty() && path[0] == literal && glob_match_here(&pattern[1..], &path[1..])
        }
    }
}

fn find_alternation_end(pattern: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, &byte) in pattern.iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_alternatives(inner: &[u8]) -> Vec<Vec<u8>> {
    let mut alternatives = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, &byte) in inner.iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b',' if depth == 0 => {
                alternatives.push(inner[start..idx].to_vec());
                start = idx + 1;
            }
            _ => {}
        }
    }
    alternatives.push(inner[start..].to_vec());
    alternatives
}

/// Whether a rule applies to a repo-relative path.
pub fn rule_applies(rule: &Rule, path: &Path) -> bool {
    let relative = path.to_string_lossy().replace('\\', "/");
    rule.include.iter().any(|glob| glob_match(glob, &relative))
        && !rule.exclude.iter().any(|glob| glob_match(glob, &relative))
}

/// Line count with TS semantics: a trailing newline does not add a
/// line, and empty text counts as zero lines.
pub fn line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let newlines = text.bytes().filter(|&b| b == b'\n').count();
    if text.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn excerpt(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() > 160 {
        let cut: String = trimmed.chars().take(157).collect();
        format!("{cut}...")
    } else {
        trimmed.to_owned()
    }
}

fn is_test_path(path: &Path) -> bool {
    if path
        .components()
        .any(|component| component.as_os_str() == "tests")
    {
        return true;
    }
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    file_name == "tests.rs" || file_name.ends_with("_test.rs")
}

fn count_max_file_lines(text: &str, path: &Path, limit: usize) -> Vec<Hit> {
    if is_test_path(path) {
        return Vec::new();
    }
    let lines = line_count(text);
    if lines > limit {
        vec![Hit {
            line: limit + 1,
            text: format!("{lines} lines, limit {limit}"),
        }]
    } else {
        Vec::new()
    }
}

fn word_at(bytes: &[u8], start: usize, word: &[u8]) -> bool {
    if start + word.len() > bytes.len() || bytes[start..start + word.len()] != *word {
        return false;
    }
    let before_ok =
        start == 0 || !matches!(bytes[start - 1], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_');
    let after = start + word.len();
    let after_ok = after >= bytes.len()
        || !matches!(bytes[after], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_');
    before_ok && after_ok
}

/// Whether a comment fragment carries a hedge marker. `TODO`/`FIXME`/
/// `XXX` are upper case only (lower-case "todo" is a ticket status word);
/// the shortcut nouns match in any case.
fn has_hedge_marker(comment: &str) -> bool {
    let bytes = comment.as_bytes();
    for marker in [b"TODO".as_slice(), b"FIXME", b"XXX"] {
        if bytes
            .windows(marker.len())
            .enumerate()
            .any(|(idx, _)| word_at(bytes, idx, marker))
        {
            return true;
        }
    }
    let lowered = comment.to_lowercase();
    let lowered = lowered.as_bytes();
    for marker in [
        b"workaround".as_slice(),
        b"workarounds",
        b"hacky",
        b"hacks",
        b"hack",
    ] {
        if lowered
            .windows(marker.len())
            .enumerate()
            .any(|(idx, _)| word_at(lowered, idx, marker))
        {
            return true;
        }
    }
    false
}

/// The comment portion of a Rust source line, when the line has one:
/// after `//` (unless the slashes belong to a URL, `://`), after `/*`,
/// or the whole line for `*` continuation lines.
fn comment_part(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('*') || trimmed.starts_with("/*") {
        return Some(line);
    }
    let bytes = line.as_bytes();
    let mut idx = 0;
    while idx + 1 < bytes.len() {
        if bytes[idx] == b'/' && bytes[idx + 1] == b'/' && (idx == 0 || bytes[idx - 1] != b':') {
            return Some(&line[idx..]);
        }
        if bytes[idx] == b'/' && bytes[idx + 1] == b'*' {
            return Some(&line[idx..]);
        }
        idx += 1;
    }
    None
}

fn count_hedge_comments(text: &str) -> Vec<Hit> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let comment = comment_part(line)?;
            if has_hedge_marker(comment) {
                Some(Hit {
                    line: index + 1,
                    text: excerpt(line),
                })
            } else {
                None
            }
        })
        .collect()
}

fn count_hits(rule: &Rule, text: &str, path: &Path) -> Vec<Hit> {
    match rule.kind {
        RuleKind::MaxFileLines(limit) => count_max_file_lines(text, path, limit),
        RuleKind::HedgeComments => count_hedge_comments(text),
    }
}

/// Reads each listed file once under `root` and runs every rule that
/// includes it. Returns rule name -> file -> hits, holding only files
/// with at least one hit. Files that vanished from the working tree are
/// skipped, as in TS.
pub fn scan(
    rules: &[Rule],
    root: &Path,
    files: &[PathBuf],
) -> Result<BTreeMap<String, FoundMap>, std::io::Error> {
    let mut found: BTreeMap<String, FoundMap> = rules
        .iter()
        .map(|rule| (rule.name.to_owned(), BTreeMap::new()))
        .collect();
    for file in files {
        let applicable: Vec<&Rule> = rules
            .iter()
            .filter(|rule| rule_applies(rule, file))
            .collect();
        if applicable.is_empty() {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => continue,
            Err(error) => return Err(error),
        };
        for rule in applicable {
            let hits = count_hits(rule, &text, file);
            if !hits.is_empty() {
                found
                    .get_mut(rule.name)
                    .expect("rule seeded above")
                    .insert(file.clone(), hits);
            }
        }
    }
    Ok(found)
}

/// Reads a baseline JSON file (`{"path": count}`), treating a missing
/// file as an empty baseline.
pub fn read_baseline(path: &Path) -> Result<Baseline, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let parsed: BTreeMap<String, usize> =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(parsed
        .into_iter()
        .map(|(file, count)| (PathBuf::from(file), count))
        .collect())
}

/// Formats a baseline as sorted-key JSON with a trailing newline, so
/// parallel pull requests rarely touch the same lines.
pub fn format_baseline(baseline: &Baseline) -> String {
    let as_strings: BTreeMap<String, usize> = baseline
        .iter()
        .map(|(file, count)| (file.to_string_lossy().replace('\\', "/"), *count))
        .collect();
    let mut rendered =
        serde_json::to_string_pretty(&as_strings).unwrap_or_else(|_| "{}".to_owned());
    rendered.push('\n');
    rendered
}

/// One file whose hit count is above what its baseline allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offender {
    pub file: PathBuf,
    pub hits: Vec<Hit>,
    pub allowed: usize,
}

/// Files whose count is above the baseline; a file absent from it is
/// allowed none.
pub fn violations(baseline: &Baseline, found: &FoundMap) -> Vec<Offender> {
    found
        .iter()
        .filter_map(|(file, hits)| {
            let allowed = baseline.get(file).copied().unwrap_or_default();
            (hits.len() > allowed).then(|| Offender {
                file: file.clone(),
                hits: hits.clone(),
                allowed,
            })
        })
        .collect()
}

/// Renders the offenders report exactly as the TS runner does.
pub fn report(rule_name: &str, message: &str, offenders: &[Offender]) -> String {
    let mut lines = vec![format!("{rule_name}: {message}")];
    for offender in offenders {
        let file = offender.file.to_string_lossy().replace('\\', "/");
        if offender.allowed > 0 {
            lines.push(format!(
                "  {file}: {} found, {} allowed",
                offender.hits.len(),
                offender.allowed
            ));
        }
        for hit in &offender.hits {
            lines.push(format!("  {file}:{}  {}", hit.line, hit.text));
        }
    }
    lines.join("\n")
}

/// One baseline entry allowing more than the file has now: a file gone,
/// clean, or below its count. Such slack means a cleanup should be
/// followed by tighten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackEntry {
    pub file: PathBuf,
    pub allowed: usize,
    pub current: usize,
}

pub fn slack(baseline: &Baseline, found: &FoundMap) -> Vec<SlackEntry> {
    baseline
        .iter()
        .filter_map(|(file, allowed)| {
            let current = found.get(file).map_or(0, Vec::len);
            (*allowed > current).then(|| SlackEntry {
                file: file.clone(),
                allowed: *allowed,
                current,
            })
        })
        .collect()
}

/// Lowers each baseline entry to the current count and drops files that
/// are gone or clean, by count. Never raises a count, never adds a file.
pub fn tighten(baseline: &Baseline, found: &FoundMap) -> Baseline {
    baseline
        .iter()
        .filter_map(|(file, allowed)| {
            let current = found.get(file).map_or(0, Vec::len);
            (current > 0).then(|| (file.clone(), (*allowed).min(current)))
        })
        .collect()
}

/// The baseline `--freeze` writes on a rule's first run: each file with
/// hits at its current count.
pub fn freeze_counts(found: &FoundMap) -> Baseline {
    found
        .iter()
        .map(|(file, hits)| (file.clone(), hits.len()))
        .collect()
}

/// Parses `cargo fmt --check` output into per-file hunk counts. Each
/// `Diff in <path> at line <n>:` header is one hit; paths under `root`
/// become repo-relative. Other output lines are ignored.
pub fn parse_fmt_check_output(output: &str, root: &Path) -> FoundMap {
    let mut found: FoundMap = BTreeMap::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("Diff in ") else {
            continue;
        };
        let Some((raw_path, tail)) = rest.split_once(" at line ") else {
            continue;
        };
        let line_number: usize = tail.trim_end_matches(':').trim().parse().unwrap_or(0);
        let absolute = PathBuf::from(raw_path.trim());
        let relative = absolute
            .strip_prefix(root)
            .unwrap_or(&absolute)
            .to_path_buf();
        found.entry(relative).or_default().push(Hit {
            line: line_number,
            text: "cargo fmt would reformat this hunk".to_owned(),
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "rakazo-devops-test-{}-{tag}-{counter}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir { path }
        }

        fn write(&self, relative: &str, text: &str) -> PathBuf {
            let full = self.path.join(relative);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, text).unwrap();
            PathBuf::from(relative)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn hits_at(count: usize) -> Vec<Hit> {
        (1..=count)
            .map(|line| Hit {
                line,
                text: format!("hit {line}"),
            })
            .collect()
    }

    #[test]
    fn glob_semantics_match_ts() {
        for (pattern, path) in [
            ("**/*.rs", "crates/db/src/lib.rs"),
            ("**/*.rs", "lib.rs"),
            ("crates/**", "crates/db/src/lib.rs"),
            ("{apps,packages}/**/*.rs", "packages/core/src/lib.rs"),
            ("{apps,packages}/**/*.rs", "apps/api/src/main.rs"),
            ("**/tests/**", "crates/db/tests/postgres.rs"),
            ("bins/devops/**", "bins/devops/src/lib.rs"),
            ("src/?.rs", "src/a.rs"),
            ("**/*.{rs,toml}", "crates/db/Cargo.toml"),
        ] {
            assert!(glob_match(pattern, path), "{pattern} vs {path}");
        }
        for (pattern, path) in [
            ("**/*.rs", "crates/db/Cargo.toml"),
            ("crates/**", "bins/api/src/main.rs"),
            ("{apps,packages}/**/*.rs", "bins/api/src/main.rs"),
            ("**/tests/**", "crates/db/src/lib.rs"),
            ("src/?.rs", "src/ab.rs"),
            ("src/?.rs", "src/x/a.rs"),
        ] {
            assert!(!glob_match(pattern, path), "{pattern} vs {path}");
        }
    }

    #[test]
    fn line_count_matches_ts() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\n"), 1);
        assert_eq!(line_count("a\nb"), 2);
        assert_eq!(line_count("a\nb\n"), 2);
        assert_eq!(line_count("\n\n"), 2);
    }

    #[test]
    fn max_file_lines_hits_once_past_limit_and_exempts_tests() {
        let over = "code\n".repeat(1001);
        let hits = count_max_file_lines(&over, Path::new("src/big.rs"), 1000);
        assert_eq!(
            hits,
            vec![Hit {
                line: 1001,
                text: "1001 lines, limit 1000".to_owned(),
            }]
        );
        let exact = "code\n".repeat(1000);
        assert!(count_max_file_lines(&exact, Path::new("src/big.rs"), 1000).is_empty());
        for test_path in ["crates/x/tests/big.rs", "src/foo_test.rs", "src/tests.rs"] {
            assert!(
                count_max_file_lines(&over, Path::new(test_path), 1000).is_empty(),
                "{test_path}"
            );
        }
    }

    #[test]
    fn hedge_comments_flag_comment_markers_only() {
        let flagged = [
            "// TODO: finish this",
            "// a workaround for now",
            "/* FIXME later */",
            " * XXX mark",
            "// Hacky but works",
            "let x = 1; // TODO trailing",
        ];
        for line in flagged {
            assert_eq!(count_hedge_comments(line).len(), 1, "{line}");
        }
        let clean = [
            "let todo = 1;",
            "// lowercase todo is a ticket word",
            "let url = \"https://example.com/TODO\";",
            "// todays decision stands",
            "// hacksaw is a tool word, not a marker",
        ];
        for line in clean {
            assert!(count_hedge_comments(line).is_empty(), "{line}");
        }
        let hits = count_hedge_comments("fn f() {}\n// TODO one\n// two\n// FIXME three");
        assert_eq!(
            hits.iter().map(|hit| hit.line).collect::<Vec<_>>(),
            vec![2, 4]
        );
    }

    #[test]
    fn violations_tighten_and_slack_follow_baseline_rules() {
        let mut baseline: Baseline = BTreeMap::new();
        baseline.insert(PathBuf::from("src/a.rs"), 2);
        baseline.insert(PathBuf::from("src/gone.rs"), 3);
        let mut found: FoundMap = BTreeMap::new();
        found.insert(PathBuf::from("src/a.rs"), hits_at(3));
        found.insert(PathBuf::from("src/b.rs"), hits_at(1));

        let offenders = violations(&baseline, &found);
        assert_eq!(offenders.len(), 2);
        assert_eq!(offenders[0].file, PathBuf::from("src/a.rs"));
        assert_eq!(offenders[0].allowed, 2);
        assert_eq!(offenders[1].file, PathBuf::from("src/b.rs"));
        assert_eq!(offenders[1].allowed, 0);

        assert_eq!(
            slack(&baseline, &found),
            vec![SlackEntry {
                file: PathBuf::from("src/gone.rs"),
                allowed: 3,
                current: 0,
            }]
        );

        // Tighten never raises a count (2 stays 2 even with 3 hits),
        // drops gone.rs, and never adds b.rs.
        let tightened = tighten(&baseline, &found);
        assert_eq!(
            tightened.get(&PathBuf::from("src/a.rs")),
            Some(&2),
            "tighten must never raise a count"
        );
        assert!(!tightened.contains_key(&PathBuf::from("src/gone.rs")));
        assert!(!tightened.contains_key(&PathBuf::from("src/b.rs")));

        let mut roomy: Baseline = BTreeMap::new();
        roomy.insert(PathBuf::from("src/a.rs"), 9);
        assert_eq!(
            tighten(&roomy, &found).get(&PathBuf::from("src/a.rs")),
            Some(&3)
        );
        assert_eq!(
            freeze_counts(&found).get(&PathBuf::from("src/b.rs")),
            Some(&1)
        );
    }

    #[test]
    fn report_and_baseline_format_match_ts_shape() {
        let offenders = vec![Offender {
            file: PathBuf::from("src/a.rs"),
            hits: hits_at(2),
            allowed: 1,
        }];
        assert_eq!(
            report("no-hedge-comments", "Do the real fix.", &offenders),
            "no-hedge-comments: Do the real fix.\n  \
             src/a.rs: 2 found, 1 allowed\n  \
             src/a.rs:1  hit 1\n  \
             src/a.rs:2  hit 2"
        );
        let mut baseline: Baseline = BTreeMap::new();
        baseline.insert(PathBuf::from("src/b.rs"), 1);
        baseline.insert(PathBuf::from("src/a.rs"), 2);
        assert_eq!(
            format_baseline(&baseline),
            "{\n  \"src/a.rs\": 2,\n  \"src/b.rs\": 1\n}\n"
        );
        assert_eq!(format_baseline(&Baseline::new()), "{}\n");
    }

    #[test]
    fn baseline_round_trips_through_disk() {
        let dir = TempDir::new("baseline");
        let path = dir.path.join("x.baseline.json");
        assert!(
            read_baseline(&path).unwrap().is_empty(),
            "missing file is empty"
        );
        let mut baseline: Baseline = BTreeMap::new();
        baseline.insert(PathBuf::from("src/a.rs"), 2);
        std::fs::write(&path, format_baseline(&baseline)).unwrap();
        assert_eq!(read_baseline(&path).unwrap(), baseline);
        std::fs::write(&path, "not json").unwrap();
        assert!(read_baseline(&path).is_err());
    }

    #[test]
    fn fmt_output_parses_to_per_file_hunks() {
        let output = "\
Diff in /repo/crates/db/src/lib.rs at line 10:
 fn f() {
-    let x=1;
+    let x = 1;
Diff in /repo/crates/db/src/lib.rs at line 40:
Diff in /repo/bins/api/src/main.rs at line 3:
warning: something else
";
        let found = parse_fmt_check_output(output, Path::new("/repo"));
        assert_eq!(found.len(), 2);
        let lib = found.get(&PathBuf::from("crates/db/src/lib.rs")).unwrap();
        assert_eq!(
            lib.iter().map(|hit| hit.line).collect::<Vec<_>>(),
            vec![10, 40]
        );
        assert_eq!(
            found
                .get(&PathBuf::from("bins/api/src/main.rs"))
                .unwrap()
                .len(),
            1
        );
        assert!(parse_fmt_check_output("", Path::new("/repo")).is_empty());
    }

    #[test]
    fn scan_applies_includes_excludes_and_skips_missing_files() {
        let dir = TempDir::new("scan");
        let rules = builtin_rules();
        let files = vec![
            dir.write("crates/x/src/big.rs", &"code\n".repeat(1001)),
            dir.write("crates/x/src/small.rs", "// TODO marker\nfn f() {}\n"),
            dir.write("crates/x/tests/big.rs", &"code\n".repeat(1001)),
            dir.write("bins/devops/src/lib.rs", "// TODO in the checker itself\n"),
            dir.write("crates/x/README.md", "// TODO not Rust\n"),
            PathBuf::from("crates/x/src/deleted.rs"),
        ];
        let found = scan(&rules, &dir.path, &files).unwrap();
        let max_lines = &found["max-file-lines"];
        assert_eq!(max_lines.len(), 1, "only the oversized source file");
        assert!(max_lines.contains_key(&PathBuf::from("crates/x/src/big.rs")));
        let hedge = &found["no-hedge-comments"];
        assert_eq!(hedge.len(), 1, "tests, checker, and non-Rust excluded");
        assert!(hedge.contains_key(&PathBuf::from("crates/x/src/small.rs")));
        assert_eq!(hedge[&PathBuf::from("crates/x/src/small.rs")].len(), 1);
    }
}
