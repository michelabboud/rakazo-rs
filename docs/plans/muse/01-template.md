# <ID> · <area in plain words>

| | |
|---|---|
| Run with | `00-common.md` + this file |
| Depends on | package ids, or "example area only" |
| Grade | **A** ordinary rows · **B** concurrency, jobs or outside calls · **C** secrets, money, roles or sign-in: tests written by Ari or Opus before the run, deep review per package |
| Size | procedures / routes / jobs / tools, and expected new lines |
| Files you may create or edit | exact paths |
| Shared lines | exact line(s) to add to shared files |

## Scope
Exact list: every `/rpc/` procedure, web route, job and tool this package delivers. And what is deliberately NOT in it, with the package that has it.

## Today in Rust
Where the in-memory version lives (file, symbol) and what already works on PostgreSQL and must be reused (file, symbol).

## Tables
Table, the columns used with their exact names and types as in `packages/db/prisma/schema.prisma`, unique keys, what is sealed, what cascades.

## Behaviour
Numbered table. One row for each rule, small enough to test alone:
| Id | Rule (input limits, default, order, filter, state change, error code and exact message, side effect) | TS file:line |

## Access
For each procedure: who may call it, what they may see or change, the exact answer otherwise, TS file:line.

## Transactions and order
What is one transaction, which rows are locked in which order, what happens on a conflict or a retry, which event, notification or job follows the commit.

## Build steps
Numbered, each with file, function signatures, and the check that shows it is done.

## Acceptance tests
File name, then numbered cases that name the behaviour ids they prove: normal, restart, other space, former member, signed out, limits, concurrency, failure of an outside service. Precise enough that another person writes the test without opening TS.

## Traps
Where a plausible implementation goes wrong, learned from reading TS.

## Open points
What you could not determine, and which decision you took. Never hide one.
