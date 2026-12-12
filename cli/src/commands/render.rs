//! `render` — rasterize pages to PNG files.
//!
//! Default path is PARALLEL STREAMING: the main thread resolves pages through
//! the document into a bounded queue while worker threads interpret,
//! rasterize, PNG-encode, and write each page immediately
//! (`render_pages_streaming`). Both `ResolvedPage` snapshots and RGBA buffers
//! stay bounded to `O(workers)`, and resolve, rasterization, and PNG encoding
//! overlap across cores. `--serial` streams one page at a time through the
//! persistent-font-cache path — identical pixels (both funnel into
//! `render_resolved_page`).
//!
//! Only available with the `rendering` feature:
//! `pdf-x <file> render [--scale S] [--out DIR] [--serial]`

use crate::args::Command;
use crate::commands::Ctx;
use serde_json::{Value, json};
use std::sync::Mutex;

enum PageOutcome {
    Written(Value),
    RenderErr(Value),
    IoErr(String),
}

fn write_page_png(
    out_dir: &str,
    stem: &str,
    page_index: usize,
    result: pdf_x_core::core::error::PDFResult<(u32, u32, Vec<u8>)>,
) -> PageOutcome {
    match result {
        Ok((w, h, rgba)) => {
            let Some(img) = image::RgbaImage::from_raw(w, h, rgba) else {
                return PageOutcome::IoErr(format!("page {page_index}: buffer size mismatch"));
            };
            let path = format!("{out_dir}/{stem}_p{}.png", page_index + 1);
            if let Err(e) = img.save_with_format(&path, image::ImageFormat::Png) {
                return PageOutcome::IoErr(format!("write {path}: {e}"));
            }
            PageOutcome::Written(json!({
                "page": page_index + 1,
                "width": w,
                "height": h,
                "file": path,
            }))
        }
        Err(e) => PageOutcome::RenderErr(json!({
            "page": page_index + 1,
            "error": e.to_string(),
        })),
    }
}

pub fn run(ctx: &mut Ctx, command: &Command) -> Result<Value, String> {
    let Command::Render {
        scale,
        out_dir,
        serial,
    } = command
    else {
        unreachable!("render::run dispatched for a different command");
    };

    use pdf_x_device_tinyskia::RenderToImage;

    let pages = ctx.page_indices();
    if pages.is_empty() {
        return Err("document has no pages".into());
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("create {out_dir}: {e}"))?;

    let stem = std::path::Path::new(ctx.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("page")
        .to_string();

    let started = std::time::Instant::now();
    let outcomes: Vec<PageOutcome> = if *serial {
        let mut out = Vec::with_capacity(pages.len());
        for &page_index in &pages {
            let result = ctx.doc.render_page_to_image(page_index, Some(*scale));
            out.push(write_page_png(out_dir, &stem, page_index, result));
        }
        out
    } else {
        let slots: Vec<Mutex<Option<PageOutcome>>> =
            pages.iter().map(|_| Mutex::new(None)).collect();
        ctx.doc
            .render_pages_streaming(&pages, Some(*scale), |seq, page_index, result| {
                // Encode and write PNG on the worker thread so the RGBA buffer
                // is dropped immediately and PNG deflate runs across cores.
                let outcome = write_page_png(out_dir, &stem, page_index, result);
                *slots[seq]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
            });
        slots
            .into_iter()
            .map(|slot| {
                slot.into_inner()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .expect("every page slot is filled by streaming render")
            })
            .collect()
    };
    let elapsed = started.elapsed();

    let mut written = Vec::with_capacity(outcomes.len());
    let mut errors = Vec::new();
    for outcome in outcomes {
        match outcome {
            PageOutcome::Written(entry) => written.push(entry),
            PageOutcome::RenderErr(entry) => errors.push(entry),
            PageOutcome::IoErr(msg) => return Err(msg),
        }
    }

    Ok(json!({
        "pages": written.len(),
        "errors": errors,
        "files": written,
        "parallel": !*serial,
        "elapsed_ms": elapsed.as_millis() as u64,
    }))
}
