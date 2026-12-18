// The render helper child (PAG-5 H4): length-framed JSON on
// stdin/stdout, one call at a time. Frame: 4-byte big-endian
// header length, header JSON, then the payloads the header
// names. Header in: {id, op, args, parts:[n...]}. Header out:
// {id, ok:true, value, parts:[n...]} or {id, ok:false, error}.
// A header over 1 MiB or a frame over 64 MiB ends the child;
// anything else on stdout is the parent's to punish. Stderr is
// the parent's log. The child exits when stdin ends (H10) and
// opens no files or connections of its own after start (H9 is
// enforced by Node's permission flags from the parent).

import { runOperation } from "./operations.js";

const MAX_HEADER = 1024 * 1024;
const MAX_FRAME = 64 * 1024 * 1024;

let buffer: Buffer = Buffer.alloc(0);
let ended = false;

function writeFrame(header: Record<string, unknown>, parts: Uint8Array[]): void {
  const headerBytes = Buffer.from(JSON.stringify(header), "utf8");
  const prefix = Buffer.alloc(4);
  prefix.writeUInt32BE(headerBytes.length, 0);
  const chunks: Buffer[] = [prefix, headerBytes];
  for (const part of parts) chunks.push(Buffer.from(part));
  process.stdout.write(Buffer.concat(chunks));
}

async function handle(header: {
  id: unknown;
  op: string;
  args: Record<string, unknown>;
  parts: number[];
}, payloads: Uint8Array[]): Promise<void> {
  try {
    const result = await runOperation(header.op, header.args ?? {}, payloads);
    writeFrame(
      {
        id: header.id,
        ok: true,
        value: result.value,
        parts: result.parts.map((part) => part.byteLength),
      },
      result.parts,
    );
  } catch (error) {
    writeFrame(
      {
        id: header.id,
        ok: false,
        error: error instanceof Error ? error.message : String(error),
        parts: [],
      },
      [],
    );
  }
}

// Serial queue: frames are handled strictly one at a time.
let chain: Promise<void> = Promise.resolve();
function enqueue(task: () => Promise<void>): void {
  chain = chain.then(task, task);
}

function drain(): boolean {
  // Returns false when the child must exit (oversize frame).
  if (buffer.length < 4) return true;
  const headerLength = buffer.readUInt32BE(0);
  if (headerLength > MAX_HEADER) return false;
  if (buffer.length < 4 + headerLength) return true;
  let header: { op: string; args: Record<string, unknown>; parts: number[]; id: unknown };
  try {
    header = JSON.parse(buffer.subarray(4, 4 + headerLength).toString("utf8"));
  } catch {
    return false;
  }
  const partLengths = Array.isArray(header.parts) ? header.parts : [];
  let total = 4 + headerLength;
  for (const length of partLengths) {
    if (typeof length !== "number" || length < 0 || !Number.isInteger(length)) return false;
    total += length;
    if (total > MAX_FRAME) return false;
  }
  if (buffer.length < total) return true;
  const payloads: Uint8Array[] = [];
  let offset = 4 + headerLength;
  for (const length of partLengths) {
    payloads.push(new Uint8Array(buffer.subarray(offset, offset + length)));
    offset += length;
  }
  buffer = buffer.subarray(total);
  enqueue(() => handle(header, payloads));
  return true;
}

process.stdin.on("data", (chunk: Buffer) => {
  buffer = Buffer.concat([buffer, chunk]);
  if (!drain()) process.exit(1);
});
process.stdin.on("end", () => {
  ended = true;
  void chain.finally(() => process.exit(0));
});
process.on("SIGTERM", () => process.exit(0));
void ended;
