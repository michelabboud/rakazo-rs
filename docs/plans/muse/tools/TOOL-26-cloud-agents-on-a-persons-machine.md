# TOOL-26 · Cloud agents in a person's own T3 Code environment

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-24; the connections area: MCP client, sign-in of an MCP server with stored tokens, `usable_mcp_server_in` (CON-1 to CON-8, see its README for the exact ones) |
| Grade | C: a person's tokens. Cases marked † exist before the run; deep review. |
| Size | about 1,000 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/cloud_agents/t3code.rs`, `crates/adapters/src/cloud_agents/t3code_protocol.rs`, `bins/worker/src/cloud_agent_connections.rs`, `bins/worker/tests/pg_cloud_agent_connections.rs`; edit `bins/worker/src/run_tools/cloud_agents.rs` (only where TOOL-24 takes the trait `UserCloudAgents`) |
| Shared lines | module lines |

## Scope

`UserCloudAgents` for MCP servers that speak the T3 Code protocol, and the provider for them. No new tool.

## Today in Rust

Nothing.

## Tables

`mcp_servers`, `mcp_assignments` (read), `secrets` (through the sign-in code), `cloud_agents` (`providerKey` = `mcp:<server id>`).

## Behaviour

`K` = `packages/adapters/src/providers/cloud-agent/t3code/t3code-connections.ts`, `T` = `t3code-cloud-agent.ts` beside it, `S` = `packages/adapters/src/cloud-agents/cloud-agent-service.ts`.

| Id | Rule | TS |
|---|---|---|
| T26-1 | Candidates: the person's servers usable in the space, with an address and a stored sign-in; for a bot also: `allBots`, or an assignment to it in this space. Oldest first, then id. They are read side by side; one that cannot be read is logged with its id and left out. | K:47-89 |
| T26-2 | A server counts when: the sign-in's resource address equals the server's address (a closing `/` does not matter); the token exists, has the right `orchestration:operate`, and does not end within the refresh margin; every address of the sign-in service has the same origin as the server; the listed rights, if any, hold both `orchestration:read` and `orchestration:operate`; and its tools accept the calls of T26-3. | K:115-190 |
| T26-3 | The protocol check: the sample calls of K:257-284 against the schemas the server lists, with the conservative reader of K:286-372 (depth 12, 1,024 steps, unknown forms refuse). Result kept 60 s per server, revision, address and token, at most 256 entries, the same request shared; a probe has 10 s. | K:218-242, 257-372 |
| T26-4 | For an existing agent (key known): the connection is made without the checks of T26-2. Server removed, switched off or signed out: a provider that refuses every call, so that the agent ends as `expired`. | K:91-113, 120-130 |
| T26-5 | Before a start and a reply the bot's permission is read again: an assignment decides over `allBots` and must allow every tool of the protocol. Reading and cancelling need no permission. | K:162-211 |
| T26-6 | A reply to such an agent comes only from the bot that started it; else `Unknown cloud agent.` New agents go to the person's own environment first, then to the deployment's. | S:32-63, 166-178 |
| T26-7 | The provider: T, all lines. No pictures. A repository runs in a worktree of a project that is already there; none → refused. A run that waits for more than 60 s while nothing runs is a hold: take it out of the queue, the agent has failed. | T:75-442 |

## Access

As T26-1 and T26-5. Nobody uses another member's environment.

## Transactions and order

Nothing is written here except what the sign-in code writes when a token is replaced.

## Build steps

1. Protocol reader with unit tests. 2. Provider against a local MCP server. 3. Connections. 4. Join with TOOL-24.

## Acceptance tests

Port `t3code-cloud-agent.test.ts`, `t3code-connections.test.ts`. † Server of another member; assignment that forbids one tool; permission taken away between start and reply; sign-in service on another origin; token without the right; address changed after the sign-in. Also: one broken server does not hide the second; a schema with endless references.

## Traps

- The token is sent only to the server's own address. `safe_http` rules of the MCP client apply.

## Open points

- Needs the connection area's final function names; take them from its packages, not from this file.
