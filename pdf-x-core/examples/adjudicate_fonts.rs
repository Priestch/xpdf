//! Golden-churn adjudicator for the font-cache-identity fix.
//!
//! ```text
//! adjudicate_fonts <file.pdf> [scale] [page-range]
//! ```
//!
//! `page-range` follows the corpus-test syntax (`..=N`, `A..=B`, `A..`); it
//! limits BOTH the shared pass and the fresh comparisons to those pages, so a
//! slow multi-hundred-page file can be adjudicated over just the pages its
//! golden covers.
//!
//! For every page in range, compares a render through ONE shared document (the
//! corpus-harness path: serial, persistent keyed font cache) against a render
//! from a FRESH document opened just for that page (zero cross-page state).
//! Equality on every page means the new output carries no cross-page state —
//! the correctness argument for regenerating goldens that were pinned by the
//! old name-keyed cache (page 1's font leaking into page 2).
use pdf_x_core::core::PDFDocument;
use pdf_x_device_tinyskia::RenderToImage;
use std::env;
use std::fs;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: adjudicate_fonts <file.pdf> [scale] [page-range]");
        std::process::exit(2);
    }
    let path = &args[1];
    let scale: f32 = args.get(2).map(|s| s.parse().unwrap_or(1.0)).unwrap_or(1.0);
    let range: std::ops::RangeInclusive<usize> =
        parse_range(args.get(3).map(String::as_str).unwrap_or(".."));
    let data = fs::read(path).expect("read pdf");

    let n = {
        let mut doc = PDFDocument::open(data.clone()).expect("open");
        doc.page_count().expect("page count") as usize
    };
    let pages: Vec<usize> = (0..n).filter(|p| range.contains(p)).collect();

    // Shared-document serial pass, ONCE, in page order (same sequential
    // state the corpus harness builds up).
    let mut shared = PDFDocument::open(data.clone()).expect("open");
    let shared_pages: Vec<_> = pages
        .iter()
        .map(|&i| shared.render_page_to_image(i, Some(scale)))
        .collect();

    let mut bad = 0usize;
    for (slot, &p) in pages.iter().enumerate() {
        // Fresh-document render of the same page.
        let mut fresh = PDFDocument::open(data.clone()).expect("open");
        let fresh_p = fresh.render_page_to_image(p, Some(scale));

        match (&shared_pages[slot], &fresh_p) {
            (Ok((w1, h1, d1)), Ok((w2, h2, d2))) => {
                if w1 != w2 || h1 != h2 || d1 != d2 {
                    bad += 1;
                    eprintln!(
                        "DIFF page {}: {}x{} vs {}x{} (bytes {} vs {})",
                        p + 1,
                        w1,
                        h1,
                        w2,
                        h2,
                        d1.len(),
                        d2.len()
                    );
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                bad += 1;
                eprintln!("ERROR page {}: {e}", p + 1);
            }
        }
    }
    if bad > 0 {
        eprintln!("{bad}/{} pages carry cross-page state", pages.len());
        std::process::exit(1);
    }
    println!(
        "{path}: {}/{} pages state-free (shared == fresh)",
        pages.len(),
        pages.len()
    );
}

/// Corpus-test range syntax: `..=N`, `A..=B`, `A..` (defaults to all pages).
fn parse_range(s: &str) -> std::ops::RangeInclusive<usize> {
    if s == ".." {
        return 0..=usize::MAX;
    }
    if let Some((start, end)) = s.split_once("..=") {
        let start = if start.is_empty() {
            0
        } else {
            start.parse().expect("range start")
        };
        let end = end.parse::<usize>().unwrap_or(usize::MAX);
        return start..=end;
    }
    if let Some(start) = s.strip_suffix("..") {
        if start.is_empty() {
            return 0..=usize::MAX;
        }
        return start.parse().expect("range start")..=usize::MAX;
    }
    0..=usize::MAX
}
