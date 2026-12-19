//! The persisted-slot desktop commands
//! (TOOL-45): the slot registry under
//! `/tmp/rakazo/desktop-assignments` that gives
//! each bot its screen, fence and view token,
//! and the commands that allocate, work on,
//! control and release a slot. TS
//! `desktop-runtime.ts` lines 417-436 and
//! 1008-1258; the supervisor's Docker port left
//! these unported because Docker servers keep
//! their slots server-side.

use super::desktop_ensure::{
    interactive_screen_command, render_ensure_screen_command, terminal_command,
};
use super::desktop_scripts::{
    DesktopEnv, browser_egress_path, browser_key_for_screen, join, layout_variables,
    render_stop_extra_screen_command, stop_browser_command,
};
use super::workspace_shell::shell_quote;

/// The slot registry directory.
const REGISTRY: &str = "/tmp/rakazo/desktop-assignments";
/// The view-token placeholder the managed
/// command rewrites to its `$2` argument.
const TOKEN_PLACEHOLDER: &str = "RAKAZO_INTERNAL_VIEW_TOKEN";

/// The default lease read: line 2 of the slot.
const SLOT_LEASE_READ: &str = r#"sed -n "2p" "$slot""#;

fn registry_lock_command(screen_id: &str) -> Vec<String> {
    vec![
        "set -eu".to_owned(),
        format!("dir={}", shell_quote(REGISTRY)),
        "mkdir -p \"$dir\"".to_owned(),
        format!(
            "exec 8>\"$dir/{}.lifecycle-lock\"",
            browser_key_for_screen(screen_id)
        ),
        "flock -w 120 8".to_owned(),
        "exec 9>\"$dir/.lock\"".to_owned(),
        "flock -w 120 9".to_owned(),
        format!("slot=\"$dir/{}.slot\"", browser_key_for_screen(screen_id)),
    ]
}

fn accept_lease_command(lease_id: Option<&str>, release: bool, read_current: &str) -> Vec<String> {
    vec![
        format!("incoming={}", shell_quote(lease_id.unwrap_or(""))),
        format!("current=$({read_current} 2>/dev/null || true)"),
        "if [ -n \"$incoming\" ] && [ -n \"$current\" ] && [ \"$incoming\" != \"$current\" ]; then"
            .to_owned(),
        "  incoming_fence=${incoming##*:}; current_fence=${current##*:}".to_owned(),
        "  case \"$incoming_fence:$current_fence\" in *[!0-9:]*|:*|*:) exit 75 ;; esac".to_owned(),
        if release {
            "  [ \"${incoming%:*}\" = \"${current%:*}\" ] && [ \"$incoming_fence\" -ge \"$current_fence\" ] || exit 75"
                .to_owned()
        } else {
            "  [ \"$incoming_fence\" -gt \"$current_fence\" ] || exit 75".to_owned()
        },
        "fi".to_owned(),
    ]
}

fn read_browser_egress_lease(screen_id: &str) -> String {
    format!(
        "sed -n '1p' {}",
        shell_quote(&browser_egress_path(screen_id))
    )
}

/// Clear the browser-egress route marker for one
/// screen (TS `clearBrowserEgressCommand`).
pub fn clear_browser_egress_command(screen_id: &str, keep_lease: bool) -> String {
    let file = shell_quote(&browser_egress_path(screen_id));
    let lease_line = if keep_lease {
        format!("  egress_lease=$(sed -n '1p' {file}); printf '%s\\n' \"$egress_lease\" >{file}")
    } else {
        format!("  rm -f -- {file}")
    };
    join(&[
        format!("if [ -f {file} ]; then"),
        format!("  egress_pid=$(sed -n '2p' {file})"),
        format!("  egress_instance=$(sed -n '4p' {file})"),
        // Chromium caches the PAC. Keep its lease until Chromium is confirmed stopped.
        lease_line,
        "  if [ -n \"$egress_pid\" ] && [ -n \"$egress_instance\" ]; then".to_owned(),
        "    rakazo-browser-egress --stop \"$egress_pid\" \"$egress_instance\" 2>/dev/null || true"
            .to_owned(),
        "  fi".to_owned(),
        "fi".to_owned(),
    ])
}

/// Install the browser-only egress route for one
/// screen (TS `configureBrowserEgressCommand`).
pub fn configure_browser_egress_command(
    screen_id: &str,
    lease_id: &str,
    env: &DesktopEnv,
) -> String {
    let marker = shell_quote(&browser_egress_path(screen_id));
    let mut lines = registry_lock_command(screen_id);
    lines.extend(accept_lease_command(Some(lease_id), false, SLOT_LEASE_READ));
    lines.extend(accept_lease_command(
        Some(lease_id),
        false,
        &read_browser_egress_lease(screen_id),
    ));
    lines.push("flock -u 9; exec 9>&-".to_owned());
    lines.push("if [ -n \"${RAKAZO_BROWSER_PROXY_PAC_URL:-}\" ]; then exit 79; fi".to_owned());
    lines.push(
        "command -v rakazo-browser >/dev/null && command -v rakazo-browser-egress >/dev/null || exit 78"
            .to_owned(),
    );
    lines.push(clear_browser_egress_command(screen_id, true));
    lines.push(stop_browser_command(screen_id, env));
    lines.push(format!("rm -f -- {marker}"));
    lines.push(format!("exec rakazo-browser-egress {marker}"));
    join(&lines)
}

/// Guard a command with the slot's index and
/// lease (TS `desktopWorkCommand`): a moved or
/// fenced-out screen answers 75 before the
/// command runs.
pub fn desktop_work_command(
    screen_id: &str,
    lease_id: Option<&str>,
    expected_index: i64,
    command: &str,
) -> String {
    let mut lines = registry_lock_command(screen_id);
    lines.push("[ -f \"$slot\" ] || exit 75".to_owned());
    lines.push(format!(
        "[ \"$(sed -n '1p' \"$slot\")\" = {} ] || exit 75",
        shell_quote(&expected_index.to_string())
    ));
    if let Some(lease_id) = lease_id {
        lines.push(format!(
            "[ \"$(sed -n '2p' \"$slot\")\" = {} ] || exit 75",
            shell_quote(lease_id)
        ));
    }
    lines.push("flock -u 9; exec 9>&-".to_owned());
    lines.push(command.to_owned());
    join(&lines)
}

/// Allocate a live slot while keeping the durable
/// profile keyed by bot identity (TS
/// `managedDesktopCommand`): the lowest free
/// index, the incoming lease fenced against the
/// slot and any egress route, then the ensure
/// script for that index.
pub fn managed_desktop_command(
    screen_id: &str,
    lease_id: Option<&str>,
    env: &DesktopEnv,
    view_token: &str,
) -> Result<String, String> {
    let marker = shell_quote(&browser_egress_path(screen_id));
    let allocate = format!(
        "index=$(python3 -I -c {} \"$dir\")",
        shell_quote(&format!(
            "import pathlib, sys\nused = set()\nfor slot in pathlib.Path(sys.argv[1]).glob(\"*.slot\"):\n    try:\n        with slot.open() as source: used.add(int(source.readline()))\n    except ValueError: pass\n# A damaged assignment must not make a live display available to another bot.\nfor marker in pathlib.Path(\"/tmp/rakazo\").glob(\"browser-profile-*\"):\n    display = marker.name.rsplit(\"-\", 1)[-1]\n    if display.isascii() and display.isdigit(): used.add(int(display) - {})\nindex = 0\nwhile index in used: index += 1\nif index > {}: sys.exit(75)\nprint(index)",
            env.display_start,
            super::desktop_scripts::MAX_DESKTOP_DISPLAY - env.display_start
        ))
    );
    let ensure = render_ensure_screen_command(None, screen_id, TOKEN_PLACEHOLDER, env)?;
    let ensure = ensure.replacen(&shell_quote(TOKEN_PLACEHOLDER), "\"$2\"", 1);
    let mut lines = registry_lock_command(screen_id);
    lines.extend(accept_lease_command(
        lease_id,
        false,
        &read_browser_egress_lease(screen_id),
    ));
    lines.extend(accept_lease_command(lease_id, false, SLOT_LEASE_READ));
    lines.push("index=$(sed -n \"1p\" \"$slot\" 2>/dev/null || true)".to_owned());
    lines.push("view_token=$(sed -n \"3p\" \"$slot\" 2>/dev/null || true)".to_owned());
    lines.push("if [ -z \"$index\" ]; then".to_owned());
    lines.push(format!("  {allocate}"));
    lines.push("  [ -n \"$index\" ] || exit 75".to_owned());
    lines.push(format!("  view_token={}", shell_quote(view_token)));
    lines.push("fi".to_owned());
    lines.push("case \"$view_token\" in ''|*[!a-zA-Z0-9_-]*) exit 75 ;; esac".to_owned());
    lines.push("[ -n \"$incoming\" ] || incoming=\"$current\"".to_owned());
    lines.push(
        "printf \"%s\\n%s\\n%s\\n\" \"$index\" \"$incoming\" \"$view_token\" >\"$slot.next\""
            .to_owned(),
    );
    lines.push("mv \"$slot.next\" \"$slot\"".to_owned());
    lines.push("flock -u 9; exec 9>&-".to_owned());
    if lease_id.is_some() {
        lines.push(format!(
            "if [ -f {marker} ] && {{ [ \"$({})\" != \"$incoming\" ] || [ -z \"$(sed -n '2p' {marker})\" ]; }}; then",
            read_browser_egress_lease(screen_id)
        ));
        lines.push(clear_browser_egress_command(screen_id, true));
        lines.push(stop_browser_command(screen_id, env));
        lines.push(format!("rm -f -- {marker}"));
        lines.push("fi".to_owned());
    }
    lines.push(format!(
        "bash -eu -c {} desktop \"$index\" \"$view_token\"",
        shell_quote(&ensure)
    ));
    lines.push("printf \"RAKAZO_DESKTOP=%s:%s\\n\" \"$index\" \"$view_token\"".to_owned());
    Ok(join(&lines))
}

/// Run `argv` with DISPLAY on the screen
/// assigned to `screen_id` (TS
/// `screenDisplayArgv`): without an assignment
/// the inherited DISPLAY stays.
pub fn screen_display_argv(argv: &[String], screen_id: &str, display_start: i64) -> Vec<String> {
    let slot = format!("{}/{}.slot", REGISTRY, browser_key_for_screen(screen_id));
    let program = join(&[
        format!("index=$(sed -n 1p {} 2>/dev/null)", shell_quote(&slot)),
        format!(
            "case \"$index\" in ''|*[!0-9]*) ;; *) DISPLAY=:$((index + {display_start})); export DISPLAY ;; esac"
        ),
        "exec \"$@\"".to_owned(),
    ]);
    let mut wrapped = vec!["sh".to_owned(), "-c".to_owned(), program, "sh".to_owned()];
    wrapped.extend(argv.iter().cloned());
    wrapped
}

/// Tear down before freeing a slot (TS
/// `releaseDesktopCommand`): failed teardown
/// leaves the slot reserved for retry.
pub fn release_desktop_command(
    screen_id: &str,
    lease_id: Option<&str>,
    env: &DesktopEnv,
    keep_view: bool,
) -> Result<String, String> {
    let retire_route = vec![
        format!(
            "if [ -f {} ]; then",
            shell_quote(&browser_egress_path(screen_id))
        ),
        clear_browser_egress_command(screen_id, true),
        stop_browser_command(screen_id, env),
        clear_browser_egress_command(screen_id, false),
        "fi".to_owned(),
    ];
    let mut lines = registry_lock_command(screen_id);
    lines.push("if [ ! -f \"$slot\" ]; then".to_owned());
    lines.extend(accept_lease_command(
        lease_id,
        true,
        &read_browser_egress_lease(screen_id),
    ));
    lines.push("  [ -n \"$incoming\" ] && [ -n \"$current\" ] || exit 0".to_owned());
    lines.push("  flock -u 9; exec 9>&-".to_owned());
    lines.extend(retire_route.iter().map(|line| format!("  {line}")));
    lines.push("  exit 0".to_owned());
    lines.push("fi".to_owned());
    lines.extend(accept_lease_command(
        lease_id,
        true,
        &read_browser_egress_lease(screen_id),
    ));
    lines.push("if [ -n \"$incoming\" ] && [ -n \"$current\" ] && ! (".to_owned());
    lines.extend(
        accept_lease_command(lease_id, true, SLOT_LEASE_READ)
            .iter()
            .map(|line| format!("  {line}")),
    );
    lines.push("); then".to_owned());
    lines.push("  flock -u 9; exec 9>&-".to_owned());
    lines.extend(retire_route.iter().map(|line| format!("  {line}")));
    lines.push("  exit 75".to_owned());
    lines.push("fi".to_owned());
    lines.extend(accept_lease_command(lease_id, true, SLOT_LEASE_READ));
    lines.push("index=$(sed -n \"1p\" \"$slot\")".to_owned());
    lines.push("flock -u 9; exec 9>&-".to_owned());
    if keep_view {
        lines.push(desktop_control_for_index(env, false, None)?);
        lines.extend(retire_route);
    } else {
        lines.push(clear_browser_egress_command(screen_id, true));
        lines.push(format!(
            "bash -eu -c {} desktop \"$index\"",
            shell_quote(&render_stop_extra_screen_command(None, screen_id, env)?)
        ));
        lines.push(clear_browser_egress_command(screen_id, false));
        lines.push("printf \"RAKAZO_DESKTOP_RELEASED=%s\\n\" \"$index\"".to_owned());
        lines.push("exec 9>\"$dir/.lock\"".to_owned());
        lines.push("flock -w 120 9".to_owned());
        lines.push("rm -f -- \"$slot\"".to_owned());
    }
    Ok(join(&lines))
}

fn desktop_control_for_index(
    env: &DesktopEnv,
    interactive: bool,
    token: Option<&str>,
) -> Result<String, String> {
    let layout = super::desktop_scripts::command_layout(None, env)?;
    let control = interactive_screen_command(interactive, token, &layout)?;
    let mut lines = layout_variables(None, env);
    lines.push(control);
    Ok(format!(
        "bash -eu -c {} desktop \"$index\"",
        shell_quote(&join(&lines))
    ))
}

/// Guard a control transition with the persisted
/// allocation and execution fence (TS
/// `desktopControlCommand`): revoking without a
/// token ends any control but keeps the slot,
/// fence, view and browser.
pub fn desktop_control_command(
    screen_id: &str,
    lease_id: Option<&str>,
    env: &DesktopEnv,
    interactive: bool,
    token: Option<&str>,
) -> Result<String, String> {
    let mut lines = registry_lock_command(screen_id);
    lines.push(format!(
        "[ -f \"$slot\" ] || exit {}",
        if interactive { 75 } else { 0 }
    ));
    lines.extend(accept_lease_command(
        lease_id,
        !interactive,
        SLOT_LEASE_READ,
    ));
    lines.push("index=$(sed -n \"1p\" \"$slot\")".to_owned());
    lines.push("flock -u 9; exec 9>&-".to_owned());
    lines.push(desktop_control_for_index(env, interactive, token)?);
    Ok(join(&lines))
}

/// Open a terminal on this bot's assigned
/// display (TS `desktopTerminalCommand`): it
/// requires the display's current control token.
pub fn desktop_terminal_command(
    screen_id: &str,
    lease_id: Option<&str>,
    env: &DesktopEnv,
    control_token: &str,
    terminal_token: &str,
    cwd: &str,
) -> Result<String, String> {
    let mut lines = registry_lock_command(screen_id);
    lines.push("[ -f \"$slot\" ] || exit 75".to_owned());
    lines.extend(accept_lease_command(lease_id, false, SLOT_LEASE_READ));
    lines.push("index=$(sed -n \"1p\" \"$slot\")".to_owned());
    lines.push("flock -u 9; exec 9>&-".to_owned());
    let layout = super::desktop_scripts::command_layout(None, env)?;
    let terminal = terminal_command(control_token, terminal_token, cwd, env, &layout)?;
    let mut body = layout_variables(None, env);
    body.push(terminal);
    lines.push(format!(
        "bash -eu -c {} desktop \"$index\"",
        shell_quote(&join(&body))
    ));
    Ok(join(&lines))
}

fn set_query_param(query: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(pair) = query.iter_mut().find(|(name, _)| name == key) {
        pair.1 = value.to_owned();
    } else {
        query.push((key.to_owned(), value.to_owned()));
    }
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) => (name.to_owned(), value.to_owned()),
            None => (pair.to_owned(), String::new()),
        })
        .collect()
}

fn render_query(query: &[(String, String)]) -> String {
    query
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// A screen URL carrying its view token (TS
/// `desktopUrl`): autoconnect and scale resize,
/// with the token on the websockify socket path.
pub fn desktop_url(screen_url: &str, token: &str) -> String {
    let (without_fragment, fragment) = match screen_url.split_once('#') {
        Some((head, tail)) => (head, Some(tail)),
        None => (screen_url, None),
    };
    let (base, query) = match without_fragment.split_once('?') {
        Some((head, tail)) => (head, tail),
        None => (without_fragment, ""),
    };
    let mut socket_query = parse_query(query);
    set_query_param(&mut socket_query, "token", token);
    let mut params = parse_query(query);
    set_query_param(&mut params, "autoconnect", "true");
    set_query_param(&mut params, "resize", "scale");
    set_query_param(
        &mut params,
        "path",
        &format!("websockify?{}", render_query(&socket_query)),
    );
    let mut url = format!("{base}?{}", render_query(&params));
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    url
}
