//! PDFium-primary 4-oracle consensus render audit over the pdf-x-corpus corpus.
//!
//! For every corpus page, render live with pdf-x and compare against cached
//! oracle renders (PDFium / pdf.js / hayro PNGs under
//! `pdf-x-corpus/oracle-cache/<engine>/…`) using shift-tolerant metrics
//! (`metrics`) and PDFium-primary consensus arbitration (`consensus`).
//!
//! Outputs, all under `pdf-x-corpus/audit-out/`:
//! - `panels/<kind>__<id>_p<page>.png`: 5-panel strip (PDFium | pdf.js |
//!   hayro | pdf-x | BT-diff heatmap with the worst tile boxed) for every
//!   record worth human review (`pdfx_bug_critical`, `pdfx_bug_defect`,
//!   `matches_peer_not_pdfium`).
//! - `audit_ledger.json`: summary counts + one record per page.
//! - `audit_report.html`: sortable/filterable table of the ledger.
//!
//! Page indices are ALWAYS actual 0-based PDF page numbers within each entry's
//! manifest page range (`first..=last`).

mod consensus;
mod metrics;
mod report_html;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::ops::RangeInclusive;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use hayro::{FontData, FontQuery, InterpreterSettings, Pdf, StandardFont};
use image::{Rgba, RgbaImage};
use pdf_x_core::core::PDFDocument;
use pdf_x_device_tinyskia::RenderToImage;
use pdf_x_corpus::{collect, load_ignored, Entry};
use rayon::prelude::*;
use serde::Serialize;

use consensus::{arbitrate, Verdict};
use metrics::{compare_with_bt_map, PairMetrics, RgbBuf};
use report_html::{PageRecord, Summary};

/// Guard rail for pathological pages: skip viewports beyond either bound.
const MAX_DIM: u32 = 8192;
const MAX_PIXELS: u64 = 25_000_000;

const KINDS: [&str; 4] = ["custom", "pdfjs", "pdfbox", "corpus"];

fn corpus_root() -> PathBuf {
    pdf_x_corpus::crate_root()
}

fn hayro_tests_assets() -> PathBuf {
    pdf_x_corpus::hayro_tests_dir().join("assets")
}

fn oracle_cache(engine: &str) -> PathBuf {
    corpus_root().join("oracle-cache").join(engine)
}

fn audit_out() -> PathBuf {
    corpus_root().join("audit-out")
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

fn read_font(assets: &Path, file: &str) -> Option<FontData> {
    // Foxit Type1 programs live in hayro-interpret's assets, not hayro-tests'.
    let path = if file.starts_with("Foxit") {
        assets.parent()?.join("hayro-interpret").join("assets").join(file)
    } else {
        assets.join(file)
    };
    let data: FontData = Arc::new(fs::read(path).ok()?);
    Some(data)
}

fn interpreter_settings(assets: &Path) -> InterpreterSettings {
    let assets = assets.to_path_buf();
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

fn oversized(w: u32, h: u32) -> bool {
    w > MAX_DIM || h > MAX_DIM || w as u64 * h as u64 > MAX_PIXELS
}

enum PdfxDocRender {
    Pages {
        pages: HashMap<u32, Result<RgbBuf, String>>,
        range: RangeInclusive<usize>,
    },
    DocError(String),
}

fn render_pdfx_checked(entry: &Entry) -> PdfxDocRender {
    catch_unwind(AssertUnwindSafe(|| -> PdfxDocRender {
        let bytes = match fs::read(&entry.file) {
            Ok(b) => b,
            Err(e) => return PdfxDocRender::DocError(format!("read: {e}")),
        };
        let mut doc = match PDFDocument::open(bytes) {
            Ok(d) => d,
            Err(e) => return PdfxDocRender::DocError(format!("open: {e:?}")),
        };
        if let Some(password) = &entry.password {
            let authed = doc
                .authenticate_with_password(password.as_bytes())
                .unwrap_or(false);
            if !authed {
                return PdfxDocRender::DocError("auth: password rejected".into());
            }
        }
        let count = match doc.page_count() {
            Ok(c) => c as usize,
            Err(e) => return PdfxDocRender::DocError(format!("page_count: {e}")),
        };
        let range = entry_range(entry, count);
        if count == 0 || range.is_empty() {
            return PdfxDocRender::DocError("0 pages in range".into());
        }
        let mut pages = HashMap::new();
        for page in range.clone() {
            let res = catch_unwind(AssertUnwindSafe(|| {
                let (w, h, rgba) = doc
                    .render_page_to_image(page, Some(1.0))
                    .map_err(|e| format!("render p{page}: {e}"))?;
                if oversized(w, h) {
                    return Err(format!("oversized viewport {w}x{h}"));
                }
                Ok(RgbBuf::from_premultiplied_rgba(w, h, &rgba))
            }))
            .unwrap_or_else(|p| Err(format!("panic p{page}: {}", panic_message(&p))));
            pages.insert(page as u32, res);
        }
        PdfxDocRender::Pages { pages, range }
    }))
    .unwrap_or_else(|p| PdfxDocRender::DocError(format!("panic: {}", panic_message(&p))))
}

fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".into()
    }
}

/// Ensure the hayro oracle cache holds `p<pdf_page>.png` + `done.json` keyed
/// by actual 0-based PDF page index.
fn cache_hayro(entry: &Entry, kind: &str, settings: &InterpreterSettings) {
    let dir = oracle_cache("hayro").join(kind).join(&entry.id);
    if dir.join("done.json").exists() {
        return;
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        let bytes = fs::read(&entry.file).map_err(|e| format!("read: {e}"))?;
        let pdf = Pdf::new_with_password(
            Arc::new(bytes),
            entry.password.as_deref().unwrap_or(""),
        )
        .map_err(|e| format!("open: {e:?}"))?;
        let count = pdf.pages().len();
        let range = entry_range(entry, count);
        if count == 0 || range.is_empty() {
            return Err("0 pages in range".into());
        }
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;
        let mut pages_meta = serde_json::Map::new();
        let mut errors_meta = serde_json::Map::new();
        for p in range {
            let page_res = catch_unwind(AssertUnwindSafe(|| {
                let page_obj = &pdf.pages()[p];
                let (rw, rh) = page_obj.render_dimensions();
                let est_w = rw.ceil().max(1.0) as u32;
                let est_h = rh.ceil().max(1.0) as u32;
                if oversized(est_w, est_h) {
                    return Err(format!("oversized_viewport {est_w}x{est_h}"));
                }
                let pixmaps = hayro::render_pdf(&pdf, 1.0, settings.clone(), Some(p..=p))
                    .ok_or_else(|| "render: no output".to_string())?;
                let pixmap = pixmaps
                    .into_iter()
                    .next()
                    .ok_or_else(|| "render: empty output".to_string())?;
                let (w, h) = (pixmap.width() as u32, pixmap.height() as u32);
                if oversized(w, h) {
                    return Err(format!("oversized_viewport {w}x{h}"));
                }
                let png = pixmap
                    .into_png()
                    .map_err(|e| format!("png encode p{p}: {e}"))?;
                fs::write(dir.join(format!("p{p}.png")), png)
                    .map_err(|e| format!("write p{p}: {e}"))?;
                Ok((w, h))
            }));
            match page_res {
                Ok(Ok((w, h))) => {
                    pages_meta.insert(
                        p.to_string(),
                        serde_json::json!({ "width": w, "height": h }),
                    );
                }
                Ok(Err(e)) => {
                    errors_meta.insert(p.to_string(), serde_json::json!(e));
                }
                Err(_) => {
                    errors_meta.insert(p.to_string(), serde_json::json!("panic"));
                }
            }
        }
        Ok(serde_json::json!({
            "page_count": count,
            "pages": pages_meta,
            "errors": errors_meta,
        }))
    }));

    let note = match result {
        Ok(Ok(val)) => val,
        Ok(Err(e)) => serde_json::json!({ "page_count": 0, "pages": {}, "errors": { "doc": e } }),
        Err(_) => serde_json::json!({ "page_count": 0, "pages": {}, "errors": { "doc": "panic" } }),
    };
    let _ = fs::create_dir_all(&dir);
    let _ = fs::write(dir.join("done.json"), serde_json::to_string_pretty(&note).unwrap());
}

/// Read actual 0-based page indices recorded in an oracle's `done.json`.
fn read_done_pages(engine: &str, kind: &str, id: &str) -> Vec<u32> {
    let done = oracle_cache(engine).join(kind).join(id).join("done.json");
    let Ok(text) = fs::read_to_string(done) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(obj) = val.get("pages").and_then(|v| v.as_object()) {
        for k in obj.keys() {
            if let Ok(p) = k.parse::<u32>() {
                out.push(p);
            }
        }
    }
    if let Some(obj) = val.get("errors").and_then(|v| v.as_object()) {
        for k in obj.keys() {
            if let Ok(p) = k.parse::<u32>() {
                out.push(p);
            }
        }
    }
    out
}

/// Load a cached oracle page as an opaque `RgbBuf` (PNG RGBA is straight).
fn load_oracle(engine: &str, kind: &str, id: &str, page: u32) -> Option<RgbBuf> {
    let path = oracle_cache(engine).join(kind).join(id).join(format!("p{page}.png"));
    let img = image::open(&path).ok()?.into_rgba8();
    Some(RgbBuf::from_straight_rgba(img.width(), img.height(), &img.into_raw()))
}

fn compare_or_none(a: Option<&RgbBuf>, b: Option<&RgbBuf>, need_map: bool) -> (PairMetrics, Option<Vec<u8>>) {
    match (a, b) {
        (Some(a), Some(b)) => compare_with_bt_map(a, b, need_map),
        _ => (PairMetrics::default(), None),
    }
}

#[derive(Serialize)]
struct Job {
    kind: String,
    id: String,
    file: PathBuf,
    password: Option<String>,
    first_page: Option<usize>,
    last_page: Option<usize>,
}

fn main() {
    let mut export_jobs: Option<PathBuf> = None;
    let mut limit = 0usize;
    let mut no_panels = false;
    let mut only_filter: Option<Vec<String>> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--export-jobs" => {
                export_jobs = args.next().map(PathBuf::from);
                if export_jobs.is_none() {
                    eprintln!("--export-jobs requires a path argument");
                    std::process::exit(2);
                }
            }
            "--limit" => {
                limit = args
                    .next()
                    .and_then(|a| a.parse().ok())
                    .unwrap_or_else(|| panic!("--limit requires a number"));
            }
            "--no-panels" => no_panels = true,
            "--only" => {
                let csv = args.next().unwrap_or_else(|| {
                    eprintln!("--only requires a comma-separated argument");
                    std::process::exit(2);
                });
                only_filter = Some(
                    csv.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                );
            }
            other => {
                eprintln!("unknown flag {other}");
                std::process::exit(2);
            }
        }
    }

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

    let ignored = load_ignored();
    let mut entries: Vec<(String, Entry)> = KINDS
        .iter()
        .flat_map(|kind| {
            collect(kind, limit, &ignored)
                .into_iter()
                .map(move |e| (kind.to_string(), e))
        })
        .collect();
    if let Some(ref only) = only_filter {
        entries.retain(|(kind, e)| {
            let full = format!("{kind}/{}", e.id);
            only.iter().any(|pat| pat == &full || pat == &e.id)
        });
    }
    eprintln!("{} entries selected (limit {limit})", entries.len());

    if let Some(path) = export_jobs {
        let jobs: Vec<Job> = entries
            .iter()
            .map(|(kind, e)| Job {
                kind: kind.clone(),
                id: e.id.clone(),
                file: e.file.clone(),
                password: e.password.clone(),
                first_page: e.range.as_ref().and_then(|r| r.0),
                last_page: e.range.as_ref().and_then(|r| r.1),
            })
            .collect();
        let json = serde_json::to_string_pretty(&jobs).expect("serialize jobs");
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&path, json).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        eprintln!("wrote {} jobs to {}", jobs.len(), path.display());
        return;
    }

    // 1. Populate the hayro oracle cache (idempotent; skipped when done).
    entries
        .par_iter()
        .for_each(|(kind, entry)| cache_hayro(entry, kind, &settings));

    // 2. Render pdf-x live and arbitrate every page.
    let out_dir = audit_out();
    fs::create_dir_all(&out_dir).expect("create audit-out dir");
    let panels_dir = out_dir.join("panels");
    if !no_panels {
        fs::create_dir_all(&panels_dir).expect("create panels dir");
    }

    let mut records: Vec<PageRecord> = entries
        .par_iter()
        .flat_map_iter(|(kind, entry)| audit_entry(entry, kind, !no_panels))
        .collect();

    let mut summary = Summary { pages_total: records.len() as u64, ..Default::default() };
    for r in &records {
        match r.verdict {
            Verdict::PassExactOrAa => summary.pass_exact_or_aa += 1,
            Verdict::PassMinor => summary.pass_minor += 1,
            Verdict::MatchesPeerNotPdfium => summary.matches_peer_not_pdfium += 1,
            Verdict::EngineVariance => summary.engine_variance += 1,
            Verdict::PdfxBugDefect => summary.pdfx_bug_defect += 1,
            Verdict::PdfxBugCritical => summary.pdfx_bug_critical += 1,
        }
    }
    summary.backlog_count = ignored.len() as u64;

    if only_filter.is_some() {
        records.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .then_with(|| a.id.cmp(&b.id))
                .then_with(|| a.page.cmp(&b.page))
        });
        for r in &records {
            println!(
                "{:?} score={:.1} {}/{} p{} bt_P={:.2?} tile_P={:.1?} bt_J={:.2?} bt_H={:.2?} ink_X={:.2?} ink_P={:.2?} | {}",
                r.verdict,
                r.outlier_score,
                r.kind,
                r.id,
                r.page,
                r.bt_pdfium,
                r.tile_pdfium,
                r.bt_pdfjs,
                r.bt_hayro,
                r.ink_x,
                r.ink_pdfium,
                r.reason
            );
        }
    } else {
        let report_path = out_dir.join("audit_report.html");
        report_html::write_html(&report_path, &summary, &mut records);

        let ledger = serde_json::json!({
            "summary": summary,
            "records": records,
        });
        let ledger_path = out_dir.join("audit_ledger.json");
        fs::write(&ledger_path, serde_json::to_string_pretty(&ledger).unwrap())
            .unwrap_or_else(|e| panic!("write {}: {e}", ledger_path.display()));

        println!("ledger: {}", ledger_path.display());
        println!("report: {}", report_path.display());
    }

    println!(
        "{} pages: {} pass_exact_or_aa, {} pass_minor, {} matches_peer_not_pdfium, {} engine_variance, {} defect, {} critical",
        summary.pages_total,
        summary.pass_exact_or_aa,
        summary.pass_minor,
        summary.matches_peer_not_pdfium,
        summary.engine_variance,
        summary.pdfx_bug_defect,
        summary.pdfx_bug_critical,
    );
}

fn audit_entry(entry: &Entry, kind: &str, want_panels: bool) -> Vec<PageRecord> {
    let x_doc = render_pdfx_checked(entry);

    let mut page_indices: BTreeSet<u32> = BTreeSet::new();
    let (x_pages_map, doc_error): (HashMap<u32, Result<RgbBuf, String>>, Option<String>) = match x_doc {
        PdfxDocRender::Pages { pages, range } => {
            for p in range {
                page_indices.insert(p as u32);
            }
            (pages, None)
        }
        PdfxDocRender::DocError(err) => (HashMap::new(), Some(err)),
    };

    if page_indices.is_empty() {
        for engine in ["pdfium", "pdfjs", "hayro"] {
            for p in read_done_pages(engine, kind, &entry.id) {
                page_indices.insert(p);
            }
        }
    }
    if page_indices.is_empty() {
        let first = entry.range.as_ref().and_then(|r| r.0).unwrap_or(0) as u32;
        page_indices.insert(first);
    }

    let mut records = Vec::new();
    for page in page_indices {
        let j = load_oracle("pdfjs", kind, &entry.id, page);
        let p = load_oracle("pdfium", kind, &entry.id, page);
        let h = load_oracle("hayro", kind, &entry.id, page);

        let (x_buf, x_err): (Option<&RgbBuf>, Option<String>) = match x_pages_map.get(&page) {
            Some(Ok(buf)) => (Some(buf), None),
            Some(Err(e)) => (None, Some(e.clone())),
            None => (None, doc_error.clone()),
        };

        let need_panel = want_panels && x_buf.is_some();
        // Primary oracle is PDFium; collect BT heatmap vs PDFium directly when available.
        let (x_p, map_p) = compare_or_none(x_buf, p.as_ref(), need_panel && p.is_some());
        let (x_j, map_j) = compare_or_none(x_buf, j.as_ref(), need_panel && p.is_none() && j.is_some());
        let (x_h, map_h) = compare_or_none(x_buf, h.as_ref(), need_panel && p.is_none() && j.is_none());
        let (j_p, _) = compare_or_none(j.as_ref(), p.as_ref(), false);
        let (j_h, _) = compare_or_none(j.as_ref(), h.as_ref(), false);
        let (p_h, _) = compare_or_none(p.as_ref(), h.as_ref(), false);

        let result = arbitrate(
            x_buf,
            x_err.as_deref(),
            j.as_ref(),
            p.as_ref(),
            h.as_ref(),
            &x_j,
            &x_p,
            &x_h,
            &j_p,
            &j_h,
            &p_h,
        );

        let panel = if need_panel
            && matches!(
                result.verdict,
                Verdict::PdfxBugCritical | Verdict::PdfxBugDefect | Verdict::MatchesPeerNotPdfium
            ) {
            let (bt_map, m) = if p.is_some() {
                (map_p, &x_p)
            } else if j.is_some() {
                (map_j, &x_j)
            } else {
                (map_h, &x_h)
            };
            let name = format!("{kind}__{}_p{page}.png", entry.id);
            let panels = audit_out().join("panels");
            write_panel(&panels.join(&name), x_buf, p.as_ref(), j.as_ref(), h.as_ref(), bt_map.as_deref(), m);
            Some(format!("panels/{name}"))
        } else {
            None
        };

        records.push(PageRecord {
            kind: kind.to_string(),
            id: entry.id.clone(),
            page,
            verdict: result.verdict,
            outlier_score: result.outlier_score,
            reason: result.reason,
            primary_oracle: result.primary_oracle,
            x_error: x_err,
            panel,
            ink_x: x_buf.map(RgbBuf::ink_pct),
            ink_pdfjs: j.as_ref().map(RgbBuf::ink_pct),
            ink_pdfium: p.as_ref().map(RgbBuf::ink_pct),
            ink_hayro: h.as_ref().map(RgbBuf::ink_pct),
            bt_pdfium: p.as_ref().map(|_| x_p.bt_sig_pct),
            tile_pdfium: p.as_ref().map(|_| x_p.max_tile_bt_pct),
            bt_pdfjs: j.as_ref().map(|_| x_j.bt_sig_pct),
            bt_hayro: h.as_ref().map(|_| x_h.bt_sig_pct),
            bt_pdfjs_pdfium: (j.is_some() && p.is_some()).then_some(j_p.bt_sig_pct),
        });
    }
    records
}

/// 5-panel strip in PDFium-primary order:
/// `[ PDFium (Ground Truth) | pdf.js | hayro | pdf-x | BT-diff heatmap + 2px cyan worst tile ]`.
fn write_panel(
    out: &Path,
    x: Option<&RgbBuf>,
    p: Option<&RgbBuf>,
    j: Option<&RgbBuf>,
    h: Option<&RgbBuf>,
    bt_map: Option<&[u8]>,
    metrics: &PairMetrics,
) {
    let slots = [p, j, h, x];
    let width = slots.iter().map(|s| s.map_or(64, |b| b.width)).max().unwrap_or(64);
    let height = slots.iter().map(|s| s.map_or(64, |b| b.height)).max().unwrap_or(64);

    let total_w = width * 5;
    let mut img = RgbaImage::from_pixel(total_w, height, Rgba([255, 255, 255, 255]));
    for (i, slot) in slots.iter().enumerate() {
        let ox = (i as u32) * width;
        match slot {
            Some(buf) => blit(&mut img, ox, buf),
            None => fill_rect(&mut img, ox, 0, width, height, [210, 210, 210, 255]),
        }
    }

    // Heatmap panel: white = BT-identical, red = strongly dissimilar.
    let ox = 4 * width;
    fill_rect(&mut img, ox, 0, width, height, [255, 255, 255, 255]);
    if let Some(map) = bt_map {
        let w = metrics.width_a.min(metrics.width_b).min(width);
        let h = metrics.height_a.min(metrics.height_b).min(height);
        for y in 0..h {
            for px in 0..w {
                let d = map[(y * w + px) as usize];
                let g = 255 - d.min(255);
                img.put_pixel(ox + px, y, Rgba([255, g, g, 255]));
            }
        }
        // 2px cyan box around the worst tile.
        let [bx, by, bw, bh] = metrics.worst_tile_bbox;
        for t in 0..bw.min(w.saturating_sub(bx)) {
            for dy in [0u32, 1] {
                for (xx, yy) in [
                    (bx + t, by.saturating_sub(2) + dy),
                    (bx + t, by + bh + dy),
                ] {
                    if xx < w && yy < h {
                        img.put_pixel(ox + xx, yy, Rgba([0, 255, 255, 255]));
                    }
                }
            }
        }
        for t in 0..bh.min(h.saturating_sub(by)) {
            for dx in [0u32, 1] {
                for (xx, yy) in [
                    (bx.saturating_sub(2) + dx, by + t),
                    (bx + bw + dx, by + t),
                ] {
                    if xx < w && yy < h {
                        img.put_pixel(ox + xx, yy, Rgba([0, 255, 255, 255]));
                    }
                }
            }
        }
    }

    img.save_with_format(out, image::ImageFormat::Png)
        .unwrap_or_else(|e| panic!("write {}: {e}", out.display()));
}

fn blit(dst: &mut RgbaImage, ox: u32, src: &RgbBuf) {
    for y in 0..src.height.min(dst.height()) {
        for x in 0..src.width.min(dst.width()) {
            let i = ((y * src.width + x) * 3) as usize;
            dst.put_pixel(ox + x, y, Rgba([src.rgb[i], src.rgb[i + 1], src.rgb[i + 2], 255]));
        }
    }
}

fn fill_rect(dst: &mut RgbaImage, ox: u32, oy: u32, w: u32, h: u32, c: [u8; 4]) {
    for y in oy..(oy + h).min(dst.height()) {
        for x in ox..(ox + w).min(dst.width()) {
            dst.put_pixel(x, y, Rgba(c));
        }
    }
}
