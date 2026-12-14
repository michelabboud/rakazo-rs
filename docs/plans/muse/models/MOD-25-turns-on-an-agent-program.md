# MOD-25 · A bot's turn on an agent program (Agent Client Protocol)

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MOD-17, MOD-10, MOD-12 (backups), TOOL-1, TOOL-3, TOOL-9, TOOL-10 |
| Grade | B (second way to run a turn; tools with approvals pass through a local address). Deep review of T1 to T5 |
| Size | 0 procedures · about 1,250 new lines |
| Files you may create or edit | new `crates/adapters/src/agent_cli/{runtime,turn_text,sessions,tool_server}.rs`; edit `crates/adapters/src/agent_cli/mod.rs`, `bins/worker/src/runtime.rs` (choice of the runtime); new `crates/adapters/tests/agent_cli_turn.rs` (extends the fake agent of MOD-17) |
| Shared lines | none |

**A** = `packages/adapters/src/runtime/acp/`; **X** = `acp-runtime.ts` in it.

## Scope

When the run's model belongs to an agent program, the program runs the loop itself. Rakazo gives it the instructions, the new messages and its own tools through a small local MCP server, and translates what it reports into the events of a run.

Not here: starting programs and the probe (MOD-17), OpenCode and Kimi Code (MOD-26), tools themselves.

## Today in Rust

`AgentRuntime` in `crates/adapters/src/agent_runtime.rs`; `bins/worker/src/runtime.rs` builds one runtime. An MCP **server** does not exist for this use; write only the four methods of T3 on axum if `crates/adapters` has it, else on `tokio::net::TcpListener` with a small HTTP/1.1 reader (one request, `Content-Length` only).

## Tables

None.

## Behaviour

**Start**

| Id | Rule | TS |
|---|---|---|
| S1 | The wrapper handles requests whose provider is the program's id; all others go to the normal runtime. | `X:97-106` |
| S2 | MOD-17 L3 and L4 are checked before every turn. | `X:175-178`; `packages/adapters/src/cli-models/runtime.ts:11-41` |
| S3 | Folder per program and bot under a private folder in the temporary directory: first 24 hex digits of SHA-256 of `{program}\0{bot}`; and a private folder for this turn, removed at the end. | `X:73, 196-201` |
| S4 | Start order: tool server (only with tools) → program → `initialize` → session (K) → model → prompt. | `X:358-559` |
| S5 | Model: the option `model` of the session. None: "{label} offers no model choice for its sessions." Not listed: `{label} on this server has no model "{id}". Set PI_DEFAULT_MODEL to one of: {first 20}` and `, and {n} more the CLI lists`. Else `session/set_config_option`, not when it is current. | `X:775-813` |
| S6 | Failed before any event, not cancelled, not T5, a backup exists: open it, report the model change, run the rest of the turn on it (MOD-12 N6). | `X:132-157` |

**Sessions** (memory of this worker only; the chat in the database is the record)

| Id | Rule | TS |
|---|---|---|
| K1 | Key: program, bot, chat. At most 500, forgotten after 7 days without use. One turn at a time uses it; a second turn gets a new session that is deleted at its end. | `A acp-sessions.ts:1-79` |
| K2 | A helper call (no tools, or kind neither answer nor subagent) and a routine beside the chat never use the chat's session. A routine keeps its own only while it waits for an approval. | `X:181-195, 657-666` |
| K3 | Known session: `session/resume` if offered, else `session/load` (its replayed updates are ignored). Error −32602, or a text "not found", "no such session", "unknown session": start a new one. Any other error ends the turn. | `X:470-507, 927-941` |
| K4 | What a session has seen: message ids, hashes of entries without id, images by hash and count, hashes of its own last 200 replies. Entries that left the history are forgotten. | `X:511-520, 617-624`; `A acp-turn.ts:27-120` |
| K5 | A failed turn after the prompt was sent drops the session, so does a stop before the program said anything. A reply written outside this session is noted, so the next turn sends it. | `X:627-642, 667-674` |

**The message**

| Id | Rule | TS |
|---|---|---|
| M1 | Parts: what the session has not seen inside `<conversation_history>` (new session) or `<new_messages>` (known one), then the new message. Lines `[{speaker}]: {text}`. Texts and tags word for word from the prompt file. | `A acp-turn.prompt.ts:1-43`; `A acp-turn.ts:62-177` |
| M2 | A new session gets the newest 32,000 characters of history, whole messages; a single longer one is cut at its start with `…`. | `A acp-turn.ts:18, 122-135` |
| M3 | Images directly after their message, only when program and model take them; otherwise left out with one warning. When images of earlier messages are there, a list of sources follows. | `A acp-turn.ts:136-177` |

**Tools**

| Id | Rule | TS |
|---|---|---|
| T1 | Server on `127.0.0.1`, free port. Checks in this order: path is not `/mcp` → 404; `Authorization: Bearer` with the 32 random bytes (base64url) made for this turn, compared in constant time, else 401; not POST → 405. The program gets `{type: "http", name: "rakazo", url, headers: [{name: "Authorization", value}]}`. It ends with the turn and closes all its connections. | `A acp-tool-server.ts:26-99` |
| T2 | Without the token nothing is read of the body. At most 10 MB per body. | same (the limit is new) |
| T3 | Methods `initialize`, `notifications/initialized`, `tools/list`, `tools/call`; JSON answers without stream and without session id. No time limit for a call: it may wait for a person. | same |
| T4 | A call runs through TOOL-1's normal way, approvals, limits and saved turn included, one after the other. Invalid arguments and errors become an error result, sanitised. A name that is not in this turn: `{name} is not one of this turn's tools.` | `X:259-306, 907-925` |
| T5 | The program may use only these tools. A reported call with another name or none, or a permission request for one, is an offence: cancel, stop, "{label} tried to use its own tools ({name}), which Rakazo keeps off. The turn was stopped." No backup then. A permission request for one of Rakazo's tools is answered with `allow_once`, else `allow_always`; Rakazo's own approval still applies. | `X:308-315, 341-354, 392-432` |
| T6 | `enter_computer_mode` and `leave_computer_mode` are never offered; the screen tools only when the program's model sees images. | `X:59-60, 237-248` |
| T7 | Names as the program reports them: Antigravity `rakazo_{tool}`, with or without `mcp_` before it, in `name` or in the title of the first update. | `packages/adapters/src/providers/agent-cli/antigravity/antigravity-agent.ts:44-56` |

**Reply and end**

| Id | Rule | TS |
|---|---|---|
| E1 | `agent_message_chunk` → text; the first text after a tool starts a new turn part. `agent_thought_chunk` → "thinking" once. Updates of another session are ignored. | `X:317-340, 385-391` |
| E2 | Nothing heard for `MODEL_STREAM_IDLE_TIMEOUT_MS` while no tool runs: "{label} stopped responding. Try again." | `X:435-440, 725-748` |
| E3 | Stop reason: `end_turn` is good; `cancelled` only when Rakazo cancelled; `refusal` "{label} refused to answer."; `max_tokens` "{label} reached its output limit before it finished."; `max_turn_requests` "{label} reached its limit of steps in one turn before it finished."; every other "{label} stopped the turn before it finished." | `X:577-592` |
| E4 | Background commands that end after the reply are given to it in a further prompt. | `X:560-575` |
| E5 | No text: the text of a tool that ended the turn, else the configured empty text, else "No response. Try again.", unless an empty answer is allowed. Tool limit reached: TOOL-3 T3-16's text. | `X:593-616` |
| E6 | Pause and stop: `session/cancel`, wait up to 3 s for the prompt to end, then kill the group. A paused turn continues later with the same session if this worker still has it, else from the chat. | `X:225-229, 675-709` |
| E7 | Usage only when given (`inputTokens`, `outputTokens`, `cachedReadTokens`, `cachedWriteTokens`, `thoughtTokens`, `totalTokens`), cost always unknown, paid by `subscription`, once per prompt, also after a stop. | `X:571-579, 684-689, 815-853` |
| E8 | Not signed in (−32000): `{label} API error (401): {label} on this server is not signed in. {how}`, so MOD-24 sees an account error. Other protocol errors: `{label} error: {text}`. Program not found: its `notInstalled` text. It ended: `{label} {reason} before it finished. {last 500 characters of its error output}`. All sanitised. | `X:643-656, 750-761` |

## Access

As MOD-17 L3. The tool server listens only on the local address and serves one turn.

## Transactions and order

No database here. Before the chat's session is free for the next turn the program must be gone.

## Build steps

1. `turn_text.rs`, `sessions.rs` (pure). 2. `tool_server.rs` with tests by `reqwest`. 3. `runtime.rs` on the fake agent. 4. Choice in the worker.

## Acceptance tests

Cases of `A acp-runtime.test.ts` (1,004 lines), with the Python agent. At least: reply in pieces; a tool with result and image; two calls at once run one after the other; own tool of the program → T5; approval pauses, resumes in the same and in a new process; second turn sends only new messages; restart sends the history; two turns of one chat; stop during a tool; silence with and without a running tool; exit in the middle; backup before the first event, none after it; tool server: no token, wrong token, other path, GET, closed after the turn.

## Traps

- The program may send updates before it answers `session/new`; compare the session id.
- Stopping at a tool that waits for a person must also end the open HTTP request.
- The session lives in one worker. Never assume it exists.
- `notifications/initialized` has no id and gets 202 without body.

## Open points

- Saved turns (TOOL-10) of this runtime hold no model transcript. Store the open call and the effect keys; the model's part is in the program's session.
