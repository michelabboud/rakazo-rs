# TOOL-24 · Cloud agents: start, ask, answer, cancel, and follow their work

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1, 5, 8, 13, 14; MTG-1 (`leases.rs`) |
| Grade | C: an account outside that costs money, and a repeat may start work twice. Cases marked † exist before the run; deep review. |
| Size | 4 bot tools, 1 job, 1 sweep, 2 providers · about 1,400 new lines without tests |
| Files you may create or edit | new: `crates/adapters/src/cloud_agents/{mod,cursor,emulator,env}.rs`, `crates/db/src/cloud_agents.rs`, `bins/worker/src/run_tools/cloud_agents.rs`, `bins/worker/src/cloud_agent_poll.rs`, `bins/worker/src/sweeps/cloud_agents.rs`, `bins/worker/tests/pg_cloud_agents.rs` |
| Shared lines | one line each in the areas blocks of `bins/worker/src/run_tools/mod.rs`, `bins/worker/src/jobs.rs` (TOOL-13) and `bins/worker/src/sweeps/mod.rs`; module lines in adapters and db |

## Scope

`cloud_agent_launch`, `cloud_agent_status`, `cloud_agent_reply`, `cloud_agent_cancel`; job `cloud_agent.poll`; the pass that finds forgotten rows; the Cursor provider and the offline emulator. A person's own environment (T3 Code) is TOOL-26; this package leaves the trait `UserCloudAgents` and works without one.

## Today in Rust

Contracts only: block `cloud_agent`, event `thread.cloud_agent`, names of the tools. Nothing else.

## Tables

`cloud_agents` (`packages/db/prisma/schema.prisma:1798-1832`: no links to other tables, on purpose: the worker must be able to stop outside work after the chat or the account is gone), `messages`, `threads`, `tasks`, `runs`, `events`, `space_members`, `bots`, `leases`.

## Contract

```rust
#[async_trait] pub trait CloudAgentProvider: Send + Sync {
    fn describe(&self) -> CloudAgentInfo;                     // id, offline
    async fn launch(&self, request: &LaunchRequest, key: &str, cx: &CloudCallContext) -> Result<Snapshot, CloudAgentError>;
    async fn get(&self, id: &str, run: Option<&str>, cx: &CloudCallContext) -> Result<Snapshot, CloudAgentError>;
    async fn reply(&self, id: &str, prompt: &PromptRequest, cx: &CloudCallContext) -> Result<Snapshot, CloudAgentError>;
    async fn cancel(&self, id: &str, run: Option<&str>, cx: &CloudCallContext) -> Result<Snapshot, CloudAgentError>;
}
pub enum CloudAgentError { Rejected(RejectReason), RetryLater { reason: RetryReason, after: Option<Duration> }, Unclear }
// RejectReason: NotFound | Expired | Invalid.  RetryReason: Credential | RateLimited | Unavailable
pub struct CloudAgentConnection { pub provider: Arc<dyn CloudAgentProvider>, pub key: String, pub space_id: Option<String>, pub base_url: Option<String> }
```

## Behaviour

`S` = `packages/adapters/src/cloud-agents/cloud-agent-service.ts`, `P` = `cloud-agent-poll.ts`, `A` = `cloud-agent-tools.ts`, `F` = `cloud-agent-factory.ts`, `V` = `cloud-agent-provider-env.ts`, `SE` = `cloud-agent-tools-select.ts` beside it, `CU` = `packages/adapters/src/providers/cloud-agent/cursor/cursor-cloud-agent.ts`. Descriptions and schemas: `packages/adapters/src/tools/builtin-services.tool-definition.ts:67-131`.

### Configuration and offer

| Id | Rule | TS |
|---|---|---|
| T24-1 | `CLOUD_AGENT_PROVIDER`: `emulator` or `fake`; `cursor` only with `CURSOR_API_KEY` and `CLOUD_AGENT_SPACE_ID`; anything else none. Never a failure at start. | V:1-23 |
| T24-2 | The deployment's connection works only in the space it names; only the emulator works in every space. Its key is `cursor:` and the SHA-256 of the account key in hex, so after a changed account key old agents are not touched. | F:37-64 |
| T24-3 | No connection: the four tools are not offered. If the person still has agents (TOOL-39 looks once): only status and cancel. | SE:3-23 |
| T24-4 | Arguments are checked before the effect row is written, in `prepare`: prompt 1–100,000 characters; at most 5 pictures, each an `https` address without user name or a picture of at most 20,000,000 base64 characters of the four types; repository an `https` address; strict objects. Refused: code `invalid_cloud_agent_arguments`, text at the cited lines; the rejected arguments are not stored. | A:4-51; `runs/tools/run-tool-request.ts:179-186` |

### The tools

| Id | Rule | TS |
|---|---|---|
| T24-10 | Start or reply without a connection: `Cloud agents are not configured for this space.` | S:78-82 |
| T24-11 | Launch, one transaction under the thread lock: row with `operationKey` = the call's operation id (found again: that agent is the answer; another space or person: an error), title = first line, 80 characters; card message; event. | S:84-147 |
| T24-12 | The other three find the agent by id, space, person and a usable connection key. Not found: `Unknown cloud agent.` | S:148-165 |
| T24-13 | Reply only when nothing is under way: `Wait for the current cloud agent operation to finish.` Then one conditional write on `version`: `followup`, status `running`, `generation` + 1, `version` + 1, next poll now. Lost: `Cloud agent changed; check its status and try again.` | S:166-201 |
| T24-14 | Cancel: `cancelRequested`, `version` + 1, next poll now. | S:202-207 |
| T24-15 | Start, reply and cancel queue the job. Status only reads. A queue that fails is logged; the pass finds the row. Result = the card's fields, `cancellationPending`, `followupPending`. | S:208-230 |

### The job

| Id | Rule | TS |
|---|---|---|
| T24-20 | Nothing to do without `nextPollAt` or a connection. Lease `cloud-agent:<id>` for 90 s; held by another: done. Read again; another `version`: done. One turn has 60 s. Every write has `id` and `version` in its condition and checks the lease. | P:26-49, 236-250 |
| T24-21 | **Abandoned** = card, membership or bot gone. Abandoned or cancelled before anything was sent: `cancelled`. | P:61-83 |
| T24-22 | Launch: write `launchDispatched` first, then call with the row's id as key. The same call may be repeated after a crash. Refused: `failed` or `expired`, request emptied. | P:84-117 |
| T24-23 | Reply: read the newest run, write `followupDispatchedAt` and that run, then send. The answer must name another run. Asked to wait: take the mark back, try later. After an unclear end: look whether a newer run exists; only after 5 minutes without one may it be sent again. | P:118-123, 158-206 |
| T24-24 | Cancel: a reply that was not sent yet is dropped. Otherwise cancel the known run (none while a reply is unclear). It counts only when the provider shows the end; an old finished run is not a confirmation within the 5 minutes. | P:124-157 |
| T24-25 | Otherwise read the known run. | P:207-209 |
| T24-26 | Errors: gone → `expired`, `failed`, or `cancelled` when a cancel was asked. Else a later try: 5 s, doubled up to 60 s; the provider's own waiting time counts up to 15 minutes. Never the provider's text in a log, card or prompt. | P:210-233, 263-284 |
| T24-27 | End of a step, one transaction, thread first: write the row; the card changed → message and event `thread.cloud_agent`; ended and `wakeGeneration` < `generation` → task with the fixed sentence of `cloudAgentWakePrompt` (id and status, nothing from the provider), run with trigger `cloud_agent` and nonce `cloud-agent-wake-run:<id>:<generation>`, `wakeGeneration` set. Still running: next poll in 5 s. Not for an abandoned one, which is also cancelled. | P:286-397 |
| T24-28 | Addresses from the provider are kept only when they are `https` without user name; otherwise empty. | P:252-261 |
| T24-29 | The pass: rows with a usable key and a due poll, 100 at a time; queue them. | S:232-255 |

### Cursor

| Id | Rule | TS |
|---|---|---|
| T24-30 | Address `https://api.cursor.com`, no redirects, 30 s, bounded body. Requests, answers, states and the mapping of error codes: CU, all lines. The id of an agent is made from the key, so a repeated create is the same agent; conflict on create → read it; that read fails → unclear, not refused. | CU:52-257 |

## Access

An agent belongs to one person in one space. Another member's bot gets `Unknown cloud agent.`

## Transactions and order

Intent in the database → call outside → result in the database. No call inside a transaction.

## Build steps

1. Trait, emulator, environment. 2. Repository with conditional writes. 3. Tools. 4. Job. 5. Pass. 6. Cursor against a local test server.

## Acceptance tests

Port `packages/adapters/src/cloud-agents/cloud-agent.postgres.test.ts` and `cloud-agent-conformance.test.ts` case by case, and `cursor-cloud-agent.test.ts`. Marked †: worker dies before and after each outside call (launch, reply, cancel); two workers on one agent; reply unclear and found later; cancel while a reply is unclear; person leaves the space; chat cleared; bot archived; changed account key; provider text with instructions does not reach the prompt.

## Traps

- `version` grows at every change a person makes; a job with an old one must not write.
- The lease row in `leases` and the row in `cloud_agents` are checked in the same transaction.

## Open points

None.
