# Vendored sources (PAG-5 H2)

Copied unchanged from the TypeScript repository at commit
`f02f7ece7a5ea5f44546e211c105ae230e1c9985`
(`/home/michel/projects/rakazo`), then bundled by
`render-helper/build.mjs`. Rebuild from these copies only;
never point the build at the TS checkout.

- `page-kit-src/` — `packages/page-kit/src` (validate, compile,
  app-icon, guide, icon-names, components, shadow, kit, runtime).
- `contracts/` — `packages/contracts/src`.
- `core-plot/` — `packages/core/src/plot`.
- `core-src/primitives/` — the egress and response primitive
  files the operations import (`egress.ts`, `response-bytes.ts`,
  `async.ts`, `retry-policy.ts`, `utf8.ts`, `slice-well-formed.ts`,
  `http-response.ts`, `given-arguments.ts`).
- `adapters/src/` — the media, page, web and network files the
  operations call, at their TS paths, plus
  `approvals/approval-effect.ts` and `bots/update-bot-patch.ts`
  (closure of `tool-result-image.ts`).
- `ui-tokens/`, `logging/`, `adapter-kit/` — those packages' `src`.
- `core-shim.ts` / `db-shim.ts` — our two alias targets (see
  their headers): the `@rakazo/core` barrel slice and the
  `@rakazo/db` constants/security recorder the vendored files
  import. Values are TS's verbatim.

One function is copied rather than vendored whole:
`EDITABLE`/`editPicture` in `../operations.ts` is TS
`editableImage` from `adapters/src/runs/tools/run-tools-files.ts`
(the file's other imports are the run engine's, which the
helper must not load). The vendored `run-tools-files.ts` copy
is reference only and is not bundled.

`*.test.*` files were not copied.
