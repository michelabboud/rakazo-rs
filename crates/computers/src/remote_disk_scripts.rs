//! The remote-disk wrapper's guest scripts (TOOL-42; TS
//! `remote-disk-sandbox.ts` constants): workspace probes,
//! the outside-workspace runners and the stop-time quiesce
//! and unmount sequence. Split out of
//! `remote_disk_sandbox.rs` for the file-size ratchet.

use rakazo_adapters::sandbox::desktop_scripts::quiesce_browser_profiles_command;
use rakazo_adapters::sandbox::workspace_shell::shell_quote;

pub(crate) const CHECK_WORKSPACE_HAS_FILES: &str = "workspace=\"$(pwd -P)\"\nfind \"$workspace\" -mindepth 1 -not -path \"$workspace/.browser-profiles\" -not -path \"$workspace/.browser-profiles/*\" -type f -print -quit | grep -q .";
pub(crate) const RESOLVE_WORKSPACE_PATH: &str = "pwd -P";
pub(crate) const FIND_FUSE_WORKSPACE_PATH: &str = "awk '{ sep = 0; for (i = 1; i <= NF; i++) if ($i == \"-\") { sep = i; break } if (sep > 0 && $(sep + 1) ~ /^fuse(\\.|$)/ && $5 ~ /^\\/home\\//) { print $5; exit } }' /proc/self/mountinfo 2>/dev/null || true";
pub(crate) const RUN_OUTSIDE_FOR_WORKSPACE: &str =
    "script=\"$1\"\nworkspace=\"$2\"\ncd /\nexec bash -eu -c \"$script\" bash \"$workspace\"";
pub(crate) const RUN_FROM_ROOT_FOR_WORKSPACE: &str = "workspace=\"$(pwd -P)\"\nscript=\"$1\"\ncd /\nexec bash -eu -c \"$script\" bash \"$workspace\"";
const PROFILES_PLACEHOLDER: &str = "RAKAZO_REMOTE_DISK_BROWSER_PROFILES";

pub(crate) const RELEASE_WORKSPACE_HOLDERS_PY: &str = "import os, signal, sys, time
ws = os.path.realpath(sys.argv[1]).rstrip(\"/\")
skip = {1}
cur = os.getpid()
while cur > 1 and cur not in skip:
    skip.add(cur)
    try:
        with open(f\"/proc/{cur}/status\") as f:
            ppid = 0
            for line in f:
                if line.startswith(\"PPid:\"):
                    ppid = int(line.split()[1]); break
        cur = ppid
    except OSError:
        break
def holders():
    found = set()
    for name in os.listdir(\"/proc\"):
        if not name.isdigit(): continue
        pid = int(name)
        if pid in skip: continue
        try:
            cwd = os.path.realpath(f\"/proc/{pid}/cwd\")
            if cwd == ws or cwd.startswith(ws + \"/\"):
                found.add(pid); continue
            for fd in os.listdir(f\"/proc/{pid}/fd\"):
                target = os.readlink(f\"/proc/{pid}/fd/{fd}\")
                if target == ws or target.startswith(ws + \"/\"):
                    found.add(pid); break
        except OSError:
            pass
    return found
pids = holders()
for pid in pids:
    try: os.kill(pid, signal.SIGTERM)
    except OSError: pass
if pids:
    for _ in range(10):
        if not holders(): break
        time.sleep(0.2)
    for pid in holders():
        try: os.kill(pid, signal.SIGKILL)
        except OSError: pass";

pub(crate) fn quiesce_and_unmount_script() -> String {
    let quiesce = quiesce_browser_profiles_command(PROFILES_PLACEHOLDER).replace(
        &shell_quote(PROFILES_PLACEHOLDER),
        "\"$workspace/.browser-profiles\"",
    );
    [
        "script=\"$1\"".to_owned(),
        "workspace=\"$2\"".to_owned(),
        "cd /".to_owned(),
        format!(
            "workspace=\"$workspace\" bash -c {} >/dev/null 2>&1 || true",
            shell_quote(&quiesce)
        ),
        format!(
            "if command -v python3 >/dev/null 2>&1; then python3 -I -c {} \"$workspace\" >/dev/null 2>&1 || true; fi",
            shell_quote(RELEASE_WORKSPACE_HOLDERS_PY)
        ),
        "exec bash -eu -c \"$script\" bash \"$workspace\"".to_owned(),
    ]
    .join("\n")
}
