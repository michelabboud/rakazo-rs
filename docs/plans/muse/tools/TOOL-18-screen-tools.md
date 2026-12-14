# TOOL-18 · Screen tools: seeing, acting, opening, asking a person to take over

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | TOOL-11 (pausing a run on a card), TOOL-16, TOOL-43, TOOL-32 (control leases), BIL-18 (check of a payment; until it is in main a trait that finds nothing) |
| Grade | C (acts as the person on web sites). Cases 1–12 exist before the run; deep review. |
| Size | 7 bot tools · about 1,400 new lines |
| Files you may create or edit | new: `crates/core/src/computer_actions.rs`, `bins/worker/src/run_tools/screen/{mod,lease,observe,act,open,mode,takeover}.rs`, `bins/worker/tests/pg_screen_tools.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod computer_actions;` · `bins/worker/src/run_tools/mod.rs`: `pub mod screen;` · `registry.rs`: one line |

## Scope

`computer_observe`, `computer_act`, `open_path`, `launch_app`, `enter_computer_mode`, `leave_computer_mode`, `request_takeover`; the lease on the screen of a computer with one display; the guard against acting without seeing a change. The page browser is TOOL-19.

## Today in Rust

`SandboxProvider::{observe, act, release_screen}` and the types `ComputerAction`, `ComputerObservation` exist. No tool, no lease.

## Behaviour

`C` = `packages/adapters/src/runs/tools/run-tools-computer.ts`, `A` = `packages/adapters/src/computers/screens/computer-tools.ts`, `L` = `packages/adapters/src/computers/computer-lifecycle.ts`. Descriptions and schemas from `packages/adapters/src/tools/builtin-computer.tool-definition.ts`: `computer_observe` 78-83, `computer_act` 84-134, `open_path` 359-368, `launch_app` 369-381, `request_takeover` 382-391. Texts for mode and errors: `run-tools-computer.prompt.ts` and `computer-support.prompt.ts`, word for word.

| Id | Rule | TS |
|---|---|---|
| T18-1 | Offered only when `RunFacts.graphical_tools_allowed()`: a graphical kind, the model sees images, no background helper, computer not off. `enter_computer_mode` and `leave_computer_mode`: which of the two, and what they hide, as cited. | TOOL-39; `packages/adapters/src/runs/assembly/run-assembly-capabilities.ts:933-948` |
| T18-2 | Before any screen tool: a recording is running → `Teaching is in progress. Stop teaching before using the computer.` A person holds the screen → the cited text. | C:160-199 |
| T18-3 | A computer of one bot has one lease on its screen. Taking it: same locks as TOOL-43 T43-2; refused for a shared computer (there the execution lease counts); fence rule as TOOL-43 T43-4; it sets `runs.computerUseStartedAt`. | L:956-1061 |
| T18-4 | `computer_observe`: picture, cursor, window, size. Stored as the last picture of the reply through `store_step_screenshot` (PAG-19). | C:498-517; `packages/adapters/src/storage/thread-artifacts.ts:498-513` |
| T18-5 | Actions: parse, number and order as cited: at most `MAX_ACTIONS_PER_CALL`, 24 steps in one batch. Every refused value has its own text. Coordinates are checked against the size of the last picture. | A:1-265; `packages/adapters/src/computers/screens/computer-support.ts:56` |
| T18-6 | After an action a new picture is taken. If the picture did not change three times in a row, the result tells the model to try something else. An observation of the same picture has the cited short form. | A:1-265; C:126-158 |
| T18-7 | Before a click or key that may pay: BIL-18's check; just before pressing it is counted. | C:201-235, 518-552 |
| T18-8 | Values of secrets, cards and codes are typed only by `browser_act` (TOOL-19), never by `computer_act`. A placeholder in `computer_act` is an error with the cited text. | C:518-552 |
| T18-9 | `open_path`: a path of TOOL-16 or an address. Addresses only `http` and `https`. | C:742-778 |
| T18-10 | `launch_app`: the name rules and the texts as cited. | C:779-814 |
| T18-11 | `request_takeover`: ends the turn, posts the card, the run waits; the lease of a shared computer is held for 24 h (TOOL-43 T43-7). When the person gives control back (TOOL-32) the run goes on from its saved turn with a new picture. | TOOL-11; L:1347-1364 |
| T18-12 | All of these are sequential. All except `computer_observe` are effects; a call that was `executing` when the worker died is uncertain. | TOOL-1 |
| T18-13 | At the end of the run `release_screen` is called once, also after an error. | `packages/adapter-kit/src/interfaces.ts:291-292` |

## Access

As TOOL-43. What a screen shows is outside content and taints the run (`tool_result_taints_run`).

## Transactions and order

Lease → effect row → action → picture → effect result.

## Build steps

1. `computer_actions.rs` (pure) with the cases of the TypeScript test. 2. `lease.rs`. 3. `observe.rs` and the guard. 4. `act.rs`. 5. The others. 6. Takeover through TOOL-11.

## Acceptance tests — `bins/worker/tests/pg_screen_tools.rs`

1. Every refused action value. 2. 25 steps. 3. A click outside the picture. 4. Three unchanged pictures. 5. A person takes control between two actions: the second one is refused. 6. Recording on. 7. Two runs of one bot want the screen: one waits. 8. Worker dies in an action: not repeated. 9. Takeover: the run waits, lease held, giving back continues it, one new picture. 10. Takeover that nobody answers: TOOL-11's expiry. 11. A payment found: card before the click. 12. `open_path` with `file:` and `javascript:` addresses. 13. Model without image input: tools hidden with the reason.

## Traps

- The picture that the model saw and the screen may have different sizes. Scale as A does.
- `release_screen` after a takeover would take the screen away from the person. Skip it while control is held.

## Open points

- None.
