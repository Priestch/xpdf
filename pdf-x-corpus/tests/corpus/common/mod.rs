//! Corpus snapshot harness, ported from `hayro/hayro-tests/tests/mod.rs`.
//!
//! Semantics are kept identical to hayro's (cite: hayro-tests README):
//! - Missing snapshot → write it, then panic ("new reference image was
//!   created") so the first run cannot silently pass.
//! - Pixel diff → write a 3-panel diff image (expected | red-marked diff |
//!   actual) into `diffs/`, then panic.
//! - `REPLACE=1` (compile-time env) → overwrite differing snapshots, then
//!   panic ("test was replaced") to force a clean confirming re-run.
//!
//! The only deliberate change vs hayro: the render engine is pdf-x
//! (`PDFDocument` + tiny-skia device) instead of hayro's interpreter.

use std::cmp::max;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use image::{Rgba, RgbaImage, load_from_memory};
use pdf_x_core::core::PDFDocument;
use pdf_x_device_tinyskia::RenderToImage;

pub(crate) const REPLACE: Option<&str> = option_env!("REPLACE");

fn workspace_path() -> PathBuf {
    // tests/corpus/common/mod.rs → crate root.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Wipe `diffs/` once per test binary, not per check_render call: cargo runs
/// tests in parallel threads, and hayro's per-call wipe lets later tests erase
/// the panels of earlier failures (verified with a planted color bug).
static DIFFS_WIPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn diffs_path() -> PathBuf {
    let path = workspace_path().join("diffs");
    if !DIFFS_WIPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let _ = std::fs::remove_dir_all(&path);
        let _ = std::fs::create_dir_all(&path);
    } else {
        let _ = std::fs::create_dir_all(&path);
    }
    path
}

fn render_snapshots_path() -> PathBuf {
    workspace_path().join("snapshots").join("render")
}

/// Decode RGBA pixels to a PNG in memory (hayro's `into_png` equivalent).
fn rgba_to_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let img = RgbaImage::from_raw(w, h, rgba.to_vec())
        .unwrap_or_else(|| panic!("pixel buffer {w}x{h} does not match data length"));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .expect("PNG encode");
    buf.into_inner()
}

pub fn check_render(name: &str, snapshot_path: PathBuf, document: Vec<Vec<u8>>) {
    // Snapshot subdirectory per corpus kind, matching the test-name prefixes
    // emitted by sync.py (hayro does the same).
    let refs_path = if name.starts_with("pdfjs_") {
        snapshot_path.join("pdfjs")
    } else if name.starts_with("pdfbox_") {
        snapshot_path.join("pdfbox")
    } else if name.starts_with("corpus_") {
        snapshot_path.join("corpus")
    } else {
        snapshot_path.join("custom")
    };
    let _ = std::fs::create_dir_all(&refs_path);

    let snapshot_name = ["pdfjs_", "pdfbox_", "corpus_"]
        .iter()
        .find_map(|p| name.strip_prefix(p))
        .unwrap_or(name);

    let mut ref_created = false;
    let mut test_replaced = false;
    let mut failed = false;
    let diffs = diffs_path();

    let mut check_single = |page_png: &[u8], page_num: usize| {
        let suffix = if document.len() == 1 {
            format!("{snapshot_name}.png")
        } else {
            format!("{snapshot_name}_p{page_num}.png")
        };
        let ref_path = refs_path.join(&suffix);

        if !ref_path.exists() {
            std::fs::write(&ref_path, page_png).expect("write snapshot");
            ref_created = true;
            return;
        }

        let reference = load_from_memory(&std::fs::read(&ref_path).unwrap())
            .unwrap()
            .into_rgba8();
        let actual = load_from_memory(page_png).unwrap().into_rgba8();

        let (diff_image, pixel_diff) = get_diff(&reference, &actual);
        if pixel_diff > 0 {
            failed = true;
            diff_image
                .save_with_format(diffs.join(&suffix), image::ImageFormat::Png)
                .unwrap();
            if REPLACE.is_some() {
                std::fs::write(&ref_path, page_png).unwrap();
                test_replaced = true;
            }
            eprintln!("pixel diff was {pixel_diff}");
        }
    };

    if document.is_empty() {
        panic!("empty document");
    }
    for (index, page) in document.iter().enumerate() {
        check_single(page, index);
    }

    if test_replaced {
        panic!("test was replaced");
    } else if failed {
        panic!("at least one page had a pixel diff");
    }
    if ref_created {
        panic!("new reference image was created");
    }
}

fn parse_range(range_str: &str) -> Option<RangeInclusive<usize>> {
    if range_str.contains("..=") {
        let parts: Vec<&str> = range_str.split("..=").collect();
        if parts.len() == 2 {
            if parts[0].is_empty() {
                if let Ok(end) = parts[1].parse::<usize>() {
                    return Some(0..=end);
                }
            } else if let (Ok(start), Ok(end)) =
                (parts[0].parse::<usize>(), parts[1].parse::<usize>())
            {
                return Some(start..=end);
            }
        }
    } else if let Some(start_str) = range_str.strip_suffix("..")
        && let Ok(start) = start_str.parse::<usize>()
    {
        return Some(start..=usize::MAX);
    }
    None
}

pub fn run_render_test(name: &str, file_path: &str, range_str: Option<&str>) {
    run_render_test_with_password(name, file_path, range_str, "");
}

pub fn run_render_test_with_password(
    name: &str,
    file_path: &str,
    range_str: Option<&str>,
    password: &str,
) {
    let full = workspace_path().join(file_path);
    let bytes = std::fs::read(&full).unwrap_or_else(|e| panic!("read {}: {e}", full.display()));

    let mut doc = PDFDocument::open(bytes).unwrap_or_else(|e| panic!("open {name}: {e}"));
    if !password.is_empty() {
        let authed = doc
            .authenticate_with_password(password.as_bytes())
            .unwrap_or(false);
        assert!(authed, "{name}: password authentication failed");
    }

    let count = doc
        .page_count()
        .unwrap_or_else(|e| panic!("{name}: page_count: {e}")) as usize;
    let range = range_str.and_then(parse_range).unwrap_or(0..=usize::MAX);

    let document: Vec<Vec<u8>> = (0..count)
        .filter(|p| range.contains(p))
        .map(|page| {
            let (w, h, rgba) = doc
                .render_page_to_image(page, Some(1.0))
                .unwrap_or_else(|e| panic!("{name} p{page}: render: {e}"));
            rgba_to_png(w, h, &rgba)
        })
        .collect();

    check_render(name, render_snapshots_path(), document);
}

/// 3-panel diff image (expected | red-marked diff | actual), ported verbatim
/// from hayro-tests `get_diff`.
pub fn get_diff(expected_image: &RgbaImage, actual_image: &RgbaImage) -> (RgbaImage, u32) {
    let width = max(expected_image.width(), actual_image.width());
    let height = max(expected_image.height(), actual_image.height());

    let mut diff_image = RgbaImage::new(width * 3, height);
    let mut pixel_diff = 0;

    for x in 0..width {
        for y in 0..height {
            let actual_pixel = actual_image.get_pixel_checked(x, y);
            let expected_pixel = expected_image.get_pixel_checked(x, y);

            match (actual_pixel, expected_pixel) {
                (Some(actual), Some(expected)) => {
                    diff_image.put_pixel(x, y, *expected);
                    diff_image.put_pixel(x + 2 * width, y, *actual);
                    if is_pix_diff(expected, actual) {
                        pixel_diff += 1;
                        diff_image.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                    } else {
                        diff_image.put_pixel(x + width, y, Rgba([0, 0, 0, 255]));
                    }
                }
                (Some(actual), None) => {
                    pixel_diff += 1;
                    diff_image.put_pixel(x + 2 * width, y, *actual);
                    diff_image.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
                (None, Some(expected)) => {
                    pixel_diff += 1;
                    diff_image.put_pixel(x, y, *expected);
                    diff_image.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
                _ => {
                    pixel_diff += 1;
                    diff_image.put_pixel(x, y, Rgba([255, 0, 0, 255]));
                    diff_image.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
            }
        }
    }

    (diff_image, pixel_diff)
}

fn is_pix_diff(pixel1: &Rgba<u8>, pixel2: &Rgba<u8>) -> bool {
    if pixel1.0[3] == 0 && pixel2.0[3] == 0 {
        return false;
    }
    pixel1.0[0] != pixel2.0[0]
        || pixel1.0[1] != pixel2.0[1]
        || pixel1.0[2] != pixel2.0[2]
        || pixel1.0[3] != pixel2.0[3]
}

// Determinism note: pdf-x renders non-embedded standard-14 fonts from the
// bundled Foxit Base-14 programs (tiny-skia + ttf-parser/skrifa, no system
// font scanning), so snapshots are deterministic run-to-run on a given host —
// same caveat as `pdf-x-core/tests/render_golden.rs`. Setting
// `PDFX_LIBERATION_FONTS_DIR` re-pins substituted-font metrics to Liberation
// TTFs (e.g. `hayro/hayro-tests/assets`) if pixel-exact parity with a fixed
// font set is desired.
