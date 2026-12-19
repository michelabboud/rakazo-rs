//! The Archil mount scripts (TOOL-42; TS
//! `archil-remote-disk.ts` builders): preflight, mounted
//! probe, mount and unmount, word for word. The mount token
//! travels only in the `ARCHIL_MOUNT_TOKEN` environment
//! variable, never in a script or log line.

use crate::sandbox::workspace_shell::shell_quote;

const ARCHIL_IS_MOUNTED_FN_LINES: [&str; 3] = [
    "is_archil_mounted() {",
    "  awk -v p=\"$1\" '$2 == p && ($3 ~ /^fuse/ || $1 ~ /archil/) { found=1 } END { exit(found ? 0 : 1) }' /proc/mounts",
    "}",
];

const ARCHIL_RESOLVE_BIN_LINES: [&str; 4] = [
    "archil_bin=\"\"",
    "for candidate in /usr/local/bin/archil /usr/bin/archil; do",
    "  if [ -x \"$candidate\" ]; then archil_bin=\"$candidate\"; break; fi",
    "done",
];

const ARCHIL_PREFLIGHT_CHECKS: [&str; 8] = [
    "[ -e /dev/fuse ] || { echo \"Archil remote disk mount requires /dev/fuse in this sandbox\" >&2; exit 1; }",
    ARCHIL_RESOLVE_BIN_LINES[0],
    ARCHIL_RESOLVE_BIN_LINES[1],
    ARCHIL_RESOLVE_BIN_LINES[2],
    ARCHIL_RESOLVE_BIN_LINES[3],
    "[ -n \"$archil_bin\" ] || { echo \"archil CLI must be pre-installed in /usr/local/bin or /usr/bin\" >&2; exit 1; }",
    "if [ \"$(id -u)\" -ne 0 ]; then",
    "  ARCHIL_MOUNT_TOKEN=preflight sudo -n --preserve-env=ARCHIL_MOUNT_TOKEN \"$archil_bin\" --version >/dev/null 2>&1 || {",
];

const ARCHIL_PREFLIGHT_TAIL: [&str; 3] = [
    "    echo \"Archil remote disk mount requires passwordless sudo preserving ARCHIL_MOUNT_TOKEN\" >&2",
    "    exit 1",
    "  }",
];

pub(crate) fn preflight_script() -> String {
    let mut lines: Vec<&str> = ARCHIL_PREFLIGHT_CHECKS.to_vec();
    lines.extend(ARCHIL_PREFLIGHT_TAIL);
    lines.push("fi");
    lines.join("\n")
}

pub(crate) fn check_mounted_script() -> String {
    [
        "target=\"$1\"",
        "[ -n \"$target\" ] || { echo \"missing mount target\" >&2; exit 2; }",
        ARCHIL_IS_MOUNTED_FN_LINES[0],
        ARCHIL_IS_MOUNTED_FN_LINES[1],
        ARCHIL_IS_MOUNTED_FN_LINES[2],
        "is_archil_mounted \"$target\"",
    ]
    .join("\n")
}

pub(crate) fn mount_script(disk_name: &str, region: &str) -> String {
    let quoted_disk = shell_quote(disk_name);
    let quoted_region = shell_quote(region);
    let mut lines: Vec<String> = vec![
        "target=\"$1\"".to_owned(),
        "[ -n \"$target\" ] || { echo \"missing mount target\" >&2; exit 1; }".to_owned(),
    ];
    lines.extend(ARCHIL_IS_MOUNTED_FN_LINES.iter().map(|s| s.to_string()));
    lines.push("uid=\"$(id -u)\"".to_owned());
    lines.push("gid=\"$(id -g)\"".to_owned());
    lines.push("if is_archil_mounted \"$target\"; then".to_owned());
    lines.push("  echo \"Archil remote disk target is already mounted\" >&2".to_owned());
    lines.push("  exit 1".to_owned());
    lines.push("fi".to_owned());
    lines.push(preflight_script());
    lines.push("mkdir -p \"$target\"".to_owned());
    lines.push("if [ \"$uid\" -eq 0 ]; then".to_owned());
    lines.push(format!(
        "  \"$archil_bin\" mount {quoted_disk} \"$target\" --region {quoted_region}"
    ));
    lines.push("else".to_owned());
    lines.push(format!(
        "  sudo -n --preserve-env=ARCHIL_MOUNT_TOKEN \"$archil_bin\" mount {quoted_disk} \"$target\" --region {quoted_region}"
    ));
    lines.push("fi".to_owned());
    lines.push("cleanup_mount() {".to_owned());
    lines.push("  if [ \"$uid\" -eq 0 ]; then".to_owned());
    lines.push("    \"$archil_bin\" unmount \"$target\" >/dev/null 2>&1 || true".to_owned());
    lines.push("  else".to_owned());
    lines
        .push("    sudo -n \"$archil_bin\" unmount \"$target\" >/dev/null 2>&1 || true".to_owned());
    lines.push("  fi".to_owned());
    lines.push("}".to_owned());
    lines.push("if [ \"$uid\" -ne 0 ] && [ ! -w \"$target\" ]; then".to_owned());
    lines
        .push("  sudo -n chown \"$uid:$gid\" \"$target\" || { cleanup_mount; exit 1; }".to_owned());
    lines.push("fi".to_owned());
    lines.push("mkdir -p \"$target/.browser-profiles\" || { cleanup_mount; exit 1; }".to_owned());
    lines.join("\n")
}

pub(crate) fn unmount_script() -> String {
    let mut lines: Vec<String> = vec![
        "target=\"$1\"".to_owned(),
        "[ -n \"$target\" ] || { echo \"missing mount target\" >&2; exit 1; }".to_owned(),
    ];
    lines.extend(ARCHIL_IS_MOUNTED_FN_LINES.iter().map(|s| s.to_string()));
    lines.push("if ! is_archil_mounted \"$target\"; then exit 0; fi".to_owned());
    lines.extend(ARCHIL_RESOLVE_BIN_LINES.iter().map(|s| s.to_string()));
    lines.push(
        "[ -n \"$archil_bin\" ] || { echo \"archil CLI not found for unmount\" >&2; exit 1; }"
            .to_owned(),
    );
    lines.push("if [ \"$(id -u)\" -eq 0 ]; then".to_owned());
    lines.push("  \"$archil_bin\" unmount \"$target\"".to_owned());
    lines.push("else".to_owned());
    lines.push("  sudo -n \"$archil_bin\" unmount \"$target\"".to_owned());
    lines.push("fi".to_owned());
    lines.join("\n")
}
