# MOD-26 · The programs an operator can choose as the server's model: OpenCode, Kimi Code, Claude Code

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-25; MOD-11 (`ModelCall`, usage) for Claude Code |
| Before the run (coordinator) | All three programs are in scope; they work only when the operator names one in the environment. Kimi Code needs a TOML reader and writer and none is in `Cargo.lock`: vet one (`toml` is the candidate), write the report under `docs/reports/`, add it to `crates/adapters` and commit the lock change. If it is missing when the run starts: stop and report; do not write TOML by hand. |
| Grade | B |
| Size | 0 procedures · about 1,150 new lines |
| Files you may create or edit | new `crates/adapters/src/agent_cli/{opencode,kimi_code}.rs`, `crates/adapters/src/agent_cli/claude_code/{mod,cli,frames,stream,sessions}.rs`; edit `crates/adapters/src/agent_cli/mod.rs`, `bins/worker/src/runtime.rs`, `bins/worker/src/main.rs` (sub-command of C4); new `crates/adapters/tests/agent_cli_operator.rs` with fake programs in Python |
| Shared lines | `bins/worker/src/main.rs`: one check for `--tool-inventory <file>` before anything else starts |

**O** = `packages/adapters/src/providers/agent-cli/opencode/opencode-agent.ts`, **K** = `packages/adapters/src/providers/agent-cli/kimi-code/kimi-code-agent.ts`, **Q** = `packages/adapters/src/providers/cli-model/claude-code/`.

## Scope

The server's default model (`PI_DEFAULT_PROVIDER`, MOD-1) is one of `opencode-cli`, `kimi-code-cli`, `claude-code` (take the ids from the `provider-id.ts` beside each source). The first two run the turn as in MOD-25. Claude Code only answers one model request at a time; Rakazo keeps its own loop.

## Today in Rust

Nothing. MOD-1 lists the providers; MOD-10 K8 gives them no key.

## Tables

None.

## Behaviour

The program is used as installed. Rakazo never signs it in, never reads its sign-in and gives it no key. The checks of MOD-17 L3 apply; L4 does not, because the operator decides where it runs.

| Id | Rule | TS |
|---|---|---|
| D1 | OpenCode: `opencode acp`. The turn's folder gets `opencode.json` (0600) with the content of `openCodeConfig`: everything denied, `rakazo_*` allowed, globally and for the agent `rakazo`, whose prompt are the instructions. `OPENCODE_CONFIG` names this file; new empty folders for `OPENCODE_CONFIG_DIR` and `XDG_CONFIG_HOME`; `OPENCODE_DISABLE_PROJECT_CONFIG`, `OPENCODE_DISABLE_CLAUDE_CODE`, `OPENCODE_DISABLE_AUTOUPDATE` = `1`. | `O:14-80` |
| D2 | OpenCode: tool name `rakazo_{tool}`, reported in `name` or in the title of the first update; a missing session is also error −32603 with `data.service = "session"`. | `O:81-95` |
| D3 | Kimi Code: `kimi acp`, profile `~/.rakazo-kimi-code` (MOD-17 P3). The turn gets its own home: `config.toml` with only `default_model`, `providers`, `models`, `thinking` of the profile, `telemetry = false` and one allow rule; links to the profile's `credentials` and `sessions`; `agents/agent.md` with the instructions and only Rakazo's tools. `KIMI_CODE_HOME`, `KIMI_CODE_NO_AUTO_UPDATE=1`, `KIMI_DISABLE_TELEMETRY=1`. | `K:7-50, 81-112` |
| D4 | Kimi Code: tool name `mcp__rakazo__{tool}`, characters outside letters, digits, `_`, `*`, `-` become `_`, several `_` one; longer than 64: cut and `_` + FNV-1a as a **signed** 32-bit number in hex, filled to 8. | `K:52-65, 114-120` |

**Claude Code**

| Id | Rule | TS |
|---|---|---|
| C1 | Before a request: `claude --version` at least 2.1.280, `claude auth status --json`: only `loggedIn` is read, never logged. 10 s and 64 KB each; a good result counts for 60 s per environment. Texts at the cited lines. No answer or a strange one does not block. | `Q cli.ts:14, 144-245` |
| C2 | Environment: MOD-17 P1 plus `CLAUDE_CONFIG_DIR` and the six fixed values. Only with `RAKAZO_CLAUDE_CODE_SETUP_TOKEN=1` also the program's own token variable, unread; then each request gets a new empty configuration folder whose `projects` is a link to a lasting private one. | `Q cli.ts:16-56`; `Q sessions.ts:156-186` |
| C3 | Arguments exactly as at the cited lines: own tools off, no settings, no permission questions, one turn, system prompt from a 0600 file, `--effort` (minimal → low, the others as they are) only for a thinking model, output limit by environment. | `Q stream.ts:198-205, 409-466` |
| C4 | Tools are only listed, never run by the program. TS starts a small script; here the worker itself is started with `--tool-inventory <file>`: it answers `initialize`, `tools/list`, `ping`, refuses `tools/call` with "Rakazo runs its tools itself.", and does nothing else: no environment, database or log is opened. | `Q stream.ts:54-86, 434-454` |
| C5 | Input frames from the transcript: earlier user turns with `shouldQuery: false`, each answered with a result of 0 turns, else "This Claude Code version cannot load conversation history. Run `claude update`."; thinking only with signature; pictures of an error result after the results; tool call ids as SHA-256 hex. The last frame must be a user message. | `Q stream.ts:97-196, 499-523` |
| C6 | First event `init`: a tool that is not Rakazo's (besides the two resource helpers) → "Claude Code started with its own tools enabled: {names}."; Rakazo's server not connected although tools were given → "Claude Code could not load Rakazo's tools." | `Q stream.ts:324-347` |
| C7 | Reading: the Anthropic events of MOD-20 inside `stream_event`. A call of a tool that was not offered gets the name `{first 36 characters}_not_offered` (with 2, 3 … behind it when an offered tool has this name), so the loop answers "not found". `max_tokens` and `model_context_window_exceeded` → length; `refusal` → error. After a tool call the program ends with `error_max_turns`: that is good. End without a complete message: "Claude Code finished without a reply." | `Q stream.ts:561-772` |
| C8 | Errors: code → status 401, 402, 400, 429, 503, 529 → `Claude Code API error ({status}): {text}`; 401 → the sign-in text. Silence: "Claude Code stopped responding. Try again." Exit: `Claude Code exited {when} (exit code {n}). {last 500 characters of its error output}`, sanitised. | `Q stream.ts:207-322` |
| C9 | Continuing a session keeps the provider's prompt cache. Key = running hash over model, system text, tool list and messages up to a reply. At most 100, 70 minutes. The next request continues before that reply (`--resume`, `--fork-session`, `--resume-session-at`) and sends the reply and what follows. Not possible → the whole conversation in a new session, once. Used and unused session files are removed, only by the session ids Rakazo created, and files older than one day in the folder of its own working directory. | `Q sessions.ts:31-153`; `Q stream.ts:398-405, 471-495, 535-552, 592-606, 773-808` |
| C10 | Usage as MOD-11 U2, cost unknown. Limits from the card `anthropic/{id}` of MOD-1, else 200,000 context, 32,000 output, text and images, thinking. | `Q provider.ts:25-43` |

## Access, transactions and order

As MOD-25. No database.

## Build steps

1. `opencode.rs`, then `kimi_code.rs`: pure functions for files, names, environment; golden files. 2. `claude_code/cli.rs` with a fake `claude` in Python on a private `PATH`. 3. `frames.rs`, `stream.rs`. 4. `sessions.rs`. 5. Choice in the worker and the sub-command.

## Acceptance tests

1. D1, D3: files with the instructions `"""` and a line break inside are valid; the fake program sees no key and no other variable.
2. D4: a table with the cases of `kimi-code-agent.test.ts`.
3. C1: missing, old, signed out, hanging program.
4. C5, C7: golden files from `Q provider.test.ts` and its fake program.
5. An own tool in `init`: nothing is shown, the program is gone.
6. C9: second step sends only the rest; a changed instruction starts anew; a session file that vanished → whole conversation, one reply.
7. Stop in each phase: program, its children and the folder are gone.
8. `--tool-inventory` without database address: answers; `tools/call` refused.

## Traps

- Write and read at the same time: the program answers while the history is still being written.
- Session files belong to the operator's program. Delete only files whose name is an id made here.
- The order of keys in the tool list must not change between steps, else no session is ever continued.

## Open points

- The minimum version 2.1.280 is from the TS source and was not tried.
