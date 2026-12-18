// One thin function per PAG-5 operation row. Each returns the
// JSON `value` plus any binary `parts`; a thrown Error becomes
// the frame's error text (the Rust side reads it as Rejected).
// The TypeScript bodies are the vendored production files,
// called unchanged.

import { checkPageSource } from "./vendor/page-kit-src/validate.js";
import { pageViewerCode } from "./vendor/page-kit-src/compile.js";
import { renderPageAppIconPng } from "./vendor/adapters/src/pages/page-app-icon.js";
import { encodePageImage } from "./vendor/adapters/src/pages/page-image.js";
import {
  ImageMarkupError,
  renderImageMarkup,
} from "./vendor/adapters/src/media/image-markup.js";
import { prepareImageForModel } from "./vendor/adapters/src/media/tool-result-image.js";
import { faviconDataUrl, iconCandidates } from "./vendor/adapters/src/web/favicon.js";
import { decodeWebText } from "./vendor/adapters/src/web/web-ssrf.js";
import {
  extractReadableText,
  htmlTextWithOmissions,
  parseDuckDuckGoResults,
} from "./vendor/adapters/src/providers/web/keyless-http/keyless-http-web.js";
import { WebProviderBusyError } from "@rakazo/adapter-kit";
import { registrableDomain } from "./vendor/core-src/primitives/egress.js";
import { searchChartCatalog } from "./vendor/core-plot/plot-catalog.js";
import {
  renderPlotSpecToSvg,
  type PlotSpec,
} from "./vendor/core-plot/plot-spec.js";

export type OpResult = { value: unknown; parts: Uint8Array[] };

const GENERATED_IMAGE_MIME_TYPES: ReadonlySet<string> = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
]);
const EDIT_MAX_INPUT_PIXELS = 100_000_000;

/**
 * TS `editableImage` (`run-tools-files.ts`), copied: image models
 * edit PNG, JPEG and WebP turned upright; anything else goes as
 * a PNG of its first frame.
 */
async function editPicture(
  bytes: Uint8Array,
  mimeType: string,
): Promise<{ bytes: Uint8Array; mimeType: string }> {
  const { default: sharp } = await import("sharp");
  const input = { limitInputPixels: EDIT_MAX_INPUT_PIXELS };
  try {
    if (!GENERATED_IMAGE_MIME_TYPES.has(mimeType)) {
      return {
        bytes: await sharp(bytes, { ...input, animated: false }).png().toBuffer(),
        mimeType: "image/png",
      };
    }
    const { orientation = 1 } = await sharp(bytes, input).metadata();
    return orientation === 1
      ? { bytes, mimeType }
      : { bytes: await sharp(bytes, input).rotate().toBuffer(), mimeType };
  } catch {
    throw new Error("An attached picture could not be read.");
  }
}

async function plot(
  spec: Record<string, unknown>,
  data: unknown[] | undefined,
): Promise<OpResult> {
  const { JSDOM } = await import("jsdom");
  const { default: sharp } = await import("sharp");
  const rows = Array.isArray(data) ? data : undefined;
  const svg = renderPlotSpecToSvg(spec as PlotSpec, rows, new JSDOM("").window.document);
  const png = await sharp(Buffer.from(svg), { density: 144 })
    .flatten({ background: "#ffffff" })
    .png()
    .toBuffer();
  const chartSpec = { ...spec };
  delete chartSpec.data;
  const chartRows = rows ?? (Array.isArray(spec.data) ? spec.data : []);
  return {
    value: { svg, spec: chartSpec, data: chartRows },
    parts: [new Uint8Array(png)],
  };
}

export async function runOperation(
  op: string,
  args: Record<string, unknown>,
  parts: Uint8Array[],
): Promise<OpResult> {
  switch (op) {
    case "check_page":
      return { value: checkPageSource(String(args.source ?? "")), parts: [] };
    case "viewer_code":
      return { value: pageViewerCode(String(args.source ?? "")), parts: [] };
    case "app_icon": {
      const png = await renderPageAppIconPng(
        {
          id: String(args.id ?? ""),
          icon: typeof args.icon === "string" ? args.icon : null,
          iconColor:
            typeof args.color === "string"
              ? (args.color as never)
              : null,
        },
        Number(args.size ?? 1024),
        args.shape === "full" ? "full" : "plate",
      );
      return { value: null, parts: [png] };
    }
    case "page_picture": {
      const encoded = await encodePageImage(parts[0] ?? new Uint8Array());
      if (typeof encoded === "string") throw new Error(encoded);
      return {
        value: {
          mimeType: encoded.mimeType,
          width: encoded.width,
          height: encoded.height,
          hash: encoded.hash,
        },
        parts: [encoded.bytes],
      };
    }
    case "mark_up": {
      try {
        const marked = await renderImageMarkup(
          parts[0] ?? new Uint8Array(),
          (args.marks as never[]) ?? [],
          typeof args.maxBytes === "number" ? args.maxBytes : undefined,
        );
        return { value: { mimeType: marked.mimeType }, parts: [marked.bytes] };
      } catch (error) {
        if (error instanceof ImageMarkupError) throw new Error(error.message);
        throw error;
      }
    }
    case "model_picture": {
      const prepared = await prepareImageForModel(
        parts[0] ?? new Uint8Array(),
        String(args.mime ?? "") as never,
      );
      if (!prepared) return { value: null, parts: [] };
      return { value: { mimeType: prepared.mimeType }, parts: [prepared.data] };
    }
    case "edit_picture": {
      const edited = await editPicture(
        parts[0] ?? new Uint8Array(),
        String(args.mime ?? ""),
      );
      return { value: { mimeType: edited.mimeType }, parts: [edited.bytes] };
    }
    case "site_icon": {
      const dataUrl = await faviconDataUrl(parts[0] ?? new Uint8Array());
      return { value: dataUrl, parts: [] };
    }
    case "icon_links":
      return {
        value: await iconCandidates(String(args.html ?? ""), String(args.pageUrl ?? "")),
        parts: [],
      };
    case "plot":
      return plot(
        (args.spec as Record<string, unknown>) ?? {},
        Array.isArray(args.data) ? (args.data as unknown[]) : undefined,
      );
    case "plot_catalog":
      return {
        value: searchChartCatalog(typeof args.query === "string" ? args.query : undefined),
        parts: [],
      };
    case "web_text": {
      const body = decodeWebText(
        parts[0] ?? new Uint8Array(),
        typeof args.contentType === "string" ? args.contentType : null,
      );
      const contentType = args.contentType;
      const mediaType =
        typeof contentType === "string"
          ? contentType.split(";", 1)[0]?.trim().toLowerCase()
          : undefined;
      const extracted =
        mediaType === "text/plain" ||
        mediaType === "text/markdown" ||
        mediaType === "application/json" ||
        mediaType?.endsWith("+json")
          ? { title: "Untitled", text: body }
          : await extractReadableText(body, String(args.url ?? ""));
      return { value: extracted, parts: [] };
    }
    case "decode_text":
      return {
        value: decodeWebText(
          parts[0] ?? new Uint8Array(),
          typeof args.contentType === "string" ? args.contentType : null,
        ),
        parts: [],
      };
    case "search_results": {
      const body = decodeWebText(
        parts[0] ?? new Uint8Array(),
        typeof args.contentType === "string" ? args.contentType : null,
      );
      try {
        const hits = await parseDuckDuckGoResults(body, Number(args.max ?? 10));
        return { value: { hits }, parts: [] };
      } catch (error) {
        if (error instanceof WebProviderBusyError) return { value: { challenge: true }, parts: [] };
        throw error;
      }
    }
    case "registrable_domain":
      return { value: registrableDomain(String(args.host ?? "")) ?? null, parts: [] };
    case "mail_text": {
      const result = await htmlTextWithOmissions(
        String(args.html ?? ""),
        String(args.omitSelector ?? ""),
      );
      return {
        value: {
          originalText: result.originalText,
          text: result.text,
          filteredText: result.filteredText,
        },
        parts: [],
      };
    }
    default:
      throw new Error(`unknown render operation: ${op}`);
  }
}
