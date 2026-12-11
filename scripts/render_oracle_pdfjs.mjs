// Render oracle: pdf.js (pdfjs-dist + @napi-rs/canvas) PNG baseline generator.
// Usage: node scripts/render_oracle_pdfjs.mjs --jobs <jobs.json> --out <out_dir> [--workers 8] [--force] [--worker]
//
// jobs.json is an array of { kind, id, file, password, first_page, last_page }
// (first_page/last_page are 0-based inclusive, nullable). Output per job:
//   <out_dir>/<kind>/<id>/p<p>.png
//   <out_dir>/<kind>/<id>/done.json  { page_count, pages: { '<p>': {width,height} }, errors: { '<p_or_doc>': 'msg' } }
//
// The parent manages a pool of forked worker processes (isolated so a crash or
// hang on one PDF only kills that worker, which is respawned) with a 25s
// per-job timeout.

import fs from "fs";
import path from "path";
import { fileURLToPath } from "url";
import { fork } from "child_process";

const SCRIPT = fileURLToPath(import.meta.url);
const REPO_ROOT = path.resolve(path.dirname(SCRIPT), "..");
const JOB_TIMEOUT_MS = 25_000;

function parseArgs(argv) {
  const args = {
    jobs: null,
    out: null,
    workers: 8,
    force: false,
    worker: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--jobs") args.jobs = argv[++i];
    else if (a === "--out") args.out = argv[++i];
    else if (a === "--workers") args.workers = parseInt(argv[++i], 10);
    else if (a === "--force") args.force = true;
    else if (a === "--worker") args.worker = true;
    else {
      console.error(`unknown arg: ${a}`);
      process.exit(2);
    }
  }
  if (!args.worker && (!args.jobs || !args.out)) {
    console.error(
      "Usage: node scripts/render_oracle_pdfjs.mjs --jobs <jobs.json> --out <out_dir> [--workers 8] [--force]"
    );
    process.exit(2);
  }
  return args;
}

function jobDir(outDir, job) {
  return path.join(outDir, job.kind, job.id);
}

// ---------------------------------------------------------------- worker mode

async function runWorker() {
  const { createCanvas } = await import("@napi-rs/canvas");
  const { getDocument } = await import("pdfjs-dist/legacy/build/pdf.mjs");

  const renderJob = async (job) => {
    const dir = jobDir(process.env.PDFJS_ORACLE_OUT, job);
    fs.mkdirSync(dir, { recursive: true });

    const done = { page_count: 0, pages: {}, errors: {} };
    const docParams = {
      data: new Uint8Array(fs.readFileSync(job.file)),
      cMapUrl: path.resolve(REPO_ROOT, "node_modules/pdfjs-dist/cmaps") + "/",
      cMapPacked: true,
      standardFontDataUrl:
        path.resolve(REPO_ROOT, "node_modules/pdfjs-dist/standard_fonts") + "/",
      wasmUrl: path.resolve(REPO_ROOT, "node_modules/pdfjs-dist/wasm") + "/",
      iccUrl: path.resolve(REPO_ROOT, "node_modules/pdfjs-dist/iccs") + "/",
      verbosity: 0,
    };
    if (job.password) docParams.password = job.password;

    const loadingTask = getDocument(docParams);
    const doc = await loadingTask.promise;
    try {
      done.page_count = doc.numPages;
      const first = job.first_page ?? 0;
      const last = Math.min(
        job.last_page ?? doc.numPages - 1,
        doc.numPages - 1
      );
      for (let p = first; p <= last; p++) {
        let page;
        try {
          page = await doc.getPage(p + 1); // pdf.js is 1-based
        } catch (err) {
          done.errors[String(p)] = `page_load: ${String(err?.message || err)}`;
          continue;
        }
        try {
          const vp = page.getViewport({ scale: 1.0 });
          const w = Math.max(1, Math.ceil(vp.width));
          const h = Math.max(1, Math.ceil(vp.height));
          if (w > 8192 || h > 8192 || w * h > 25_000_000) {
            done.errors[String(p)] = "oversized_viewport";
            continue;
          }
          const canvas = createCanvas(w, h);
          const ctx = canvas.getContext("2d");
          ctx.fillStyle = "#ffffff";
          ctx.fillRect(0, 0, w, h);
          await page.render({
            canvasContext: ctx,
            viewport: vp,
            background: "rgb(255,255,255)",
          }).promise;
          fs.writeFileSync(path.join(dir, `p${p}.png`), canvas.toBuffer("image/png"));
          done.pages[String(p)] = { width: w, height: h };
        } catch (err) {
          done.errors[String(p)] = `render: ${String(err?.message || err)}`;
        } finally {
          page.cleanup();
        }
      }
    } finally {
      await doc.cleanup().catch(() => {});
      await loadingTask.destroy().catch(() => {});
    }
    fs.writeFileSync(
      path.join(dir, "done.json"),
      JSON.stringify(done, null, 2)
    );
  };

  process.on("message", async (msg) => {
    if (msg.type !== "job") return;
    try {
      await renderJob(msg.job);
      process.send({ type: "done", id: msg.id, ok: true });
    } catch (err) {
      process.send({
        type: "done",
        id: msg.id,
        ok: false,
        error: String(err?.message || err),
      });
    }
  });
}

// ---------------------------------------------------------------- parent mode

function writeFailureDone(outDir, job, message) {
  const dir = jobDir(outDir, job);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(
    path.join(dir, "done.json"),
    JSON.stringify({ page_count: 0, pages: {}, errors: { doc: message } }, null, 2)
  );
}

async function runParent(args) {
  const jobs = JSON.parse(fs.readFileSync(args.jobs, "utf8"));
  const pending = [];
  for (let i = 0; i < jobs.length; i++) {
    const job = jobs[i];
    const donePath = path.join(jobDir(args.out, job), "done.json");
    if (!args.force && fs.existsSync(donePath)) continue;
    pending.push({ id: i, job });
  }
  console.error(
    `${jobs.length} jobs, ${pending.length} to render (${args.workers} workers)`
  );

  let next = 0;
  let failures = 0;
  const respawn = () =>
    fork(SCRIPT, ["--worker"], {
      stdio: ["inherit", "inherit", "inherit", "ipc"],
      env: { ...process.env, PDFJS_ORACLE_OUT: args.out },
    });

  const pump = async () => {
    while (true) {
      const idx = next++;
      if (idx >= pending.length) return;
      const { id, job } = pending[idx];
      const item = `${job.kind}/${job.id}`;

      let worker;
      try {
        worker = respawn();
      } catch (err) {
        failures++;
        console.error(`[fork failed] ${item}: ${err}`);
        writeFailureDone(args.out, job, "timeout_or_crash");
        continue;
      }

      const outcome = await new Promise((resolve) => {
        const timer = setTimeout(() => resolve("timeout"), JOB_TIMEOUT_MS);
        worker.on("message", (msg) => {
          if (msg.type === "done" && msg.id === id) {
            clearTimeout(timer);
            resolve(msg.ok ? "ok" : `error: ${msg.error}`);
          }
        });
        worker.on("exit", (code, signal) => {
          clearTimeout(timer);
          resolve(`exit: ${signal || code}`);
        });
        worker.send({ type: "job", id, job });
      });

      // Kill regardless of outcome (timeout, crash, or normal completion).
      worker.kill();
      if (outcome !== "ok") {
        failures++;
        console.error(`[${outcome}] ${item}`);
        writeFailureDone(args.out, job, "timeout_or_crash");
      }
    }
  };

  await Promise.all(
    Array.from({ length: Math.max(1, Math.min(args.workers, pending.length || 1)) }, pump)
  );
  console.error(`done: ${pending.length - failures} ok, ${failures} failed`);
}

const args = parseArgs(process.argv.slice(2));
if (args.worker) {
  runWorker();
} else {
  runParent(args);
}
