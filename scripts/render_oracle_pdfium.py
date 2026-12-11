#!/usr/bin/env python3
"""Render oracle: PDFium (pypdfium2 + Pillow) PNG baseline generator.

Usage:
    /home/gaopeng/Enter/docex/.venv/bin/python scripts/render_oracle_pdfium.py \
        --jobs <jobs.json> --out <out_dir> [--workers 8] [--force]

jobs.json is an array of { kind, id, file, password, first_page, last_page }
(first_page/last_page are 0-based inclusive, nullable). Output per job:
    <out_dir>/<kind>/<id>/p<p>.png
    <out_dir>/<kind>/<id>/done.json  { page_count, pages, errors }

Each job runs in a `--worker-one <job_json>` subprocess with a 25s timeout, so
a C++ segfault or hang in pdfium only affects that job and is recorded as
errors: { doc: "timeout_or_crash" } in done.json.
"""
import argparse
import json
import math
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

SCRIPT = os.path.abspath(__file__)
JOB_TIMEOUT_S = 25


def job_dir(out_dir, job):
    return os.path.join(out_dir, job["kind"], job["id"])


def write_failure_done(out_dir, job, message):
    d = job_dir(out_dir, job)
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, "done.json"), "w") as f:
        json.dump({"page_count": 0, "pages": {}, "errors": {"doc": message}}, f, indent=2)


def render_one(job, out_dir):
    import pypdfium2 as pdfium

    d = job_dir(out_dir, job)
    os.makedirs(d, exist_ok=True)
    done = {"page_count": 0, "pages": {}, "errors": {}}

    doc = pdfium.PdfDocument(job["file"], password=job.get("password"))
    try:
        done["page_count"] = len(doc)
        first = job.get("first_page") or 0
        last = min(job.get("last_page") if job.get("last_page") is not None else len(doc) - 1,
                   len(doc) - 1)
        for p in range(first, last + 1):
            try:
                page = doc[p]
            except Exception as exc:
                done["errors"][str(p)] = f"page_load: {exc}"
                continue
            try:
                pw, ph = page.get_size()
                w = max(1, math.ceil(pw))
                h = max(1, math.ceil(ph))
                if w > 8192 or h > 8192 or w * h > 25_000_000:
                    done["errors"][str(p)] = "oversized_viewport"
                    continue
                bmp = page.render(scale=1.0, may_draw_forms=True)
                try:
                    img = bmp.to_pil().convert("RGB")
                    img.save(os.path.join(d, f"p{p}.png"))
                    done["pages"][str(p)] = {"width": img.width, "height": img.height}
                finally:
                    bmp.close()
            except Exception as exc:
                done["errors"][str(p)] = f"render: {exc}"
            finally:
                page.close()
    finally:
        doc.close()

    with open(os.path.join(d, "done.json"), "w") as f:
        json.dump(done, f, indent=2)


def run_job(job, out_dir):
    """Run one job in an isolated subprocess; record crash/timeout in done.json."""
    item = f"{job['kind']}/{job['id']}"
    try:
        r = subprocess.run(
            [sys.executable, SCRIPT, "--worker-one", json.dumps(job), "--out", out_dir],
            capture_output=True,
            timeout=JOB_TIMEOUT_S,
        )
        if r.returncode != 0:
            sys.stderr.write(f"[pdfium rc={r.returncode}] {item}: "
                             f"{r.stderr.decode('utf-8', 'replace')[:300]}\n")
            write_failure_done(out_dir, job, "timeout_or_crash")
            return False
    except subprocess.TimeoutExpired:
        sys.stderr.write(f"[pdfium timeout] {item}\n")
        write_failure_done(out_dir, job, "timeout_or_crash")
        return False
    return True


def main():
    ap = argparse.ArgumentParser(description="Render oracle: PDFium PNG baselines.")
    ap.add_argument("--jobs", required=False)
    ap.add_argument("--out", required=False)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--worker-one", help=argparse.SUPPRESS)
    args = ap.parse_args()

    if args.worker_one:
        render_one(json.loads(args.worker_one), args.out)
        return

    if not args.jobs or not args.out:
        ap.error("--jobs and --out are required")

    with open(args.jobs) as f:
        jobs = json.load(f)

    pending = []
    for job in jobs:
        if not args.force and os.path.exists(os.path.join(job_dir(args.out, job), "done.json")):
            continue
        pending.append(job)
    print(f"{len(jobs)} jobs, {len(pending)} to render ({args.workers} workers)",
          file=sys.stderr)

    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        results = list(pool.map(lambda j: run_job(j, args.out), pending))

    ok = sum(results)
    print(f"done: {ok} ok, {len(results) - ok} failed", file=sys.stderr)


if __name__ == "__main__":
    main()
