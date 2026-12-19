//! One GUI action on an extra display
//! (TOOL-45): the xdotool commands for keys,
//! clicks, scroll and clipboard, and the
//! browser routing of open/launch/focus (TS
//! `extra-displays.ts` and `browserActionCommand`
//! in `linux-desktop.ts`).

use super::desktop_scripts::{
    BROWSER_APPLICATIONS, DesktopEnv, ScreenLayout, browser_launcher_path,
};
use super::linux_desktop::{clamp_rounded, seconds_text};
use super::workspace_shell::{shell_quote, workspace_path};
use crate::computers::{ComputerAction, ComputerInput, CursorPosition, SandboxError};

/// Capture one extra display (TS
/// `observeExtraDisplayCommand`): fresh files per
/// call, so concurrent observations never share
/// a half-written screenshot.
pub fn observe_extra_display_command(layout: &ScreenLayout) -> String {
    let n = &layout.display_number;
    [
        "mkdir -p /tmp/rakazo".to_owned(),
        format!("dir=$(mktemp -d /tmp/rakazo/observe-{n}-XXXXXX)"),
        "trap 'rm -rf \"$dir\"' EXIT".to_owned(),
        "image=\"$dir/screen.png\"; cursor=\"$dir/cursor.txt\"".to_owned(),
        format!(
            "DISPLAY={} xdotool getmouselocation --shell >\"$cursor\" || true",
            layout.display
        ),
        format!(
            "DISPLAY={d} scrot -o \"$image\" 2>/dev/null || DISPLAY={d} import -window root \"$image\"",
            d = layout.display
        ),
        "test -s \"$image\"".to_owned(),
        "base64 <\"$image\" | tr -d '\\n'".to_owned(),
        "printf '\\nCURSOR '".to_owned(),
        "tr '\\n' ' ' <\"$cursor\" 2>/dev/null || true".to_owned(),
    ]
    .join("; ")
}

/// Read an extra-display capture (TS
/// `parseExtraDisplayObservation`): the base64
/// image line and the cursor line.
pub fn parse_extra_display_observation(
    output: &str,
) -> Result<(Vec<u8>, Option<CursorPosition>), SandboxError> {
    use base64::Engine;
    let cursor = parse_cursor(output);
    let base64_line = output
        .split("\nCURSOR ")
        .next()
        .unwrap_or("")
        .trim()
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let image = base64::engine::general_purpose::STANDARD
        .decode(base64_line)
        .unwrap_or_default();
    if image.is_empty() {
        return Err(SandboxError::Other(
            "extra display observation did not capture an image".to_owned(),
        ));
    }
    Ok((image, cursor))
}

fn parse_cursor(output: &str) -> Option<CursorPosition> {
    let x_at = output.find("X=")? + 2;
    let x_digits: String = output[x_at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let y_at = output.find("Y=")? + 2;
    let y_digits: String = output[y_at..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some(CursorPosition {
        x: clamp_rounded(x_digits.parse::<f64>().ok()?, 0.0, 1000.0) as f64,
        y: clamp_rounded(y_digits.parse::<f64>().ok()?, 0.0, 1000.0) as f64,
    })
}

fn pointer_command(
    display: &str,
    x: f64,
    y: f64,
    pointer_type: &str,
    button: Option<&str>,
) -> String {
    let button = if button == Some("right") { "3" } else { "1" };
    match pointer_type {
        "move" => format!("DISPLAY={display} xdotool mousemove {x} {y}"),
        "down" => format!("DISPLAY={display} xdotool mousemove {x} {y} mousedown {button}"),
        "up" => format!("DISPLAY={display} xdotool mousemove {x} {y} mouseup {button}"),
        _ => format!("DISPLAY={display} xdotool mousemove {x} {y} click {button}"),
    }
}

/// One GUI action (TS `extraDisplayActionCommand`).
pub fn extra_display_action_command(
    layout: &ScreenLayout,
    action: &ComputerAction,
) -> Result<String, SandboxError> {
    let display = &layout.display;
    Ok(match action {
        ComputerAction::Wait { ms } => {
            format!(
                "sleep {}",
                seconds_text(clamp_rounded(*ms as f64, 0.0, 5000.0))
            )
        }
        ComputerAction::Scroll {
            direction,
            amount,
            x,
            y,
        } => {
            let repeat = clamp_rounded(amount.unwrap_or(3.0), 1.0, 20.0);
            let button = match direction.as_str() {
                "up" => "4",
                "down" => "5",
                "left" => "6",
                "right" => "7",
                _ => "5",
            };
            let at = match (x, y) {
                (Some(x), Some(y)) => {
                    format!("mousemove {} {} ", (*x).round() as i64, (*y).round() as i64)
                }
                _ => String::new(),
            };
            format!("DISPLAY={display} xdotool {at}click --repeat {repeat} {button}")
        }
        ComputerAction::Key { key, modifiers } => {
            let mut keys: Vec<&str> = modifiers
                .as_ref()
                .map(|mods| mods.iter().map(String::as_str).collect())
                .unwrap_or_default();
            keys.push(key);
            format!(
                "DISPLAY={display} xdotool key {}",
                shell_quote(&keys.join("+"))
            )
        }
        ComputerAction::Clipboard { text } => {
            format!("DISPLAY={display} xdotool type -- {}", shell_quote(text))
        }
        ComputerAction::Pointer {
            x,
            y,
            button,
            pointer_type,
        } => pointer_command(display, *x, *y, pointer_type, button.as_deref()),
        ComputerAction::Open { path } => {
            format!("DISPLAY={display} xdg-open {}", shell_quote(path))
        }
        ComputerAction::Launch { application, uri } => {
            let uri = uri
                .as_ref()
                .map(|uri| format!(" {}", shell_quote(uri)))
                .unwrap_or_default();
            format!("DISPLAY={display} {}{uri}", shell_quote(application))
        }
        ComputerAction::Focus { application, uri } => {
            let uri_part = uri
                .as_ref()
                .map(|uri| format!(" {}", shell_quote(uri)))
                .unwrap_or_default();
            format!("DISPLAY={display} {}{uri_part}", shell_quote(application))
        }
    })
}

/// Keys and clicks between actions (TS
/// `extraDisplayInputCommand`).
pub fn extra_display_input_command(layout: &ScreenLayout, input: &ComputerInput) -> String {
    let display = &layout.display;
    match input {
        ComputerInput::Key { key, .. } => {
            format!("DISPLAY={display} xdotool key {}", shell_quote(key))
        }
        ComputerInput::Clipboard { text } => {
            format!("DISPLAY={display} xdotool type -- {}", shell_quote(text))
        }
        ComputerInput::Pointer {
            x,
            y,
            button,
            pointer_type,
        } => pointer_command(display, *x, *y, pointer_type, button.as_deref()),
    }
}

/// Chrome-family WM_CLASS components (TS
/// `CHROME_WM_CLASSES`): matched whole, so
/// "xterm" does not raise "uxterm".
const CHROME_WM_CLASSES: &str =
    "chromium|chromium-browser|google-chrome|google-chrome-stable|chrome|brave-browser";

/// The browser aliases (TS `isChromiumBrowser`).
fn is_chromium_browser(application: &str) -> bool {
    BROWSER_APPLICATIONS
        .iter()
        .any(|name| name.eq_ignore_ascii_case(application))
}

/// The focus probe (TS `FOCUS_LAUNCH_PROBE`):
/// a GUI that stays up is success; an immediate
/// non-zero exit fails before any raise.
const FOCUS_LAUNCH_PROBE: &str = "import subprocess,sys\ntry:\n code=subprocess.Popen(sys.argv[1:],start_new_session=True,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL).wait(timeout=0.2)\nexcept subprocess.TimeoutExpired:\n raise SystemExit(0)\nraise SystemExit(code)";

fn binary_name(application: &str) -> String {
    let tail = application.rsplit('/').next().unwrap_or("");
    tail.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

/// Raise an app's window or spawn it (TS
/// `focusOrLaunchActionCommand`).
fn focus_or_launch_action_command(
    application: &str,
    uri: Option<&str>,
    layout: &ScreenLayout,
) -> String {
    let browser = is_chromium_browser(application);
    let binary = binary_name(application);
    let quoted_app = shell_quote(application);
    let quoted_arg = uri
        .map(|uri| format!(" {}", shell_quote(uri)))
        .unwrap_or_default();
    let display = &layout.display;
    let launch = if browser {
        format!(
            "nohup {} {} </dev/null >/tmp/rakazo/browser-open-{}.log 2>&1 &",
            browser_launcher_path(&layout.display_number),
            shell_quote(uri.unwrap_or("about:blank")),
            layout.display_number
        )
    } else {
        format!(
            "DISPLAY={display} python3 -I -c {probe} {quoted_app}{quoted_arg} || exit $?",
            probe = shell_quote(FOCUS_LAUNCH_PROBE)
        )
    };
    if !browser && binary.is_empty() {
        return launch;
    }
    let class_case = if browser {
        CHROME_WM_CLASSES.to_owned()
    } else {
        binary.to_lowercase()
    };
    let mut lines: Vec<String> = vec![
        "wid=".to_owned(),
        "fallback=".to_owned(),
        "saw_profile=0".to_owned(),
        "while read -r id desktop pid class _; do".to_owned(),
        "  [ -n \"$id\" ] || continue".to_owned(),
        "  class_lc=$(printf '%s' \"$class\" | tr '[:upper:]' '[:lower:]')".to_owned(),
        "  old_ifs=$IFS".to_owned(),
        "  IFS=.".to_owned(),
        "  set -f".to_owned(),
        "  matched=0".to_owned(),
        "  for part in $class_lc; do".to_owned(),
        format!("    case \"$part\" in {class_case}) matched=1 ;; esac"),
        "  done".to_owned(),
        "  set +f".to_owned(),
        "  IFS=$old_ifs".to_owned(),
        "  [ \"$matched\" -eq 1 ] || continue".to_owned(),
        "  [ -z \"$fallback\" ] && fallback=$id".to_owned(),
    ];
    if browser {
        lines.extend([
            "  if [ -n \"$CHROME_USER_DATA_DIR\" ]; then".to_owned(),
            "    case \"$pid\" in".to_owned(),
            "      ''|*[!0-9]*) owner=\"\" ;;".to_owned(),
            "      *) owner=$(tr '\\0' '\\n' <\"/proc/$pid/cmdline\" 2>/dev/null | awk 'prev == \"--user-data-dir\" { print; exit } index($0, \"--user-data-dir=\") == 1 { print substr($0, 17); exit } { prev = $0 }') ;;".to_owned(),
            "    esac".to_owned(),
            "    if [ -n \"$owner\" ]; then".to_owned(),
            "      saw_profile=1".to_owned(),
            "      if [ \"$owner\" = \"$CHROME_USER_DATA_DIR\" ]; then wid=$id; break; fi".to_owned(),
            "      continue".to_owned(),
            "    fi".to_owned(),
            "  fi".to_owned(),
        ]);
    } else {
        lines.extend(["  wid=$id".to_owned(), "  break".to_owned()]);
    }
    lines.push("done <<RAKAZO_WINDOWS".to_owned());
    lines.push(format!(
        "$(DISPLAY={display} wmctrl -lxp 2>/dev/null || true)"
    ));
    lines.push("RAKAZO_WINDOWS".to_owned());
    lines.push(
        "if [ -z \"$wid\" ] && [ \"$saw_profile\" -eq 0 ]; then wid=$fallback; fi".to_owned(),
    );
    lines.push("if [ -n \"$wid\" ]; then".to_owned());
    if uri.is_some() {
        lines.push(format!("  {launch}"));
    }
    lines.push(format!("  DISPLAY={display} wmctrl -ia \"$wid\""));
    lines.push("else".to_owned());
    lines.push(format!("  {launch}"));
    lines.push("fi".to_owned());
    lines.join("\n")
}

/// `file://` for an absolute path (TS
/// `pathToFileURL`): each segment encoded.
fn path_to_file_url(path: &str) -> String {
    let mut out = String::from("file://");
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'~' | b'!' | b'*' | b'\'' | b'(' | b')' | b'/'
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One action as the desktop browser takes it
/// (TS `browserActionCommand`): browser actions
/// go to the screen's browser; the rest run in
/// the workspace.
pub(super) fn browser_action_command(
    action: &ComputerAction,
    layout: &ScreenLayout,
    env: &DesktopEnv,
) -> Result<String, SandboxError> {
    if let ComputerAction::Focus { application, uri } = action {
        let command = focus_or_launch_action_command(application, uri.as_deref(), layout);
        if is_chromium_browser(application) {
            return Ok(command);
        }
        return Ok(format!("cd {}\n{command}", shell_quote(&env.workspace_dir)));
    }
    let file = if let ComputerAction::Open { path } = action
        && !path.to_ascii_lowercase().starts_with("http://")
        && !path.to_ascii_lowercase().starts_with("https://")
    {
        Some(workspace_path(&env.workspace_dir, path)?)
    } else {
        None
    };
    let browser = if let Some(file) = &file {
        Some(path_to_file_url(file))
    } else {
        match action {
            ComputerAction::Open { path } => Some(path.clone()),
            ComputerAction::Launch { application, uri }
                if BROWSER_APPLICATIONS
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(application)) =>
            {
                Some(uri.clone().unwrap_or_else(|| "about:blank".to_owned()))
            }
            _ => None,
        }
    };
    if let Some(browser) = browser {
        let exists = match &file {
            Some(file) => format!(
                "[ -e {} ] || {{ echo {} >&2; exit 2; }}\n",
                shell_quote(file),
                shell_quote(&format!("file '{file}' does not exist"))
            ),
            None => String::new(),
        };
        return Ok(format!(
            "{exists}nohup {} {} </dev/null >/tmp/rakazo/browser-open-{}.log 2>&1 &",
            browser_launcher_path(&layout.display_number),
            shell_quote(&browser),
            layout.display_number
        ));
    }
    Ok(format!(
        "cd {}\n{}",
        shell_quote(&env.workspace_dir),
        extra_display_action_command(layout, action)?
    ))
}
