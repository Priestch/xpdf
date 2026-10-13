#!/usr/bin/env python3
"""Corpus sync for pdf-x-corpus — ported from hayro/hayro-tests/sync.py.

Downloads corpus PDFs from hayro-assets.dev, copies local-file entries from
the hayro checkout, and generates `tests/corpus/generated.rs` with one #[test]
per entry.

Differences from the hayro original:
- stdlib only (urllib; honors http_proxy/https_proxy env vars).
- `--limit N`: take only the first N non-ignored entries per category
  (pilot mode). Omit / `--limit 0` for everything.
- Reads `ignore_pdfx.txt` (one id per line, `#` comments) and skips those —
  the pdf-x backlog of files that do not open/render yet. Triage with
  `cargo run --bin triage` regenerates that list.

Usage: python3 sync.py [--limit 25]
"""

import argparse
import json
import shutil
import sys
import urllib.request
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
DOWNLOADS_DIR = SCRIPT_DIR / "downloads"
LOCAL_PDFS_DIR = SCRIPT_DIR / "pdfs"
OUTPUT_FILE = SCRIPT_DIR / "tests" / "corpus" / "generated.rs"
# Committed hayro checkout supplies entries with a local `file` path.
HAYRO_TESTS_DIR = SCRIPT_DIR.parent / "hayro" / "hayro-tests"

MANIFESTS = [
    ("custom", SCRIPT_DIR / "manifest_custom.json", False),
    ("pdfjs", SCRIPT_DIR / "manifest_pdfjs.json", True),
    ("pdfbox", SCRIPT_DIR / "manifest_pdfbox.json", True),
    ("corpus", SCRIPT_DIR / "manifest_corpus.json", True),
]

REMOTE_SOURCES = {
    "custom": "https://hayro-assets.dev/custom/",
    "pdfjs": "https://hayro-assets.dev/pdfjs/",
    "pdfbox": "https://hayro-assets.dev/pdfbox/",
    "corpus": "https://hayro-assets.dev/corpus/",
}

IGNORE_FILE = SCRIPT_DIR / "ignore_pdfx.txt"


def load_ignored() -> set[str]:
    if not IGNORE_FILE.exists():
        return set()
    ids = set()
    for line in IGNORE_FILE.read_text().splitlines():
        line = line.split("#", 1)[0].strip()
        if line:
            ids.add(line)
    return ids


def load_manifest(path: Path, assume_link: bool) -> list[dict]:
    if not path.exists():
        return []
    entries = []
    for item in json.loads(path.read_text()):
        if isinstance(item, str):
            entries.append({"id": item, "link": assume_link})
        else:
            entry = dict(item)
            entry.setdefault("link", assume_link)
            entries.append(entry)
    return entries


def download_pdf(entry_id: str, url: str, kind: str) -> tuple[bool, str]:
    target_dir = DOWNLOADS_DIR / kind
    target_dir.mkdir(parents=True, exist_ok=True)
    destination = target_dir / f"{entry_id}.pdf"
    if destination.exists():
        return True, "cached"
    try:
        # Cloudflare fronts hayro-assets.dev and 403s the default
        # Python-urllib User-Agent; send a plain curl-style one.
        request = urllib.request.Request(url, headers={"User-Agent": "curl/8.5.0"})
        with urllib.request.urlopen(request, timeout=60) as response:
            destination.write_bytes(response.read())
    except Exception as exc:  # noqa: BLE001 — report any download failure
        if destination.exists():
            destination.unlink()
        return False, str(exc)
    return True, "downloaded"


def copy_local_file(file_field: str, kind: str) -> tuple[bool, str]:
    source = HAYRO_TESTS_DIR / file_field
    if not source.exists():
        return False, f"missing local file {source}"
    # Custom entries already carry their subdir in `file` ("pdfs/custom/x.pdf");
    # the other kinds keep a flat name and get one here.
    destination = LOCAL_PDFS_DIR / file_field.replace("pdfs/", "") if kind == "custom" else LOCAL_PDFS_DIR / kind / source.name
    destination.parent.mkdir(parents=True, exist_ok=True)
    if not destination.exists():
        shutil.copyfile(source, destination)
    return True, str(destination)


def build_test(entry: dict, kind: str) -> str:
    entry_id = entry["id"]
    first_page = entry.get("first_page")
    last_page = entry.get("last_page")

    if first_page is not None and last_page is not None:
        length = f'Some("{first_page}..={last_page}")'
    elif first_page is not None:
        length = f'Some("{first_page}..")'
    elif last_page is not None:
        length = f'Some("..={last_page}")'
    else:
        length = "None"

    func_stub = entry_id.replace("-", "_").replace(".", "_")
    func_name = f"{kind}_{func_stub}" if kind != "custom" else func_stub

    if entry.get("link"):
        file_path = f"downloads/{kind}/{entry_id}.pdf"
    elif kind == "custom":
        # `file` is already a "pdfs/custom/..." path.
        file_path = entry.get("file", "")
    else:
        file_path = f"pdfs/{kind}/{Path(entry.get('file', '')).name}"

    password = entry.get("password")
    if password:
        return (
            f'#[test] fn {func_name}() {{ run_render_test_with_password('
            f'"{func_name}", "{file_path}", {length}, "{password}"); }}'
        )
    return f'#[test] fn {func_name}() {{ run_render_test("{func_name}", "{file_path}", {length}); }}'


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--limit", type=int, default=25, help="first N non-ignored entries per category; 0 = all")
    args = parser.parse_args()

    ignored = load_ignored()
    DOWNLOADS_DIR.mkdir(exist_ok=True)

    rust_functions: list[str] = []
    failures: list[tuple[str, str]] = []
    counters = {}

    for kind, path, assume_link in MANIFESTS:
        entries = load_manifest(path, assume_link)
        taken = 0
        skipped_ignored = 0
        for entry in entries:
            if entry.get("ignore"):
                continue
            if f"{kind}/{entry['id']}" in ignored:
                skipped_ignored += 1
                continue
            if args.limit and taken >= args.limit:
                break

            if entry.get("link"):
                url = f"{REMOTE_SOURCES[kind]}{entry['id']}.pdf"
                ok, detail = download_pdf(entry["id"], url, kind)
                if not ok:
                    failures.append((entry["id"], detail))
                    continue
            else:
                ok, detail = copy_local_file(entry.get("file", ""), kind)
                if not ok:
                    failures.append((entry["id"], detail))
                    continue

            rust_functions.append(build_test(entry, kind))
            taken += 1
        counters[kind] = (taken, skipped_ignored, len(entries))

    if rust_functions:
        # Corpus ids keep their original CamelCase names (hayro does the same).
        imports = ["run_render_test"]
        if any("run_render_test_with_password" in f for f in rust_functions):
            imports.append("run_render_test_with_password")
        header = (
            "//! Generated by sync.py — do not edit by hand.\n"
            "#![allow(non_snake_case)]\n"
            "use crate::common::{" + ", ".join(imports) + "};\n\n"
        )
        OUTPUT_FILE.write_text(header + "\n".join(rust_functions) + "\n")

    for kind, (taken, skipped, total) in counters.items():
        print(f"{kind}: {taken} tests generated ({skipped} ignored, {total} in manifest)")
    if rust_functions:
        print(f"wrote {len(rust_functions)} tests to {OUTPUT_FILE}")
    else:
        print("no tests generated")

    if failures:
        print("Failed downloads/copies:")
        for entry_id, message in failures:
            print(f"- {entry_id}: {message}")
        sys.exit(1)


if __name__ == "__main__":
    main()
