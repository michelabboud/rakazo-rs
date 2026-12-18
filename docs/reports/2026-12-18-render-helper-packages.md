# Render helper packages (PAG-5 build step 1)

Pinned versions are the TypeScript lock file's, copied from the
TS manifests at `f02f7ece7a5ea5f44546e211c105ae230e1c9985`;
the helper installs exactly these and nothing newer.

| Package | Version | Used for | Licence |
|---|---|---|---|
| `sucrase` | 3.35.1 | page compile + token checks | MIT |
| `sharp` | 0.35.5 | pictures (libvips 0.35.x line) | Apache-2.0 (libvips LGPL-3.0) |
| `jsdom` | 30.1.3 | article parsing, plot DOM | MIT |
| `@mozilla/readability` | 0.6.0 | article extraction | Apache-2.0 |
| `@observablehq/plot` | 0.6.19 | charts | BSD-3-Clause |
| `d3-dsv` | 3.0.2 | chart data parsing | BSD-3-Clause |
| `react` | 19.3.1 | app icons | MIT |
| `react-dom` | 19.3.1 | app icons | MIT |
| `lucide-react` | 1.70.0 | app icons | ISC |
| `mermaid` | 11.17.2 | copied runtime asset only (`mermaid.min.js`) | MIT |
| `tldts` | 7.4.19 | registrable domain | MIT |
| `undici` | 8.12.4 | web text fetch internals | MIT |
| `esbuild` | 0.28.2 | bundling `dist/main.mjs` (build only) | MIT |

Notes:

- Sharp's native binaries come from its own `@img/sharp-*`
  optional packages (no install scripts beyond unpacking); the
  bundle keeps `sharp` external-to-`node_modules` resolution by
  shipping `dist/` beside the installed tree in the image. The
  committed development bundle resolves them from
  `render-helper/node_modules` (not committed).
- `mermaid.min.js` is a build-time copied asset (upstream file
  from the `mermaid` package), not bundled code.
- Advisory pass (2026-12-18, `npm audit --omit=dev` over the
  installed tree): 2 low findings, both through `mermaid` —
  KaTeX prototype pollution bypassing trust restrictions
  (GHSA-238p-pmpm-9mq7, low). Mermaid is asset-only here (its
  minified file serves pages in the viewer); no other package
  in the tree has findings. Pins stay identical to the TS lock
  file regardless; upgrading mermaid is a separate, reviewed
  bump. Vetting of the exact pins was by identity with the
  production TypeScript deployment's lock file, not a fresh
  review of each release.
