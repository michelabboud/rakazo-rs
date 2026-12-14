# MEM-24 · The SKILL.md format and skill mentions in text

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | nothing |
| Grade | **B**: no database, but a small YAML reader written by hand |
| Size | no procedure; a library; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/core/src/skills/{mod,yaml,document,mentions,merge,prompts,builtin}.rs`, `crates/core/tests/skill_documents.rs` |
| Shared lines | `crates/core/src/lib.rs`: `pub mod skills;` |

## Scope

Pure functions that MEM-11 (settings screens), MEM-13 (runs and tools) and MEM-19 (routines) call: read and write a SKILL.md, find skills by name, merge built-in skills, find, expand, strip and rename skill mentions in a prompt, and the fixed texts around them. No SQL, no clock, no environment.

## Today in Rust

`bins/api/src/rpc_skills2.rs`: `parse_skill_md` (1031), `build_skill_md` (1146), `parse_frontmatter_scalar` (987), `emit_yaml_scalar` (1011) read only one-line values and stay for memory mode. `BUILTIN_SKILLS` (661) has shortened bodies. Nothing expands a mention. The workspace has no YAML crate and no regular-expression crate among the direct dependencies, and you may not add one.

## Tables

None.

## Behaviour

K = `/home/michel/projects/rakazo/packages/core/src/skills/agent-skill.ts`, KP = `agent-skill.prompt.ts` and KT = `agent-skill.test.ts` beside it.

### Document

| Id | Rule | TS |
|---|---|---|
| D1 | A byte order mark at the start is dropped. The text must start, after optional blank space, with a line of exactly `---` plus spaces or tabs, and have a later closing line of the same form. `----` is no fence. Else the error `SKILL.md must start with YAML frontmatter (--- ... ---).` | K 10-11, 70-75 |
| D2 | Body = everything after the closing line, without one leading line break. `\r\n` is accepted everywhere. | K 77 |
| D3 | The front matter must be a mapping: else `SKILL.md frontmatter must be a YAML object.` | K 80-84 |
| D4 | `name` and `description` are turned into text and trimmed. Missing: `SKILL.md frontmatter requires name.` / `SKILL.md frontmatter requires description.` Too long (80, 2,000 UTF-16 units): `Skill name must be at most 80 characters.` / `Skill description must be at most 2000 characters.` | K 90-97 |
| D5 | All other keys are kept with their structure. With two equal keys the last wins. | K 98, 103 |
| D6 | `name: null` and `description: null` are the text `null`. | K 102 |
| D7 | Deeper than 32 levels: `SKILL.md frontmatter is nested too deeply.` An alias that contains itself: `SKILL.md frontmatter cannot contain recursive YAML aliases.` | K 204-227 |
| D8 | When the text is not valid, one repair pass is made and the text read again: leading tabs become two spaces each; a plain `name`/`description` that is not valid alone is taken literally; a plain value that contains `: ` is taken literally; an unknown backslash escape inside double quotes is kept as a backslash. Lines inside a block text (`|`, `>`) are never repaired. Still invalid: an error with a short reason. | K 108-202 |
| D9 | Writing: `name` and `description` trimmed and checked (`Skill name is required.`, `Skill description is required.`, the texts of D4); keys in the order name, description, then the rest alphabetically; indent 2; no line folding; then `---`, then a blank line before the body unless the body already begins with a line break. | K 230-260 |

### YAML subset to read

Block mappings and block sequences, nested; plain, single-quoted and double-quoted values, plain values continued on deeper lines; inline `[…]` and `{…}`, nested; `|` and `>` with `+`, `-` and an indent digit in either order, and a comment after the header; comments; `true`, `false`, `null`, `~`, whole and decimal numbers; anchors, aliases. Values go into `serde_json::Value` with insertion order kept by your own `Vec<(String, Value)>` type, because the workspace `serde_json` may sort keys. Tags (`!x`), several documents and complex keys (`? `) are an error: `SKILL.md frontmatter uses YAML this server cannot read.`

### Names and mentions

| Id | Rule | TS |
|---|---|---|
| N1 | `find_by_name`: trimmed, lower case, first match. | K 347-354 |
| N2 | `merge_builtins`: built-in skills whose name no saved skill has, then the saved ones. | K 340-345 |
| N3 | A forced skill: the prompt, after leading space, begins with `/` or `use skill:` (any case); the name is the rest of that line without further leading `/`, trimmed. Not a skill: empty, longer than 80, or beginning with `chat settings` or `settings:`. | K 39, 263-273 |
| N4 | A mention is `@<name>`, any case. Before the `@`: start of text, white space, or one of `( , ， 。 、 ； ： ！ ？ （ 【 「 『 《`. After the name: end of text, white space, or one of `, . ) ， 。 、 ； ： ！ ？ ） 】 」 』 》`. With known names the longest name wins, and each place in the text counts once. Answer: names in order of length, longest first, each once. | K 57-58, 280-308 |
| N5 | Without known names: `@` + a word that starts with a letter (letters, digits, `_`, `-`), plus up to 5 more words that start with a letter; trailing words of the list K 40-55 are dropped; `everyone` is never a skill. | K 60-63, 310-336 |
| N6 | `expand(prompt, skills)`: a forced name that exists → text F2 with its content and the rest; if the rest already begins with that content, the prompt is returned unchanged (apart from leading space). Otherwise one F2 block per mentioned skill, then the prompt without the mentions; parts joined by a blank line; blank parts dropped. No mention, or no skill found: the prompt as it was. | K 357-366, 399-432 |
| N7 | Removing a mention also removes the double space it leaves: text on both sides keeps one separator; at the start of a line the indentation stays; repeated mentions side by side are one. | K 368-396 |
| N8 | `rename(prompt, {old → new})`: forced name and every mention, in one pass; a name mapped to itself still matches so that it protects a longer name. | K 438-472 |
| N9 | `mention_sequence(prompt, names)`: every mention in order, repeats included. | K 475-478 |

### Fixed texts

| Id | Rule | TS |
|---|---|---|
| F1 | The catalogue block: none for no skill; else the seven-part text, one line `- <name>: <description>` per skill. Copy it word for word. | KP 3-18 |
| F2 | `Use skill: <name>`, blank line, trimmed content, then blank line and trimmed rest if there is one. | KP 20-25 |
| F3 | The two built-in skills with name, description and full content; ids `builtin:<lower-case name>` as in `rpc_skills2.rs` `BUILTIN_SKILLS`. | `packages/adapters/src/tools/builtin-skills.prompt.ts:3-80` |

## Access

None.

## Transactions and order

None.

## Build steps

1. `yaml.rs`: a reader over characters with an explicit depth counter (no unbounded recursion) and a writer. The reader is linear in the text length: no re-reading of the rest of the text per line.
2. `document.rs`: D1 to D9. `pub struct SkillDocument { name, description, body, frontmatter }`, `pub fn parse(&str) -> Result<SkillDocument, String>`, `pub fn build(&SkillDocument) -> Result<String, String>`.
3. `mentions.rs`: N3 to N9 with one scanner that yields `(start, end, name index)`; all four uses share it, so they agree on the borders.
4. `merge.rs`, `prompts.rs`, `builtin.rs`.

## Acceptance tests

1. Translate every case of KT, with its inputs and expected values, except where it compares with the TS library's own error text: there check that an error comes back. (D1 to D9)
2. A document that this module wrote is read back equal, for nested maps, lists, the three block endings (`|`, `|-`, `|+`), texts that look like numbers or `true`, texts with `#`, `: `, quotes and emoji. (D9)
3. 200,000 spaces after the fence, 90,000 blank lines, 40,000 escaped quotes: each answer within 2 seconds in a debug build. (D8)
4. A 1,000-level nested list is refused without a crash. (D7)
5. `/Email triage\nplease` expands once, and a second expansion of the answer changes nothing. (N6)
6. `@Email` and `@Email triage` with both names known: each place counts for the longer name only. (N4)
7. `Use @A and @B.` leaves `Use and .` with single spaces; a mention alone on a line leaves the line's indentation. (N7)
8. Renaming `Email` to `Mail` leaves `@Email triage` alone when that name is in the map; `/Email` at the start changes. (N8)
9. A mention after `（` and before `。` is found. (N4)

## Traps

- Lengths in D4 are UTF-16 units, as everywhere in the contracts. A count of `char` refuses or accepts other texts than TS.
- "Any case" in JS regular expressions compares single characters; compare `char::to_lowercase` character by character and never use positions of a lower-cased copy on the original text: some letters change their length.
- `yes`, `no`, `on`, `off` are plain text in YAML 1.2; only `true`, `false`, `null`, `~` (and their capitalised forms) have a type.
- When writing, quote every text that would be read back as another type or that begins with an indicator character.
- A description that is a list in the source (`[WIP] thing`) is one of the repairs (D8), not an error.

## Open points

1. If a case of KT needs a YAML feature outside the subset, add the feature. If that is out of reach, answer `ESCALATE:` with the case. A YAML crate is a decision for the owner.
