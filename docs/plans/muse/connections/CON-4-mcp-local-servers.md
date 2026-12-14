# CON-4 · MCP servers that run as a local process

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-3 |
| Grade | C — it starts programs on the server |
| Size | about 750 new lines without tests |
| Files you may create or edit | `crates/adapters/src/mcp/stdio.rs`, `crates/adapters/src/mcp/packages.rs`, `crates/adapters/src/mcp/credential_files.rs`, `crates/adapters/src/mcp/tests/{stdio,packages}.rs` |
| Shared lines | `crates/adapters/src/mcp/mod.rs`: `pub mod stdio; pub mod packages; pub mod credential_files;` |

## Scope

Starting an allowed command, speaking newline-delimited JSON-RPC with it, stopping it; installing an npm package once for an `npx` server; private files for credentials; values from the OAuth grant in environment and files.

Not here: who may add a local server (CON-1), reading the server row and its secret, idle time and reuse (CON-7), getting the token (CON-5).

## Today in Rust

`crates/adapters/src/connectors.rs` has the policy and it is right: `McpStdioPolicy::from_env`, `mcp_stdio_refusal`, `is_npx_command`, `is_package_runner_command`, `McpStdioDescriptor::{with_env, validate}`, `McpStdioTimings::from_env`. Nothing starts a process. `McpStdioDescriptor.installed_bin` is a plain string; a launch must accept only the type of this package (S3).

## Behaviour

| Id | Rule | TS |
|---|---|---|
| S1 | Refusals before anything else, in this order: local servers off or empty list → `Stdio MCP servers aren't available here`; command not exactly in the list → `This stdio command isn't allowed here`; npm, pnpm, pnpx, yarn, yarnpkg, corepack, bun, bunx, deno, uv, uvx, pipx → `Only npx can launch packages here`. | mcp-transport.ts:360-382, mcp-package-installer.ts:86-95 |
| S2 | An `npx` command that `parse_npx_launch` does not understand → `This npx command isn't supported here`. Understood: `npx [-y\|--yes] <spec> [args]` and `npx [-y] -p\|--package\|--package= <spec> <bin> [args]`, each with an optional `--`. Two packages, any other flag, a path, URL, git or tarball spec → not understood. | mcp-connector.ts:1347-1349, mcp-package-installer.ts:64-133 |
| S3 | `npx` itself is never started. The launch takes an `InstalledMcpBin` whose only constructor is inside `packages.rs` (private field). | mcp-transport.ts:389-395 |
| S4 | The child gets no shell, the arguments as they are, and only these variables of the server process: `HOME`, `LOGNAME`, `PATH`, `SHELL`, `TERM`, `USER` (a value starting with `()` is left out), then the server's own whose names match `[A-Za-z_][A-Za-z0-9_]*`. | mcp-transport.ts:396-407, SDK |
| S5 | One JSON message per line on stdin/stdout. A line that is not a message is ignored. Standard error is always read; the last 4,096 characters without terminal colour codes are kept. | mcp-transport.ts:113-128, 528-553 |
| S6 | A failed start reads `<cause>` and, when there was output, a new line `stderr: <tail>`. | mcp-transport.ts:101-111 |
| S7 | Start-up budget 30 s (`MCP_STDIO_STARTUP_TIMEOUT_MS`) for the handshake, after any installation. | mcp-connector.ts:135, 1463-1471 |
| S8 | Stop: close stdin, wait 2 s, SIGTERM, wait 2 s, SIGKILL. The caller waits at most 5 s; the stop goes on behind it. The credential directory is removed after the process has ended. | mcp-close.ts:1-19, mcp-connector.ts:347-358, SDK |

### Package installation

| Id | Rule | TS |
|---|---|---|
| K1 | Root: `MCP_PACKAGES_DIR`, else `<DATA_DIR or /data>/mcp-packages` when that folder is writable, else `<temp>/rakazo-mcp-packages`. | mcp-package-installer.ts:135-149 |
| K2 | Directory name = first 32 hex characters of SHA-256 over `<spec>\0node<major>\0<JSON of the sorted npm settings as [name,value] pairs>`. TS and Rust may share the volume: the bytes must match. The Node major version comes from `node --version`, read once. | mcp-package-installer.ts:172-189, 402-409 |
| K3 | Ready = the file `.ready` exists. A ready directory is used without npm. | :206, :237-244 |
| K4 | One installation at a time: in the process by a shared future, across processes by `mkdir <dir>.lock` with a file `owner` `{token,pid,host,expiresAt}`, `expiresAt` = now + install budget + 30 s; waiting polls every 250 ms. | :36-38, 277-337 |
| K5 | A lock is stale when past `expiresAt`, or its owner ran on this host and is gone, or it has no owner file and is older than budget + 30 s. It is renamed aside first and deleted only if what was moved is what was inspected; otherwise moved back. Release deletes only a lock with our own token. | :347-400 |
| K6 | With the lock: check ready again, delete the unfinished target and old `.tmp-<key>-*`, create a staging folder `.tmp-<key>-XXXXXX` with `package.json` `{"private":true}`, run npm, make the bins executable, write `.ready`, rename to the final name. | :289-316 |
| K7 | Command: `npm install --ignore-scripts --prefix <staging> --no-save --no-audit --no-fund --no-package-lock --loglevel=warn <spec>`, own process group, budget 180 s (`MCP_STDIO_INSTALL_TIMEOUT_MS`), then the whole group is killed. | :428-493 |
| K8 | npm gets the variables of S4, `npm_config_*`, `http_proxy`, `https_proxy`, `no_proxy`, `NODE_EXTRA_CA_CERTS` of the host and the same names from the server's own settings on top. Settings that refer to the grant are never handed to npm. | :402-426, mcp-connector.ts:1352-1358 |
| K9 | Errors: `Could not run npm to install <spec>: <reason>` · `npm install <spec> timed out after <n>s` or `failed (exit <n>)` / `failed (signal <s>)`, then `: <last 2,000 characters>` · `npm did not install <name>` · `<name> does not declare a bin to run`. | :467-482, 497-534 |
| K10 | Bin: the named one, else the only file, else the one named like the package without scope. It must lie, after resolving links, inside the package, and the package inside the directory. Not found → `<name> has no bin named <bin> (available: a, b)` or `<name> does not declare a single bin to run (available: …)`. | :497-556 |
| K11 | A caller that is cancelled stops waiting; the installation goes on and the next start finds it. `on_install` is called once when waiting begins, `on_settled` when it ended either way. | :157-163, 206-229, 246-264 |

### Credentials for the process

| Id | Rule | TS |
|---|---|---|
| F1 | Templates in variables and files (`{{…}}` forms of the OAuth fields access_token, refresh_token, client_id, client_secret, expires_at, scope, token_type) are filled as `resolveMcpOAuthEnv` and `resolveMcpOAuthFileTemplate` do; port both with `mcpOAuthEnvReferences`. A field without a value → `MCP OAuth value oauth.<name> is not available for <variable>`. A file that is valid JSON when every reference is replaced by `0` gets the values escaped for a JSON string. | packages/contracts/src/integrations/mcp.ts:41-128, adapters/src/mcp/mcp-connector.ts:1396-1431 |
| F2 | Files: one new private directory per start (mode 0700) named `rakazo-mcp-*` in the temp folder, one file per entry (mode 0600), name must match `[A-Z_][A-Z0-9_]*` else `Invalid MCP credential file name`; the variable of that name then holds the path. | mcp-connector.ts:1437-1462 |
| F3 | Secrets to hide later: filled variable values ≥ 8 characters; from each file the whole content ≥ 8 characters and the parts `credentialContentSecrets` finds; launch arguments per `launchArgSecrets`. | mcp-connector.ts:322-345, 1332, 1432-1440 |
| F4 | A failed deletion of the directory is logged as `MCP credential file cleanup failed`, without path or error text. | mcp-connector.ts:351-355 |

## Transactions and order

No database. Order of a start: S1 → S2 → installation → F1–F2 → process → handshake. A failure at any step stops the process and removes the directory of F2.

## Build steps

1. `packages.rs`: `parse_npx_launch`, `registry_package_name`, `mcp_package_dir`, `ensure_mcp_package(spec, EnsureOptions) -> Result<InstalledMcpBin, PackageError>`; `npm_command` is an option so that tests use a stub script. Check: package tests.
2. `stdio.rs`: `StdioTransport` implementing the `Transport` trait of CON-3; `launch(StdioLaunch) -> Result<McpSession, StdioLaunchError>`. Use `tokio::process::Command` with `env_clear()` and `kill_on_drop(true)`.
3. `credential_files.rs`: F1–F4; the directory is a guard value whose `Drop` starts the removal.

## Acceptance tests

Written before the run by the coordinator: 1, 2, 5, 8 and 11 (Grade C).

1. Every refusal of S1 and S2, each with its text, and no process was started (the stub writes a marker file when it runs).
2. A process prints its environment: only the variables of S4; a marker variable set in the test process is absent.
3. Handshake, list, call with a small script; noise lines on stdout are ignored.
4. A script that exits with text on standard error: the error ends in `stderr: …` without colour codes; 100,000 lines of standard error do not block it.
5. `InstalledMcpBin` cannot be built outside the module (compile-fail doc test) and an `npx` launch without it is refused.
6. A process that ignores SIGTERM is gone 5 s after `close`, and the caller was back in time.
7. Directory name for two fixed inputs equals the value TS computes (take it from `mcp-package-installer.test.ts` or compute it with `sha256sum` over the bytes of K2).
8. Two processes install the same package at once with a stub npm: it ran once. A lock whose owner is gone is taken over; a lock of a living owner on this host is not.
9. A stub npm that hangs is stopped together with its child after the budget; the next call starts clean.
10. A package whose bin points outside its folder, directly or through a link, is not launched.
11. Files of F2 have mode 0600 in a 0700 folder, the process can read them, and they are gone after it ended and after a failed start.
12. Cancelled caller: the installation still completes and the second start does not run npm.

## Traps

- `--ignore-scripts` is part of the rule, not an optimisation.
- `rename` onto an existing directory fails; K6 removes the unfinished one first, and only while holding the lock.
- Process groups need `process_group(0)` and a kill on the negative id; killing only npm leaves its children.
- macOS and Linux differ in the temp folder; take it from `std::env::temp_dir()`.

## Open points

- Whether the production image of the Rust server contains Node and npm at all. If not, S2 answers every `npx` server with K9's first message; the image is the coordinator's decision.
