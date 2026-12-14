# MOD-17 · Connecting a model program installed on the server (Antigravity)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-5 (list entries), MOD-6 (`connect`, `save_connection`), MOD-10 |
| Grade | B (starts a program, waits for it, must always stop it) |
| Size | 1 procedure and one branch of `connect` · about 900 new lines |
| Files you may create or edit | new `crates/adapters/src/agent_cli/{mod,process,acp_connection,probe,antigravity}.rs`, `bins/api/src/models_pg/local_cli.rs`, `crates/db/src/model_connections/cli_access.rs`; edit `bins/api/src/models_pg/connect_steps.rs` and the list function of MOD-5 (one call each); new `crates/adapters/tests/agent_cli_probe.rs`, `crates/adapters/tests/support/fake_acp_agent.py`, `bins/api/tests/pg_model_cli.rs` |
| Shared lines | `crates/adapters/src/lib.rs`: `pub mod agent_cli;` · `rpc_models_pg.rs`: one arm · `pg_procedures.rs`: `/rpc/models/probeCli` |

**C** = `packages/adapters/src/cli-models/`, **A** = `packages/adapters/src/runtime/acp/`, **R** = `apps/api/src/routes/models.ts`, **P** = `apps/api/src/models/model-credentials.ts`, **B** = `packages/adapters/src/models/model-connect.ts`.

## Scope

`/rpc/models/probeCli`; `connect` with `cli: true`; the entries of local programs in the model list; and the parts MOD-25 reuses: starting a program with a clean environment, stopping it with its children, and the Agent Client Protocol (ACP) connection over its input and output.

Not here: running a bot's turn (MOD-25), the programs only an operator can choose (MOD-26).

## Today in Rust

- Memory only: `bins/api/src/rpc_models2.rs` `probe_cli` (749) answers from the catalog. Contract types are complete: `rakazo_contracts::models::{ProbeCliInput, ProbeCliModel, ProbeCliOutput, ModelCliSetup}`.
- Nothing starts an agent program. `tokio::process` is available; `Command::process_group(0)` gives it its own group.

## Tables

`user`, `member`, `space_members` (count of L3, read); `user_model_credentials`, `secrets` through MOD-6.

## Behaviour

**Who may use it**

| Id | Rule | TS |
|---|---|---|
| L1 | Only `antigravity-cli` can be connected by a member. Take the provider id, display name, hint, billing text and sign-in command from the cited lines. | `packages/adapters/src/models/model-provider-registry.ts:296-304`; `C personal-cli-connections.ts:33-38` |
| L2 | Order of the checks: allow list of MOD-1 → the provider has a local connection, else "This provider does not support local CLI connections." → L3 → L4. | `C personal-cli-connections.ts:109-129` |
| L3 | Model credits are sold here: "Personal CLI access is turned off on servers that bill for model usage." More than one person: "Personal CLI access runs only on a server with one account, because its sign-in belongs to one person." People = users that are not deactivated, whose address does not end with `MESSAGING_EMAIL_SUFFIX`, and who are a member of an organization and of at least one space. Read with ORG-1's `system_tx`, and again before every turn (MOD-25). | `C personal-access.ts:8-35` |
| L4 | Not in a container: `/.dockerenv` or `/run/.containerenv` exists, or `RAKAZO_LOOPBACK_HOST` is `host.docker.internal` → "{label} is only available on a personal local install running directly on this computer." | `C personal-cli-connections.ts:44-54` |
| L5 | List entry, only when L2 to L4 hold; each refusal simply leaves it out: provider, name and label as in L1, id = provider id, `auth: "cli"`, `authHint`, `billing`, `subscription: true`, `placeholder: true`, `images: true`, `cliSetup.signInCommand`. | `C personal-cli-connections.ts:61-95` |

**The program**

| Id | Rule | TS |
|---|---|---|
| P1 | Environment: start empty, copy only the names of the list at the cited lines that are set. Nothing else, also not for debugging. `env_clear()` first. | `C cli-process.ts:13-87` |
| P2 | Started directly, without a shell, in its own process group, input, output and error as pipes. Stop: SIGKILL to the whole group, once; "already gone" is fine, every other error is a warning with the process id. Stop also when the future is dropped. | `C cli-process.ts:89-110`; `A acp-connection.ts:61-67, 198-201` |
| P3 | Private folder: created 0700. An existing one must be a real directory (`symlink_metadata`), owned by this user, without rights for others; else "Make {name} in the Rakazo worker's home a private directory before using {label}." | `C cli-process.ts:112-137` |
| P4 | Antigravity: command `agy`, arguments `acp --gemini-dir <home>/.rakazo-antigravity --process-per-session`, the folder checked by P3; `PATH` gets `<home>/.antigravity/antigravity/bin` at the end when missing. Session data `{"antigravity":{"enabledTools":[],"eagerMcpServers":[…],"systemPrompt":{"append":…}}}`. | `packages/adapters/src/providers/agent-cli/antigravity/antigravity-agent.ts:7-43` |

**The connection** (JSON-RPC 2.0, one JSON text per line)

| Id | Rule | TS |
|---|---|---|
| J1 | Lines: empty ones are ignored; text that is no JSON is a warning with 200 characters, sanitised, and ignored. At most 16 MB per line, then the connection ends. | `A acp-connection.ts:125-143` (the limit is new) |
| J2 | Message with `method` and without `id` → notification; with `id` → a request that gets an answer, an unknown method error −32601 "Method not found"; without `method` → the answer to our call with this number; unknown numbers are ignored. | `A acp-connection.ts:111-123, 145-191` |
| J3 | The connection ends when the program exits ("exited (exit code N)" or the signal), stops reading ("stopped reading its input"), or closes its output ("closed its output"). All open calls fail with this reason. Only the last 2,000 characters of its error output are kept. | `A acp-connection.ts:47, 68-104, 177-181` |
| J4 | Time of the last protocol message is kept for MOD-25; a stray line does not count. | `A acp-connection.ts:143-144` |

**Asking which models it has** (`probe`)

| Id | Rule | TS |
|---|---|---|
| Q1 | Two new private temporary folders (working folder, files), removed in every case. Limit for all together 20 s. | `A acp-probe.ts:13, 28-30, 156-160` |
| Q2 | `initialize` with `{protocolVersion: 1, clientCapabilities: {fs: {readTextFile: false, writeTextFile: false}, terminal: false}}`; another version in the answer: "{label} speaks Agent Client Protocol version {v}, not 1." Then `session/new` with `cwd`, `mcpServers: []` and the session data without tools. An answer without `sessionId`: "{label} did not start a session." No prompt is ever sent. | `A acp-probe.ts:109-141` |
| Q3 | A permission request is answered `{outcome: {outcome: "cancelled"}}`. | `A acp-probe.ts:53-61` |
| Q4 | The option with `category` or `id` `model`: its values, nested groups included, each id once, label = `name`, else `label`, else the id. Default: the current value when listed, else the first. No option: "{label} offers no model choice for its sessions."; empty list but a current value: that one; nothing: "{label} did not list any models for this account." | `A acp-probe.ts:163-214` |
| Q5 | Errors: program not found → the text `notInstalled`; code −32000 → "{label} is not signed in. {how to sign in}"; it ended → "{label} {reason}."; over time → "{label} did not respond in time. Try again."; cancelled by the caller → "Could not verify {label}. Try again."; every other error → its message. | `A acp-probe.ts:31-36, 70-107` |
| Q6 | At the end `session/delete`, or `session/close`, if offered, at most 500 ms; then stop. | `A acp-probe.ts:125-129, 142-152` |
| Q7 | Calls at the same time share one run of the program. Who leaves gets "Cancelled checking {label}."; when the last one left, the program is stopped. | `C personal-cli-connections.ts:97-102, 135-181` |

**Procedures**

| Id | Rule | TS |
|---|---|---|
| R1 | `probeCli {provider}` → `{models, defaultModelId?}`. Every failure is 400 with the text above, after MOD-6 C6's cleaning. | `R:428-443` |
| R2 | `connect` with `cli: true`: L2; a key was sent → "CLI connections use the CLI's own sign-in, not an API key."; Q; the sent model must be listed, else `{label} on this server has no model "{id}".`; model = sent, else default, else first; label = sent, else the display name; enabled models = all listed. Stored as MOD-4 F4: limits sent or kept, "Maximum output tokens must leave room for input". Then MOD-6 C7 to C11. | `P:519-590`; `B:189-225` |

## Access

A signed-in member, on a server with one person (L3). The check runs on the server each time; the list entry is no permission.

## Transactions and order

The program runs outside every transaction. `connect`: checks → probe → MOD-6's transaction, which checks L3 again.

## Build steps

1. `process.rs` (P1 to P3). 2. `acp_connection.rs`, with the fake agent in Python (`python3` is on the test machines; take the script's behaviour from `A fake-acp-agent.test-support.mjs`). 3. `probe.rs`, sharing (Q7). 4. `antigravity.rs`, `cli_access.rs`. 5. Handlers, list entry.

## Acceptance tests

1. Fake agent with grouped models: list and default; sees only the allowed environment names, although a key is set in the test's environment.
2. Not signed in, wrong version, no model option, exit with code 3, silence: the texts; the process and its child are gone afterwards, both folders too.
3. Lines that are no JSON, one line in two writes, two lines in one.
4. Two callers: one start; one leaves: the other gets its answer; both leave: the process ends.
5. The profile folder is a link, or readable for others: refused.
6. PostgreSQL: one person → entry and connection; a second member of a space → no entry, refused, also when the second one appeared after the probe; a deactivated second person or one that only writes from a messenger does not count.
7. `connect` with a key, with an unknown model; a second `connect` keeps the limits.

## Traps

- `kill_on_drop` kills only the program itself, not its children. Kill the group.
- Read the error output all the time; a full pipe stops the program.
- Windows is not supported by the Rust server; do not port the Windows branches.

## Open points

- Killing a process group needs a system call. Use the crate that the workspace already has for it; if there is none, run `/bin/kill -KILL -- -<group>` and report it.
