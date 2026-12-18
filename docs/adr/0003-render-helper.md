# ADR-0003: A Node helper process renders pages, pictures, plots and readable text

Status: **accepted** — the owner's yes to Option A, 2026-12-18 (recorded from the PAG-5 decision discussion; the mixed-route alternative was reviewed the same day and left unchanged).

## Context

TypeScript compiles a page with `sucrase` 3.35.1 at save time and reads the same parser's tokens for its checks (`packages/page-kit/src/validate.ts`). The result is stored (`page_versions.code`); no read compiles. Pictures go through `sharp` 0.35.5, plots through `@observablehq/plot` 0.6.19 and `sharp`, articles through `jsdom` 30.1.3 and `@mozilla/readability` 0.6.0. The Rust workspace has no crate for any of these with identical output:

- Sucrase → Oxc/SWC transpile to the same effect but different tokens, spacing and error texts. The 476-line page check (`validate.ts`) is written against Sucrase's token stream; its texts are what a bot repairs its page with.
- Sharp → the libvips Rust bindings reach the same C library but only match bytes with the same libvips version and encoders Sharp bundles; pure-Rust image crates differ in every byte.
- Observable Plot + jsdom → no Rust equivalent renders the same SVG. (The Readability half does have Rust ports, but the charts alone force a JavaScript runtime.)

## Decision

**Option A: a small Node 24 helper process runs the unchanged TypeScript operations behind the `Render` trait in `rakazo-page-kit`** (PAG-5). One answer for all fifteen operations; a crash or memory bomb stays in the child; operations can move to Rust one at a time later (picture scaling first) without touching callers.

Rejected: B — a JavaScript engine inside Rust covers only compile and plot SVG, leaving pictures and articles open, for one or two new crates. C — Rust compilers and image crates change tokens, error texts and output bytes, and the page checks must be rewritten on another tree. D — hand-porting Sucrase is about 10,000 lines of parser to own.

## Consequences

- The API and worker images keep Node 24 (available on this host: v24.20.0) plus the committed `render-helper/dist` bundle; a Rust build needs no Node.
- The child runs with an empty environment (H3), Node permission flags scoped to its own folder (H9), `--max-old-space-size=512`, and per-call timeouts (H6). The service starts and stays ready without the helper; calls then answer `Unavailable` (H11).
- Exact output is preserved: same Sucrase code and messages, same libvips pipeline (Sharp defaults kept, per the PAG-5 traps), same Plot SVG, same Readability extraction.
- Pinned npm versions stay those of the TypeScript lock file (`docs/reports/2026-12-18-render-helper-packages.md` lists them with licences). Rebuilding the bundle is a deliberate, reviewed act, like a dependency bump.

## Alternatives revisited later

A single operation may move to Rust when a crate matches its output (picture scaling first, per PAG-5). Charts keep the helper until a Rust renderer can produce the same SVG.
