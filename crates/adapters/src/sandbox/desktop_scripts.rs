//! The desktop command builders (TOOL-45): the
//! shell scripts that start, stop and drive a
//! computer's screens, word for word as the
//! TypeScript `desktop-runtime.ts` builds them.
//! The ensure/session/launcher/stop sections are
//! copied from the supervisor's Docker port
//! (`bins/supervisor/src/desktop.rs`, TOOL-44),
//! which the plan keeps in place; the persisted
//! -slot commands it left unported are ported
//! here from the same TS source.

use sha2::{Digest, Sha256};

use super::workspace_shell::shell_quote;

/// TS `MAX_DESKTOP_DISPLAY`.
pub const MAX_DESKTOP_DISPLAY: i64 = 65535 - 9221;

pub const BROWSER_APPLICATIONS: [&str; 10] = [
    "brave",
    "brave-browser",
    "browser",
    "chrome",
    "chromium",
    "chromium-browser",
    "firefox",
    "google-chrome",
    "google-chrome-stable",
    "rakazo-browser",
];

pub struct DesktopEnv {
    pub home_dir: String,
    pub workspace_dir: String,
    pub browser_profiles_dir: String,
    pub display_start: i64,
    pub preserve_primary_display: bool,
    pub port_start: Option<i64>,
    pub bind_host: String,
}

/// TS `DEFAULT_DESKTOP_ENV`.
pub fn default_desktop_env() -> DesktopEnv {
    DesktopEnv {
        home_dir: "/home/rakazo".to_owned(),
        workspace_dir: "/home/rakazo".to_owned(),
        browser_profiles_dir: "/home/rakazo/.browser-profiles".to_owned(),
        display_start: 1,
        preserve_primary_display: true,
        port_start: None,
        bind_host: "127.0.0.1".to_owned(),
    }
}

pub(super) const TARGETS: &str = "/tmp/rakazo/desktop-targets";
pub(super) const TERMINAL_SERVER: &str = "/tmp/rakazo/rakazo-terminal.py";

/// Exit status of a browser stop that found a browser open on the profile again.
pub const BROWSER_STILL_RUNNING_EXIT: i32 = 76;
/// The screen did not come up this time (display, browser, or viewer).
pub const SCREEN_NOT_READY_EXIT: i32 = 77;
/// `configureBrowserEgressCommand` exit (kept for the constant's parity).
pub const BROWSER_EGRESS_PROXY_CONFIGURED_EXIT: i32 = 79;

/// TS `DesktopLayout` as generated strings: concrete values for a fixed
/// index, or the `${desktop_*}` shell variables for the generic form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenLayout {
    pub display: String,
    pub display_number: String,
    pub bind_host: String,
    pub view_port: String,
    pub control_port: String,
    pub debug_port: String,
}

pub(super) fn gateway_host(host: &str) -> Result<String, String> {
    // TS: localhost, ::, or an IPv4 literal only.
    let valid = host == "localhost" || host == "::" || host.parse::<std::net::Ipv4Addr>().is_ok();
    if !valid {
        return Err("invalid screen gateway bind host".to_string());
    }
    Ok(host.to_string())
}

pub(super) fn gateway_probe_host(host: &str) -> &str {
    match host {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        other => other,
    }
}

/// TS `screenPorts(index, env)`.
pub fn screen_ports(index: i64, env: &DesktopEnv) -> Result<ScreenLayout, String> {
    if index < 0 || index + env.display_start > MAX_DESKTOP_DISPLAY {
        return Err("invalid desktop index".to_string());
    }
    let display_number = env.display_start + index;
    let port = env.port_start.unwrap_or(6080).to_string();
    Ok(ScreenLayout {
        display: format!(":{display_number}"),
        display_number: display_number.to_string(),
        bind_host: gateway_host(&env.bind_host)?,
        view_port: port.clone(),
        control_port: port,
        debug_port: (9221 + display_number).to_string(),
    })
}

/// TS `commandLayout`: fixed layout, or the generic shell-variable layout.
pub(super) fn command_layout(index: Option<i64>, env: &DesktopEnv) -> Result<ScreenLayout, String> {
    match index {
        Some(index) => screen_ports(index, env),
        None => Ok(ScreenLayout {
            display: ":${desktop_display}".to_string(),
            display_number: "${desktop_display}".to_string(),
            bind_host: gateway_host(&env.bind_host)?,
            view_port: env.port_start.unwrap_or(6080).to_string(),
            control_port: env.port_start.unwrap_or(6080).to_string(),
            debug_port: "${desktop_debug}".to_string(),
        }),
    }
}

/// TS `layoutVariables`: the generic form reads and validates `$1`.
pub(super) fn layout_variables(index: Option<i64>, env: &DesktopEnv) -> Vec<String> {
    if index.is_some() {
        return Vec::new();
    }
    vec![
        "desktop_index=\"$1\"".to_string(),
        "case \"$desktop_index\" in ''|*[!0-9]*) exit 75 ;; esac".to_string(),
        "[[ \"$desktop_index\" =~ ^(0|[1-9][0-9]{0,4})$ ]] || exit 75".to_string(),
        format!("desktop_display=$((desktop_index + {}))", env.display_start),
        format!("[ \"$desktop_display\" -le {MAX_DESKTOP_DISPLAY} ] || exit 75"),
        "desktop_debug=$((9221 + desktop_display))".to_string(),
    ]
}

/// Expand only generated layout variables and validated values (TS quoteLayout).
pub(super) fn quote_layout(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    loop {
        let Some(start) = rest.find("${desktop_") else {
            out.push_str(&shell_quote(rest));
            break;
        };
        out.push_str(&shell_quote(&rest[..start]));
        let after = &rest[start..];
        let Some(end) = after.find('}') else {
            out.push_str(&shell_quote(after));
            break;
        };
        let var = &after[..end + 1];
        let inner = &var[2..var.len() - 1];
        let is_layout_var = inner.starts_with("desktop_")
            && inner[8..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '_')
            && inner.len() > 8;
        if is_layout_var {
            out.push('"');
            out.push_str(var);
            out.push('"');
        } else {
            out.push_str(&shell_quote(var));
        }
        rest = &after[end + 1..];
        if rest.is_empty() {
            break;
        }
    }
    out
}

pub(super) fn browser_key_for_screen(screen_id: &str) -> String {
    let digest = Sha256::digest(screen_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..32].to_string()
}

/// TS `browserProfilePathForScreen`.
pub fn browser_profile_path_for_screen(screen_id: &str, env: &DesktopEnv) -> String {
    format!(
        "{}/chromium-bot-{}",
        env.browser_profiles_dir,
        browser_key_for_screen(screen_id)
    )
}

pub(super) fn browser_pid_path_for_screen(screen_id: &str) -> String {
    format!(
        "/tmp/rakazo/browser-pid-{}",
        browser_key_for_screen(screen_id)
    )
}

pub(super) fn browser_egress_path(screen_id: &str) -> String {
    format!(
        "/tmp/rakazo/browser-egress-{}",
        browser_key_for_screen(screen_id)
    )
}

/// TS `browserLauncherPath`.
pub fn browser_launcher_path(display_number: &str) -> String {
    format!("/tmp/rakazo/browser-launch-{display_number}")
}

pub(super) fn join(lines: &[String]) -> String {
    lines.join("\n")
}

pub(super) fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|s| s.to_string()).collect()
}

/// TS `browserRunningFunction`: pid/cmdline matching for one profile's Chromium.
pub(super) fn browser_running_function(profile: &str, pid_file: &str) -> Vec<String> {
    let flag = shell_quote(&format!("--user-data-dir={profile}"));
    let profile_quoted = shell_quote(profile);
    let mut lines = owned(&[
        "  cmdline_text() {",
        r#"    tr '\0' '\n' <"/proc/$1/cmdline" 2>/dev/null || true"#,
        "  }",
        "  has_arg() {",
        r#"    text=$(cmdline_text "$1")"#,
        r#"    if printf '%s\n' "$text" | grep -Fx -- "$2" >/dev/null; then return 0; fi"#,
        r#"    if printf ' %s ' "$text" | grep -F -- " $2 " >/dev/null; then return 0; fi"#,
        "    return 1",
        "  }",
        "  has_prefix() {",
        r#"    text=$(cmdline_text "$1")"#,
        r#"    if [ $# -ge 3 ]; then"#,
        r#"      case "$text" in"#,
        r#"        *"$3"*) text="${text%%"$3"*}${text#*"$3"}" ;;"#,
        "      esac",
        "    fi",
        r#"    if printf '%s\n' "$text" | grep -e "^$2" >/dev/null; then return 0; fi"#,
        r#"    if printf ' %s ' "$text" | grep -F -- " $2" >/dev/null; then return 0; fi"#,
        "    return 1",
        "  }",
        "  browser_matches() {",
        r#"    case "$1" in ''|0|*[!0-9]*) return 1 ;; esac"#,
        r#"    kill -0 "$1" 2>/dev/null || return 1"#,
        r#"    case "$(readlink "/proc/$1/exe" 2>/dev/null)" in */bash|*/dash|*/sh|*/timeout) return 1 ;; esac"#,
    ]);
    lines.push(format!("    if ! has_arg \"$1\" {flag}; then return 1; fi"));
    lines.push(format!(
        "    if ! has_prefix \"$1\" '--remote-debugging-port=' {flag}; then return 1; fi"
    ));
    lines.push(format!(
        "    if has_prefix \"$1\" '--type=' {flag}; then return 1; fi"
    ));
    lines.push(format!(
        "    mkdir -p \"$(dirname {pid_file})\" 2>/dev/null || true"
    ));
    lines.push(format!(
        "    printf %s \"$1\" >{pid_file} 2>/dev/null || true"
    ));
    lines.extend(owned(&["    return 0", "  }", "browser_running() {"]));
    lines.push(format!("  tracked=$(cat {pid_file} 2>/dev/null || true)"));
    lines.push(format!(
        "  lock=$(readlink {profile_quoted}/SingletonLock 2>/dev/null || true)"
    ));
    lines.extend(owned(&[
        r#"  for pid in "$tracked" "${lock##*-}"; do"#,
        r#"    if browser_matches "$pid"; then return 0; fi"#,
        "  done",
        "  if [ -d /proc ]; then",
        "    for proc_dir in /proc/[0-9]*; do",
        r#"      pid="${proc_dir#/proc/}""#,
        r#"      if browser_matches "$pid"; then return 0; fi"#,
        "    done",
        "  fi",
        "  return 1",
        "}",
    ]));
    lines
}

pub const CLOSE_BROWSER_PROGRAM: &str = r##"import base64, json, os, socket, sys, urllib.request
pid = sys.argv[1]
profile = ''
print_port = False
for arg in sys.argv[2:]:
    if arg == '--print-port':
        print_port = True
    elif not profile:
        profile = arg
data = open('/proc/' + pid + '/cmdline', 'rb').read().replace(b'\0', b' ')
if profile:
    data = data.replace(b'--user-data-dir=' + profile.encode(), b' ', 1)
key = b'--remote-debugging-port='
start = len(data)
port = None
while True:
    start = data.rfind(key, 0, start)
    if start < 0:
        break
    if start == 0 or data[start - 1:start] == b' ':
        digits = bytearray()
        index = start + len(key)
        while index < len(data) and 48 <= data[index] <= 57:
            digits.append(data[index])
            index += 1
        if digits:
            port = int(digits)
            break
if port is None:
    raise SystemExit(1)
if print_port:
    print(port)
    raise SystemExit(0)
with urllib.request.urlopen('http://127.0.0.1:' + str(port) + '/json/version', timeout=2) as response:
    endpoint = json.load(response)['webSocketDebuggerUrl']
path = '/' + endpoint.split('/', 3)[3]
with socket.create_connection(('127.0.0.1', port), timeout=2) as connection:
    key = base64.b64encode(os.urandom(16)).decode()
    connection.sendall(('GET ' + path + ' HTTP/1.1\r\nHost: 127.0.0.1:' + str(port) + '\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ' + key + '\r\nSec-WebSocket-Version: 13\r\n\r\n').encode())
    response = b''
    while b'\r\n\r\n' not in response:
        chunk = connection.recv(4096)
        if not chunk: raise RuntimeError('browser debugger disconnected')
        response += chunk
    if b' 101 ' not in response.split(b'\r\n')[0]: raise RuntimeError('browser debugger rejected connection')
    payload = b'{"id":1,"method":"Browser.close"}'
    mask = os.urandom(4)
    connection.sendall(bytes([0x81, 0x80 | len(payload)]) + mask + bytes(value ^ mask[index % 4] for index, value in enumerate(payload)))
    connection.recv(4096)
"##;

/// TS `browserCloseProgram`.
pub fn browser_close_program() -> &'static str {
    CLOSE_BROWSER_PROGRAM
}

/// TS `stopBrowserProfileCommand`: close one Chromium profile gracefully.
pub fn stop_browser_profile_command(profile: &str, pid_file: &str) -> String {
    let mut lines = browser_running_function(profile, pid_file);
    lines.extend(owned(&["if browser_running; then"]));
    lines.push(format!(
        "  python3 -I -c {} \"$pid\" {} >/dev/null 2>&1 || true",
        shell_quote(CLOSE_BROWSER_PROGRAM),
        shell_quote(profile)
    ));
    lines.extend(owned(&[
        r#"  for i in $(seq 1 40); do browser_matches "$pid" || break; sleep 0.25; done"#,
        r#"  if browser_matches "$pid"; then kill "$pid" 2>/dev/null || true; for i in $(seq 1 40); do browser_matches "$pid" || break; sleep 0.25; done; fi"#,
        r#"  browser_matches "$pid" && kill -KILL "$pid" 2>/dev/null || true"#,
        "fi",
        "if browser_running; then echo 'browser still running' >&2; exit 76; fi",
    ]));
    lines.push(format!("rm -f {pid_file}"));
    lines.push(format!(
        "rm -f {}/SingletonLock {}/SingletonCookie {}/SingletonSocket",
        shell_quote(profile),
        shell_quote(profile),
        shell_quote(profile)
    ));
    join(&lines)
}

/// TS `stopBrowserCommand`.
pub fn stop_browser_command(screen_id: &str, env: &DesktopEnv) -> String {
    stop_browser_profile_command(
        &browser_profile_path_for_screen(screen_id, env),
        &browser_pid_path_for_screen(screen_id),
    )
}

pub(super) fn stop_profile_directories_command(profile_list: &str) -> String {
    let placeholder = "RAKAZO_INTERNAL_PROFILE";
    let stop = stop_browser_profile_command(placeholder, "\"$pid_file\"")
        .replace(
            &shell_quote(&format!("--user-data-dir={placeholder}")),
            "\"--user-data-dir=$profile\"",
        )
        .replace(&shell_quote(placeholder), "\"$profile\"");
    let inner = format!("profile=$1; pid_file=$2;\n{stop}");
    let mut lines = owned(&["set -eu", "failed=0", "running=0", "mkdir -p /tmp/rakazo"]);
    lines.push(format!("for profile in {profile_list}; do"));
    lines.extend(owned(&[
        r#"  [ -d "$profile" ] || continue"#,
        r#"  case "$profile" in"#,
        r#"    */chromium-bot-*) hash=${profile##*chromium-bot-} ;;"#,
        r#"    *) hash=$(basename -- "$profile") ;;"#,
        "  esac",
        r#"  pid_file="/tmp/rakazo/browser-pid-$hash""#,
    ]));
    lines.push(format!(
        "  bash -eu -c {} desktop \"$profile\" \"$pid_file\" || {{ [ \"$?\" -eq {BROWSER_STILL_RUNNING_EXIT} ] && running=1 || failed=1; }}",
        shell_quote(&inner)
    ));
    lines.extend(owned(&[
        "done",
        r#"[ "$failed" -eq 0 ] || exit 1"#,
        "[ \"$running\" -eq 0 ] || exit 76",
    ]));
    join(&lines)
}

/// TS `quiesceBrowserProfilesCommand`: close every durable
/// Chromium profile under one profiles root before a stop.
pub fn quiesce_browser_profiles_command(browser_profiles_dir: &str) -> String {
    let root = shell_quote(browser_profiles_dir);
    stop_profile_directories_command(&format!(
        "{root}/chromium {root}/chromium-bot-* {root}/chromium-screen-*"
    ))
}

/// TS `stopAllDesktopBrowsersCommand`.
pub fn stop_all_desktop_browsers_command(env: &DesktopEnv) -> String {
    stop_profile_directories_command(&format!(
        "{}/chromium-bot-*",
        shell_quote(&env.browser_profiles_dir)
    ))
}

pub(super) fn revoke_target_command(kind: &str, display: &str) -> String {
    format!(
        "mkdir -p {TARGETS}; : >/tmp/rakazo/{kind}-target-next-{display}; mv /tmp/rakazo/{kind}-target-next-{display} {TARGETS}/{kind}-{display}"
    )
}

pub(super) fn stop_vnc_command(kind: &str, layout: &ScreenLayout) -> String {
    let socket_prefix = format!("/tmp/rakazo/sockets/{kind}-{}-", layout.display_number);
    let pattern = quote_layout(&format!(
        "^([^ ]*/)?x11vnc .* -unixsock {socket_prefix}[^ ]+( |$)"
    ));
    join(&owned(&[
        &format!("pkill -f {pattern} || true"),
        "sleep 0.1",
        &format!("pkill -KILL -f {pattern} || true"),
        &format!(
            "for i in $(seq 1 10); do pgrep -f {pattern} >/dev/null || break; sleep 0.1; done"
        ),
        &format!(
            "if pgrep -f {pattern} >/dev/null; then echo 'computer screen transport failed to stop' >&2; exit 1; fi"
        ),
        &format!("rm -f {socket_prefix}*"),
    ]))
}

pub(super) fn terminal_server_pattern(socket: &str) -> String {
    format!("^([^ ]*/)?python[0-9.]* (-I )?{TERMINAL_SERVER} {socket}( |$)")
}

pub(super) fn stop_terminal_command(layout: &ScreenLayout) -> String {
    let socket_prefix = format!("/tmp/rakazo/sockets/terminal-{}-", layout.display_number);
    let pattern = quote_layout(&terminal_server_pattern(&format!("{socket_prefix}[^ ]+")));
    join(&owned(&[
        &revoke_target_command("terminal", &layout.display_number),
        &format!("pkill -f {pattern} || true"),
        &format!(
            "for i in $(seq 1 10); do pgrep -f {pattern} >/dev/null || break; sleep 0.1; done"
        ),
        &format!("pkill -KILL -f {pattern} || true"),
        &format!(
            "rm -rf {socket_prefix}* /tmp/rakazo/terminal-state-{}",
            layout.display_number
        ),
    ]))
}

pub(super) fn proxy_environment_command() -> String {
    join(&owned(&[
        &format!(
            "if command -v websockify >/dev/null 2>&1; then proxy=$(command -v websockify); elif [ -x /opt/noVNC/utils/websockify/run ]; then proxy=/opt/noVNC/utils/websockify/run; else echo \"websockify is required\" >&2; exit {SCREEN_NOT_READY_EXIT}; fi"
        ),
        &format!(
            "if [ -d /usr/share/novnc ]; then web=/usr/share/novnc; elif [ -d /opt/noVNC ]; then web=/opt/noVNC; else echo \"noVNC is required\" >&2; exit {SCREEN_NOT_READY_EXIT}; fi"
        ),
    ]))
}

pub(super) fn gateway_command(port: &str, host: &str) -> Result<String, String> {
    let host = gateway_host(host)?;
    let probe_host = gateway_probe_host(&host);
    let host_pattern = host.replace('.', "[.]");
    let process_pattern = "^([^ ]*/)?python[0-9.]* +(-m +websockify|[^ ]*websockify[^ ]*) +.*";
    let port_pattern = shell_quote(&format!("{process_pattern}[ :]{port}( |$)"));
    let gateway_pattern = shell_quote(&format!(
        "{process_pattern}--token-source={TARGETS} +{host_pattern}:{port}( |$)"
    ));
    let mut lines = vec![proxy_environment_command()];
    lines.extend(owned(&[
        &format!("mkdir -p {TARGETS}"),
        &format!("exec 10>/tmp/rakazo/gateway-{port}.lock; flock -w 120 10"),
        &format!(
            "if ! pgrep -f {gateway_pattern} >/dev/null || ! (echo >/dev/tcp/{probe_host}/{port}) >/dev/null 2>&1; then"
        ),
        &format!("  pkill -f {port_pattern} || true"),
        &format!(
            "  for i in $(seq 1 20); do if ! (echo >/dev/tcp/{probe_host}/{port}) >/dev/null 2>&1; then break; fi; sleep 0.1; done"
        ),
        &format!(
            "  if (echo >/dev/tcp/{probe_host}/{port}) >/dev/null 2>&1; then echo 'screen gateway port is busy' >&2; exit 1; fi"
        ),
        &format!(
            "  nohup \"$proxy\" --heartbeat=30 --web=\"$web\" --token-plugin=TokenFile --token-source={TARGETS} {host}:{port} 8>&- 9>&- 10>&- </dev/null >/tmp/rakazo/gateway-{port}.log 2>&1 &"
        ),
        "fi",
        &format!(
            "for i in $(seq 1 50); do (echo >/dev/tcp/{probe_host}/{port}) >/dev/null 2>&1 && break; sleep 0.1; done"
        ),
        "flock -u 10; exec 10>&-",
        &format!(
            "if ! (echo >/dev/tcp/{probe_host}/{port}) >/dev/null 2>&1; then"
        ),
        "  echo 'screen gateway did not start' >&2",
        &format!("  tail -c 2000 /tmp/rakazo/gateway-{port}.log >&2 || true"),
        &format!("  exit {SCREEN_NOT_READY_EXIT}"),
        "fi",
    ]));
    Ok(join(&lines))
}

pub(super) fn render_stop_screen_transports_command(
    index: Option<i64>,
    env: &DesktopEnv,
) -> Result<String, String> {
    let layout = command_layout(index, env)?;
    let mut lines = layout_variables(index, env);
    lines.push(revoke_target_command("view", &layout.display_number));
    lines.push(revoke_target_command("control", &layout.display_number));
    lines.push(stop_vnc_command("view", &layout));
    lines.push(stop_vnc_command("control", &layout));
    lines.push(stop_terminal_command(&layout));
    lines.push(format!(
        "rm -f /tmp/rakazo/control-token-{}",
        layout.display_number
    ));
    Ok(join(&lines))
}

pub(super) fn render_stop_extra_screen_command(
    index: Option<i64>,
    screen_id: &str,
    env: &DesktopEnv,
) -> Result<String, String> {
    let layout = command_layout(index, env)?;
    let flux_home = format!("/tmp/fluxbox-home-{}", layout.display_number);
    let mut lines = vec![
        "set -eu".to_string(),
        render_stop_screen_transports_command(index, env)?,
        stop_browser_command(screen_id, env),
        format!(
            "rm -f /tmp/rakazo/browser-profile-{} {}",
            layout.display_number,
            browser_launcher_path(&layout.display_number)
        ),
    ];
    lines.extend(render_stop_screen_session_command(index, env)?);
    let skip_display_stop = index == Some(0) && env.preserve_primary_display;
    if !skip_display_stop {
        if env.preserve_primary_display {
            lines.push(format!(
                "if [ \"{}\" != \"{}\" ]; then",
                layout.display_number, env.display_start
            ));
        }
        lines.push(format!(
            "pkill -f {} || true",
            quote_layout(&format!("[X]vfb {} -screen", layout.display))
        ));
        lines.push(format!(
            "pkill -f {} || true",
            quote_layout(&format!("[f]luxbox -rc {flux_home}/.fluxbox/init"))
        ));
        lines.push(format!(
            "for i in $(seq 1 20); do if ! xdpyinfo -display {} >/dev/null 2>&1; then break; fi; sleep 0.1; done",
            layout.display
        ));
        lines.push(format!(
            "if xdpyinfo -display {} >/dev/null 2>&1; then echo 'computer screen failed to stop' >&2; exit 1; fi",
            layout.display
        ));
        lines.push(format!(
            "rm -f /tmp/.X{}-lock /tmp/.X11-unix/X{}",
            layout.display_number, layout.display_number
        ));
        if env.preserve_primary_display {
            lines.push("fi".to_string());
        }
    }
    Ok(join(&lines))
}

/// The tools the desktop needs, and how to find
/// the missing ones (TS
/// `FIND_MISSING_DESKTOP_TOOLS`).
const FIND_MISSING_DESKTOP_TOOLS: [&str; 4] = [
    r#"missing="""#,
    r#"for pair in python3:python3 flock:util-linux Xvfb:xvfb xdpyinfo:x11-utils x11vnc:x11vnc fluxbox:fluxbox xdotool:xdotool wmctrl:wmctrl scrot:scrot xterm:xterm; do command -v "${pair%%:*}" >/dev/null 2>&1 || missing="$missing ${pair#*:}"; done"#,
    r#"if ! command -v websockify >/dev/null 2>&1 && [ ! -x /opt/noVNC/utils/websockify/run ]; then missing="$missing websockify"; fi"#,
    r#"if [ ! -d /usr/share/novnc ] && [ ! -d /opt/noVNC ]; then missing="$missing novnc"; fi"#,
];

/// The browser policy the hosted desktops run
/// with (TS `BROWSER_POLICY`): Rakazo keeps
/// credentials itself, so the browser's own
/// save-password, address and card prompts stay
/// off; pop-ups open.
pub const BROWSER_POLICY: &str = r#"{"PasswordManagerEnabled":false,"AutofillAddressEnabled":false,"AutofillCreditCardEnabled":false,"DefaultPopupsSetting":1,"CommandLineFlagSecurityWarningsEnabled":false}"#;

/// Managed policy directories (TS `BROWSER_POLICY_DIRS`).
const BROWSER_POLICY_DIRS: [&str; 4] = [
    "/etc/chromium/policies/managed",
    "/etc/chromium-browser/policies/managed",
    "/etc/opt/chrome/policies/managed",
    "/etc/brave/policies/managed",
];

/// Chromium's own policy (TS `CHROMIUM_POLICY`):
/// its builds without Google API keys cannot
/// finish their own sign-in.
pub const CHROMIUM_POLICY: &str = r#"{"BrowserSignin":0}"#;

/// Managed policy directories only Chromium
/// reads (TS `CHROMIUM_POLICY_DIRS`).
const CHROMIUM_POLICY_DIRS: [&str; 2] = [
    "/etc/chromium/policies/managed",
    "/etc/chromium-browser/policies/managed",
];

/// APT with patience for the machine's own
/// package jobs (TS `APT`).
const APT: &str = "apt-get -o DPkg::Lock::Timeout=60";

/// Bot scripts often call the unversioned
/// `python` (TS `linkPythonCommand`); `root`
/// prefixes the link when not already root.
pub fn link_python_command(root: &str) -> String {
    format!(
        "command -v python >/dev/null 2>&1 || {root}ln -s \"$(command -v python3)\" /usr/local/bin/python || echo \"could not link python to python3\" >&2"
    )
}

/// Install the desktop tools in a minimal
/// Ubuntu sandbox, only if its image lacks
/// them (TS `PREPARE_LINUX_DESKTOP`, word for
/// word; the hash test pins it).
pub static PREPARE_LINUX_DESKTOP: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let mut lines: Vec<String> = vec![
            "set -eu".to_owned(),
            "if command -v flock >/dev/null 2>&1; then exec 9>/tmp/rakazo-desktop-prepare.lock; flock 9; fi".to_owned(),
        ];
    lines.extend(
        FIND_MISSING_DESKTOP_TOOLS
            .iter()
            .map(|line| line.to_string()),
    );
    lines.push(r#"if [ "$(id -u)" -eq 0 ]; then root=""; else root="sudo -n"; fi"#.to_owned());
    lines.push("apt_update() {".to_owned());
    lines.push("  tries=0".to_owned());
    lines.push(format!(
        "  while ! err=$($root {APT} update -qq --allow-releaseinfo-change-label 2>&1); do"
    ));
    lines.push(r#"    case "$err" in"#.to_owned());
    lines.push(r#"      *"Could not get lock"*|*"Unable to lock"*) tries=$((tries + 1)); [ "$tries" -lt 12 ] || { echo "$err" >&2; return 1; }; sleep 5 ;;"#.to_owned());
    lines.push(r#"      *) echo "$err" >&2; return 1 ;;"#.to_owned());
    lines.push("    esac".to_owned());
    lines.push("  done".to_owned());
    lines.push("}".to_owned());
    lines.push(r#"if [ -n "$missing" ]; then"#.to_owned());
    lines.push("  apt_update".to_owned());
    lines.push("  packages=$missing".to_owned());
    lines.push(r#"  case "$missing " in *" websockify "*) packages="$packages python3-websockify" ;; esac"#.to_owned());
    lines.push(format!(
            "  if ! $root env DEBIAN_FRONTEND=noninteractive {APT} install -y -qq --reinstall --no-remove $packages; then"
        ));
    lines.push(r#"    if command -v dpkg >/dev/null 2>&1; then $root env DEBIAN_FRONTEND=noninteractive dpkg --configure -a || true; fi"#.to_owned());
    lines.push(format!(
        "    $root env DEBIAN_FRONTEND=noninteractive {APT} install -y -qq --fix-broken --no-remove"
    ));
    lines.push(format!(
            "    $root env DEBIAN_FRONTEND=noninteractive {APT} install -y -qq --reinstall --no-remove $packages"
        ));
    lines.push("  fi".to_owned());
    lines.extend(
        FIND_MISSING_DESKTOP_TOOLS
            .iter()
            .map(|line| format!("  {line}")),
    );
    lines.push(r#"  if [ -n "$missing" ]; then echo "desktop tools still missing after install:$missing" >&2; exit 1; fi"#.to_owned());
    lines.push("fi".to_owned());
    lines.push(link_python_command("$root "));
    lines.push("if [ ! -e /usr/share/fonts/truetype/noto/NotoColorEmoji.ttf ]; then".to_owned());
    lines.push(format!(
            "  {{ apt_update && $root env DEBIAN_FRONTEND=noninteractive {APT} install -y -qq fonts-noto-color-emoji; }} || echo \"could not install the emoji font\" >&2"
        ));
    lines.push("fi".to_owned());
    lines.push(format!("policy={}", shell_quote(BROWSER_POLICY)));
    lines.push(format!("for dir in {}; do", BROWSER_POLICY_DIRS.join(" ")));
    lines.push(
        r#"  [ "$(cat "$dir/rakazo-browser.json" 2>/dev/null)" = "$policy" ] && continue"#
            .to_owned(),
    );
    lines.push(r#"  printf '%s\n' "$policy" | $root sh -c 'mkdir -p "$1" && cat > "$1/rakazo-browser.json"' sh "$dir" || echo "could not set browser policy in $dir" >&2"#.to_owned());
    lines.push("done".to_owned());
    lines.push(format!("policy={}", shell_quote(CHROMIUM_POLICY)));
    lines.push(format!("for dir in {}; do", CHROMIUM_POLICY_DIRS.join(" ")));
    lines.push(
        r#"  [ "$(cat "$dir/rakazo-chromium.json" 2>/dev/null)" = "$policy" ] && continue"#
            .to_owned(),
    );
    lines.push(r#"  printf '%s\n' "$policy" | $root sh -c 'mkdir -p "$1" && cat > "$1/rakazo-chromium.json"' sh "$dir" || echo "could not set Chromium policy in $dir" >&2"#.to_owned());
    lines.push("done".to_owned());
    lines.join("\n")
});

/// Install Google Chrome on images that ship
/// without a browser (TS `INSTALL_LINUX_BROWSER`).
pub static INSTALL_LINUX_BROWSER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    [
            "if ! command -v google-chrome >/dev/null && ! command -v chromium >/dev/null; then".to_owned(),
            r#"  if [ "$(id -u)" -eq 0 ]; then root=""; else root="sudo -n"; fi"#.to_owned(),
            "  package=$(mktemp /tmp/rakazo-chrome-XXXXXX.deb)".to_owned(),
            "  trap 'rm -f \"$package\"' EXIT".to_owned(),
            r#"  curl -fsSL https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb -o "$package""#.to_owned(),
            format!("  $root env DEBIAN_FRONTEND=noninteractive {APT} install -y -qq \"$package\""),
            "fi".to_owned(),
        ]
        .join("\n")
});

/// Fail unless every desktop tool is installed
/// and a virtual display answers (TS
/// `VERIFY_LINUX_DESKTOP`).
pub static VERIFY_LINUX_DESKTOP: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let mut lines: Vec<String> = vec!["set -eu".to_owned()];
    lines.extend(
        FIND_MISSING_DESKTOP_TOOLS
            .iter()
            .map(|line| line.to_string()),
    );
    lines.extend([
        r#"if [ -n "$missing" ]; then echo "missing desktop tools:$missing" >&2; exit 1; fi"#
            .to_owned(),
        "Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &".to_owned(),
        "xvfb=$!".to_owned(),
        "ready=0".to_owned(),
        "for _ in $(seq 50); do".to_owned(),
        "  if xdpyinfo -display :99 >/dev/null 2>&1; then ready=1; break; fi".to_owned(),
        "  sleep 0.1".to_owned(),
        "done".to_owned(),
        r#"kill "$xvfb" 2>/dev/null || true"#.to_owned(),
        r#"wait "$xvfb" 2>/dev/null || true"#.to_owned(),
        r#"if [ "$ready" -ne 1 ]; then echo "Xvfb did not start" >&2; exit 1; fi"#.to_owned(),
    ]);
    lines.join("\n")
});

/// TS `renderStopScreenSessionCommand`.
pub(super) fn render_stop_screen_session_command(
    index: Option<i64>,
    env: &DesktopEnv,
) -> Result<Vec<String>, String> {
    if index == Some(0) {
        return Ok(Vec::new());
    }
    let layout = command_layout(index, env)?;
    let paths = screen_session_paths(&layout.display_number);
    let mut lines = screen_session_matchers();
    lines.push(format!(
        "screen_stop_recorded {} xdg-desktop-portal",
        paths.portal_pid
    ));
    lines.push(format!(
        "screen_stop_recorded {} xdg-desktop-portal-gtk",
        paths.gtk_pid
    ));
    lines.push(format!(
        "screen_stop_recorded {} dbus-daemon",
        paths.dbus_pid
    ));
    lines.push(format!("rm -f {}", paths.bus));
    if index.is_some() {
        return Ok(lines);
    }
    let mut wrapped = vec![format!(
        "if [ \"$desktop_display\" != \"{}\" ]; then",
        env.display_start
    )];
    wrapped.extend(lines);
    wrapped.push("fi".to_string());
    Ok(wrapped)
}

pub(super) fn screen_session_paths(display_number: &str) -> SessionPaths {
    SessionPaths {
        bus: format!("/tmp/rakazo/dbus-session-{display_number}"),
        dbus_pid: format!("/tmp/rakazo/dbus-pid-{display_number}"),
        portal_pid: format!("/tmp/rakazo/portal-pid-{display_number}"),
        gtk_pid: format!("/tmp/rakazo/portal-gtk-pid-{display_number}"),
        portal_log: format!("/tmp/rakazo/portal-{display_number}.log"),
        gtk_log: format!("/tmp/rakazo/portal-gtk-{display_number}.log"),
    }
}
/// TS `screenSessionMatchers`: pid-file records verified by start time + exe.
pub(super) fn screen_session_matchers() -> Vec<String> {
    owned(&[
        "screen_starttime() {",
        r#"  screen_stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 1"#,
        r#"  case "$screen_stat" in"#,
        r#"    *')'*) ;;"#,
        "    *) return 1 ;;",
        "  esac",
        r#"  screen_rest=${screen_stat##*)}"#,
        "  set -f",
        "  set -- $screen_rest",
        "  set +f",
        r#"  [ "$#" -ge 20 ] || return 1"#,
        r#"  case "${20}" in ''|*[!0-9]*) return 1 ;; esac"#,
        r#"  screen_starttime_value=${20}"#,
        "}",
        "screen_record() {",
        r#"  screen_starttime "$1" || return 1"#,
        r#"  printf '%s %s\n' "$1" "$screen_starttime_value" >"$2""#,
        "}",
        "screen_live() {",
        r#"  case "$1" in ''|*[!0-9]*|0|1) return 1 ;; esac"#,
        r#"  kill -0 "$1" 2>/dev/null || return 1"#,
        r#"  case "$(readlink "/proc/$1/exe" 2>/dev/null || true)" in"#,
        r#"    */"$2"|"$2") return 0 ;;"#,
        "  esac",
        "  return 1",
        "}",
        "screen_starting() {",
        r#"  kill -0 "$1" 2>/dev/null || return 1"#,
        r#"  case "$(readlink "/proc/$1/exe" 2>/dev/null || true)" in"#,
        r#"    */"$2"|"$2"|*/bash|*/dash|*/sh|*/nohup) return 0 ;;"#,
        "  esac",
        "  return 1",
        "}",
        "screen_recorded() {",
        r#"  [ -r "$1" ] || return 1"#,
        r#"  screen_recorded_exe=$2"#,
        r#"  screen_line=$(cat "$1" 2>/dev/null || true)"#,
        r#"  case "$screen_line" in"#,
        r#"    *' '*) ;;"#,
        "    *) return 1 ;;",
        "  esac",
        r#"  screen_recorded_pid=${screen_line%% *}"#,
        r#"  screen_recorded_start=${screen_line#* }"#,
        r#"  case "$screen_recorded_start" in ''|*[!0-9]*) return 1 ;; esac"#,
        r#"  kill -0 "$screen_recorded_pid" 2>/dev/null || return 1"#,
        r#"  screen_starttime "$screen_recorded_pid" || return 1"#,
        r#"  [ "$screen_starttime_value" = "$screen_recorded_start" ] || return 1"#,
        r#"  case "$(readlink "/proc/$screen_recorded_pid/exe" 2>/dev/null || true)" in"#,
        r#"    */"$screen_recorded_exe"|"$screen_recorded_exe") return 0 ;;"#,
        r#"    */"$screen_recorded_exe (deleted)"|"$screen_recorded_exe (deleted)") return 0 ;;"#,
        "  esac",
        "  return 1",
        "}",
        "screen_stop_recorded() {",
        r#"  if screen_recorded "$1" "$2"; then"#,
        r#"    kill "$screen_recorded_pid" 2>/dev/null || true"#,
        r#"    kill -KILL "$screen_recorded_pid" 2>/dev/null || true"#,
        "  fi",
        r#"  rm -f "$1""#,
        "}",
    ])
}

pub(super) struct SessionPaths {
    pub(super) bus: String,
    pub(super) dbus_pid: String,
    pub(super) portal_pid: String,
    pub(super) gtk_pid: String,
    pub(super) portal_log: String,
    pub(super) gtk_log: String,
}
