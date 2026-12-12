//! TS source: ~/projects/rakazo/packages/core/src/node/desktop-runtime.ts
//! (screen shell-command generation: ensure/interactive/terminal/stop/reset)
//! TS source: ~/projects/rakazo/packages/core/src/node/terminal-server.ts
//! (the Python PTY server program the terminal command installs)
//! TS source: ~/projects/rakazo/packages/core/src/node/browser-ready.ts
//! (the CDP readiness wait embedded in the ensure command)
//!
//! Behavior-for-behavior port of the command builders the supervisor's
//! Docker screen paths run inside a computer container. Only the entry
//! points the supervisor uses are ported (ensure, interactive, terminal,
//! stop-extra, stop-transports, reset, stop-browser); the core-side
//! persisted-slot commands (managedDesktopCommand, desktopWorkCommand,
//! releaseDesktopCommand, configureBrowserEgressCommand) serve the
//! non-Docker desktop runtime and stay unported. Layouts are concrete
//! (`screenPorts(index)`) or the generic `$desktop_*` form the reset
//! script replays per index, exactly as in TS.

use sha2::{Digest, Sha256};

/// TS `MAX_DESKTOP_DISPLAY` (also in spec.rs; kept there for spec tests).
pub use crate::spec::MAX_DESKTOP_DISPLAY;

/// TS `BROWSER_APPLICATIONS`: applications the image aliases to its browser.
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

/// TS `DesktopEnvironment` (the fields the command builders read).
#[derive(Clone, Copy, Debug)]
pub struct DesktopEnv {
    pub home_dir: &'static str,
    pub browser_profiles_dir: &'static str,
    pub display_start: i64,
    pub preserve_primary_display: bool,
    pub port_start: Option<i64>,
    pub bind_host: &'static str,
}

/// TS `DEFAULT_DESKTOP_ENV`.
pub const DEFAULT_DESKTOP_ENV: DesktopEnv = DesktopEnv {
    home_dir: "/home/rakazo",
    browser_profiles_dir: "/home/rakazo/.browser-profiles",
    display_start: 1,
    preserve_primary_display: true,
    port_start: None,
    bind_host: "127.0.0.1",
};

/// TS supervisor-logic `DOCKER_DESKTOP_ENV`: Docker forwarding reaches the
/// isolated container's bridge interface, so the gateway binds 0.0.0.0.
pub const DOCKER_DESKTOP_ENV: DesktopEnv = DesktopEnv {
    bind_host: "0.0.0.0",
    ..DEFAULT_DESKTOP_ENV
};

const TARGETS: &str = "/tmp/rakazo/desktop-targets";
const TERMINAL_SERVER: &str = "/tmp/rakazo/rakazo-terminal.py";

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

fn gateway_host(host: &str) -> Result<String, String> {
    // TS: localhost, ::, or an IPv4 literal only.
    let valid = host == "localhost" || host == "::" || host.parse::<std::net::Ipv4Addr>().is_ok();
    if !valid {
        return Err("invalid screen gateway bind host".to_string());
    }
    Ok(host.to_string())
}

fn gateway_probe_host(host: &str) -> &str {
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
        bind_host: gateway_host(env.bind_host)?,
        view_port: port.clone(),
        control_port: port,
        debug_port: (9221 + display_number).to_string(),
    })
}

/// TS `commandLayout`: fixed layout, or the generic shell-variable layout.
fn command_layout(index: Option<i64>, env: &DesktopEnv) -> Result<ScreenLayout, String> {
    match index {
        Some(index) => screen_ports(index, env),
        None => Ok(ScreenLayout {
            display: ":${desktop_display}".to_string(),
            display_number: "${desktop_display}".to_string(),
            bind_host: gateway_host(env.bind_host)?,
            view_port: env.port_start.unwrap_or(6080).to_string(),
            control_port: env.port_start.unwrap_or(6080).to_string(),
            debug_port: "${desktop_debug}".to_string(),
        }),
    }
}

/// TS `layoutVariables`: the generic form reads and validates `$1`.
fn layout_variables(index: Option<i64>, env: &DesktopEnv) -> Vec<String> {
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
fn quote_layout(value: &str) -> String {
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

/// TS `shellQuote`: single-quote a value for POSIX shell.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn browser_key_for_screen(screen_id: &str) -> String {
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

fn browser_pid_path_for_screen(screen_id: &str) -> String {
    format!(
        "/tmp/rakazo/browser-pid-{}",
        browser_key_for_screen(screen_id)
    )
}

fn browser_egress_path(screen_id: &str) -> String {
    format!(
        "/tmp/rakazo/browser-egress-{}",
        browser_key_for_screen(screen_id)
    )
}

/// TS `browserLauncherPath`.
pub fn browser_launcher_path(display_number: &str) -> String {
    format!("/tmp/rakazo/browser-launch-{display_number}")
}

fn join(lines: &[String]) -> String {
    lines.join("\n")
}

fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|s| s.to_string()).collect()
}

/// TS `browserRunningFunction`: pid/cmdline matching for one profile's Chromium.
fn browser_running_function(profile: &str, pid_file: &str) -> Vec<String> {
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

struct SessionPaths {
    bus: String,
    dbus_pid: String,
    portal_pid: String,
    gtk_pid: String,
    portal_log: String,
    gtk_log: String,
}

fn screen_session_paths(display_number: &str) -> SessionPaths {
    SessionPaths {
        bus: format!("/tmp/rakazo/dbus-session-{display_number}"),
        dbus_pid: format!("/tmp/rakazo/dbus-pid-{display_number}"),
        portal_pid: format!("/tmp/rakazo/portal-pid-{display_number}"),
        gtk_pid: format!("/tmp/rakazo/portal-gtk-pid-{display_number}"),
        portal_log: format!("/tmp/rakazo/portal-{display_number}.log"),
        gtk_log: format!("/tmp/rakazo/portal-gtk-{display_number}.log"),
    }
}

const DESKTOP_PORTAL: &str = "/usr/libexec/xdg-desktop-portal";
const DESKTOP_PORTAL_GTK: &str = "/usr/libexec/xdg-desktop-portal-gtk";

fn portal_start_line(binary: &str, display: &str, log: &str) -> String {
    format!(
        "DISPLAY={display} DBUS_SESSION_BUS_ADDRESS=\"$DBUS_SESSION_BUS_ADDRESS\" nohup {binary} 8>&- 9>&- </dev/null >{log} 2>&1 &"
    )
}

fn screen_activation_line(display: &str) -> String {
    format!(
        "if command -v dbus-update-activation-environment >/dev/null 2>&1; then dbus-update-activation-environment DISPLAY={display} || exit 1; fi"
    )
}

fn screen_claim_gtk_lines(display: &str, log: &str) -> Vec<String> {
    let mut lines = owned(&["screen_claim_gtk() {"]);
    lines.push(format!(
        "  {}",
        portal_start_line(DESKTOP_PORTAL_GTK, display, log)
    ));
    lines.extend(owned(&[
        "  screen_gtk_pid=$!",
        "  screen_gtk_ready=0",
        "  for i in $(seq 1 50); do",
        r#"    screen_starting "$screen_gtk_pid" xdg-desktop-portal-gtk || break"#,
        r#"    if dbus-send --session --print-reply --dest=org.freedesktop.DBus \"#,
        r#"        /org/freedesktop/DBus org.freedesktop.DBus.NameHasOwner \"#,
        r#"        string:org.freedesktop.impl.portal.desktop.gtk 2>/dev/null | grep -q 'boolean true'; then"#,
        "      screen_gtk_ready=1",
        "      break",
        "    fi",
        "    sleep 0.1",
        "  done",
        r#"  if [ "$screen_gtk_ready" -ne 1 ]; then"#,
        r#"    if screen_live "$screen_gtk_pid" xdg-desktop-portal-gtk; then"#,
        r#"      kill "$screen_gtk_pid" 2>/dev/null || true"#,
        r#"      kill -KILL "$screen_gtk_pid" 2>/dev/null || true"#,
        "    fi",
        "    echo 'screen file chooser did not claim the bus' >&2",
        "    exit 1",
        "  fi",
        r#"  screen_record "$screen_gtk_pid" "$screen_gtk_pid_file""#,
        "}",
    ]));
    lines
}

/// TS `screenSessionMatchers`: pid-file records verified by start time + exe.
fn screen_session_matchers() -> Vec<String> {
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

/// TS `renderStartScreenSessionCommand`.
fn render_start_screen_session_command(
    index: Option<i64>,
    env: &DesktopEnv,
) -> Result<Vec<String>, String> {
    if index == Some(0) {
        return Ok(Vec::new());
    }
    let layout = command_layout(index, env)?;
    let paths = screen_session_paths(&layout.display_number);
    let mut lines = vec![
        format!("screen_bus_file={}", paths.bus),
        format!("screen_dbus_pid_file={}", paths.dbus_pid),
        format!("screen_portal_pid_file={}", paths.portal_pid),
        format!("screen_gtk_pid_file={}", paths.gtk_pid),
    ];
    lines.extend(screen_session_matchers());
    lines.extend(screen_claim_gtk_lines(&layout.display, &paths.gtk_log));
    lines.push("screen_portals=0".to_string());
    lines.push(format!(
        "if [ -x {DESKTOP_PORTAL} ] && [ -x {DESKTOP_PORTAL_GTK} ]; then screen_portals=1; fi"
    ));
    lines.extend(owned(&[
        "screen_bus_alive=0",
        r#"if [ -r "$screen_bus_file" ] && screen_recorded "$screen_dbus_pid_file" dbus-daemon; then screen_bus_alive=1; fi"#,
        r#"if [ "$screen_bus_alive" -eq 0 ]; then"#,
        r#"  screen_stop_recorded "$screen_portal_pid_file" xdg-desktop-portal"#,
        r#"  screen_stop_recorded "$screen_gtk_pid_file" xdg-desktop-portal-gtk"#,
        r#"  screen_stop_recorded "$screen_dbus_pid_file" dbus-daemon"#,
        r#"  rm -f "$screen_bus_file""#,
        "    if command -v dbus-launch >/dev/null 2>&1; then",
    ]));
    lines.push(format!(
        "      eval \"$(DISPLAY={} dbus-launch --sh-syntax)\"",
        layout.display
    ));
    lines.extend(owned(&[
        r#"      if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] || [ -z "${DBUS_SESSION_BUS_PID:-}" ]; then echo 'screen session bus did not start' >&2; exit 1; fi"#,
        r#"      printf 'export DBUS_SESSION_BUS_ADDRESS=%q\nexport DBUS_SESSION_BUS_PID=%q\n' "$DBUS_SESSION_BUS_ADDRESS" "$DBUS_SESSION_BUS_PID" >"$screen_bus_file""#,
        r#"      screen_record "$DBUS_SESSION_BUS_PID" "$screen_dbus_pid_file""#,
    ]));
    lines.push(format!("      {}", screen_activation_line(&layout.display)));
    lines.extend(owned(&[
        r#"      if [ "$screen_portals" -eq 1 ]; then"#,
        "        screen_claim_gtk",
    ]));
    lines.push(format!(
        "        {}",
        portal_start_line(DESKTOP_PORTAL, &layout.display, &paths.portal_log)
    ));
    lines.extend(owned(&[
        r#"        screen_record "$!" "$screen_portal_pid_file""#,
        "      fi",
        "      unset DBUS_SESSION_BUS_ADDRESS DBUS_SESSION_BUS_PID",
        "    fi",
        "  else",
        r#"    . "$screen_bus_file""#,
    ]));
    lines.push(format!("    {}", screen_activation_line(&layout.display)));
    lines.extend(owned(&[
        r#"    if [ "$screen_portals" -eq 1 ]; then"#,
        r#"      if ! screen_recorded "$screen_gtk_pid_file" xdg-desktop-portal-gtk; then"#,
        "        screen_claim_gtk",
        "      fi",
        r#"      if ! screen_recorded "$screen_portal_pid_file" xdg-desktop-portal; then"#,
    ]));
    lines.push(format!(
        "        {}",
        portal_start_line(DESKTOP_PORTAL, &layout.display, &paths.portal_log)
    ));
    lines.extend(owned(&[
        r#"        screen_record "$!" "$screen_portal_pid_file""#,
        "      fi",
        "    fi",
        "    unset DBUS_SESSION_BUS_ADDRESS DBUS_SESSION_BUS_PID",
        "  fi",
    ]));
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

/// TS `renderStopScreenSessionCommand`.
fn render_stop_screen_session_command(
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

/// TS `browserSessionBusLines`.
fn browser_session_bus_lines(index: Option<i64>, env: &DesktopEnv) -> Vec<String> {
    match index {
        Some(0) => owned(&[
            r#"if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -r /tmp/rakazo/dbus-session ]; then . /tmp/rakazo/dbus-session; fi"#,
        ]),
        None => vec![
            format!(
                "if [ \"$desktop_display\" = \"{}\" ]; then",
                env.display_start
            ),
            r#"  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && [ -r /tmp/rakazo/dbus-session ]; then . /tmp/rakazo/dbus-session; fi"#
                .to_string(),
            "else".to_string(),
            "  screen_bus=/tmp/rakazo/dbus-session-$desktop_display".to_string(),
            r#"  if [ -r "$screen_bus" ]; then . "$screen_bus"; else unset DBUS_SESSION_BUS_ADDRESS; fi"#
                .to_string(),
            "  unset screen_bus".to_string(),
            "fi".to_string(),
        ],
        Some(index) => {
            let bus = format!("/tmp/rakazo/dbus-session-{}", env.display_start + index);
            vec![format!(
                "if [ -r {bus} ]; then . {bus}; else unset DBUS_SESSION_BUS_ADDRESS; fi"
            )]
        }
    }
}

/// TS `browserLauncherCommand`: the per-screen browser wrapper script.
fn browser_launcher_command(
    index: Option<i64>,
    screen_id: &str,
    env: &DesktopEnv,
) -> Result<String, String> {
    let layout = command_layout(index, env)?;
    let profile = shell_quote(&browser_profile_path_for_screen(screen_id, env));
    let egress = shell_quote(&browser_egress_path(screen_id));
    let mut lines = owned(&["#!/bin/bash", "set -eu"]);
    if index.is_none() {
        lines.extend(owned(&[
            r#"desktop_display="${0##*-}""#,
            "desktop_debug=$((9221 + desktop_display))",
        ]));
    }
    lines.push(
        "browser=$(command -v rakazo-browser || command -v google-chrome || command -v google-chrome-stable || command -v chromium || command -v chromium-browser)"
            .to_string(),
    );
    lines.push(format!(
        "export DISPLAY={} HOME={}",
        layout.display,
        shell_quote(env.home_dir)
    ));
    lines.push(
        r#"if [[ ! -v RAKAZO_BROWSER_PROXY_PAC_URL || -z "$RAKAZO_BROWSER_PROXY_PAC_URL" ]]; then"#
            .to_string(),
    );
    lines.push(format!("  if [ -f {egress} ]; then"));
    lines.push(format!(
        "    RAKAZO_BROWSER_PROXY_PAC_URL=$(sed -n '3p' {egress})"
    ));
    lines.extend(owned(&[
        "    export RAKAZO_BROWSER_PROXY_PAC_URL",
        "  fi",
        "fi",
    ]));
    lines.extend(browser_session_bus_lines(index, env));
    lines.extend(owned(&[
        r#"if [ -n "${LD_PRELOAD:-}" ]; then"#,
        r#"  _kept="""#,
        r#"  _rest="$LD_PRELOAD""#,
        r#"  while [ -n "$_rest" ]; do"#,
        r#"    case "$_rest" in"#,
        r#"      *[:\ ]*) _entry="${_rest%%[: ]*}"; _rest="${_rest#*[: ]}" ;;"#,
        r#"      *) _entry="$_rest"; _rest="" ;;"#,
        "    esac",
        r#"    case "$_entry" in"#,
        r#"      *libnss_wrapper.so|"") ;;"#,
        r#"      *) _kept="${_kept:+$_kept:}$_entry" ;;"#,
        "    esac",
        "  done",
        r#"  if [ -n "$_kept" ]; then export LD_PRELOAD="$_kept"; else unset LD_PRELOAD; fi"#,
        "  unset _kept _rest _entry",
        "fi",
        r#"case "${browser##*/}" in"#,
    ]));
    lines.push(format!(
        "  rakazo-browser) exec \"$browser\" --user-data-dir={profile} \"$@\" ;;"
    ));
    lines.push(format!(
        "  *) exec \"$browser\" --test-type --no-sandbox --disable-dev-shm-usage --disable-gpu --enable-unsafe-swiftshader --no-first-run --no-default-browser-check --disable-session-crashed-bubble --hide-crash-restore-bubble --password-store=basic --restore-last-session --start-maximized --remote-debugging-address=127.0.0.1 --remote-debugging-port={} --user-data-dir={profile} \"$@\" ;;",
        layout.debug_port
    ));
    lines.push("esac".to_string());
    Ok(join(&lines))
}

/// TS `CLOSE_BROWSER`: Browser.close over the DevTools websocket.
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

fn stop_profile_directories_command(profile_list: &str) -> String {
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

/// TS `stopAllDesktopBrowsersCommand`.
pub fn stop_all_desktop_browsers_command(env: &DesktopEnv) -> String {
    stop_profile_directories_command(&format!(
        "{}/chromium-bot-*",
        shell_quote(env.browser_profiles_dir)
    ))
}

/// TS `quiesceBrowserProfilesCommand`.
pub fn quiesce_browser_profiles_command(env: &DesktopEnv) -> String {
    let root = shell_quote(env.browser_profiles_dir);
    stop_profile_directories_command(&format!(
        "{root}/chromium {root}/chromium-bot-* {root}/chromium-screen-*"
    ))
}

fn revoke_target_command(kind: &str, display: &str) -> String {
    format!(
        "mkdir -p {TARGETS}; : >/tmp/rakazo/{kind}-target-next-{display}; mv /tmp/rakazo/{kind}-target-next-{display} {TARGETS}/{kind}-{display}"
    )
}

fn stop_vnc_command(kind: &str, layout: &ScreenLayout) -> String {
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

fn terminal_server_pattern(socket: &str) -> String {
    format!("^([^ ]*/)?python[0-9.]* (-I )?{TERMINAL_SERVER} {socket}( |$)")
}

fn stop_terminal_command(layout: &ScreenLayout) -> String {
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

fn proxy_environment_command() -> String {
    join(&owned(&[
        &format!(
            "if command -v websockify >/dev/null 2>&1; then proxy=$(command -v websockify); elif [ -x /opt/noVNC/utils/websockify/run ]; then proxy=/opt/noVNC/utils/websockify/run; else echo \"websockify is required\" >&2; exit {SCREEN_NOT_READY_EXIT}; fi"
        ),
        &format!(
            "if [ -d /usr/share/novnc ]; then web=/usr/share/novnc; elif [ -d /opt/noVNC ]; then web=/opt/noVNC; else echo \"noVNC is required\" >&2; exit {SCREEN_NOT_READY_EXIT}; fi"
        ),
    ]))
}

fn gateway_command(port: &str, host: &str) -> Result<String, String> {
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

fn render_stop_screen_transports_command(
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

/// TS `stopScreenTransportsCommand`.
pub fn stop_screen_transports_command(index: i64, env: &DesktopEnv) -> Result<String, String> {
    render_stop_screen_transports_command(Some(index), env)
}

fn render_stop_extra_screen_command(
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

/// TS `stopExtraScreenCommand`.
pub fn stop_extra_screen_command(
    index: i64,
    screen_id: &str,
    env: &DesktopEnv,
) -> Result<String, String> {
    render_stop_extra_screen_command(Some(index), screen_id, env)
}

/// TS `resetDesktopRuntimeCommand`.
pub fn reset_desktop_runtime_command(env: &DesktopEnv) -> Result<String, String> {
    let port = env.port_start.unwrap_or(6080);
    let gateway_pattern = format!(
        "^([^ ]*/)?python[0-9.]* +(-m +websockify|[^ ]*websockify[^ ]*) +.*[ :]{port}( |$)"
    );
    let mut stop_lines = layout_variables(None, env);
    stop_lines.push(render_stop_screen_transports_command(None, env)?);
    stop_lines.extend(render_stop_screen_session_command(None, env)?);
    if env.preserve_primary_display {
        stop_lines.push(format!(
            "if [ \"$desktop_display\" != \"{}\" ]; then",
            env.display_start
        ));
    }
    stop_lines.extend(owned(&[
        r#"pkill -f "[X]vfb :${desktop_display} -screen" || true"#,
        r#"pkill -f "[f]luxbox -rc /tmp/fluxbox-home-${desktop_display}/.fluxbox/init" || true"#,
    ]));
    if env.preserve_primary_display {
        stop_lines.push("fi".to_string());
    }
    let stop = join(&stop_lines);
    let lines = vec![
        "set -eu".to_string(),
        format!("pkill -f {} || true", shell_quote(&gateway_pattern)),
        "sleep 0.1".to_string(),
        format!("pkill -KILL -f {} || true", shell_quote(&gateway_pattern)),
        stop_all_desktop_browsers_command(env),
        "for marker in /tmp/rakazo/browser-profile-*; do".to_string(),
        r#"  [ -f "$marker" ] || continue"#.to_string(),
        "  display=${marker##*-}".to_string(),
        r#"  [[ "$display" =~ ^(0|[1-9][0-9]{0,4})$ ]] || continue"#.to_string(),
        format!(
            "  [ \"$display\" -ge {} ] && [ \"$display\" -le {MAX_DESKTOP_DISPLAY} ] || continue",
            env.display_start
        ),
        format!("  index=$((display - {}))", env.display_start),
        format!("  bash -eu -c {} desktop \"$index\"", shell_quote(&stop)),
        "done".to_string(),
        "pkill -f '^([^ ]*/)?x11vnc .* -rfbport 5900( |$)' || true".to_string(),
        format!(
            "rm -f {TARGETS}/view-* {TARGETS}/control-* /tmp/rakazo/browser-pid-* /tmp/rakazo/browser-profile-* /tmp/rakazo/browser-launch-*"
        ),
    ];
    Ok(join(&lines))
}

/// TS `TERMINAL_MENU_COMMAND`.
pub const TERMINAL_MENU_COMMAND: &str = "xterm -bg rgb:11/11/13 -fg rgb:e8/e8/ea -cr rgb:e8/e8/ea -title Terminal -xrm 'XTerm*selectToClipboard: true'";

/// TS `prepareBrowserProfileCommand`.
pub fn prepare_browser_profile_command(screen_id: &str, env: &DesktopEnv) -> String {
    format!(
        "mkdir -p {}",
        shell_quote(&browser_profile_path_for_screen(screen_id, env))
    )
}

fn render_ensure_screen_command(
    index: Option<i64>,
    screen_id: &str,
    view_token: &str,
    env: &DesktopEnv,
) -> Result<String, String> {
    let layout = command_layout(index, env)?;
    let flux_home = format!("/tmp/fluxbox-home-{}", layout.display_number);
    let log = format!("/tmp/rakazo/screen-{}", layout.display_number);
    let profile = browser_profile_path_for_screen(screen_id, env);
    let pid_file = browser_pid_path_for_screen(screen_id);
    let launcher = browser_launcher_path(&layout.display_number);
    let mut setup_display: Vec<String> = Vec::new();
    if index == Some(0) && env.preserve_primary_display {
        setup_display.push(format!(
            "for i in $(seq 1 100); do xdpyinfo -display {} >/dev/null 2>&1 && break; sleep 0.1; done",
            layout.display
        ));
    } else {
        setup_display.push(format!("mkdir -p {flux_home}/.fluxbox"));
        setup_display.push(format!(
            r##"{{ [ -r /etc/rakazo/fluxbox/menu ] && sed "s#{{rakazo-browser\([ }}]\)#{{{launcher}}}\1#g" /etc/rakazo/fluxbox/menu || printf '[begin] (Desktop)\n[exec] (Browser) {{%s}}\n[exec] (Terminal) {{%s}}\n[end]\n' {launcher} {}; }} >{flux_home}/.fluxbox/menu"##,
            shell_quote(TERMINAL_MENU_COMMAND)
        ));
        setup_display.extend(owned(&[
            &format!("if ! xdpyinfo -display {} >/dev/null 2>&1; then", layout.display),
            &format!("  mkdir -p /tmp/rakazo {flux_home}/.fluxbox /tmp/.X11-unix"),
            &format!(
                "  rm -f /tmp/.X{}-lock /tmp/.X11-unix/X{}",
                layout.display_number, layout.display_number
            ),
            &format!(
                "  nohup Xvfb {} -screen 0 1280x800x24 -ac +extension RANDR +render -noreset -nolisten tcp 8>&- 9>&- </dev/null >{log}-xvfb.log 2>&1 &",
                layout.display
            ),
            &format!(
                "  for i in $(seq 1 100); do xdpyinfo -display {} >/dev/null 2>&1 && break; sleep 0.1; done",
                layout.display
            ),
            &format!(
                "  if ! xdpyinfo -display {} >/dev/null 2>&1; then echo 'computer display did not start' >&2; tail -c 2000 {log}-xvfb.log >&2 || true; exit {SCREEN_NOT_READY_EXIT}; fi",
                layout.display
            ),
            &format!(
                r#"  if [ -f /etc/rakazo/fluxbox/init ]; then cp /etc/rakazo/fluxbox/init {flux_home}/.fluxbox/init; else printf "session.screen0.toolbar.visible: false\n" >{flux_home}/.fluxbox/init; fi"#
            ),
            &format!(
                "  cp /etc/rakazo/fluxbox/apps {flux_home}/.fluxbox/apps 2>/dev/null || true"
            ),
            &format!(
                r#"  printf '\nsession.menuFile: %s\n' {flux_home}/.fluxbox/menu >>{flux_home}/.fluxbox/init"#
            ),
            &format!(
                r##"  mkdir -p {flux_home}/bin && printf '#!/bin/sh\nexec xsetroot -solid "#111113"\n' >{flux_home}/bin/fbsetbg && chmod +x {flux_home}/bin/fbsetbg"##
            ),
            &format!(
                "  mkdir -p {}",
                shell_quote(&format!("{}/.fluxbox", env.home_dir))
            ),
            &format!(
                "  PATH={flux_home}/bin:$PATH HOME={} CHROME_USER_DATA_DIR={} BROWSER={launcher} DISPLAY={} nohup fluxbox -rc {flux_home}/.fluxbox/init 8>&- 9>&- </dev/null >{log}-fluxbox.log 2>&1 &",
                shell_quote(env.home_dir),
                shell_quote(&profile),
                layout.display
            ),
            "fi",
        ]));
    }
    let target_file = format!("{TARGETS}/view-{}", layout.display_number);
    let socket = format!(
        "/tmp/rakazo/sockets/view-{}-${{desktop_view_token}}",
        layout.display_number
    );
    let setup_view: Vec<String> = vec![
        format!("mkdir -p {TARGETS} /tmp/rakazo/sockets"),
        format!(
            "if [ ! -S {socket} ] || ! pgrep -f {} >/dev/null; then",
            quote_layout(&format!(
                "^([^ ]*/)?x11vnc .* -viewonly -repeat .* -unixsock {socket}( |$)"
            ))
        ),
        stop_vnc_command("view", &layout),
        format!(
            "  nohup x11vnc -display {} -forever -shared -viewonly -repeat -nopw -rfbport 0 -unixsock {socket} -xkb -ncache 0 8>&- 9>&- </dev/null >{log}-x11vnc.log 2>&1 &",
            layout.display
        ),
        "fi".to_string(),
        format!("for i in $(seq 1 50); do [ -S {socket} ] && break; sleep 0.1; done"),
        format!(
            "if [ ! -S {socket} ]; then echo 'screen viewer did not start' >&2; tail -c 2000 {log}-x11vnc.log >&2 || true; exit {SCREEN_NOT_READY_EXIT}; fi"
        ),
        format!(r#"desired=$(printf '%s: unix_socket:%s\n' "$desktop_view_token" {socket})"#),
        format!(r#"if [ ! -f {target_file} ] || [ "$(cat {target_file})" != "$desired" ]; then"#),
        format!(
            r#"  printf '%s\n' "$desired" >/tmp/rakazo/view-target-next-{}"#,
            layout.display_number
        ),
        format!(
            "  mv /tmp/rakazo/view-target-next-{} {target_file}",
            layout.display_number
        ),
        "fi".to_string(),
        gateway_command(&layout.view_port, &layout.bind_host)?,
    ];
    let profile_dir = profile
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();
    let mut lines = vec!["set -eu".to_string()];
    lines.extend(layout_variables(index, env));
    lines.push(format!("desktop_view_token={}", shell_quote(view_token)));
    lines.extend(owned(&[
        r#"[[ "$desktop_view_token" =~ ^[a-zA-Z0-9_-]{1,64}$ ]] || exit 75"#,
        &proxy_environment_command(),
        "mkdir -p /tmp/rakazo",
        &format!(
            "printf %s {} >{launcher}",
            shell_quote(&browser_launcher_command(index, screen_id, env)?)
        ),
        &format!("chmod 700 {launcher}"),
    ]));
    lines.extend(setup_display);
    lines.push(format!(
        "xdpyinfo -display {} >/dev/null 2>&1 || {{ echo 'computer display is not running' >&2; exit 1; }}",
        layout.display
    ));
    lines.push(format!(
        "mkdir -p /tmp/rakazo {}",
        shell_quote(&profile_dir)
    ));
    lines.extend(browser_running_function(&profile, &pid_file));
    lines.push(format!(
        "printf %s {} >/tmp/rakazo/browser-profile-{}",
        shell_quote(&profile),
        layout.display_number
    ));
    lines.extend(render_start_screen_session_command(index, env)?);
    lines.extend(owned(&[
        "launch_browser() {",
        &format!("  {}", prepare_browser_profile_command(screen_id, env)),
        &format!(
            "  rm -f {}/SingletonLock {}/SingletonCookie {}/SingletonSocket",
            shell_quote(&profile),
            shell_quote(&profile),
            shell_quote(&profile)
        ),
        &format!("  nohup {launcher} 8>&- 9>&- </dev/null >{log}-browser.log 2>&1 & launched=$!"),
        &format!("  printf %s \"$launched\" >{pid_file}"),
        "}",
    ]));
    lines.extend(browser_ready_command(
        &layout.debug_port,
        &pid_file,
        &format!("{log}-browser.log"),
        SCREEN_NOT_READY_EXIT,
    ));
    lines.extend(setup_view);
    lines.push(format!(
        "for i in $(seq 1 50); do (echo >/dev/tcp/{}/{}) >/dev/null 2>&1 && exit 0; sleep 0.1; done",
        gateway_probe_host(&layout.bind_host),
        layout.view_port
    ));
    lines.extend(owned(&[
        "echo 'screen view port did not open' >&2",
        &format!("exit {SCREEN_NOT_READY_EXIT}"),
    ]));
    Ok(join(&lines))
}

/// TS `ensureScreenCommand` (supervisor wrapper passes the Docker env).
pub fn ensure_screen_command(
    index: i64,
    screen_id: &str,
    view_token: &str,
    env: &DesktopEnv,
) -> Result<String, String> {
    render_ensure_screen_command(Some(index), screen_id, view_token, env)
}

/// TS `interactiveScreenCommand` (supervisor wrapper binds the Docker host).
pub fn interactive_screen_command(
    interactive: bool,
    control_token: Option<&str>,
    layout: &ScreenLayout,
) -> Result<String, String> {
    let token_file = format!("/tmp/rakazo/control-token-{}", layout.display_number);
    let target_file = format!("{TARGETS}/control-{}", layout.display_number);
    let stop_processes = join(&owned(&[
        "set -eu",
        &revoke_target_command("control", &layout.display_number),
        &stop_vnc_command("control", layout),
        &stop_terminal_command(layout),
        &format!("rm -f {token_file}"),
    ]));
    if !interactive {
        return Ok(match control_token {
            None => stop_processes,
            Some(token) => join(&owned(&[
                &format!(
                    "if [ -f {token_file} ] && [ \"$(cat {token_file})\" = {} ]; then",
                    shell_quote(token)
                ),
                &stop_processes,
                r"printf 'RAKAZO_CONTROL_RELEASED\n'",
                "fi",
            ])),
        });
    }
    let Some(control_token) = control_token else {
        return Err("interactive screen requires a control token".to_string());
    };
    let socket = format!(
        "/tmp/rakazo/sockets/control-{}-{}",
        layout.display_number,
        browser_key_for_screen(control_token)
    );
    let process = quote_layout(&format!("^([^ ]*/)?x11vnc .* -unixsock {socket}( |$)"));
    let lines = vec![
        "set -eu".to_string(),
        format!(
            "if ! {{ [ -f {token_file} ] && [ \"$(cat {token_file})\" = {} ] && [ -S {socket} ] && pgrep -f {process} >/dev/null; }}; then",
            shell_quote(control_token)
        ),
        stop_processes,
        format!("mkdir -p {TARGETS} /tmp/rakazo/sockets"),
        format!(
            "nohup x11vnc -display {} -forever -shared -nopw -rfbport 0 -unixsock {socket} -xkb -ncache 0 -wait 5 -defer 5 8>&- 9>&- </dev/null >/tmp/rakazo/x11vnc-control-{}.log 2>&1 &",
            layout.display, layout.display_number
        ),
        format!(
            "for i in $(seq 1 50); do [ -S {socket} ] && pgrep -f {process} >/dev/null && break; sleep 0.1; done"
        ),
        format!("[ -S {socket} ] && pgrep -f {process} >/dev/null || exit 1"),
        format!("printf %s {} >{token_file}", shell_quote(control_token)),
        "fi".to_string(),
        format!(
            r"desired=$(printf '%s: unix_socket:%s\n' {} {socket})",
            shell_quote(control_token)
        ),
        format!(r#"if [ ! -f {target_file} ] || [ "$(cat {target_file})" != "$desired" ]; then"#),
        format!(
            "  printf '%s\\n' \"$desired\" >/tmp/rakazo/control-target-next-{}",
            layout.display_number
        ),
        format!(
            "  mv /tmp/rakazo/control-target-next-{} {target_file}",
            layout.display_number
        ),
        "fi".to_string(),
        gateway_command(&layout.control_port, &layout.bind_host)?,
    ];
    Ok(join(&lines))
}

/// TS `TERMINAL_SERVER_PROGRAM` (terminal-server.ts): the PTY server the
/// terminal command writes into the computer.
pub const TERMINAL_SERVER_PROGRAM: &str = r##"import fcntl, glob, os, pty, pwd, select, signal, socket, struct, sys, tempfile, termios

path, cwd, state = sys.argv[1], sys.argv[2], sys.argv[3]
MAX_FRAME = 1 << 20

def identity(env):
    try:
        pwd.getpwuid(os.getuid())
        return env, []
    except KeyError:
        pass
    env = dict(env, USER="rakazo", LOGNAME="rakazo")
    libraries = glob.glob("/usr/lib/*/libnss_wrapper.so") + glob.glob("/usr/lib/libnss_wrapper.so")
    if not libraries:
        return env, []
    uid, gid, home = os.getuid(), os.getgid(), env.get("HOME", "/")
    with open("/etc/passwd") as source:
        passwd = source.read()
    with open("/etc/group") as source:
        group = source.read()
    passwd += "rakazo:x:%d:%d:Rakazo:%s:/bin/bash\n" % (uid, gid, home)
    if not any(line.split(":")[2:3] == [str(gid)] for line in group.splitlines()):
        group += "rakazo:x:%d:\n" % gid
    names = {}
    for kind, content in (("passwd", passwd), ("group", group)):
        handle, name = tempfile.mkstemp(prefix=kind + "-", dir=state)
        with os.fdopen(handle, "w") as target:
            target.write(content)
        names[kind] = name
    return dict(
        env,
        LD_PRELOAD=libraries[0],
        NSS_WRAPPER_PASSWD=names["passwd"],
        NSS_WRAPPER_GROUP=names["group"],
    ), list(names.values())

def write_all(fd, data):
    while data:
        data = data[os.write(fd, data):]

def serve(conn):
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    env, temporary = identity(dict(os.environ, TERM="xterm-256color"))
    pid, fd = pty.fork()
    if pid == 0:
        try:
            os.chdir(cwd)
        except OSError:
            os.chdir(os.path.expanduser("~"))
        shell = env.get("SHELL") or "/bin/bash"
        os.execvpe(shell, [shell, "-l"], env)
    pending = b""
    try:
        while True:
            ready = select.select([conn, fd], [], [])[0]
            if fd in ready:
                try:
                    data = os.read(fd, 65536)
                except OSError:
                    break
                if not data:
                    break
                conn.sendall(data)
            if conn in ready:
                data = conn.recv(65536)
                if not data:
                    break
                pending += data
                while len(pending) >= 5:
                    kind = pending[0]
                    size = struct.unpack(">I", pending[1:5])[0]
                    if size > MAX_FRAME:
                        return
                    if len(pending) < 5 + size:
                        break
                    payload, pending = pending[5:5 + size], pending[5 + size:]
                    if kind == 0:
                        write_all(fd, payload)
                    elif kind == 1 and len(payload) == 4:
                        cols, rows = struct.unpack(">HH", payload)
                        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    finally:
        try:
            os.killpg(pid, signal.SIGHUP)
        except OSError:
            pass
        os.close(fd)
        conn.close()
        try:
            os.waitpid(pid, 0)
        except OSError:
            pass
        for name in temporary:
            try:
                os.unlink(name)
            except OSError:
                pass

try:
    os.unlink(path)
except FileNotFoundError:
    pass
os.makedirs(state, mode=0o700, exist_ok=True)
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
previous = os.umask(0o077)
server.bind(path)
os.umask(previous)
server.listen(8)
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
while True:
    conn = server.accept()[0]
    if os.fork() == 0:
        server.close()
        try:
            serve(conn)
        finally:
            os._exit(0)
    conn.close()
"##;

fn valid_terminal_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// TS `startTerminalCommand`.
pub fn start_terminal_command(
    control_token: &str,
    terminal_token: &str,
    cwd: &str,
    env: &DesktopEnv,
    layout: &ScreenLayout,
) -> Result<String, String> {
    if !valid_terminal_token(terminal_token) {
        return Err("invalid terminal token".to_string());
    }
    let display = &layout.display_number;
    let token_file = format!("/tmp/rakazo/control-token-{display}");
    let socket = format!(
        "/tmp/rakazo/sockets/terminal-{display}-{}",
        browser_key_for_screen(control_token)
    );
    let target = format!("{TARGETS}/terminal-{display}");
    let next = format!("/tmp/rakazo/terminal-target-next-{display}");
    let entry = format!(
        "printf '%s: unix_socket:%s\\n' {} {socket}",
        shell_quote(terminal_token)
    );
    let lines = vec![
        "set -e".to_string(),
        format!(
            "[ -f {token_file} ] && [ \"$(cat {token_file})\" = {} ] || exit 75",
            shell_quote(control_token)
        ),
        format!(
            "if [ -S {socket} ] && pgrep -f {} >/dev/null; then",
            quote_layout(&terminal_server_pattern(&socket))
        ),
        format!("  {{ cat {target} 2>/dev/null || true; {entry}; }} >{next}"),
        "else".to_string(),
        stop_terminal_command(layout),
        format!("  mkdir -p {TARGETS} /tmp/rakazo/sockets"),
        format!(
            "  printf %s {} >{TERMINAL_SERVER}.$$",
            shell_quote(TERMINAL_SERVER_PROGRAM)
        ),
        format!("  mv {TERMINAL_SERVER}.$$ {TERMINAL_SERVER}"),
        format!(
            "  HOME={} nohup python3 -I {TERMINAL_SERVER} {socket} {} /tmp/rakazo/terminal-state-{display} 8>&- 9>&- </dev/null >/tmp/rakazo/terminal-{display}.log 2>&1 &",
            shell_quote(env.home_dir),
            shell_quote(cwd)
        ),
        format!("  for i in $(seq 1 50); do [ -S {socket} ] && break; sleep 0.1; done"),
        format!("  [ -S {socket} ] || exit 1"),
        format!("  {entry} >{next}"),
        "fi".to_string(),
        format!("mv {next} {target}"),
    ];
    Ok(join(&lines))
}

/// TS `terminalCommand`.
pub fn terminal_command(
    control_token: &str,
    terminal_token: &str,
    cwd: &str,
    env: &DesktopEnv,
    layout: &ScreenLayout,
) -> Result<String, String> {
    Ok(join(&owned(&[
        &start_terminal_command(control_token, terminal_token, cwd, env, layout)?,
        &proxy_environment_command(),
        &gateway_command(&layout.control_port, &layout.bind_host)?,
    ])))
}

/// TS `browserReadyCommand` (browser-ready.ts).
pub fn browser_ready_command(
    debug_port: &str,
    pid_file: &str,
    browser_log: &str,
    screen_not_ready_exit: i32,
) -> Vec<String> {
    let mut lines = owned(&["port_open() {"]);
    lines.push(format!(
        "  timeout 2 bash -c 'exec 7<>/dev/tcp/127.0.0.1/$1' desktop {debug_port} 2>/dev/null"
    ));
    lines.extend(owned(&["}", "browser_answers() {"]));
    lines.push(format!(
        "  timeout 2 bash -c 'exec 7<>/dev/tcp/127.0.0.1/$1 && printf \"GET /json/version HTTP/1.1\\r\\nHost: 127.0.0.1\\r\\nConnection: close\\r\\n\\r\\n\" >&7 && IFS= read -r line <&7 && case \"$line\" in \"HTTP/1.\"*\" 200\"*) exit 0 ;; esac; exit 1' desktop {debug_port} 2>/dev/null"
    ));
    lines.extend(owned(&[
        "}",
        "browser_ready() {",
        r#"  if [ "$found_open" -eq 1 ]; then browser_answers; else port_open; fi"#,
        "}",
        &format!("restarted_file={pid_file}-restarted"),
        "restarted_recently() {",
        r#"  last=$(cat "$restarted_file" 2>/dev/null || echo 0)"#,
        r#"  case "$last" in ''|*[!0-9]*) last=0 ;; esac"#,
        r#"  [ $(( $(date +%s) - last )) -lt 600 ]"#,
        "}",
        "launched=",
        "relaunched=0",
        "found_open=0",
        "unanswered=0",
        "ready=0",
        "if browser_running; then found_open=1; else launch_browser; fi",
        "deadline=$((SECONDS + 20))",
        r#"while [ "$SECONDS" -lt "$deadline" ]; do"#,
        "  if browser_running; then",
        "    answer=0",
        "    browser_ready || answer=$?",
        r#"    if [ "$answer" -eq 0 ]; then ready=1; break; fi"#,
        r#"    if [ "$found_open" -eq 1 ] && [ "$answer" -eq 124 ]; then"#,
        "      unanswered=$((unanswered + 1))",
        r#"      if [ "$unanswered" -ge 3 ]; then"#,
        r#"        if [ "$relaunched" -eq 1 ] || restarted_recently; then break; fi"#,
        "        relaunched=1",
        "        found_open=0",
        &format!("        hung=$(cat {pid_file} 2>/dev/null || true)"),
        r#"        browser_matches "$hung" && kill -KILL "$hung" 2>/dev/null || true"#,
        r#"        for i in $(seq 1 40); do browser_matches "$hung" || break; sleep 0.25; done"#,
        r#"        browser_matches "$hung" && break"#,
        r#"        date +%s >"$restarted_file""#,
        "        echo RAKAZO_BROWSER_RESTARTED=unresponsive",
        "        launch_browser",
        "        deadline=$((SECONDS + 20))",
        "      fi",
        "    else",
        "      unanswered=0",
        "    fi",
        "  elif [ \"$relaunched\" -eq 0 ] && ! { [ -n \"$launched\" ] && kill -0 \"$launched\" 2>/dev/null; }; then",
        "    relaunched=1",
        "    found_open=0",
        "    launch_browser",
        "    deadline=$((SECONDS + 20))",
        "  fi",
        "  sleep 0.25",
        "done",
        r#"if [ "$ready" -eq 0 ] && { ! browser_running || ! browser_ready; }; then"#,
    ]));
    lines.push(format!(
        "  echo \"computer browser CDP not ready on {debug_port} (running=$(browser_running && echo yes || echo no))\" >&2"
    ));
    lines.push(format!("  tail -c 4000 {browser_log} >&2 || true"));
    lines.push(format!("  exit {screen_not_ready_exit}"));
    lines.push("fi".to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_ports_match_ts_layouts() {
        let docker = screen_ports(0, &DOCKER_DESKTOP_ENV).unwrap();
        assert_eq!(docker.display, ":1");
        assert_eq!(docker.display_number, "1");
        assert_eq!(docker.view_port, "6080");
        assert_eq!(docker.control_port, "6080");
        assert_eq!(docker.debug_port, "9222");
        assert_eq!(docker.bind_host, "0.0.0.0");
        let second = screen_ports(1, &DEFAULT_DESKTOP_ENV).unwrap();
        assert_eq!(second.display, ":2");
        assert_eq!(second.debug_port, "9223");
        assert_eq!(second.bind_host, "127.0.0.1");
        assert_eq!(
            screen_ports(-1, &DEFAULT_DESKTOP_ENV).unwrap_err(),
            "invalid desktop index"
        );
        assert!(screen_ports(MAX_DESKTOP_DISPLAY, &DEFAULT_DESKTOP_ENV).is_err());
    }

    #[test]
    fn shell_quote_and_profile_key() {
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote("a'b"), "'a'\"'\"'b'");
        let profile = browser_profile_path_for_screen("bot-1", &DEFAULT_DESKTOP_ENV);
        assert!(profile.starts_with("/home/rakazo/.browser-profiles/chromium-bot-"));
        let hash = profile.rsplit("chromium-bot-").next().unwrap();
        assert_eq!(hash.len(), 32);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            profile,
            browser_profile_path_for_screen("bot-1", &DEFAULT_DESKTOP_ENV)
        );
        assert_ne!(
            profile,
            browser_profile_path_for_screen("bot-2", &DEFAULT_DESKTOP_ENV)
        );
    }

    #[test]
    fn ensure_command_carries_view_gateway_and_browser_ready() {
        let script =
            ensure_screen_command(1, "screen-a", "view-token-1", &DOCKER_DESKTOP_ENV).unwrap();
        assert!(script.starts_with("set -eu\n"));
        assert!(script.contains("desktop_view_token='view-token-1'"));
        assert!(script.contains("websockify is required"));
        assert!(script.contains("launch_browser()"));
        assert!(script.contains("computer browser CDP not ready on 9223"));
        assert!(script.contains("x11vnc -display :2"));
        assert!(script.contains("gateway-6080.lock"));
        assert!(script.contains("exit 77"));
    }

    #[test]
    fn interactive_command_gates_release_on_the_token() {
        let layout = screen_ports(0, &DOCKER_DESKTOP_ENV).unwrap();
        let release = interactive_screen_command(false, Some("tok-1"), &layout).unwrap();
        assert!(release.contains("RAKAZO_CONTROL_RELEASED"));
        assert!(release.contains("'tok-1'"));
        let plain_release = interactive_screen_command(false, None, &layout).unwrap();
        assert!(!plain_release.contains("RAKAZO_CONTROL_RELEASED"));
        let grant = interactive_screen_command(true, Some("tok-1"), &layout).unwrap();
        assert!(grant.contains("/tmp/rakazo/sockets/control-1-"));
        assert!(grant.contains("x11vnc -display :1"));
        assert_eq!(
            interactive_screen_command(true, None, &layout).unwrap_err(),
            "interactive screen requires a control token"
        );
    }

    #[test]
    fn terminal_command_requires_the_control_lease() {
        let layout = screen_ports(0, &DOCKER_DESKTOP_ENV).unwrap();
        let script = terminal_command(
            "ctl-1",
            "term-1",
            "/home/rakazo/notes",
            &DOCKER_DESKTOP_ENV,
            &layout,
        )
        .unwrap();
        assert!(script.contains("|| exit 75"));
        assert!(script.contains("rakazo-terminal.py"));
        assert!(script.contains("import fcntl, glob, os, pty"));
        assert!(script.contains("/tmp/rakazo/terminal-target-next-1"));
        assert_eq!(
            terminal_command(
                "ctl-1",
                "bad token!",
                "/home/rakazo",
                &DOCKER_DESKTOP_ENV,
                &layout
            )
            .unwrap_err(),
            "invalid terminal token"
        );
    }

    #[test]
    fn stop_and_reset_commands_carry_their_teardowns() {
        let stop0 = stop_extra_screen_command(0, "screen-a", &DEFAULT_DESKTOP_ENV).unwrap();
        assert!(stop0.contains("browser still running"));
        assert!(stop0.contains("exit 76"));
        // Index 0 with a preserved primary display keeps its Xvfb/fluxbox.
        assert!(!stop0.contains("computer screen failed to stop"));
        let stop1 = stop_extra_screen_command(1, "screen-a", &DEFAULT_DESKTOP_ENV).unwrap();
        assert!(stop1.contains("computer screen failed to stop"));
        assert!(stop1.contains(r#"if [ "2" != "1" ]; then"#));
        let reset = reset_desktop_runtime_command(&DEFAULT_DESKTOP_ENV).unwrap();
        assert!(reset.contains("pkill -f"));
        assert!(reset.contains("websockify"));
        assert!(reset.contains("/tmp/rakazo/browser-profile-*"));
        assert!(reset.contains("desktop-targets/view-*"));
    }
}
