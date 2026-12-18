// Golden files (PAG-5 build step 3): run the operations on
// inputs taken from their own TypeScript tests and write
// crates/page-kit/tests/golden/*.json. Binary parts are
// described by type/dimensions/hash, never byte-compared
// (plan test 3); plot SVG is compared as text (test 4).

import { build } from "esbuild";
import { createHash } from "node:crypto";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import sharp from "sharp";

const here = dirname(fileURLToPath(import.meta.url));
const vendor = join(here, "src/vendor");
const outDir = join(here, "../crates/page-kit/tests/golden");
mkdirSync(outDir, { recursive: true });

const bundled = await build({
  entryPoints: [join(here, "src/golden-entry.ts")],
  bundle: true,
  write: false,
  format: "esm",
  platform: "node",
  alias: {
    "@rakazo/contracts": join(vendor, "contracts/index.ts"),
    "@rakazo/contracts/chart-limits": join(vendor, "contracts/threads/chart-limits.ts"),
    "@rakazo/core": join(vendor, "core-shim.ts"),
    "@rakazo/core/egress": join(vendor, "core-src/primitives/egress.ts"),
    "@rakazo/core/plot": join(vendor, "core-plot/plot-spec.ts"),
    "@rakazo/db": join(vendor, "db-shim.ts"),
    "@rakazo/page-kit/app-icon": join(vendor, "page-kit-src/app-icon.ts"),
    "@rakazo/ui-tokens": join(vendor, "ui-tokens/index.ts"),
    "@rakazo/logging": join(vendor, "logging/index.ts"),
    "@rakazo/adapter-kit": join(vendor, "adapter-kit/index.ts"),
  },
  external: ["sharp", "@img/*", "jsdom", "undici", "react", "react-dom", "react-dom/server", "react/jsx-runtime"],
  logLevel: "silent",
});
// A real file inside the tree, so the external packages
// (sharp, jsdom, undici) resolve from node_modules.
const entryPath = join(here, "dist/.golden-entry.mjs");
writeFileSync(entryPath, bundled.outputFiles[0].text);
const { runOperation, PAGE_KIT_GUIDE } = await import(entryPath);

const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
async function describePart(bytes) {
  const meta = await sharp(bytes).metadata().catch(() => null);
  return {
    mime: meta?.format ?? null,
    width: meta?.width ?? null,
    height: meta?.height ?? null,
    sha256: sha256(bytes),
    bytes: bytes.byteLength,
  };
}

async function describeInput(bytes) {
  return { ...(await describePart(bytes)), bytesB64: Buffer.from(bytes).toString("base64") };
}

const cases = [];
async function record(name, op, args, parts = []) {
  try {
    const result = await runOperation(op, args, parts);
    cases.push({
      name,
      op,
      args,
      inputParts: await Promise.all(parts.map(describeInput)),
      value: result.value,
      parts: await Promise.all(result.parts.map(describePart)),
    });
  } catch (error) {
    cases.push({
      name,
      op,
      args,
      inputParts: await Promise.all(parts.map(describeInput)),
      error: error instanceof Error ? error.message : String(error),
    });
  }
}

const page = (body) => `${body}\nexport default App;\n`;
const guideExample = PAGE_KIT_GUIDE.slice(PAGE_KIT_GUIDE.indexOf("## Example") + "## Example".length);
await record("guide-example", "check_page", { source: guideExample });
await record("viewer-guide-example", "viewer_code", { source: guideExample });
await record("lowercase-html", "check_page", {
  source: page("const App = () => <Page title='t'><div><strong>bold</strong></div></Page>;"),
});
await record("reject-import", "check_page", {
  source: page("import x from 'lodash';\nconst App = () => <Text />;"),
});
await record("reject-require", "check_page", {
  source: page("const fs = require('fs');\nconst App = () => <Text />;"),
});
await record("reject-syntax", "check_page", {
  source: page("function App() {\n  return <Page title='t'>;\n}"),
});
await record("warn-escapes", "check_page", {
  source: page(
    "const target = '&lt;800ms';\nconst note = `a &amp; b`;\nconst App = () => <Text>{target}{note}</Text>;",
  ),
});
await record("reject-no-default", "check_page", { source: "const App = () => <Text />;" });
await record("oversize", "check_page", { source: "a".repeat(262_145) });
await record("viewer-broken", "viewer_code", { source: "function App( {" });

// Pictures.
const rotatedJpeg = await sharp({
  create: { width: 4, height: 2, channels: 3, background: { r: 200, g: 10, b: 10 } },
})
  .jpeg()
  .withMetadata({ orientation: 6 })
  .toBuffer();
await record("page-picture-rotated", "page_picture", {}, [rotatedJpeg]);
await record("edit-picture-rotated", "edit_picture", { mime: "image/jpeg" }, [rotatedJpeg]);
const widePng = await sharp({
  create: { width: 1601, height: 4, channels: 3, background: { r: 10, g: 10, b: 200 } },
})
  .png()
  .toBuffer();
await record("page-picture-wide", "page_picture", {}, [widePng]);
await record("page-picture-broken", "page_picture", {}, [Buffer.from("not a picture")]);
await record("page-picture-svg", "page_picture", {}, [
  Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"></svg>'),
]);
const smallPng = await sharp({
  create: { width: 10, height: 8, channels: 3, background: { r: 30, g: 30, b: 30 } },
})
  .png()
  .toBuffer();
await record("model-picture-small", "model_picture", { mime: "image/png" }, [smallPng]);
await record("model-picture-broken-small", "model_picture", { mime: "image/png" }, [
  Buffer.from("junk"),
]);
await record(
  "mark-up-pin",
  "mark_up",
  { marks: [{ kind: "pin", at: [0.5, 0.5] }], maxBytes: 10_000_000 },
  [smallPng],
);
await record("mark-up-broken", "mark_up", { marks: [{ kind: "pin", at: [0, 0] }] }, [
  Buffer.from("junk"),
]);

// App icons at the web-app sizes, both shapes.
for (const [shape, size] of [["plate", 192], ["plate", 512], ["full", 512]]) {
  await record(`app-icon-${shape}-${size}`, "app_icon", {
    id: "page_golden",
    icon: null,
    color: null,
    size,
    shape,
  });
}

// Site icon and icon links.
await record("site-icon-png", "site_icon", {}, [smallPng]);
await record("icon-links", "icon_links", {
  html: '<html><head><link rel="icon" href="/f.ico"><link rel="apple-touch-icon" href="touch.png"></head></html>',
  pageUrl: "https://example.com/page",
});

// Plot.
await record("plot-bar", "plot", {
  spec: { marks: [{ type: "dot", options: { x: "k", y: "v" } }] },
  data: [
    { k: "a", v: 3 },
    { k: "b", v: 7 },
  ],
});
await record("plot-catalog-bar", "plot_catalog", { query: "bar" });

// Web text pieces.
const articleHtml =
  "<html><head><title>Story</title></head><body><article><h1>Story</h1><p>" +
  "lorem ipsum ".repeat(30) +
  "</p><p>second paragraph here</p></article></body></html>";
await record("web-text-article", "web_text", {
  contentType: "text/html; charset=utf-8",
  url: "https://example.com/story",
}, [Buffer.from(articleHtml)]);
await record("web-text-json", "web_text", {
  contentType: "application/json",
  url: "https://example.com/data",
}, [Buffer.from('{"a":1}')]);
await record("decode-latin1", "decode_text", { contentType: "text/plain; charset=iso-8859-1" }, [
  Buffer.from([0x63, 0x61, 0x66, 0xe9]),
]);
const ddgHtml =
  '<div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fx">Example X</a><a class="result__snippet">The snippet.</a></div>';
await record("search-results", "search_results", { contentType: "text/html", max: 5 }, [
  Buffer.from(ddgHtml),
]);
await record("search-challenge", "search_results", { contentType: "text/html", max: 5 }, [
  Buffer.from('<form id="challenge-form"></form>'),
]);
await record("registrable-domain", "registrable_domain", { host: "www.example.co.uk" });
await record("registrable-domain-none", "registrable_domain", { host: "co.uk" });
await record(
  "mail-text",
  "mail_text",
  {
    html: "<html><body><p>Keep me</p><div hidden>drop me</div><p class=\"omit\">omit me</p></body></html>",
    omitSelector: ".omit",
  },
  [],
);

writeFileSync(join(outDir, "golden.json"), `${JSON.stringify(cases, null, 2)}\n`);
console.log(`wrote ${cases.length} golden cases`);
