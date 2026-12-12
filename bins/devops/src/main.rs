//! CLI for the Rust ratchet runner (workflow E8).
//!
//! Usage (run from the repo root, or pass `--root`):
//!
//! ```text
//! rakazo-devops ratchet check [--rule NAME]
//! rakazo-devops ratchet freeze <rule>
//! rakazo-devops ratchet tighten [rule]
//! rakazo-devops fmt check [--manifest-path PATH]
//! rakazo-devops fmt freeze [--manifest-path PATH]
//! rakazo-devops fmt tighten [--manifest-path PATH]
//! ```
//!
//! Baselines live in `bins/devops/ratchets/<rule>.baseline.json`
//! (`cargo-fmt.baseline.json` for the fmt producer). `check` exits 1 on
//! any violation or baseline slack, mirroring the TS ratchet tests.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rakazo_devops::{
    FoundMap, Rule, builtin_rules, format_baseline, freeze_counts, parse_fmt_check_output,
    read_baseline, report, scan, slack, tighten, violations,
};

const FMT_RULE_NAME: &str = "cargo-fmt";
const FMT_MESSAGE: &str = "Run cargo fmt; commit the reformatted files.";

/// Parsed CLI flags shared by every subcommand.
struct Flags {
    root: PathBuf,
    manifest_path: Option<PathBuf>,
    rule: Option<String>,
    positional: Vec<String>,
}

fn parse_flags(args: &[String]) -> Flags {
    let mut flags = Flags {
        root: PathBuf::from("."),
        manifest_path: None,
        rule: None,
        positional: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" if index + 1 < args.len() => {
                flags.root = PathBuf::from(&args[index + 1]);
                index += 2;
            }
            value if value.starts_with("--root=") => {
                flags.root = PathBuf::from(value.trim_start_matches("--root="));
                index += 1;
            }
            "--manifest-path" if index + 1 < args.len() => {
                flags.manifest_path = Some(PathBuf::from(&args[index + 1]));
                index += 2;
            }
            value if value.starts_with("--manifest-path=") => {
                flags.manifest_path =
                    Some(PathBuf::from(value.trim_start_matches("--manifest-path=")));
                index += 1;
            }
            "--rule" if index + 1 < args.len() => {
                flags.rule = Some(args[index + 1].clone());
                index += 2;
            }
            value if value.starts_with("--rule=") => {
                flags.rule = Some(value.trim_start_matches("--rule=").to_owned());
                index += 1;
            }
            other => {
                flags.positional.push(other.to_owned());
                index += 1;
            }
        }
    }
    flags
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{message}");
    ExitCode::from(1)
}

fn baseline_path(root: &Path, rule_name: &str) -> PathBuf {
    root.join("bins/devops/ratchets")
        .join(format!("{rule_name}.baseline.json"))
}

fn write_baseline(path: &Path, baseline: &rakazo_devops::Baseline) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, format_baseline(baseline))
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Tracked files plus untracked non-ignored ones, NUL-separated from
/// `git ls-files -z`. Like TS, CI skips the untracked walk.
fn repo_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut arguments = vec!["ls-files", "-z", "--cached"];
    if std::env::var_os("CI").is_none() {
        arguments.extend(["--others", "--exclude-standard"]);
    }
    let output = std::process::Command::new("git")
        .args(&arguments)
        .current_dir(root)
        .output()
        .map_err(|error| format!("could not run git ls-files: {error}"))?;
    if !output.status.success() {
        return Err(format!("git ls-files exited with {}", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect())
}

fn scan_rules(
    root: &Path,
    rules: &[Rule],
) -> Result<std::collections::BTreeMap<String, FoundMap>, String> {
    let files = repo_files(root)?;
    scan(rules, root, &files).map_err(|error| format!("scan failed: {error}"))
}

fn find_rule<'a>(rules: &'a [Rule], name: &str) -> Result<&'a Rule, String> {
    rules.iter().find(|rule| rule.name == name).ok_or_else(|| {
        let names: Vec<&str> = rules.iter().map(|rule| rule.name).collect();
        format!("no rule named {name}; rules are: {}", names.join(", "))
    })
}

fn check_found(
    root: &Path,
    rule_name: &str,
    message: &str,
    found: &FoundMap,
) -> Result<bool, String> {
    let path = baseline_path(root, rule_name);
    let baseline = read_baseline(&path)?;
    let offenders = violations(&baseline, found);
    let slack_entries = slack(&baseline, found);
    if !offenders.is_empty() {
        println!("{}", report(rule_name, message, &offenders));
    }
    for entry in &slack_entries {
        println!(
            "{}: {} allows {} but has {}; run tighten to lower it.",
            rule_name,
            entry.file.to_string_lossy(),
            entry.allowed,
            entry.current
        );
    }
    Ok(offenders.is_empty() && slack_entries.is_empty())
}

fn freeze_found(root: &Path, rule_name: &str, found: &FoundMap) -> Result<(), String> {
    let path = baseline_path(root, rule_name);
    if path.exists() {
        return Err(format!(
            "{} already has a baseline; freeze writes only the first one (use tighten to lower it)",
            path.display()
        ));
    }
    write_baseline(&path, &freeze_counts(found))
}

fn tighten_found(root: &Path, rule_name: &str, found: &FoundMap) -> Result<(), String> {
    let path = baseline_path(root, rule_name);
    if !path.exists() {
        println!("{rule_name} has no baseline: there is nothing to tighten.");
        return Ok(());
    }
    let baseline = read_baseline(&path)?;
    write_baseline(&path, &tighten(&baseline, found))
}

fn ratchet_command(root: &Path, flags: &Flags) -> ExitCode {
    let action = flags.positional.first().map(String::as_str).unwrap_or("");
    let rules = builtin_rules();
    let selected: Vec<Rule> = match (&flags.rule, action) {
        (Some(name), _) => match find_rule(&rules, name) {
            Ok(rule) => vec![(*rule).clone()],
            Err(message) => return fail(&message),
        },
        (None, _) => rules.clone(),
    };
    // Freeze/tighten take the rule as a positional, like the TS runner.
    let positional_rule = if action == "freeze" || action == "tighten" {
        flags.positional.get(1)
    } else {
        None
    };
    let selected: Vec<Rule> = match positional_rule {
        Some(name) if flags.rule.is_none() => match find_rule(&rules, name) {
            Ok(rule) => vec![(*rule).clone()],
            Err(message) => return fail(&message),
        },
        _ => selected,
    };
    if matches!(action, "freeze") && positional_rule.is_none() && flags.rule.is_none() {
        return fail("freeze takes one rule name; run it once per rule");
    }
    if action == "tighten" && flags.positional.len() > 2 {
        return fail("--tighten takes one rule name; run it once per rule");
    }
    let found = match scan_rules(root, &selected) {
        Ok(found) => found,
        Err(message) => return fail(&message),
    };
    match action {
        "check" => {
            let mut clean = true;
            for rule in &selected {
                match check_found(root, rule.name, rule.message, &found[rule.name]) {
                    Ok(ok) => clean &= ok,
                    Err(message) => return fail(&message),
                }
            }
            if clean {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        "freeze" => {
            for rule in &selected {
                if let Err(message) = freeze_found(root, rule.name, &found[rule.name]) {
                    return fail(&message);
                }
            }
            ExitCode::SUCCESS
        }
        "tighten" => {
            for rule in &selected {
                if let Err(message) = tighten_found(root, rule.name, &found[rule.name]) {
                    return fail(&message);
                }
            }
            ExitCode::SUCCESS
        }
        _ => fail("usage: rakazo-devops ratchet <check|freeze|tighten> [rule] [--root DIR]"),
    }
}

fn fmt_found(root: &Path, flags: &Flags) -> Result<FoundMap, String> {
    let manifest = flags
        .manifest_path
        .clone()
        .unwrap_or_else(|| root.join("Cargo.toml"));
    let output = std::process::Command::new("cargo")
        .args(["fmt", "--check", "--manifest-path"])
        .arg(&manifest)
        .output()
        .map_err(|error| format!("could not run cargo fmt: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    Ok(parse_fmt_check_output(&text, &canonical_root))
}

fn fmt_command(root: &Path, flags: &Flags) -> ExitCode {
    let action = flags.positional.first().map(String::as_str).unwrap_or("");
    let found = match fmt_found(root, flags) {
        Ok(found) => found,
        Err(message) => return fail(&message),
    };
    match action {
        "check" => match check_found(root, FMT_RULE_NAME, FMT_MESSAGE, &found) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(message) => fail(&message),
        },
        "freeze" => match freeze_found(root, FMT_RULE_NAME, &found) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => fail(&message),
        },
        "tighten" => match tighten_found(root, FMT_RULE_NAME, &found) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => fail(&message),
        },
        _ => fail(
            "usage: rakazo-devops fmt <check|freeze|tighten> [--manifest-path PATH] [--root DIR]",
        ),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        return fail(
            "usage: rakazo-devops <ratchet|fmt> <check|freeze|tighten> [rule] [--root DIR]",
        );
    };
    let flags = parse_flags(&args[1..]);
    let root = flags
        .root
        .canonicalize()
        .unwrap_or_else(|_| flags.root.clone());
    match command.as_str() {
        "ratchet" => ratchet_command(&root, &flags),
        "fmt" => fmt_command(&root, &flags),
        _ => fail("usage: rakazo-devops <ratchet|fmt> <check|freeze|tighten> [rule] [--root DIR]"),
    }
}
