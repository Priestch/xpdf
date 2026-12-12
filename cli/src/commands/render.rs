//! `render` — rasterize pages to PNG files.
//!
//! Default path is PARALLEL: pages are resolved sequentially through the
//! document (the single-threaded owner side of the thread model), then
//! interpretation + rasterization fan out across `thread::scope` workers over
//! immutable `ResolvedPage` snapshots (`render_pages_to_images`). `--serial`
//! renders through the persistent-font-cache single-thread path instead —
//! same pixels (both funnel into `render_resolved_page`).
//!
//! Only available with the `rendering` feature:
//! `pdf-x <file> render [--scale S] [--out DIR] [--serial]`

use crate::args::Command;
use crate::commands::Ctx;
use serde_json::{Value, json};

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
    let results = if *serial {
        let mut out = Vec::with_capacity(pages.len());
        for &i in &pages {
            out.push(ctx.doc.render_page_to_image(i, Some(*scale)));
        }
        out
    } else {
        ctx.doc.render_pages_to_images(&pages, Some(*scale))
    };
    let elapsed = started.elapsed();

    let mut written = Vec::with_capacity(results.len());
    let mut errors = Vec::new();
    for (i, result) in results.into_iter().enumerate() {
        match result {
            Ok((w, h, rgba)) => {
                // RGBA8 -> PNG.
                let img = image::RgbaImage::from_raw(w, h, rgba)
                    .ok_or_else(|| format!("page {}: buffer size mismatch", pages[i]))?;
                let path = format!("{out_dir}/{stem}_p{}.png", pages[i] + 1);
                img.save_with_format(&path, image::ImageFormat::Png)
                    .map_err(|e| format!("write {path}: {e}"))?;
                written
                    .push(json!({ "page": pages[i] + 1, "width": w, "height": h, "file": path }));
            }
            Err(e) => errors.push(json!({ "page": pages[i] + 1, "error": e.to_string() })),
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
