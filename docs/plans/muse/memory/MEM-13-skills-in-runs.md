# MEM-13 · Skills in a run, and the four skill tools

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-11, MEM-12 (`rakazo_core::teaching`), MEM-24, TOOL-1 |
| Grade | **B**: what a run is told, plus writes by a model |
| Size | 4 tools and three text blocks; about 800 new lines without tests |
| Files you may create or edit | create `bins/worker/src/run_tools/skills.rs`, `bins/worker/src/run_context/skills.rs`, `bins/worker/tests/pg_run_skills.rs`; edit `bins/worker/src/run_context/{mod,pg}.rs` (insert the blocks) |
| Shared lines | `bins/worker/src/run_tools/mod.rs`: `mod skills;` and one line between `// areas:start` and `// areas:end` |

## Scope

The skill catalogue and the taught-skill list in the instructions, expansion of `/Name` and `@Name` in the task prompt, a taught skill the person asks for, and the tools `skill_read`, `skill_create`, `skill_update`, `skill_delete`.

## Today in Rust

`bins/worker/src/run_context/mod.rs` builds instructions and prompt without skills. No skill tool is registered.

## Tables

Read `agent_skills`, `taught_skills`, `"user"."hiddenBuiltinSkills"`; write `agent_skills`, `routines` through `rakazo_db::agent_skills`.

## Behaviour

X = `/home/michel/projects/rakazo/packages/adapters/src/runs/assembly/run-assembly-context.ts`, Q = `run-assembly-records.ts` and I = `run-instructions.prompt.ts` beside it, T = `packages/adapters/src/tools/skill-tools.ts`, D = `packages/adapters/src/tools/builtin-fleet.tool-definition.ts`.

### What the run is told

| Id | Rule | TS |
|---|---|---|
| S1 | Skills = those visible to the run's space and user (MEM-11 R1, R2), one per lower-case trimmed name, the first wins. | Q 314-317; T 229-238 |
| S2 | Taught skills = this bot's with status `saved`; a member skill only when the run is in that member's private chat. | Q 311-313, 444-448 |
| S3 | A routine that uses its owner's own computer: no catalogue, no taught list, no expansion. A chat run started by someone else than the owner: built-in skills only, no taught skills. | X 337-347 |
| S4 | Catalogue text: MEM-24 F1. Taught list: the first 20, name (or first 80 units of the goal) and `whenToUse` (or goal), text of I 372-382 word for word. | X 348-355; I 372-382 |
| S5 | Order in the instructions: connected plugins, catalogue, the sentence about the Rakazo skill when `skill_read` is offered, taught list. | X 523-531 |
| S6 | Prompt = task prompt, attached-files text, missing-pictures text, joined by blank lines, then MEM-24 `expand` with the skills of S3. | X 357-360 |
| S7 | A taught skill is put before the prompt (run text without the safety sentence, blank line, prompt) when the prompt asks for it by name and: the run is a message of its own person and no routine, or the skill's `"userId"` is the run's user. First match wins. | X 361-373 |
| S8 | Asks for it: name of at least 3 units; text does not start with `run taught skill:`; contains one of the whole words run, use, do, repeat, perform, execute; contains the whole name with no letter or digit next to it. Everything in lower case. | `packages/core/src/skills/teach-playbook.ts:209-228` |

### Tools

Owner is always the run's space and user, also in a child bot or a group. Names, descriptions and input schemas: copy D 44-112.

| Id | Rule | TS |
|---|---|---|
| K1 | Lookup: by id; else by name as MEM-24 N1; else by the NFC form, only if exactly one skill matches. | T 243-262 |
| K2 | `skill_read`: read only. Catalogue entries first as id and name, then the one full row, with the name again in the condition. `{name, description, source, readOnly, content, files?}`, files = sorted paths. With `file` (leading `./` dropped): only an exact stored path: `{name, file, content}`, else `{error: "No file \"<path>\" in this skill.", files}`. Not found: `{error: "Skill not found."}`. | T 292-350 |
| K3 | `skill_create`: document or name and description, else `Provide name and description (and optional body), or full SKILL.md content.`; limits with MEM-11's texts; a visible personal or built-in skill with this name: `A skill named "<name>" already exists.`; stored with home space, `"allSpaces"` false, source `user`. Answer `{ok, id, name, description, hint: "Created skill. Mention /<name> so the user can open it."}`. A lost race: `Could not create skill (name may already exist).` | T 352-407 |
| K4 | `skill_update`: `name` or `skillId` finds it; a rename needs `newName`. Built-in, plugin and organization skills: `Builtin and plugin skills are read-only.` Fields not given stay. Clash: text of K3. Changed meanwhile: `Could not update skill. It may have changed; read it and try again.` A rename changes routines as MEM-11 W6. | T 409-528 |
| K5 | `skill_delete`: only the owner's skills available in this space with source `user`; `{ok: true, name}`. | T 530-545 |
| K6 | Create, update, delete go through TOOL-1's recorded effect and are sequential. Their approval after outside text is TOOL-36 P16. | `run-tools-tasks.ts:323-380` |

## Access

As MEM-11, with the run's user as the person. `"userId"` null never matches a personal skill.

## Transactions and order

Reads for the context in the read transaction the context already uses. Each write is one transaction with the effect receipt (`external_effects::complete_in`); signals after the commit.

## Build steps

1. `run_context/skills.rs`: `load(tx, scope)` and pure `blocks(&SkillsView, offered) -> {catalogue, rakazo_sentence, taught}` and `prompt(&SkillsView, text)`.
2. Insert at the places of S5 and S6. A resumed run must not expand twice: MEM-24 N6 makes it safe, test it.
3. `run_tools/skills.rs` with four `ToolSpec`s.

## Acceptance tests

1. Instructions of an owner's chat run contain catalogue, sentence, taught list in this order; without any skill saved only the two built-in ones. (S4, S5)
2. A guest's message: built-in skills only, and `/My skill` stays plain text. (S3)
3. `@Email triage` in a routine prompt: content once, mention gone. (S6)
4. `please run the weekly report` uses the taught skill `weekly report`; `the weekly report is late` does not; a routine uses only its own person's. (S7, S8)
5. Member skill: in the member's private chat yes, in the shared chat and in another member's chat no. (S2)
6. `skill_read` with `../x` or a missing path gives the file list and no content. (K2)
7. Two NFC spellings that match the same request: not found. (K1)
8. Crash after the commit of `skill_create`, run again: one skill, same answer. (K6)
9. Update of a plugin or organization skill: the text of K4 and no change. (K4)

## Traps

- S7 looks at the prompt after expansion, so a name inside an expanded skill body can match. TS does the same.
- The tool answers errors as a normal result with `error`, not as a failed call.
- File contents never enter the instructions.

## Open points

None.
