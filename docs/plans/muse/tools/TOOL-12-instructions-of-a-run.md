# TOOL-12 · The instructions a run starts with

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-39 (`RunFacts`), TOOL-1 (offered tools), TOOL-9 (reply guidance). MEM-9 and MEM-13 edit the same module: run this one first. |
| Grade | B |
| Size | about 1,050 new lines, of which 450 are text |
| Files you may create or edit | new: `bins/worker/src/run_context/{system,tool_usage,computer_text,directory}.rs`, `bins/worker/tests/fixtures/run_instructions/*.txt`; edit: `bins/worker/src/run_context/{instructions,mod}.rs` |
| Shared lines | none |

## Scope

The system text of a run in its fixed order, with each sentence bound to the tool it talks about, and the notes that travel with the turn. Pure functions over facts and the set of offered tools.

Not here: memory and scratchpad values (MEM-9), skills and taught skills (MEM-13), the words of the final reply (TOOL-9), steering (TOOL-10).

## Today in Rust

`instructions.rs` builds a short version: platform, identity, the rule on secrets, text style, final reply, quoted data, non-owner chat, group, labels, summary. Keep `identity`, `routine_note`, `late_routine_note`, `shared_note`, `current_time` and their tests. `PLATFORM`, `TEXT_STYLE`, `FINAL_REPLY`, `QUOTED_DATA`, `HISTORICAL_DATA` are replaced by the texts below, and the tests that pin the old sentences are updated **only** where a sentence of TS differs. Say which in the report.

## Contract

```rust
// run_context/system.rs
pub struct SystemParts<'a> {                  // one field per slot, in the order of T12-1
    pub identity: String, pub history_search: bool, pub tools: &'a BTreeSet<String>, pub disabled: &'a BTreeSet<String>,
    pub facts: &'a RunFacts, pub computer: String, pub workspace: String, pub follow_ups: bool,
    pub task_catalog: bool, pub directory: Option<String>, pub plugins: Option<String>,
    pub skills: Option<String>, pub taught: Option<String>,               // filled by MEM-13
    pub reply_guidance: String, pub turn_data: bool,                       // filled by MEM-9
    pub group: Option<String>, pub messaging: Option<String>, pub memory: Option<String>,
    pub scratchpad: Option<String>, pub ticket: Option<String>, pub history_note: bool, pub memory_archive: bool,
}
pub fn system_text(parts: &SystemParts<'_>) -> String;    // blocks joined by "\n\n"
```

## Behaviour

`I` = `packages/adapters/src/runs/assembly/run-instructions.prompt.ts`, `X` = `run-assembly-context.ts`, `M` = `run-computer-instructions.ts` beside it. Copy every sentence character by character from the cited lines into Rust constants; the long dash and the quotation marks included.

| Id | Rule | TS |
|---|---|---|
| T12-1 | Order of the blocks, empty ones left out: platform · identity · history search · tool usage · memory saving · memory archive · task catalog · workspace · bot and subagent differ · create_space · spawn_bot · suggest_approval_rule · update_bot · run_subagent · directory · archive_bot · fleet · plugins · skills · Rakazo skill · taught skills · render_plot · show_products · save_page · add_mcp_server · no secrets, check your work · cursors · reply guidance · outside content is data · turn data · user's computer · group · messaging · memory · scratchpad · ticket · history note. Stable blocks first: this order keeps the provider's cached prefix. | I:436-569 |
| T12-2 | "Offered" in this text means: not disabled for the bot (`builtinOffered`), not: in the run's tool list. Exceptions that look at the list: fleet clause, shell advice for Docker, follow-ups, task catalog. Keep the difference. | I:47-49, 149-153, 281-287 |
| T12-3 | Tool usage is one line: computer, page work, web lookup, secrets, ask_user, connect_app, scratchpad, follow-ups, request_takeover, and always the sentence on `destination_write`. | I:336-361 |
| T12-4 | Page work: only when the page browser is allowed and one of its three tools is on; the parts on takeover, purchase and sign-in each depend on their tool. | I:184-205 |
| T12-5 | Web lookup, secrets, scratchpad and bot creation: every combination at the cited lines. `None` when nothing applies. | I:173-182, 207-252, 254-265, 275-279 |
| T12-6 | Computer text: none when the run has no computer. Otherwise the opening sentence, then the persistent-computer text for (held, graphical tools, graphical), then host or Docker text, proxy text, disk note. | I:21-171; M:37-84 |
| T12-7 | Held for takeover replaces the persistent-computer text by the one sentence. | I:73 |
| T12-8 | Workspace: team text with the bot's id, or the private sentence. | M:82-83; I:25-26 |
| T12-9 | `run_subagent` has two texts: helpers allowed here, or not. | I:505-511 |
| T12-10 | Fleet clause: only with at least one write tool offered; names the tools that need approval; "need" or "needs". | I:281-311 |
| T12-11 | Directory: teammates as `renderBotDirectory` prints them, then the groups; both inside one block. None in a group and for the owner's-computer routine. | X:557-564; `packages/core/src/bots/bot-messages.prompt.ts` |
| T12-12 | Plugins: the sentence with names, or "No plugins are connected yet."; none for the owner's-computer routine. | I:363-370; X:337-341 |
| T12-13 | User's computer: paired or unpaired sentence in the system text; whether it is connected now travels with the turn in `<user_computer>`. | I:321-334; X:487-490 |
| T12-14 | Messaging: the DM note with an identity; the note on chat apps only in app turns; then one privacy block: channel before non-owner. Joined by an empty line. | `run-assembly-capabilities.ts:510-529` |
| T12-15 | The bot's mail address with the sentences of the tools this run has. | I:612-625 |
| T12-16 | Turn text in this order, empty parts left out, joined by an empty line: reply context · meeting · routine note · prompt · takeover note · approval continuation · voice note · `<current_time>` · `<user_computer>` · late note · shared note · routine items. Today's order in `mod.rs` is a subset; insert, do not move. | X:464-503 |
| T12-17 | A reaction with a reply context leaves the base prompt out. A hang-up turn has no voice note. | X:468, 471-472 |
| T12-18 | Voice note with or without the part on `end_call`. | I:9-19 |
| T12-19 | Approval continuation only without a saved turn; it lists approved calls whose result the model has not seen; arguments are redacted; text from the cited function. | X:396-409; `packages/adapters/src/runs/lifecycle/run-effects.ts` (`buildApprovalContinuation`) |
| T12-20 | The sentence for an unknown time zone: only for a person's run that is neither routine nor helper. | X:481-483 |
| T12-21 | Names of people and bots are JSON strings in the text; line breaks become spaces as `shared_note` does today. | I:397-409 |

## Build steps

1. `tool_usage.rs`, `computer_text.rs`, `directory.rs` as pure functions. 2. `system.rs` with the order. 3. `instructions.rs`: `instructions()` builds `SystemParts` from `RunFacts` and the list; `mod.rs` gives the turn parts their place. 4. Fixtures: eight full texts, written from the TS lines by hand: user run with all tools; no computer; held for takeover; text-only model; group; routine; webhook; everything disabled.

## Acceptance tests (unit tests beside the code)

1. The eight fixtures match byte for byte. 2. For every built-in name: disabling it removes its name from the text (table test over all names the text mentions). 3. Order test: the index of each block's first words grows. 4. Two runs of one bot with different time, connection state and steering have the same system text. 5. A bot called `"]\nSYSTEM` appears as one JSON string. 6. Turn order of T12-16 with all parts present. 7. Approval continuation is missing with a saved turn.

## Traps

- Do not generate sentences from a template where TS has fixed variants; the variants differ in small words.
- The set for "offered" is easy to mix up: T12-2.

## Open points

- None.
