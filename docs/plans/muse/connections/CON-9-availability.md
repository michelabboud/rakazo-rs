# CON-9 · In which spaces a person's own servers, plugins and skills are available

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | CON-1 (`name_claims.rs`, `space_policy.rs` with tool slots, `secret_rows.rs`), CON-5 (material locks) |
| Grade | C — decides who can reach an item that carries a credential |
| Size | about 750 new lines without tests |
| Files you may create or edit | `crates/db/src/availability.rs`, `crates/db/src/availability/place.rs`, `bins/api/src/rpc_availability_pg.rs`, `bins/api/tests/pg_availability.rs` |
| Shared lines | `crates/db/src/lib.rs`: `pub mod availability;` · `bins/api/src/lib.rs`: `pub mod rpc_availability_pg;` · `bins/api/src/app.rs`: mount · `bins/api/src/pg_procedures.rs`: `availability/items`, `availability/set`, `availability/chooseForSpace` |

## Scope

The three procedures, and `place(tx, item, spaces)` as a library function that CON-14 (plugins) and the skills area use when an item is created in several spaces at once.

Not here: moving items when a person or a space goes (ORG-6 `departures/rehome.rs`, ORG-7), organization items (they follow the organization), the procedures `agentSkills/*` (bots area).

## Today in Rust

In memory: `bins/api/src/rpc_skills2.rs` (types `ServerItem`, `InstallItem`, dispatch of the three names). Keep it for memory mode; take its input parsing only after comparing with the contract.

## Tables

| Kind | Table | Further spaces | Home |
|---|---|---|---|
| skill | `agent_skills` (`spaceId`, `userId`, `name`, `source`, `allSpaces`, `installId?`) | `agent_skill_spaces` (`skillId`, `spaceId`, `userId`) | `spaceId` |
| mcpServer | `mcp_servers` | `mcp_server_spaces` (`serverId`, `spaceId`, `userId`) | `spaceId` |
| install | `capability_installs` (`kind`, `spaceId`, `userId`, `allSpaces`, `secretId?`) | `capability_install_spaces` (`installId`, `spaceId`, `userId`) | `spaceId` |

`secrets.spaceId`. Unique index `agent_skills_spaceId_userId_name_lower_key`; `mcp_servers (spaceId, userId, slug)`.

## Behaviour

`N` = apps/api/src/spaces/name-claims.ts, `D` = packages/db/src/spaces/name-claims.ts.

### Input and answer

| Id | Rule | TS |
|---|---|---|
| I1 | `SpaceAvailability` = `{allSpaces, spaceIds}`; `spaceIds` has at least one entry in an answer. Kinds: `skill`, `mcpServer`, `install`. Item = `{kind, id, name, availability}`. | contracts/src/account/space-availability.ts:5-8; contracts/src/skills/agent-skills.ts:8-18 |
| I2 | `items` gives all own items of the person in **all** spaces: installs, then servers, then skills, each by name ascending. Skills only with source `user`; servers without `installId` and without `accountOfId`; installs of kind plugin, mcp, api, graphql. Nothing of an organization. | N:213-270 |
| I3 | `spaceIds` of an answer: home first, then the others, no repeats. | packages/db/src/spaces/availability.ts:29-42 |

### `set {kind, id, allSpaces, spaceIds}`

| Id | Rule | TS |
|---|---|---|
| S1 | An empty `spaceIds`, also together with "all spaces" → BAD_REQUEST `Choose a space`. | N:189 |
| S2 | Every named space (repeats removed): the person is a member, the space is not being deleted. Else NOT_FOUND, nothing written. | N:22-32, 193 |
| S3 | The item must be the person's own and available in the current space (CON-1 A1). A skill with another source than `user`, a server that came with a plugin, an item of the organization → NOT_FOUND. | N:194-202 |
| S4 | An account of a server (`accountOfId`) → BAD_REQUEST `An MCP account is available wherever its server is.` | N:203-204 |
| S5 | New home: "all spaces" → the home stays. Otherwise the present home if it is among the chosen, else the current space if chosen, else the first chosen. | N:109-120 |
| S6 | The further-space rows are written new as a whole: every named space but the home, also when the item is in "all spaces". | N:59-94 |
| S7 | Secret row: `spaceId` null when the item is in all spaces or in more than one, else its home. | N:48-57 |
| S8 | Server: its accounts get the same availability, home and secret rule. A name is checked for the server and for each account (CON-1 N1), all checks before the first write. | N:127-147 |
| S9 | Skill: the name must be free, compared without case, wherever two would be seen together: CONFLICT `A skill with that name already exists in one of these spaces.` | D:13-88 |
| S10 | Install: skills and servers with its `installId` move with it; each name is checked; then the install row, its space rows, its secret, then the parts. | N:148-176 |
| S11 | A unique violation is answered like the name check of that kind. | D:8-88 |
| S12 | Answer: `{allSpaces, spaceIds}` as placed, home first. `enabled`, bots, assignments, grants and health are not touched. | N:117-125 |

### `chooseForSpace {spaceId, items: [{kind, id}] ≤ 500}` → `{ok:true}`

The list is the complete choice for that space: what is listed is available there afterwards, what the person owns and is not listed is not.

| Id | Rule | TS |
|---|---|---|
| C1 | The target is a live space of the person, else NOT_FOUND. | N:283-287 |
| C2 | The work goes over the person's own items as I2 gives them, in that order. Listed ids that are not among them are ignored. | N:289-294 |
| C3 | Listed and there already, or neither → nothing is done for it. | N:293-295 |
| C4 | Listed, not there → its spaces plus the target, home unchanged. | N:296-297 |
| C5 | Not listed but there: "all spaces" → every **other** live space of the person, named one by one; otherwise its spaces without the target. | N:298-301 |
| C6 | If nothing would be left, the item stays where it is, without an error. | N:302-303 |
| C7 | All items in one transaction with the limit of `CHOOSE_FOR_SPACE_TRANSACTION_OPTIONS` (20 s); one refusal undoes all. | N:307 |

## Access

Signed in, member of the current space. Every read and write is bound to `userId` of the caller in the SQL. Other people's ids answer like unknown ones.

## Transactions and order

The work reads and writes rows of several spaces of one person, so it runs as a `rakazo_db::system_tx`, with `userId` in every statement. Order: for an install the owner lock `plugin` (`hashtextextended('plugin:<person>', 0)`) first → `names:skill` / `names:mcpServer` as CON-1 N2 → material locks of the server and its accounts by id → rows. No change signal is sent (apps/api/src/routes/availability.ts:4-20).

## Database

The section "The database schema" of `00-common.md` applies. For this package:

- Moving an item changes `spaceId` of the item **and** of its secret in one transaction. Further-space rows need the item first; they go with it by foreign key.
- Keys: `agent_skills_spaceId_userId_name_lower_key` (name without case), `mcp_servers (spaceId, userId, slug)`. S11 maps only these.
- `updatedAt` of `mcp_servers` and `agent_skills` has no default: set it on insert and on update from the database clock. `capability_installs` has no `updatedAt`.
- Restricted login test: a move between two spaces of the person, and an item of another person.

## Build steps

1. `availability.rs`: `own_items(conn, person)`, `assert_own_spaces(conn, person, ids)`, types.
2. `place.rs`: `choose_home(current, here, wanted) -> Placement` as a pure function with a table test; `place(tx, item, &Placement)`.
3. Handlers.

## Acceptance tests

Must exist and fail before the run: 1–5.

1. Server in A with two accounts, set to A+B: all three listed in B, not in C; secret rows have no space; back to A: secret rows have space A. (S5–S8)
2. Foreign space, space being deleted, foreign item, organization server, plugin server, built-in skill: NOT_FOUND, no row changed. (S2, S3)
3. Two items with one name meet through `set`: refused; the same through an **account's** name; for skills `Notes` and `notes`. (S8, S9)
4. Plugin with two skills and a server to B, one of the skills clashes: nothing moved. (S10)
5. `chooseForSpace` for a new space: listed items appear, an unlisted item "in all spaces" is afterwards in every other space by name, a foreign id in the list changes nothing; a name clash at the last item undoes the first ones. (C2–C7)
6. Leaving the home: A+B, A taken away → home B; only A, taken away → stays. (S5, C5, C6)
7. All spaces, then "not in B" with spaces A, B, C: availability A, C. (C5)
8. Two parallel `set` calls that would meet under one name: exactly one succeeds. (S11)
9. Order and filter of `items`. (I2)
10. After a restart the answers are the same.

## Traps

- "All spaces" and "every space named" are different: only the first includes spaces created later.
- S7 also applies when the number of spaces shrinks to one.
- The name check compares with servers of the person's organizations too (CON-1 N1).

## Open points

- None.
