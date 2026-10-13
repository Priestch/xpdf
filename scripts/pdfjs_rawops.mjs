// Dump pdf.js RAW content-stream operators for 1:1 diff against pdf-x ops_* snapshots.
// Hooks EvaluatorPreprocessor.prototype.read to capture operators before interpretation.
// Output format matches Rust Operation::format_snapshot() exactly.
//
// Usage: node scripts/pdfjs_rawops.mjs <pdf-path> [page-index]

import fs from "fs";
import path from "path";
import { fileURLToPath } from "url";

const ROOT = path.dirname(fileURLToPath(import.meta.url));
const CMAP_DIR = path.resolve(ROOT, "../pdf.js/external/bcmaps");
const FONT_DIR = path.resolve(ROOT, "../pdf.js/external/standard_fonts");

// Set up fake worker BEFORE importing display API
const { WorkerMessageHandler } = await import("../pdf.js/src/pdf.worker.js");
globalThis.pdfjsWorker = { WorkerMessageHandler };

// Now import the modules we need
const { OPS } = await import("../pdf.js/src/shared/util.js");
const { EvaluatorPreprocessor } = await import("../pdf.js/src/core/evaluator.js");

// Reverse OPS map: number -> command string
const FN_TO_CMD = new Map();
for (const [cmd, spec] of Object.entries(EvaluatorPreprocessor.opMap)) {
  if (spec?.id != null) FN_TO_CMD.set(spec.id, cmd);
}

// Capture all raw operators across all content streams
let allOps = [];

const origRead = EvaluatorPreprocessor.prototype.read;
EvaluatorPreprocessor.prototype.read = function (op) {
  const r = origRead.call(this, op);
  if (r) {
    allOps.push(r);
  }
  return r;
};

function fmtObj(v) {
  if (v === null || v === undefined) return "null";
  if (typeof v === "number") return v.toFixed(6);
  if (typeof v === "boolean") return v ? "true" : "false";
  if (typeof v === "string") return v;
  // Name object
  if (v?.name !== undefined) return "/" + v.name;
  // Ref object
  if (v?.num !== undefined && v?.gen !== undefined) return v.num + " " + v.gen + " R";
  // Array of numbers (coords etc)
  if (Array.isArray(v)) {
    if (v.length === 0) return "[]";
    // If all numbers, format as space-separated
    if (v.every(x => typeof x === "number")) {
      return v.map(x => x.toFixed(6)).join(" ");
    }
    return "[" + v.map(fmtObj).join(", ") + "]";
  }
  // Dict-like object
  if (typeof v === "object") {
    const parts = [];
    for (const [k, val] of Object.entries(v)) {
      if (typeof val === "function") continue;
      if (k === "data" || k === "bytes") {
        parts.push(k + "=(len=" + (val.length || val.byteLength || "?") + ")");
        continue;
      }
      parts.push(k + "=" + fmtObj(val));
    }
    return "<<" + parts.join(" ") + ">>";
  }
  return String(v);
}

function formatRawOp(op) {
  const cmd = FN_TO_CMD.get(op.fn) || "UNKNOWN(" + op.fn + ")";
  if (!op.args || op.args.length === 0) return cmd;
  return cmd + " " + op.args.map(fmtObj).join(" ");
}

async function main() {
  const pdfPath = process.argv[2];
  if (!pdfPath) {
    console.error("Usage: node scripts/pdfjs_rawops.mjs <pdf-path> [page-index]");
    process.exit(1);
  }
  const pageIndex = parseInt(process.argv[3] || "0", 10);

  const { getDocument } = await import("../pdf.js/src/display/api.js");
  const data = new Uint8Array(fs.readFileSync(pdfPath));
  const doc = await getDocument({
    data,
    cMapUrl: CMAP_DIR + "/",
    cMapPacked: true,
    standardFontDataUrl: FONT_DIR + "/",
    verbosity: 0,
  }).promise;

  const page = await doc.getPage(pageIndex + 1);
  await page.getOperatorList();

  for (const op of allOps) {
    console.log(formatRawOp(op));
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
