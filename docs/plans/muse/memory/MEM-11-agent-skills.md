# MEM-11 · Skills: the list in settings

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | MEM-1 (`space_changes`), MEM-24 (`rakazo_core::skills`), CON-1 (`organization_items`, `name_claims`) |
| Grade | **B**: names are unique across spaces, a rename changes routines in other spaces |
| Size | 5 procedures; about 1,100 new lines without tests |
| Files you may create or edit | create `crates/db/src/agent_skills.rs`, `crates/db/src/agent_skills/{read,write,rename}.rs`, `bins/api/src/rpc_agent_skills_pg.rs`, `bins/api/tests/pg_agent_skills.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod agent_skills;` · `bins/api/src/lib.rs`: `mod rpc_agent_skills_pg;` · `bins/api/src/app.rs` `build_router`: mount for `BtsStore::Postgres` · `bins/api/src/pg_procedures.rs`: the 5 names |

## Scope

`agentSkills/list`, `get`, `create`, `update`, `remove`. Not here: in which spaces a skill is available (`availability.*`, organizations area), plugin installs that bring skills (connections area), the bot's own skill tools (MEM-13). The repository functions are written so that MEM-13 calls them.

## Today in Rust

In memory only: list and get in `bins/api/src/rpc_rrsm.rs` (226-229, 2301-2309), create, update, remove in `bins/api/src/rpc_skills2.rs` (1339-1508). Contract types: `rakazo_contracts` as these handlers use them. Both stay for memory mode.

## Tables

- `agent_skills`: `id`, `"spaceId"` null, `"userId"` null, `"organizationId"` null, `name`, `description`, `content`, `source` (`user`, `plugin`), `"installId"` null, `files` jsonb (path → text), `"allSpaces"` boolean, `"createdAt"`, `"updatedAt"`. Text columns are not sealed.
- `agent_skill_spaces`: `"skillId"`, `"spaceId"`, `"userId"`.
- `"user"."hiddenBuiltinSkills"` text[].
- `routines`: `prompt`, `"userId"`, `"spaceId"`, `"updatedAt"`.

A personal skill has person and home space; an organization skill has only the organization. Unique indexes: `("spaceId", "userId", lower(name))` and, for organization skills, `("organizationId", lower(name))`. They cover the home space only; names across spaces are guarded by CON-1 N2's lock. A unique violation on create or rename is 409 `A skill with that name already exists.` (S 380-383, 468-471).

## Behaviour

S = `/home/michel/projects/rakazo/apps/api/src/bots/agent-skills.ts`, T = `packages/adapters/src/tools/skill-tools.ts`, C = `packages/contracts/src/skills/agent-skills.ts`, DB = `packages/db/src/spaces/`.

### Input

| Id | Rule | TS |
|---|---|---|
| I1 | Limits in UTF-16 units: `name` 80, `description` 2,000, `content` and `body` 100,000 each. | C 48-55, 101-107 |
| I2 | Create needs `content`, or `name` and `description`: `Provide content (SKILL.md) or name + description (+ optional body)`. Get needs one of two: `Provide skillId or name`. | C 56-65; `apps/api/src/routes/skills-rpc.ts` |
| I3 | Update: `file` alone (`Update the skill file separately from the skill document.`), and at least one field (`Provide at least one field to update`). | C 117-130 |
| I4 | A file path: 1 to 240 units; none of `\ : % ? #`, control characters or lone surrogates; not `skill.md` in any case; not one of `constructor`, `__proto__`, `toString`, `valueOf`, `hasOwnProperty`, `isPrototypeOf`, `propertyIsEnumerable`, `toLocaleString`, `__defineGetter__`, `__defineSetter__`, `__lookupGetter__`, `__lookupSetter__`; every part between `/` is not empty, `.` or `..` and has no space at its ends. Else `Use a relative file path within the skill.` Content: at most 100,000 units; no control characters except tab, line feed, carriage return (`Skill files must contain plain text.`); at most 100,000 UTF-8 bytes (`Skill files must be at most 100000 UTF-8 bytes each.`). | C 66-98 |
| I5 | A document is read and written again through MEM-24 so that what is stored has the normal form; its errors are 400 with the same text. Result over 100,000 units: `Skill content must be at most 100000 characters.` With fields instead of `content`, omitted fields come from the stored document, extra front matter is kept. | S 91-147 |

### Reading

| Id | Rule | TS |
|---|---|---|
| R1 | Visible: personal skills available in this space (CON-1 rule A1 with the skill tables) and skills of this space's organization (CON-1 rule A2). | S 173-181; DB `availability.ts:7-16`, `organization-items.ts:14-24` |
| R2 | Order: personal before organization, then name, then id. Built-in skills first, unless the caller hid them or a saved skill has the name. | S 159-163, 285-297; T 194-198 |
| R3 | Item: `id, name, description, source, installId?, readOnly, organization: true` or `availability {allSpaces, spaceIds}`; `get`, `create`, `update` add `content`, `createdAt`, `updatedAt`. The list never loads `content` or `files`. Built-in skills have 1970-01-01 as both dates. | S 65-89 |
| R4 | `readOnly`: built-in and plugin skills; an organization skill for a caller who is not its owner or admin. | S 65-81 |
| R5 | `get` by id, also `builtin:…`; by name: saved skills first, then built-in. Not found: 404 `Resource not found`. | S 313-333 |

### Writing

| Id | Rule | TS |
|---|---|---|
| W1 | Create, personal: home space = this space, `"allSpaces"` true, source `user`. Refused when the name belongs to a built-in skill the caller still sees (409 `A skill with that name already exists.`) or to any own or organization skill it would be seen together with (409 `A skill with that name already exists in one of these spaces.`). | S 335-386; DB `name-claims.ts:13-20, 35-88` |
| W2 | Create, `organization: true`: the caller manages this space's organization, else 403 `Only organization admins can share items.`; stored without person and space, `"allSpaces"` false. | S 335-386; DB `organization-items.ts:145-152` |
| W3 | Update and remove: a skill the caller can see but that is built-in or from a plugin: 400 `Builtin and plugin skills are read-only.` An organization skill needs W2's right. | S 388-477 |
| W4 | The update names the old `name` and `"updatedAt"` in its condition; no row: 409 `This skill changed. Reload and try again.` | S 388-477 |
| W5 | The name check of W1 runs only when the name differs without regard to case. | S 388-477 |
| W6 | Renaming changes the routines that name the skill: MEM-24 `rename` on the prompt of every routine of the owner in the spaces where the skill is available (all spaces of the organization for an organization skill) that contains `@<old>` or forces the old name. The map contains every skill name of that space, mapped to itself, plus old → new. If afterwards a routine would name another skill than before (compare `mention_sequence` before and after), nothing is saved: 409 `That name would change which skills a routine uses.` A routine changes only if its prompt is still the one read. | T 114-183 |
| W7 | Update of one file: the row is locked for the change, so a concurrent edit of the document and another file both survive. Only source `user` (`Only custom skills can have files updated.`); the same text changes nothing; at most 40 files (`A skill can have at most 40 files.`), at most 400,000 UTF-8 bytes together (`Skill files can use at most 400000 UTF-8 bytes in total.`). TS compares and retries instead (`The skill changed while saving its file. Try again.`); with the lock that text is not needed. | S 209-282 |
| W8 | Remove a built-in skill: add its lower-case name to the person's hidden list, once, under the advisory lock `hidden-builtin-skills:<user>`; an unknown built-in id is 404. Remove a saved one: delete the skill; its `agent_skill_spaces` rows go with it (foreign key). Answer `{ok: true}`. | S 479-519 |
| W9 | After the commit: signal `routines` for every space with a changed routine; for an organization skill the signal `capabilities` for every space of the organization that is not being deleted. | T 186-191; `apps/api/src/spaces/organization-capabilities.ts:5-27` |

## Access

Every signed-in member of the space, guests included, for their own skills. Organization skills as R4 and W2. A skill of another person is 404, never 403.

## Transactions and order

Create and rename: membership (`Tenant::begin`), for an organization skill `lock_managed_organization` (CON-1 A6), the owner lock `names:skill:<user>` (CON-1 N2), name check, row write, routines ordered by id, commit, signals. A change without a new name needs no owner lock. Reads of the person's skills and routines in their other spaces run with CON-1's cross-space context; nothing of them appears in an answer.

## Build steps

1. `read.rs`: `visible(tx, owner)`, `keys(tx, owner)`, `one(tx, owner, id)`, `files(tx, owner, id)`, `hidden_builtins(tx, user)`. `owner` is `{space_id, user_id}`; MEM-13 passes the run's.
2. `write.rs`: `create`, `update_document`, `update_file`, `remove`, `hide_builtin`. Errors as an enum; the handler makes codes, MEM-13 makes texts.
3. `rename.rs`: W6.
4. Handler with the contract types; input checks before any query.

## Acceptance tests

1. Create from fields and from a document; after `restart()` list and get show the normal form. (I5, R3)
2. Two persons in one space: neither sees nor changes the other's skill; both see the organization skill, only the admin changes it. (R1, R4, W2)
3. 20 concurrent creations of one name in two spaces of one person: exactly one row. (W1)
4. A skill made available in one other space only clashes there. (W1)
5. Renaming `Triage` changes `@Triage` in routines of both spaces and leaves `@Triage mail`; another person's routine stays. (W6)
6. A rename that would make `@New name` hit another skill: 409 and no change anywhere. (W6)
7. Hidden built-in skill: gone from the list, 404 by id for an invented one, and its name may be used again. (W1, W8)
8. File limits: 40 pass, 41 fail, 400,000 bytes pass, one more fails, with non-ASCII text. (W7)
9. Plugin skill: read works, update and remove answer the text of W3. (W3)
10. A failure before commit leaves skill, spaces and routines as they were, and no signal goes out. (W9)

## Traps

- `"allSpaces"` is true for a skill created here and false for one a bot creates (MEM-13). Do not unify.
- `source = 'plugin'` rows belong to an install. Never delete them here.
- `updatedAt` is written by the code, not by the database.
- The organization's skill names count in W1 also when the personal skill comes first in lists.

## Open points

None.
