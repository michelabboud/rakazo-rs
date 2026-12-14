# TOOL-45 · The Linux desktop: screens, windows, actions, page tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-44, TOOL-18 and TOOL-19 (their types for actions and page commands), TOOL-32 (sealed screen addresses) |
| Grade | C: it carries sign-in values to the page and screen tokens. Cases 1–4 exist before the run; deep review. |
| Size | no procedure · about 1,450 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/sandbox/{linux_desktop,desktop_scripts,image_computer}.rs`, `crates/adapters/tests/linux_desktop.rs` |
| Shared lines | `crates/adapters/src/sandbox/mod.rs`: three module lines |

## Scope

Everything that the providers of 50–57 do on the screen, given only "run a command", the workspace folders and an address for a port. Also the common class of providers that use the computer image (`image_computer`: Kubernetes, Incus, exe, local VM).

## Today in Rust

The Docker supervisor (`bins/supervisor`) does this for Docker computers with the helpers of the computer image. Nothing exists for other providers. Text of scripts that the supervisor has already: use it from there by moving it to a place both can read only if the supervisor is in your file list; it is not, so copy and say so in the report.

## Contract

```rust
#[async_trait] pub trait DesktopHost { async fn environment(&self, c: &ComputerRef, cx) -> Result<DesktopEnv, SandboxError>;
  async fn run(&self, c, command: &str, cx) -> Result<Output, SandboxError>;
  async fn run_with_input(&self, c, command: &str, input: Secret<String>, timeout, cx) -> Option<Result<Output, SandboxError>>;
  async fn screen_url(&self, c, port: u16, cx) -> Result<String, SandboxError>; }
pub struct DesktopEnv { home_dir, workspace_dir, browser_profiles_dir: String, display_start: u16, port_start: u16, bind_host: String }
pub struct LinuxDesktop<H: DesktopHost>;   // connect_screen, connect_terminal, set_screen_control, observe, act, send_input, page_browser, stop_browsers, release_screen, configure_browser_egress
pub trait ImageComputer { fn kind(); fn label(); async fn exec_raw(..); async fn screen_address(..); async fn relay_bind_host(..); fn persistent_home() -> bool { false } async fn screen_control_failure(..) }
```

A blanket type `ImageComputerSandbox<T: ImageComputer>` gives the whole `SandboxProvider` except provision, is_running, stop, destroy.

## Tables

None. The caller writes the rows.

## Behaviour

`L` = `packages/adapters/src/computers/screens/linux-desktop.ts`, `I` = `packages/adapters/src/computers/sandbox/image-computer-sandbox.ts`. Scripts that L imports lie beside it (`extra-displays.ts`, `computer-browser.ts`, `computer-proxy.ts`, `computer-support.ts`); open each one.

| Id | Rule | TS |
|---|---|---|
| T45-1 | Display numbers start at 20, screen ports at 6100, the ready port of the image is 6080. A bot's command gets its own display and profile unless the caller chose a display. | I:18-22; L:89-107 |
| T45-2 | Status 75 of a desktop command = the screen belongs to a newer lease → `ComputerScreenUnavailable`; the status "browser still running" → `BrowserStillRunning`; another status → an error with the standard error, or `computer desktop operation failed` with the last line as cause. A start script that ends with the status "screen not ready" becomes the cited error; only the first line of its output is logged, because the rest is the browser's own log. A browser that was restarted because it did not answer is logged before the status is judged. | L:112-149 |
| T45-3 | Connecting, terminals and control: ask for the screen slot of the key, start the desktop if needed, return the address with the token of this slot. `set_screen_control` sets or takes away the control token. | L:150-239 |
| T45-4 | Observe and act: the same order of "act, wait, take picture" as TOOL-18 expects; `launch` and `open`: a browser name always means the installed Chromium launcher; a file of the workspace opens as a tab of this screen's browser; an application whose window exists is raised, else started and the window awaited; an application that ends at once with an error fails the action. | L:240-286, 467-594 |
| T45-5 | **Page tools**: the helper `rakazo-page-browser` gets the request as one JSON line on standard input, never in the command. 25 s; output at most 512 KiB. Status 2: the helper's own refusal is returned as a result, not as an error. | L:85-88, 287-339, 743-753 |
| T45-6 | Releasing a screen: an old fence (status 75) is a success that does nothing; a failed stop keeps the slot for the next try; when the browser has stopped, a later error of cleaning must not read as "browser still running". With a routed browser the browser stops before the next run uses the profile. | L:370-399 |
| T45-7 | Browser routes through the person's device (`configure_browser_egress`): as cited. Callers come with ACC-13..16. | L:345-369 |
| T45-8 | Preparing a plain Ubuntu machine: the scripts `PREPARE_LINUX_DESKTOP`, `INSTALL_LINUX_BROWSER`, `VERIFY_LINUX_DESKTOP`, the two browser policies and `python` link are copied as text, byte for byte. The text is part of the snapshot name (T44-16): another byte means another snapshot. | L:596-742 |
| T45-9 | Image computers: environment, streaming input with a time limit that answers 124, ready test with `/dev/tcp/127.0.0.1/6080` in 10 s, screen address `http://<host>:<port>/embed.html` with brackets around IPv6. Export and import stop the browsers first. The terminal does not carry the screen lease. | I:31-228 |
| T45-10 | Capabilities of image computers: graphical, terminal, snapshots, takeover, several screens; persistent home only when the provider says so. | I:121-135 |

## Access

None: the caller has checked the person and the bot. Keys, tokens, signed addresses, commands and file content never appear in an error or a log line. Values for a sign-in travel only on standard input; the type that carries them has no readable debug form.

## Transactions and order

No database. Every call takes the signal of the caller, except the clean-up calls named above, which have a time limit of their own.

## Build steps

1. Scripts as `const` with a test that compares a hash with the one in the test file (computed once from the TypeScript text). 2. `LinuxDesktop` with a host that records commands. 3. Slots and fences. 4. Page tools. 5. `ImageComputerSandbox` over the test `RawExec` of TOOL-44.

## Acceptance tests

There is no test file for L alone; its cases are in `packages/adapters/src/providers/computer/{daytona,incus,kubernetes}/*-sandbox.test.ts`; take those about screens. Named: 1. † a page fill: the value is in standard input and in no command, log line or error; 2. † the control token: wrong, right, taken away; 3. † old fence; 4. † status 2 of the helper; 5. browser fails to stop: slot is kept; 6. IPv6 address; 7. hashes of the three scripts. With Docker present: one run against the computer image of the repository (observe, click, type, page snapshot); else say that it did not run.

## Traps

- A window class is compared as a whole word, or `xterm` raises `uxterm`.
- Do not improve the scripts; they are shared with the TypeScript server on the same machines.

## Open points

None.
