//! The desktop command guard (TOOL-17 T17-13, written once here
//! for MEM-26 to call): short reason a shell command would reach
//! beyond a bot's own work on a shared graphical computer, when it
//! would. TS source:
//! `packages/adapters/src/providers/computer/desktop/desktop-command-guard.ts`.
//! A literal check for honest mistakes — words anywhere in the
//! command match, so loops, `bash -c` and `sudo` wrappers are
//! caught; a command that hides what it does is not looked into.

/// Processes of the shared desktop: the browser, the display, its
/// window manager, the viewer, and the session bus and portal the
/// browser's file chooser uses.
const SHARED_PROCESS: &[&str] = &[
    "chrom",
    "brave",
    "rakazo-browser",
    "xvfb",
    "x11vnc",
    "websockify",
    "novnc",
    "fluxbox",
    "dbus-daemon",
    "xdg-desktop-portal",
];

/// The refusal a shell tool answers with (MEM-26 reason parent).
pub fn desktop_guard_refusal_message() -> &'static str {
    "Not run: this would stop or break browser or desktop processes that other bots share, and your own browser restarts by itself at your next screen action."
}

fn is_kill(name: &str) -> bool {
    matches!(name, "pkill" | "killall" | "kill")
}

fn is_change(name: &str) -> bool {
    matches!(
        name,
        "rm" | "rmdir"
            | "unlink"
            | "mv"
            | "cp"
            | "rsync"
            | "dd"
            | "tee"
            | "ln"
            | "shred"
            | "truncate"
            | "install"
            | "chmod"
            | "chown"
            | "-delete"
    )
}

fn has_shared_path(word: &str) -> bool {
    word.contains(".browser-profiles")
        || word.contains("/tmp/.x11-unix")
        || has_tmp_x_lock(word)
}

fn has_tmp_x_lock(word: &str) -> bool {
    // /tmp/\.x\d+-lock
    let mut rest = word;
    while let Some(at) = rest.find("/tmp/.x") {
        let tail = &rest[at + "/tmp/.x".len()..];
        let digits: usize = tail.bytes().take_while(|byte| byte.is_ascii_digit()).count();
        if digits > 0 && tail[digits..].starts_with("-lock") {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

fn is_redirected_to_shared(text: &str) -> bool {
    // >\s*[^\s;&|]*(?:\.browser-profiles|/tmp/\.x11-unix|/tmp/\.x\d+-lock)
    let mut rest = text;
    while let Some(at) = rest.find('>') {
        let tail = rest[at + 1..].trim_start();
        let token: String = tail
            .chars()
            .take_while(|ch| !ch.is_whitespace() && !matches!(ch, ';' | '&' | '|'))
            .collect();
        if has_shared_path(&token) {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

struct CommandWords {
    text: String,
    words: Vec<String>,
    names: Vec<String>,
}

fn command_words(command: &str) -> CommandWords {
    let text: String = command
        .to_lowercase()
        .chars()
        .filter(|ch| !matches!(ch, '\\' | '\'' | '"'))
        .collect();
    let words: Vec<String> = text
        .split(|ch: char| {
            ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '<' | '>' | '`' | '$' | '=' | '{' | '}')
        })
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    let names = words
        .iter()
        .map(|word| word.rsplit('/').next().unwrap_or("").to_owned())
        .collect();
    CommandWords { text, words, names }
}

/**
 * Short reason the command would reach beyond the bot's own work on a shared computer, when it
 * would. A literal check for honest mistakes: it matches words anywhere in the command, so a
 * loop, `bash -c` or `sudo` wrapper is still caught, and any other shell syntax runs. A command
 * that hides what it does is not looked into.
 */
pub fn protected_computer_lifecycle_refusal(command: &str) -> Option<String> {
    let parsed = command_words(command);
    if parsed.names.iter().any(|name| name == "killall5" || name == "xkill") {
        return Some("kill of every process".to_owned());
    }
    let kill = parsed.names.iter().find(|name| is_kill(name));
    // kill -9 -1 and pkill -u name reach every process of this user, the shared desktop included.
    if kill.is_some()
        && (parsed.names.iter().any(|name| name == "-1" || name == "-u"))
    {
        return Some("kill of every process".to_owned());
    }
    if let Some(kill) = kill
        && parsed
            .words
            .iter()
            .any(|word| SHARED_PROCESS.iter().any(|needle| word.contains(needle)))
    {
        return Some(format!("{kill} of a shared process"));
    }
    // A service restart inside `ssh host '...'` runs on that host, not on the shared desktop.
    let local = command_words(&without_ssh_remote_commands(command));
    let service = local
        .names
        .iter()
        .find(|name| name.as_str() == "systemctl" || name.as_str() == "service");
    if let Some(service) = service
        && local
            .names
            .iter()
            .any(|name| matches!(name.as_str(), "stop" | "restart" | "kill"))
    {
        return Some(format!("{service} stop or restart"));
    }
    let shared_path = parsed.words.iter().any(|word| has_shared_path(word));
    let redirected = is_redirected_to_shared(&parsed.text);
    if redirected || (shared_path && local.names.iter().any(|name| is_change(name))) {
        return Some("change to a shared file".to_owned());
    }
    None
}

/// Whether commands reach the Linux desktop this guard protects rather than a native shell.
/// `native_shell_of(kind)` answers the capability table for a kind; before a desktop computer
/// starts, guard unless both the stored kind and the starting kind have a native shell.
pub fn desktop_guard_applies(
    graphical: bool,
    kinds: &[&str],
    native_shell_of: &dyn Fn(&str) -> bool,
) -> bool {
    graphical && kinds.iter().any(|kind| !native_shell_of(kind))
}

// The ssh options let through: ones that cannot point ssh at another host or run a local
// command. Any other option (-o, -F, -J...) keeps the whole command checked.
const SSH_FLAGS: &str = "46ACNTXaqtvx";
const SSH_VALUE_FLAGS: &str = "ilp";
const SEPARATOR: &[char] = &[' ', '\t', '\n', ';', '&', '|', '(', ')', '<', '>'];

fn is_separator(ch: char) -> bool {
    SEPARATOR.contains(&ch)
}

/// A plainly remote host: a name with a letter (not localhost/ip6-), or an
/// IPv4 address outside 0.x and 127.x (TS `REMOTE_HOST`).
fn is_remote_host(value: &str) -> bool {
    let host = value.rsplit('@').next().unwrap_or(value);
    let lower = host.to_lowercase();
    if host.is_empty() || lower.starts_with("localhost") || lower.starts_with("ip6-") {
        return false;
    }
    let has_letter = host.bytes().any(|byte| byte.is_ascii_alphabetic());
    let name_ok = host
        .split('.')
        .all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && has_letter;
    if name_ok {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit()))
        && !host.starts_with("0.")
        && !host.starts_with("127.")
}

/**
 * The command with the remote command of each plain `ssh [options] host ...` blanked out. Only
 * words the local shell passes to ssh unexpanded are blanked; anything unusual (comments, new
 * lines, other options, a local-looking host) leaves the command as is. An ssh config alias for
 * this machine is not looked into, like the rest of this check.
 */
fn without_ssh_remote_commands(command: &str) -> String {
    if command.contains(['#', '\r', '\n']) {
        return command.to_owned();
    }
    let Some(words) = shell_words(command) else {
        return command.to_owned();
    };
    let mut result: Vec<char> = command.chars().collect();
    // shell_words tracks char indices; blanking by char preserves length.
    for index in 0..words.len() {
        let ssh = &words[index];
        if !ssh.command_start || !ssh.literal || ssh.value.rsplit('/').next() != Some("ssh") {
            continue;
        }
        let Some(next) = ssh_host_index(&words, index + 1) else {
            continue;
        };
        let Some(host) = words.get(next) else { continue };
        if !host.literal || host.command_start || !is_remote_host(&host.value) {
            continue;
        }
        let mut remote: Vec<&ShellWord> = Vec::new();
        for word in &words[next + 1..] {
            if word.command_start || !word.literal {
                break;
            }
            remote.push(word);
        }
        // ssh may read an option after the host, and such an option may run a local command.
        if remote.iter().any(|word| word.value.starts_with('-')) {
            continue;
        }
        for word in remote {
            for slot in result.iter_mut().skip(word.start).take(word.end - word.start) {
                *slot = ' ';
            }
        }
    }
    result.into_iter().collect()
}

/// Index of the host after ssh's options, or undefined when an option is not let through.
fn ssh_host_index(words: &[ShellWord], start: usize) -> Option<usize> {
    let mut next = start;
    while let Some(word) = words.get(next) {
        if !word.value.starts_with('-') {
            break;
        }
        if word.command_start || !word.literal {
            return None;
        }
        let flags: Vec<char> = word.value[1..].chars().collect();
        let mut consumed_next = false;
        for (at, flag) in flags.iter().enumerate() {
            if SSH_FLAGS.contains(*flag) {
                continue;
            }
            if !SSH_VALUE_FLAGS.contains(*flag) {
                return None;
            }
            // -p22 carries its value; -p takes the next word.
            if at == flags.len() - 1 {
                consumed_next = true;
            }
            break;
        }
        next += 1;
        if consumed_next {
            next += 1;
        }
    }
    Some(next)
}

struct ShellWord {
    start: usize,
    end: usize,
    value: String,
    literal: bool,
    command_start: bool,
}

/// Shell words with their unquoted value, or undefined when a quote is left open.
fn shell_words(command: &str) -> Option<Vec<ShellWord>> {
    let chars: Vec<char> = command.chars().collect();
    let mut words = Vec::new();
    let mut command_start = true;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if is_separator(ch) {
            if !matches!(ch, ' ' | '\t') {
                command_start = true;
            }
            index += 1;
            continue;
        }
        let start = index;
        let mut value = String::new();
        let mut literal = true;
        while index < chars.len() && !is_separator(chars[index]) {
            let ch = chars[index];
            if ch == '\'' || ch == '"' {
                let quote = ch;
                let mut close = index + 1;
                while close < chars.len() && chars[close] != quote {
                    close += if quote == '"' && chars[close] == '\\' { 2 } else { 1 };
                }
                if close >= chars.len() {
                    return None;
                }
                let quoted: String = chars[index + 1..close].iter().collect();
                if quote == '"' && quoted.contains(['$', '`']) {
                    literal = false;
                }
                value.push_str(&quoted);
                index = close + 1;
            } else if ch == '\\' {
                if index + 1 < chars.len() {
                    value.push(chars[index + 1]);
                }
                index += 2;
            } else {
                if ch == '$' || ch == '`' {
                    literal = false;
                }
                value.push(ch);
                index += 1;
            }
        }
        words.push(ShellWord {
            start,
            end: index,
            value,
            literal,
            command_start,
        });
        command_start = false;
    }
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_refusals() {
        assert_eq!(
            protected_computer_lifecycle_refusal("pkill -f chrome").as_deref(),
            Some("pkill of a shared process")
        );
        assert_eq!(
            protected_computer_lifecycle_refusal("kill -9 -1").as_deref(),
            Some("kill of every process")
        );
        assert_eq!(
            protected_computer_lifecycle_refusal("systemctl restart x11vnc").as_deref(),
            Some("systemctl stop or restart")
        );
        assert_eq!(
            protected_computer_lifecycle_refusal("rm -rf ~/.browser-profiles/x").as_deref(),
            Some("change to a shared file")
        );
        assert_eq!(protected_computer_lifecycle_refusal("ls -la ~/notes"), None);
        assert_eq!(
            protected_computer_lifecycle_refusal("ssh example.com 'systemctl restart x'").as_deref(),
            None
        );
    }

    /// The TS case table (`desktop-command-guard.test.ts`):
    /// every refused command names a reason.
    #[test]
    fn ts_refused_table() {
        let refused = [
            "pkill chromium",
            "pkill -f 'chromium --user-data-dir'",
            "killall chrome",
            "killall Xvfb",
            "killall brave-browser",
            "kill -9 -1 2>/dev/null",
            "/usr/bin/pkill x11vnc",
            "kill $(pgrep chromium)",
            "ps aux | grep chrome | awk '{print $2}' | xargs kill -9",
            "killall5 -9",
            "sudo systemctl restart display",
            "service chromium stop",
            "rm -rf ~/.browser-profiles/chromium",
            "mv /home/rakazo/.browser-profiles /tmp/old",
            "find ~/.browser-profiles -name Cookies -delete",
            "rm -f /tmp/.X1-lock",
            "rm -rf /tmp/.X11-unix",
            "printf X > ~/.browser-profiles/chromium/Cookies",
            ": > /tmp/.X1-lock",
            "kill -9 -1",
            "pkill -u rakazo",
            "killall -u rakazo",
            "pkill dbus-daemon",
            "xkill -all",
            "/bin/rm -rf ~/.browser-profiles",
            "chmod -R 000 ~/.browser-profiles",
            "for p in $(pgrep chromium); do kill $p; done",
            "if pgrep chromium; then pkill chromium; fi",
            "bash -lc 'pkill chromium'",
            "timeout 5 pkill chromium",
            "sudo -u rakazo pkill chromium",
            "find ~/.browser-profiles -name 'Singleton*' -exec rm {} \\;",
            "git commit -m \"say \\\"hi\\\"\" && pkill chromium",
            "ssh gpu-box true; systemctl restart display",
            "ssh gpu-box 'uptime' && sudo systemctl restart display",
            "bash -c 'true; ssh gpu-box '; systemctl restart display; echo '",
            "ssh gpu-box \"$(systemctl restart display)\"",
            "ssh gpu-box `systemctl restart display`",
            "ssh -o 'ProxyCommand=systemctl restart display' gpu-box true",
            "ssh gpu-box -o ProxyCommand='systemctl restart display' true",
            "ssh gpu-box <<'EOF'\nsystemctl restart display\nEOF",
            "ssh localhost systemctl restart display",
            "ssh rakazo@127.0.0.1 'systemctl restart display'",
            "ssh -o HostName=localhost gpu-box systemctl restart display",
            "ssh -F ./config gpu-box systemctl restart display",
            "ssh gpu-box true -o 'ProxyCommand=systemctl restart display'",
            "ssh gpu-box true # '\nsystemctl restart display\n# '",
            "ssh gpu-box true # ' ; systemctl restart display",
            "ssh 0 systemctl restart display",
            "ssh 2130706433 systemctl restart display",
            "ssh ip6-localhost systemctl restart display",
            "ssh localhost. systemctl restart display",
            "ssh ::ffff:127.0.0.1 systemctl restart display",
        ];
        for command in refused {
            assert!(
                protected_computer_lifecycle_refusal(command).is_some(),
                "expected refusal: {command}",
            );
        }
    }

    /// The TS case table: these run (no refusal).
    #[test]
    fn ts_allowed_table() {
        let allowed = [
            "cd ~ && (test -d app || git clone https://example.test/app.git)",
            "grep -rn TODO $(grep -rln \"export function Lightbox\" src)",
            "for n in 1 2 3; do gh issue view $n; done",
            "eval 'ls'; source .venv/bin/activate",
            "python3 - <<'EOF'\nprint(1)\nEOF",
            "kill 1234",
            "pkill -f 'node server.js'",
            "systemctl status chromium",
            "ls -la ~/.browser-profiles",
            "rm -rf build dist",
            "ssh gpu-box 'sudo systemctl daemon-reload && sudo systemctl restart llama-server'",
            "ssh -p 2222 -i ~/.ssh/id admin@gpu-box \"systemctl restart llama-server\" && echo done",
            "ssh gpu-box sudo systemctl restart llama-server",
            "ssh -t admin@10.0.0.5 'sudo systemctl restart llama-server'",
        ];
        for command in allowed {
            assert_eq!(
                protected_computer_lifecycle_refusal(command),
                None,
                "expected allowed: {command}",
            );
        }
    }

    /// TS `desktopGuardApplies` cases, with the native-shell
    /// kinds the TS table implies (desktop and wuying).
    #[test]
    fn guard_applies_cases() {
        let native = |kind: &str| kind == "desktop" || kind == "wuying";
        assert!(desktop_guard_applies(true, &["docker"], &native));
        assert!(desktop_guard_applies(true, &["docker", "wuying"], &native));
        assert!(!desktop_guard_applies(true, &["wuying"], &native));
        assert!(desktop_guard_applies(true, &["docker"], &native));
        assert!(!desktop_guard_applies(true, &["wuying"], &native));
        assert!(!desktop_guard_applies(false, &["docker"], &native));
    }
}
