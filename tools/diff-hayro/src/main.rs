//! Cross-engine differential audit: render every selected corpus entry with
//! BOTH pdf-x and hayro, then compare page-by-page with pdfium image_diff-style
//! metrics (max per-channel delta + share of pixels differing), because
//! pixel-exact equality across render engines is not achievable (font
//! rasterization, anti-aliasing, color management all differ — pdfium itself
//! only compares its own goldens fuzzily, with thresholds and per-platform
//! fallback suffixes).
//!
//! Output:
//! - console + `pdf-x-corpus/diffs-hayro/report.txt`: one line per page with
//!   metrics
//! - `pdf-x-corpus/diffs/hayro/<entry>[_pN].png`: 3-panel diff (hayro |
//!   red-marked diff | pdf-x) for pages whose "significant" pixel share
//!   (channel delta > 16) reaches the threshold — the ones worth human review.
//!
//! This is an audit/ratchet tool, NOT a CI gate: the committed regression net
//! is the snapshot suite (`cargo test -p pdf-x-corpus`). Expect a nonzero
//! baseline of minor diffs everywhere; the value is the long tail of
//! large-divergence pages, which usually point at real pdf-x bugs.
//!
//! Font parity: both engines are pinned to the Liberation TTFs from
//! `hayro/hayro-tests/assets` (pdf-x via `PDFX_LIBERATION_FONTS_DIR`,
//! defaulted here if unset; hayro via the same resolver hayro-tests uses).

use std::collections::HashSet;
use std::fs;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::Arc;

use hayro::{FontData, FontQuery, InterpreterSettings, Pdf, StandardFont};
use image::{Rgba, RgbaImage};
use pdf_x_core::core::PDFDocument;
use pdf_x_device_tinyskia::RenderToImage;
use pdf_x_corpus::{collect, load_ignored, Entry};

/// Channel delta above which a pixel counts as "significantly" different
/// (pdfium image_diff's default perceptual slack, testing/image_diff).
const SIGNIFICANT_DELTA: u8 = 16;

fn corpus_root() -> PathBuf {
    pdf_x_corpus::crate_root()
}

fn hayro_tests_assets() -> PathBuf {
    pdf_x_corpus::hayro_tests_dir().join("assets")
}

struct PageMetrics {
    max_delta: u8,
    diff_pixels: u64,
    sig_pixels: u64,
    total: u64,
}

impl PageMetrics {
    fn diff_pct(&self) -> f64 {
        100.0 * self.diff_pixels as f64 / self.total as f64
    }
    fn sig_pct(&self) -> f64 {
        100.0 * self.sig_pixels as f64 / self.total as f64
    }
}

/// Liberation/Foxit file per standard font — mirrors hayro-tests'
/// `get_standard` so both engines substitute the same font programs.
fn standard_font_file(font: &StandardFont) -> &'static str {
    match font {
        StandardFont::Helvetica => "LiberationSans-Regular.ttf",
        StandardFont::HelveticaBold => "LiberationSans-Bold.ttf",
        StandardFont::HelveticaOblique => "LiberationSans-Italic.ttf",
        StandardFont::HelveticaBoldOblique => "LiberationSans-BoldItalic.ttf",
        StandardFont::Courier => "LiberationMono-Regular.ttf",
        StandardFont::CourierBold => "LiberationMono-Bold.ttf",
        StandardFont::CourierOblique => "LiberationMono-Italic.ttf",
        StandardFont::CourierBoldOblique => "LiberationMono-BoldItalic.ttf",
        StandardFont::TimesRoman => "LiberationSerif-Regular.ttf",
        StandardFont::TimesBold => "LiberationSerif-Bold.ttf",
        StandardFont::TimesItalic => "LiberationSerif-Italic.ttf",
        StandardFont::TimesBoldItalic => "LiberationSerif-BoldItalic.ttf",
        StandardFont::ZapfDingBats => "FoxitDingbats.pfb",
        StandardFont::Symbol => "FoxitSymbol.pfb",
    }
}

fn read_font(assets: &PathBuf, file: &str) -> Option<FontData> {
    // Foxit Type1 programs live in hayro-interpret's assets, not hayro-tests'.
    let path = if file.starts_with("Foxit") {
        assets.parent()?.join("hayro-interpret").join("assets").join(file)
    } else {
        assets.join(file)
    };
    let data: FontData = Arc::new(fs::read(path).ok()?);
    Some(data)
}

fn interpreter_settings(assets: &PathBuf) -> InterpreterSettings {
    let assets = assets.clone();
    InterpreterSettings {
        font_resolver: Arc::new(move |query| {
            let standard = match query {
                FontQuery::Standard(s) => s.clone(),
                FontQuery::Fallback(f) => f.pick_standard_font(),
            };
            read_font(&assets, standard_font_file(&standard)).map(|data| (data, 0))
        }),
        ..Default::default()
    }
}

fn entry_range(entry: &Entry, count: usize) -> RangeInclusive<usize> {
    let (first, last) = entry.range.clone().unwrap_or((Some(0), None));
    let first = first.unwrap_or(0);
    let last = last.unwrap_or(usize::MAX).min(count.saturating_sub(1));
    first..=last.max(first)
}

fn render_pdfx(entry: &Entry) -> Result<Vec<RgbaImage>, String> {
    let bytes = fs::read(&entry.file).map_err(|e| format!("read: {e}"))?;
    let mut doc = PDFDocument::open(bytes).map_err(|e| format!("open: {e:?}"))?;
    if let Some(password) = &entry.password {
        let authed = doc
            .authenticate_with_password(password.as_bytes())
            .unwrap_or(false);
        if !authed {
            return Err("auth: password rejected".into());
        }
    }
    let count = doc.page_count().map_err(|e| format!("page_count: {e}"))? as usize;
    let range = entry_range(entry, count);
    if count == 0 || range.is_empty() {
        return Err("0 pages in range".into());
    }
    let mut pages = Vec::new();
    for page in range {
        let (w, h, rgba) = doc
            .render_page_to_image(page, Some(1.0))
            .map_err(|e| format!("render p{page}: {e}"))?;
        pages.push(
            RgbaImage::from_raw(w, h, rgba)
                .unwrap_or_else(|| panic!("pixel buffer {w}x{h} does not match data length")),
        );
    }
    Ok(pages)
}

fn render_hayro(entry: &Entry, settings: &InterpreterSettings) -> Result<Vec<RgbaImage>, String> {
    let bytes = fs::read(&entry.file).map_err(|e| format!("read: {e}"))?;
    let pdf = Pdf::new_with_password(
        Arc::new(bytes),
        entry.password.as_deref().unwrap_or(""),
    )
    .map_err(|e| format!("open: {e:?}"))?;
    let count = pdf.pages().len();
    let range = entry_range(entry, count);
    let pixmaps = hayro::render_pdf(&pdf, 1.0, settings.clone(), Some(range))
        .ok_or_else(|| "render: no output".to_string())?;
    let mut pages = Vec::new();
    for (idx, pixmap) in pixmaps.into_iter().enumerate() {
        let png = pixmap
            .into_png()
            .map_err(|e| format!("png encode p{idx}: {e}"))?;
        let img = image::load_from_memory(&png)
            .map_err(|e| format!("png decode p{idx}: {e}"))?
            .into_rgba8();
        pages.push(img);
    }
    Ok(pages)
}

fn compare_pages(expected: &RgbaImage, actual: &RgbaImage) -> PageMetrics {
    // Compare over the intersection only: pdf-x rounds raster dims up
    // (`ceil`, like pdf.js at the display layer) while hayro rounds down
    // (`floor`), so a ±1px edge is a convention difference, not content —
    // larger size mismatches are still reported per page in the report.
    let width = expected.width().min(actual.width());
    let height = expected.height().min(actual.height());
    let mut metrics = PageMetrics { max_delta: 0, diff_pixels: 0, sig_pixels: 0, total: 0 };
    for y in 0..height {
        for x in 0..width {
            let a = actual.get_pixel(x, y);
            let e = expected.get_pixel(x, y);
            metrics.total += 1;
            if a.0 == e.0 {
                continue;
            }
            let delta = (0..4).map(|i| a.0[i].abs_diff(e.0[i])).max().unwrap_or(0);
            metrics.max_delta = metrics.max_delta.max(delta);
            metrics.diff_pixels += 1;
            if delta > SIGNIFICANT_DELTA {
                metrics.sig_pixels += 1;
            }
        }
    }
    metrics
}

/// 3-panel diff image (hayro expected | red-marked diff | pdf-x actual),
/// same composition as the snapshot harness's `get_diff`.
fn diff_panel(expected: &RgbaImage, actual: &RgbaImage) -> RgbaImage {
    let width = expected.width().max(actual.width());
    let height = expected.height().max(actual.height());
    let mut out = RgbaImage::new(width * 3, height);
    for y in 0..height {
        for x in 0..width {
            match (expected.get_pixel_checked(x, y), actual.get_pixel_checked(x, y)) {
                (Some(e), Some(a)) => {
                    out.put_pixel(x, y, *e);
                    out.put_pixel(x + 2 * width, y, *a);
                    let mark = if e.0 == a.0 { [0, 0, 0, 255] } else { [255, 0, 0, 255] };
                    out.put_pixel(x + width, y, Rgba(mark));
                }
                (None, Some(a)) => {
                    out.put_pixel(x + 2 * width, y, *a);
                    out.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
                (Some(e), None) => {
                    out.put_pixel(x, y, *e);
                    out.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
                (None, None) => {
                    out.put_pixel(x, y, Rgba([255, 0, 0, 255]));
                    out.put_pixel(x + width, y, Rgba([255, 0, 0, 255]));
                }
            }
        }
    }
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    let limit: usize = args.next().and_then(|a| a.parse().ok()).unwrap_or(25);
    let threshold: f64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(0.5);

    let assets = hayro_tests_assets();
    if !assets.exists() {
        eprintln!("hayro-tests assets not found at {}", assets.display());
        std::process::exit(1);
    }
    // Pin pdf-x's substituted-font metrics to the same Liberation set hayro
    // uses (must happen before the first render; the device caches it once).
    if std::env::var("PDFX_LIBERATION_FONTS_DIR").is_err() {
        std::env::set_var("PDFX_LIBERATION_FONTS_DIR", &assets);
    }
    let settings = interpreter_settings(&assets);

    let ignored: HashSet<String> = load_ignored();
    // NOT under `diffs/`: the snapshot suite wipes that directory at the start
    // of a run (hayro semantics), which would race this tool's output.
    let out_dir = corpus_root().join("diffs-hayro");
    let diffs_dir = out_dir.clone();
    let _ = fs::create_dir_all(&diffs_dir);
    let mut report = String::from(
        "# pdf-x vs hayro differential audit\n\
         # per page: max channel delta | % pixels differing | % pixels with delta>16\n",
    );

    let (mut pages_total, mut identical, mut minor, mut significant, mut size_mismatch) =
        (0u64, 0u64, 0u64, 0u64, 0u64);

    for kind in ["custom", "pdfjs", "pdfbox", "corpus"] {
        for entry in collect(kind, limit, &ignored) {
            let (pdfx, hay) = match (render_pdfx(&entry), render_hayro(&entry, &settings)) {
                (Ok(p), Ok(h)) => (p, h),
                (Err(e), _) | (_, Err(e)) => {
                    report.push_str(&format!("{kind}/{}: engine-fail: {e}\n", entry.id));
                    continue;
                }
            };
            if pdfx.len() != hay.len() {
                report.push_str(&format!(
                    "{kind}/{}: page-count mismatch (pdf-x {} vs hayro {})\n",
                    entry.id,
                    pdfx.len(),
                    hay.len()
                ));
            }
            for (idx, (h, p)) in hay.iter().zip(pdfx.iter()).enumerate() {
                pages_total += 1;
                let (hw, hh) = h.dimensions();
                let (pw, ph) = p.dimensions();
                let size_note = if hw.abs_diff(pw) > 1 || hh.abs_diff(ph) > 1 {
                    size_mismatch += 1;
                    format!(" size {hw}x{hh} vs {pw}x{ph}")
                } else {
                    String::new()
                };
                let m = compare_pages(h, p);
                report.push_str(&format!(
                    "{kind}/{} p{idx}: max_delta={} diff={:.2}% sig={:.2}%{}\n",
                    entry.id,
                    m.max_delta,
                    m.diff_pct(),
                    m.sig_pct(),
                    size_note
                ));
                if m.sig_pct() >= threshold {
                    significant += 1;
                    let suffix = if hay.len() == 1 { String::new() } else { format!("_p{idx}") };
                    let panel = diff_panel(h, p);
                    panel
                        .save_with_format(
                            diffs_dir.join(format!("{}{suffix}.png", entry.id)),
                            image::ImageFormat::Png,
                        )
                        .expect("write diff panel");
                    println!("SIGNIFICANT {kind}/{} p{idx}: sig={:.2}%", entry.id, m.sig_pct());
                } else if m.diff_pixels == 0 {
                    identical += 1;
                } else {
                    minor += 1;
                }
            }
        }
    }

    report.push_str(&format!(
        "\nsummary: {pages_total} pages compared, {identical} identical, \
         {minor} minor (sig<{threshold}%), {significant} significant (>={threshold}%), \
         {size_mismatch} size-mismatched\n\
         panels for significant pages: {}\n",
        diffs_dir.display()
    ));
    fs::write(out_dir.join("report.txt"), &report)
        .expect("write report.txt");
    println!("{identical} identical, {minor} minor, {significant} significant, {size_mismatch} size-mismatched (of {pages_total} pages)");
}
