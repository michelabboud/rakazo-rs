// Bundle the helper and its build-time assets (PAG-5 build
// step 2). Outputs: dist/main.mjs (committed), and the Rust
// include_bytes assets under crates/page-kit/assets/:
// page-runtime.js, chart-runtime.js (runtime-build.ts options
// unchanged), mermaid.min.js (the pinned package's file),
// page-kit-guide.txt, plot-guide.txt, icon-names.json.

import { build } from "esbuild";
import { copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const vendor = join(here, "src/vendor");
const assetsDir = join(here, "../crates/page-kit/assets");
mkdirSync(join(here, "dist"), { recursive: true });
mkdirSync(assetsDir, { recursive: true });

const alias = {
  "@rakazo/contracts": join(vendor, "contracts/index.ts"),
  "@rakazo/contracts/chart-limits": join(vendor, "contracts/threads/chart-limits.ts"),
  "@rakazo/core": join(vendor, "core-shim.ts"),
  "@rakazo/core/egress": join(vendor, "core-src/primitives/egress.ts"),
  "@rakazo/core/plot": join(vendor, "core-plot/plot-spec.ts"),
  "@rakazo/core/chart-runtime": join(vendor, "core-plot/chart-runtime.ts"),
  "@rakazo/db": join(vendor, "db-shim.ts"),
  "@rakazo/page-kit/app-icon": join(vendor, "page-kit-src/app-icon.ts"),
  "@rakazo/page-kit/runtime": join(vendor, "page-kit-src/runtime.tsx"),
  "@rakazo/ui-tokens": join(vendor, "ui-tokens/index.ts"),
  "@rakazo/logging": join(vendor, "logging/index.ts"),
  "@rakazo/adapter-kit": join(vendor, "adapter-kit/index.ts"),
};

await build({
  entryPoints: [join(here, "src/main.ts")],
  bundle: true,
  outfile: join(here, "dist/main.mjs"),
  platform: "node",
  format: "esm",
  target: ["es2022"],
  alias,
  // Native and dynamic-require packages stay in node_modules,
  // shipped beside dist/ in the image; resolved at run time.
  external: ["sharp", "@img/*", "jsdom", "undici", "react", "react-dom", "react-dom/server", "react/jsx-runtime"],
  legalComments: "eof",
  logLevel: "warning",
});

// The viewer runtimes, with runtime-build.ts's exact options.
async function buildViewerRuntime(entry, outfile) {
  const result = await build({
    entryPoints: [entry],
    bundle: true,
    write: false,
    format: "iife",
    platform: "browser",
    target: ["es2020", "safari15"],
    minify: true,
    jsx: "automatic",
    legalComments: "eof",
    define: { "process.env.NODE_ENV": '"production"' },
    alias,
    logLevel: "silent",
  });
  const [output] = result.outputFiles;
  if (!output) throw new Error(`The runtime build for ${entry} produced no output.`);
  writeFileSync(outfile, output.text);
}

await buildViewerRuntime(
  join(vendor, "page-kit-src/runtime.tsx"),
  join(assetsDir, "page-runtime.js"),
);
await buildViewerRuntime(
  join(vendor, "core-plot/chart-runtime.ts"),
  join(assetsDir, "chart-runtime.js"),
);

copyFileSync(
  join(here, "node_modules/mermaid/dist/mermaid.min.js"),
  join(assetsDir, "mermaid.min.js"),
);

// Text assets, evaluated from a tiny bundle so the TS sources
// stay the single origin.
const assetsResult = await build({
  entryPoints: [join(here, "src/export-assets.ts")],
  bundle: true,
  write: false,
  format: "esm",
  platform: "node",
  alias,
  logLevel: "silent",
});
const assetsUrl = `data:text/javascript;base64,${Buffer.from(assetsResult.outputFiles[0].text).toString("base64")}`;
const assets = await import(assetsUrl);
writeFileSync(join(assetsDir, "page-kit-guide.txt"), assets.PAGE_KIT_GUIDE);
writeFileSync(join(assetsDir, "plot-guide.txt"), assets.PLOT_TOOL_GUIDE);
writeFileSync(join(assetsDir, "icon-names.json"), `${JSON.stringify(assets.PAGE_ICONS)}\n`);

console.log("render-helper built");
