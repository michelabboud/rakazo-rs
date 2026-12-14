# Brief for a planner

You write work packages that a cheaper model (Muse Ember 1.1) will execute without you. The project: the Rust server `/home/michel/projects/rakazo-rs` (main, read only for you) replaces the TypeScript server `/home/michel/projects/rakazo` (TS, read only) on the SAME PostgreSQL database. Most Rust procedures answer from sample data in memory; the packages connect them properly and add what is missing.

Read first: `00-common.md` (rules the executor gets), `01-template.md` (the shape of a package), `procedures.txt` (all 494 procedures), `http-routes.txt` (TS web routes), `jobs.txt` (39 TS jobs), and `../MUSE1.md` (the finished tickets package, as an example of tone), all in or beside this folder. Then the TS code of your areas: route, repository, adapter, contract, schema, and the tests beside them. TS tests are the best source of edge cases. Then the present Rust code of the areas (`bins/api/src/rpc_*2.rs`, `rpc_account.rs`, `rpc_orgs.rs`, `rpc_registry_fill.rs`, `rpc_rrsm.rs`, `bins/worker/src`, `crates/adapters/src`, `crates/db/src`).

Quality bar
- The executor is capable at writing code but takes the shortest reading of an unclear sentence. State every rule, exact message, limit and order. Cite TS `file:line` you have opened yourself; never cite from a search hit or from memory.
- Package size: one Workflow run. At most about 10 procedures, or 1,500 new lines without tests. Split by what can be tested alone. Packages should not edit the same file; where two must, set the dependency.
- Reuse: many Rust modules already hold correct pure logic (validation, formatting, decisions, provider request builders). Name what to reuse by file and symbol; do not let the executor write it twice.
- Everything in your scope gets a home: each procedure, web route, job and bot tool of your areas is in exactly one package, or in your "already works" or "handed over to" list. Rust adapters that exist but are connected to nothing count as missing.
- Grade honestly. Grade C (secrets, money, roles, sign-in, approvals) says which tests must exist before the run.
- The plans go into a PUBLIC repository: describe rules, never attacks or weaknesses. If you find a security fault in TS or Rust, do not write it into a package: put it in your final answer.
- 120 to 300 lines a package. No filler, no praise, no repetition of `00-common.md`.

Already done or being done; do not plan it: sign-in and sessions, home space, conversation access, threads send/read/pins/stream, public API tasks, run settlement in the worker, bots/groups/templates archive-restore-duplicate-import (lane T4), administrator checks and computers status/boot/stop/reset/files/control (lane T2), trusted link sites and scratchpad (example area, T6), boards and tickets (MUSE1), refusing unconnected procedures in PostgreSQL mode through an allow list in `bins/api/src/pg_procedures.rs` (T3), public task callbacks (C3). If your area needs something of these, name it as a dependency.

Write files only into your own folder `/tmp/claude-1000/-home-michel-projects-rakazo-rs/8c04cb0e-653a-4617-9901-ec5a9b99aff1/scratchpad/plans/<folder>/`: `README.md` (packages in order with grade, size, dependencies; table of every procedure/route/job/tool of your scope → package; what already works; what you hand over) and one file per package named `<ID>-<slug>.md`. Do not build, do not run tests, do not change any repository, do not start other agents.

Final answer, under 2,500 characters: number of packages per grade, the riskiest three points, what you could not determine, conflicts with other areas, security observations if any.
