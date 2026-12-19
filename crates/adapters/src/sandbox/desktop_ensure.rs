//! The ensure-screen and terminal commands
//! (TOOL-45): starting a screen session and its
//! terminal, copied from the supervisor's Docker
//! port (`bins/supervisor/src/desktop.rs`,
//! TOOL-44) beside the layout builders in
//! `desktop_scripts.rs`.

use super::desktop_scripts::*;
use super::workspace_shell::shell_quote;

pub const TERMINAL_MENU_COMMAND: &str = "xterm -bg rgb:11/11/13 -fg rgb:e8/e8/ea -cr rgb:e8/e8/ea -title Terminal -xrm 'XTerm*selectToClipboard: true'";

/// TS `prepareBrowserProfileCommand`.
pub fn prepare_browser_profile_command(screen_id: &str, env: &DesktopEnv) -> String {
    format!(
        "mkdir -p {}",
        shell_quote(&browser_profile_path_for_screen(screen_id, env))
    )
}

pub(super) fn render_ensure_screen_command(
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
                shell_quote(&env.home_dir),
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
            shell_quote(&env.home_dir),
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

pub(super) const DESKTOP_PORTAL: &str = "/usr/libexec/xdg-desktop-portal";
pub(super) const DESKTOP_PORTAL_GTK: &str = "/usr/libexec/xdg-desktop-portal-gtk";

pub(super) fn portal_start_line(binary: &str, display: &str, log: &str) -> String {
    format!(
        "DISPLAY={display} DBUS_SESSION_BUS_ADDRESS=\"$DBUS_SESSION_BUS_ADDRESS\" nohup {binary} 8>&- 9>&- </dev/null >{log} 2>&1 &"
    )
}

pub(super) fn screen_activation_line(display: &str) -> String {
    format!(
        "if command -v dbus-update-activation-environment >/dev/null 2>&1; then dbus-update-activation-environment DISPLAY={display} || exit 1; fi"
    )
}

pub(super) fn screen_claim_gtk_lines(display: &str, log: &str) -> Vec<String> {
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

/// TS `renderStartScreenSessionCommand`.
pub(super) fn render_start_screen_session_command(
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

/// TS `browserSessionBusLines`.
pub(super) fn browser_session_bus_lines(index: Option<i64>, env: &DesktopEnv) -> Vec<String> {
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
pub(super) fn browser_launcher_command(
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
        shell_quote(&env.home_dir)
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
