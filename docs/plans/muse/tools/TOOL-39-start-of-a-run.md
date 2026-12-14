# TOOL-39 · What a run knows when it starts: who asked, what it may use

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-1 (`RunToolContext`), TOOL-2 (events), TOOL-8 (failing a run before the model), TOOL-10 (saved turn) |
| Grade | C (who asked decides what a run may reach). Before the run Ari or Opus writes `bins/worker/tests/pg_run_start.rs` with cases 1–14 below. Deep review after the run. |
| Size | no procedure · about 1,200 new lines |
| Files you may create or edit | new: `crates/core/src/run_origin.rs`, `crates/db/src/run_start.rs`, `bins/worker/src/run_turn/start.rs`, `bins/worker/src/run_tools/facts.rs`; edit: `bins/worker/src/run_tools/context.rs` (field `facts`), `bins/worker/src/run_context/mod.rs` (call order only), `bins/worker/src/dispatch.rs` (call `start`) |
| Shared lines | `crates/core/src/lib.rs`: `pub mod run_origin;` · `crates/db/src/lib.rs`: `pub mod run_start;` · `bins/worker/src/run_tools/mod.rs`: `pub mod facts;` |

## Scope

The origin of a run that another run started, the facts that decide which tools are offered, the trust a run starts with, the event `run.started`, and the order of the steps between claim and first model call.

Not here: the tools themselves and their `offer` functions (they read `RunFacts`), the words of the instructions (TOOL-12), history (TOOL-38), the computer (TOOL-15), paired computers (ACC-16 fills its two facts).

## Today in Rust

- `run_context/pg.rs` `Scope` and `Turn` hold trigger, owner, group, private chat, routine, `non_owner_chat`, `from_owner`, `outside`. Reuse them; do not read the rows twice.
- `RunToolContext.source: RunSource` (TOOL-1) has five booleans. This package fills them from `RunFacts`.

## Contract

```rust
// bins/worker/src/run_tools/facts.rs — plain data, no I/O
pub struct RunFacts {
    pub trigger: String, pub conversation: Conversation,       // the run whose person asked (T39-3)
    pub owner_started: bool, pub non_owner_chat: bool, pub channel_run: bool, pub call_end: bool, pub voice_call: bool,
    pub group_id: Option<String>, pub private_member: Option<String>, pub owner_computer_routine: bool,
    pub source_from_person: bool, pub source_steering: bool,
    pub disabled: BTreeSet<String>, pub reply_mode: ReplyMode, pub fleet_management: bool,
    pub labs: Labs { tickets, calendar, collections: bool }, pub routine_items: Option<RoutineItemsRef>,
    pub teammates: Vec<Teammate>, pub in_other_groups: bool, pub may_create_bots: bool,
    pub computer_off: bool, pub graphical: bool, pub sees_images: bool, pub held_for_takeover: bool,
    pub mail: MailFacts, pub user_computer: UserComputerFacts, pub phone_app_usage: bool,
    pub initial_taint: bool, pub initial_outside_text: String,
}
// bins/worker/src/run_turn/start.rs
pub async fn start(input: StartInput<'_>) -> Result<StartedRun, StartStop>;
pub enum StartStop { RunLost, FailedBeforeModel, Waiting }
```

`facts.rs` also has the small predicates that several areas need, so that nobody writes them twice: `background()` (trigger `helper`), `graphical_tools_allowed()`, `page_browser_allowed()`, `follow_ups_offered(&offered)`, `my_chats_allowed()`.

## Tables

Read: `runs`, `messages` (source), `threads`, `chat_groups`, `chat_group_members`, `bots`, `routines`, `spaces`, `organizations`, `bot_email_addresses`, `external_effects` (approved rows). Write: `thread_events` through TOOL-2, `messages` (tool-question cards that expired).

## Behaviour

`R` = `packages/adapters/src/runs/assembly/run-assembly-records.ts`, `K` = `run-assembly-capabilities.ts` beside it, `O` = `packages/adapters/src/runs/lifecycle/run-origin.ts`.

| Id | Rule | TS |
|---|---|---|
| T39-1 | Order: claim → saved turn (TOOL-10) → origin → records and facts → tools selected → computer prepared lazily → tools of sources → trust → history → instructions and prompt → `run.started` already written → model. A cancelled run stops before each step that writes. | R:474-568; K:721-972 |
| T39-2 | Origin. Triggers that continue someone else's request: the set at the cited lines. For them the first run is followed through its source, at most 2 steps. Rules at 51-104 as they stand. An origin that cannot be proved ends the run with the stored error `RUN_ORIGIN_UNAUTHORIZED_ERROR`. | O:1-104; R:193-196 |
| T39-3 | `conversation` is the origin's run when there is one, else the run itself. Whether a person asked, which chat it is, and whose computer applies are read from it. The run's own trigger decides everything else. | K:587-634 |
| T39-4 | `non_owner_chat`: a message from a connected chat app whose writer is not the owner, a team-chat run of someone else, or a channel whose writer is unknown. Use the function in `pg.rs`; add the cases it does not have. | R:197-214, 324-336 |
| T39-5 | `owner_started`: trigger of a person, the source message has role `user`, and not `non_owner_chat`. A follow-up that a bot queued is not started by a person. | K:590-595 |
| T39-6 | `call_end` is the trigger of that name; its call id comes from the run's own nonce. `voice_call` is `call_end` or a call nonce on the source message. | K:586-599 |
| T39-7 | `owner_computer_routine`: as at the cited lines. Such a run gets no teammates, no connected tools, no plugin and skill names, and no shared-space note. | R:215-217; K:783-787, 884-891 |
| T39-8 | Teammates: other bots of the space that are not archived and have a chat, by `createdAt`, at most 40. None in a group. `in_other_groups`: the bot is in another group that is not archived and has a chat. | K:785-810; `run-instructions.prompt.ts:39-40` |
| T39-9 | Disabled tools: the bot's list, trimmed, unknown names ignored. In a group turn where a reply is optional `handoff_to_bot` is hidden too, but this gives no reason text. | K:606, 847-850, 939-948 |
| T39-10 | `computer_off`: the bot's computer is switched off; then no file, shell or screen tool. | R:403-425; K:940-946 |
| T39-11 | Mail: the address exists only with a configured inbound domain. The inbox is offered only in runs of the bot's owner, not for `bot_message`, not in a group, not in a non-owner chat. The address can be claimed only when there is none and the run is the owner's. | K:608-622, 860-862 |
| T39-12 | `routine_items`: only the routine's own runs where the routine tracks items. | R:169-183, 337-346 |
| T39-13 | Labs switches of the space decide tickets, calendar and collections. | R:351-354 |
| T39-14 | A trigger `created` gets only built-in tools, and of those what each tool's `offer` allows for it. | K:933-938 |
| T39-15 | Initial taint: trigger `helper` or `helper_result`; not `owner_started`; a routine prompt that contains one of the three notes for watched input; a saved turn, also an unreadable one; a history that replays outside content. | K:911-926 |
| T39-16 | Initial outside text: the task prompt when it is outside text, then the tool results in the history, joined with the size rule of the cited function. | K:927-932 |
| T39-17 | Approved calls that wait for replay are read in the order `createdAt`, `id` and given to TOOL-5. | K:952-957 |
| T39-18 | `run.started` is appended once per claim, with `{trigger, userId, routineId, routineName?}`. The routine name is missing when the routine is gone. | R:525-538 |
| T39-19 | Open questions inside a call from an earlier attempt expire at the start (`tool_questions::expire_for_run`, TOOL-37). | R:540-546 |
| T39-20 | Secrets to hide: values the run may reach, collected before the first text is written. The same list goes to `RunSecrets`. A failure to read them ends the start; the run is tried again. | R:366-377 |
| T39-21 | Model chosen by the space policy: when the member's choice is not allowed, the run fails before the model with the text of the cited function. | R:387-402, 460-467 |
| T39-22 | Failing before the model: the run ends through TOOL-8 with the given error. A routine's run adds the routine's back-off or pause: call MEM-32 H1 to H3. | K:164-183 |
| T39-23 | Reads that only improve the answer (teammates, other groups, mail address, labs) do not fail a run: log the class, use the empty value. Reads that decide access (origin, owner, private chat, owner's computer, disabled tools) fail the start as a storage error, and the run is tried again. | K:643-646, 657-665, 681-684 |

## Access

Every id comes from the run row. A private chat of one member gives only that member's facts. The facts of a person other than the run's user are never read, except the display names the group and shared-space notes use.

## Transactions and order

All reads of `run_start.rs` run in one `REPEATABLE READ READ ONLY` transaction, together with the scope read of `run_context/pg.rs` where that is possible without a second snapshot. `run.started` is a separate short write under the lease.

## Build steps

1. `run_origin.rs`: pure, input rows, output `Origin` or refusal. 2. `run_start.rs`: the reads. 3. `facts.rs` and the field in `context.rs`; TOOL-1's `RunSource` is filled from it. 4. `start.rs`: the order of T39-1. 5. `dispatch.rs`: replace the inline steps by the one call; the file must not grow.

## Acceptance tests — `bins/worker/tests/pg_run_start.rs`

1. A person's message: `owner_started`, no taint. 2. A follow-up queued by a bot: not owner-started, tainted. 3. A helper result: origin is the person's run; the facts of that chat apply. 4. Origin of three steps, origin in another space, missing origin: refused, run failed with the constant, no model call. 5. Webhook, API, routine, reaction, `created`, `call_end`, `bot_message`: one table of expected facts. 6. Routine prompt with each of the three notes: tainted. 7. Owner's-computer routine: no teammates. 8. 41 teammates: 40, oldest first; archived ones missing. 9. Disabled tool with white space around its name. 10. A space policy that forbids the model: failed before the model, exact text; a routine gets its back-off. 11. Second claim of the same run: a second `run.started`, open tool questions expired. 12. Teammate read fails: the run goes on. Origin read fails: the run goes back to the queue. 13. A run cancelled between facts and model: nothing more is written. 14. Memory mode unchanged.

## Traps

- The trigger of the run and the trigger of the conversation differ. Check for each rule which one it names.
- Do not derive `owner_started` from `userId == bot.userId`: a webhook run has the owner's id too.

## Open points

- Purchases, cloud agents and messaging identity are facts of other areas. Their tools read them in their own `offer` data, loaded by a `RunToolSource`, not here.
