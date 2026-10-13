//! Triage: classify manifest entries by what pdf-x can do with them today.
//!
//! For each selected entry (first N per category, same selection as sync.py):
//! open → authenticate (if password) → page_count → render the configured
//! page range — WITHOUT snapshot comparison — and classify:
//!
//! - ok           → renders, becomes a generated snapshot test
//! - open-fail    → PDFDocument::open / auth / page_count fails
//! - render-fail  → some page in range fails to render (or 0 pages in range)
//!
//! Failures are written to `ignore_pdfx.txt` (`<kind>/<id>  # reason`), which
//! sync.py then filters out. The ignore list is the pdf-x rendering backlog:
//! fix a gap, delete its line, re-run sync.py — the ratchet only tightens.
//!
//! Note: ignored entries are skipped, not re-examined; after fixing a gap,
//! delete its line (or comment it out) and re-run to re-test it.

use std::fs;

use pdf_x_core::core::PDFDocument;
use pdf_x_corpus::Entry;
use pdf_x_corpus::{collect, crate_root, load_ignored};
use pdf_x_device_tinyskia::RenderToImage;

fn triage_entry(entry: &Entry) -> Result<(), String> {
    let bytes = fs::read(&entry.file).map_err(|e| format!("read: {e}"))?;
    let mut doc = PDFDocument::open(bytes).map_err(|e| format!("open: {e}"))?;
    if let Some(password) = &entry.password {
        let authed = doc
            .authenticate_with_password(password.as_bytes())
            .unwrap_or(false);
        if !authed {
            return Err("auth: password rejected".into());
        }
    }
    let count = doc.page_count().map_err(|e| format!("page_count: {e}"))? as usize;
    let (first, last) = entry.range.unwrap_or((Some(0), None));
    let first = first.unwrap_or(0);
    let last = last.unwrap_or(usize::MAX).min(count.saturating_sub(1));
    if first > last || count == 0 {
        return Err("render: 0 pages in range".into());
    }
    for page in first..=last {
        doc.render_page_to_image(page, Some(1.0))
            .map_err(|e| format!("render p{page}: {e}"))?;
    }
    Ok(())
}

fn main() {
    let limit: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(25);

    let ignore_path = crate_root().join("ignore_pdfx.txt");
    let mut ignored = load_ignored();

    let mut fails: Vec<(String, String)> = Vec::new();
    let mut ok_count = 0usize;

    for kind in ["custom", "pdfjs", "pdfbox", "corpus"] {
        for entry in collect(kind, limit, &ignored) {
            let key = format!("{kind}/{}", entry.id);
            match triage_entry(&entry) {
                Ok(()) => {
                    ok_count += 1;
                    ignored.remove(&key);
                    println!("ok       {key}");
                }
                Err(reason) => {
                    ignored.insert(key.clone());
                    println!("FAIL     {key}: {reason}");
                    fails.push((key, reason));
                }
            }
        }
    }

    // Rewrite the ignore list sorted; keep the reason of the current run.
    let mut lines: Vec<String> = ignored.iter().cloned().collect();
    lines.sort();
    let mut text = String::from(
        "# pdf-x corpus backlog: entries that do not open/render yet.\n\
         # Regenerate: cargo run -p pdf-x-corpus --bin triage -- [limit]\n\
         # Fix a gap, delete its line (or re-run triage), then sync.py picks it up.\n",
    );
    for key in lines {
        let reason = fails
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, r)| format!("  # {r}"))
            .unwrap_or_default();
        text.push_str(&format!("{key}{reason}\n"));
    }
    fs::write(&ignore_path, text).expect("write ignore_pdfx.txt");

    println!(
        "\ntriage: {ok_count} ok, {} ignored (of {} examined) → {}",
        fails.len(),
        ok_count + fails.len(),
        ignore_path.display()
    );
}
