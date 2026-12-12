//! tiny-skia `Device` backend adapter for [`pdf_x_core`](pdf_x_core).
//!
//! Phase 0 decision A: device backends are **adapter crates**, not hard dependencies
//! of `pdf-x-core`. This crate owns the tiny-skia CPU rasterizer and the
//! TrueType / Type1 / CFF font shaping it needs (`rustybuzz` / `ttf-parser` /
//! `hayro-font`). The core stays backend-free (`cargo build -p pdf-x-core
//! --no-default-features` links none of them); a shell picks this adapter — or a
//! future `pdf-x-device-vello` / `pdf-x-device-canvas2d` — for actual pixel output.
//!
//! [`pdf_x_core::rendering::interpret`] is a pure function over a `ResolvedPage`;
//! this adapter just supplies a `Device` (a `Pixmap`-backed `SkiaDevice`) and,
//! for convenience, the [`RenderToImage`] extension that renders a page to RGBA.

#![allow(dead_code)] // `font` (rustybuzz wrapper) is retained backend surface, not yet wired through.

mod font;
mod skia_device;
mod type1_font;

pub use skia_device::SkiaDevice;
pub use skia_device::standard_font_resolvers;

use pdf_x_core::core::PDFDocument;
use pdf_x_core::core::error::{PDFError, PDFResult};
use pdf_x_core::core::resolved_page::ResolvedPage;
use pdf_x_core::rendering::interpret_with_scale;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

/// Helper trait for font arena access (type-erased cache on PDFDocument).
trait FontCacheExt {
    fn ensure_font_cache(&mut self) -> &mut FontCache;
}

impl FontCacheExt for PDFDocument {
    fn ensure_font_cache(&mut self) -> &mut FontCache {
        if self.font_cache_mut().is_none() {
            self.set_font_cache(Box::new(FontCache::new()));
        }
        self.font_cache_mut()
            .as_mut()
            .expect("just initialized")
            .downcast_mut::<FontCache>()
            .expect("font_cache type mismatch — only tinyskia should set it")
    }
}

/// Render a page of a [`PDFDocument`] to RGBA pixels using the tiny-skia backend.
///
/// This is the adapter-side equivalent of the former `PDFDocument::render_page_to_image`.
/// Brought into scope via `use pdf_x_device_tinyskia::RenderToImage;` so call sites
/// read `doc.render_page_to_image(...)` unchanged.
///
/// Returns `(width, height, pixels)` where `pixels` is `[R, G, B, A, ...]` row-major,
/// top to bottom.
pub trait RenderToImage {
    fn render_page_to_image(
        &mut self,
        page_index: usize,
        scale: Option<f32>,
    ) -> PDFResult<(u32, u32, Vec<u8>)>;

    /// Render multiple pages in parallel, returning every rendered RGBA buffer.
    ///
    /// Built on [`render_pages_streaming`](Self::render_pages_streaming): page
    /// resolution overlaps with rendering over a bounded queue (`O(workers)`
    /// `ResolvedPage` snapshots live at once), and each worker keeps its
    /// `FontCache` across the pages it renders. Because this method returns all
    /// pixel buffers together, output memory still scales with
    /// `page_indices.len()`; callers writing pages to disk or a stream should
    /// prefer [`render_pages_streaming`](Self::render_pages_streaming) so RGBA
    /// buffers are dropped as each page finishes.
    ///
    /// Returns one result per input page index, in order. A page whose render
    /// panics is reported as `Err` (in unwind builds) and its worker moves on
    /// to the next page.
    fn render_pages_to_images(
        &mut self,
        page_indices: &[usize],
        scale: Option<f32>,
    ) -> Vec<PDFResult<(u32, u32, Vec<u8>)>>;

    /// Stream-render multiple pages in parallel with bounded memory.
    ///
    /// The calling thread resolves pages sequentially through
    /// `DocStore::resolve_page` into a bounded queue (`O(workers)` slots) while
    /// [`render_thread_count`] workers pull snapshots, interpret + rasterize,
    /// and pass each finished page immediately to `on_page(seq_index,
    /// page_index, result)` on the worker thread. Both `ResolvedPage` snapshots
    /// and rendered RGBA buffers stay bounded to `O(workers)` — a caller that
    /// encodes and writes each page inside `on_page` drops the RGBA buffer
    /// before that worker claims its next page, and overlaps resolve, render,
    /// and encoding across all workers.
    ///
    /// Pages may reach `on_page` in any order; `seq_index` is the position in
    /// `page_indices` and `page_index` is `page_indices[seq_index]`. A panic
    /// during rendering is caught at the page boundary (in unwind builds), the
    /// worker's `FontCache` is cleared, and `Err` is delivered to `on_page`.
    fn render_pages_streaming<F>(&mut self, page_indices: &[usize], scale: Option<f32>, on_page: F)
    where
        F: Fn(usize, usize, PDFResult<(u32, u32, Vec<u8>)>) + Sync;
}

impl RenderToImage for PDFDocument {
    fn render_page_to_image(
        &mut self,
        page_index: usize,
        scale: Option<f32>,
    ) -> PDFResult<(u32, u32, Vec<u8>)> {
        let resolved = self.resolve_page(page_index)?;
        let cache = self.ensure_font_cache();
        render_resolved_page(&resolved, scale, cache)
    }

    fn render_pages_to_images(
        &mut self,
        page_indices: &[usize],
        scale: Option<f32>,
    ) -> Vec<PDFResult<(u32, u32, Vec<u8>)>> {
        if page_indices.is_empty() {
            return Vec::new();
        }
        let slots: Vec<Mutex<Option<PDFResult<PagePixels>>>> =
            page_indices.iter().map(|_| Mutex::new(None)).collect();
        self.render_pages_streaming(page_indices, scale, |seq, _page_idx, result| {
            *slots[seq]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
        });
        slots
            .into_iter()
            .map(|slot| {
                slot.into_inner()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .expect("every page slot is filled: streaming delivers every requested page")
            })
            .collect()
    }

    fn render_pages_streaming<F>(&mut self, page_indices: &[usize], scale: Option<f32>, on_page: F)
    where
        F: Fn(usize, usize, PDFResult<(u32, u32, Vec<u8>)>) + Sync,
    {
        render_streaming_on_pool_with(
            self,
            page_indices,
            render_thread_count(),
            |_seq, page, font_cache| render_resolved_page(page, scale, font_cache),
            on_page,
        );
    }
}

/// One rendered page: `(width, height)` in pixels, then row-major RGBA.
type PagePixels = (u32, u32, Vec<u8>);

/// Streaming bounded-queue pipeline: resolve on the caller thread, render and
/// invoke `on_page` on `workers` pool threads.
///
/// The channel bound equals `workers`, so at most `workers` resolved pages wait
/// in the queue plus `workers` are actively rendering (`2 * workers` snapshots
/// total) and at most `workers` RGBA buffers exist at any instant. The receiver
/// `Arc` is moved into the workers and dropped on the producer before resolving
/// begins, so if every worker exits abnormally (e.g. a panic inside `on_page`),
/// `tx.send` sees a disconnected channel immediately rather than deadlocking.
fn render_streaming_on_pool_with<R, C>(
    doc: &mut PDFDocument,
    page_indices: &[usize],
    workers: usize,
    render_one: R,
    on_page: C,
) where
    R: Fn(usize, &ResolvedPage, &mut FontCache) -> PDFResult<PagePixels> + Sync,
    C: Fn(usize, usize, PDFResult<PagePixels>) + Sync,
{
    if page_indices.is_empty() {
        return;
    }
    let workers = workers.max(1).min(page_indices.len());
    type Job = (usize, usize, PDFResult<Arc<ResolvedPage>>);
    let (tx, rx) = mpsc::sync_channel::<Job>(workers);
    let rx = Arc::new(Mutex::new(rx));

    std::thread::scope(|s| {
        for _ in 0..workers {
            let (rx, render_one, on_page) = (Arc::clone(&rx), &render_one, &on_page);
            s.spawn(move || {
                // One cache per worker, kept across its pages: per-object PDF
                // font state (/Widths, /CIDToGIDMap, …) is re-read only when a
                // font lands on a worker that has not seen it yet, while the
                // parsed programs and glyph outlines are shared process-wide
                // (`skia_device::font_program`).
                let mut font_cache = FontCache::new();
                loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard.recv()
                    };
                    let Ok((seq, page_index, resolved)) = job else {
                        break;
                    };
                    let result = match resolved {
                        Err(e) => Err(e),
                        Ok(page) => render_catching_panic(seq, &page, &mut font_cache, render_one),
                    };
                    on_page(seq, page_index, result);
                }
            });
        }
        // Drop the producer's handle to `rx` so channel closure reflects live
        // workers accurately (prevents `tx.send` deadlock if callbacks panic).
        drop(rx);

        for (seq, &page_index) in page_indices.iter().enumerate() {
            let resolved = doc.resolve_page(page_index);
            if tx.send((seq, page_index, resolved)).is_err() {
                break;
            }
        }
        // Signal EOF so workers drain queued pages and exit before scope joins.
        drop(tx);
    });
}

/// Interpret + rasterize resolved snapshots on a bounded worker pool — the
/// parallel half of [`RenderToImage::render_pages_to_images`], over immutable
/// pages (no document access, so a shell can call it without its doc lock).
///
/// Each worker claims its next page from a shared cursor and publishes it
/// into its result slot as soon as it finishes. A render that panics is
/// caught at the page boundary — `thread::scope` would otherwise unwind the
/// caller — and reported as `Err`, and the worker carries on; only that one
/// page is lost. (`panic = "abort"` builds cannot catch it, as for the
/// serial path.)
pub fn render_resolved_pages(
    resolved: &[PDFResult<Arc<ResolvedPage>>],
    scale: Option<f32>,
) -> Vec<PDFResult<(u32, u32, Vec<u8>)>> {
    render_on_pool(resolved, scale, render_thread_count())
}

/// [`render_resolved_pages`] on exactly `workers` threads.
fn render_on_pool(
    resolved: &[PDFResult<Arc<ResolvedPage>>],
    scale: Option<f32>,
    workers: usize,
) -> Vec<PDFResult<PagePixels>> {
    render_on_pool_with(resolved, workers, |_i, page, font_cache| {
        render_resolved_page(page, scale, font_cache)
    })
}

/// Core pool loop, parameterized by the per-page render function so tests can
/// inject a panic without a process-wide static seam.
fn render_on_pool_with<F>(
    resolved: &[PDFResult<Arc<ResolvedPage>>],
    workers: usize,
    render_one: F,
) -> Vec<PDFResult<PagePixels>>
where
    F: Fn(usize, &ResolvedPage, &mut FontCache) -> PDFResult<PagePixels> + Sync,
{
    // One slot per page, handed out up front so results are published as
    // they complete instead of at join.
    let slots: Vec<Mutex<Option<PDFResult<PagePixels>>>> =
        resolved.iter().map(|_| Mutex::new(None)).collect();
    if slots.is_empty() {
        return Vec::new();
    }
    let workers = workers.max(1).min(slots.len());
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..workers {
            let (next, slots, resolved, render_one) = (&next, &slots[..], resolved, &render_one);
            s.spawn(move || {
                // One cache per worker, kept across its pages: per-object PDF
                // font state (/Widths, /CIDToGIDMap, …) is re-read only when a
                // font lands on a worker that has not seen it yet, while the
                // parsed programs and glyph outlines are shared process-wide
                // (`skia_device::font_program`).
                let mut font_cache = FontCache::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(slot) = slots.get(i) else {
                        break;
                    };
                    let result = match &resolved[i] {
                        Err(e) => Err(e.clone()),
                        Ok(page) => render_catching_panic(i, page, &mut font_cache, render_one),
                    };
                    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .expect("every page slot is filled: a claimed index is always stored by its worker")
        })
        .collect()
}

/// Run `render_one` for page `seq`, converting any unwind panic into `Err` and
/// clearing `font_cache` so a half-configured font cannot poison later pages.
fn render_catching_panic<F>(
    seq: usize,
    page: &ResolvedPage,
    font_cache: &mut FontCache,
    render_one: &F,
) -> PDFResult<PagePixels>
where
    F: Fn(usize, &ResolvedPage, &mut FontCache) -> PDFResult<PagePixels>,
{
    let render = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        render_one(seq, page, font_cache)
    }));
    match render {
        Ok(result) => result,
        Err(payload) => {
            // A panic can leave a font entry half-configured (loaded,
            // `/Widths` not yet applied); drop this worker's per-object state
            // so later pages rebuild it rather than draw with it.
            font_cache.clear();
            Err(PDFError::Generic(format!(
                "render thread panicked on page {seq}: {}",
                panic_message(payload.as_ref())
            )))
        }
    }
}

/// Text of a caught panic payload (the `&str` / `String` forms the panic
/// macros produce).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Default number of render workers: one per **physical** core.
///
/// Rasterizing a page streams whole-page buffers (pixmap, clip and soft
/// masks), and on that workload SMT pairing is a net loss: with two workers
/// on the two siblings of one core each runs at under half its solo speed, so
/// the pair gets through less than one worker alone did while burning twice
/// the CPU. Measured on 8C/16T Tiger Lake with this pool, pdfjs/issue1709
/// (32 pages): 8 workers spread over the physical cores render in 211 ms —
/// 5.6x serial for 1.2x its CPU time; the same 8 workers confined to 4 cores
/// x 2 siblings take 407 ms at 2.5x; 16 workers (one per logical CPU) take
/// 365 ms at 3.8x. Left unpinned, the Linux scheduler put up to 8 workers on
/// 8 distinct cores by itself (211 ms vs 216 ms pinned), so no affinity is
/// set.
///
/// The physical-core count comes from Linux sysfs; where that is unavailable
/// the logical count is used. `PDFX_RENDER_THREADS` (a positive integer)
/// overrides both.
pub fn render_thread_count() -> usize {
    if let Some(n) = std::env::var_os("PDFX_RENDER_THREADS")
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return n;
    }
    // `available_parallelism` already honors the affinity mask and any cgroup
    // CPU quota, so it stays the upper bound.
    let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
    static PHYSICAL: OnceLock<Option<usize>> = OnceLock::new();
    PHYSICAL
        .get_or_init(physical_core_count)
        .unwrap_or(logical)
        .min(logical)
        .max(1)
}

/// Distinct SMT sibling groups among the CPUs this process may run on
/// (Linux sysfs); `None` where that information is unavailable.
fn physical_core_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let allowed_line = status
        .lines()
        .find(|line| line.starts_with("Cpus_allowed_list:"))?;
    let allowed = parse_cpu_list(allowed_line.split_once(':')?.1.trim())?;
    let mut groups: Vec<Vec<u32>> = Vec::new();
    for cpu in &allowed {
        let siblings = std::fs::read_to_string(format!(
            "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        ))
        .ok()?;
        let mut group: Vec<u32> = parse_cpu_list(siblings.trim())?
            .into_iter()
            .filter(|sibling| allowed.contains(sibling))
            .collect();
        group.sort_unstable();
        if !group.is_empty() && !groups.contains(&group) {
            groups.push(group);
        }
    }
    (!groups.is_empty()).then_some(groups.len())
}

/// Parse a sysfs CPU list such as `0-3,8`.
fn parse_cpu_list(list: &str) -> Option<Vec<u32>> {
    let mut cpus = Vec::new();
    for part in list.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last): (u32, u32) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
        cpus.extend(first..=last);
    }
    Some(cpus)
}

/// The type stored in PDFDocument's `font_cache`: parsed fonts keyed by
/// `name@obj.gen` (resource name + font object identity), persisting across
/// renders so font setup only happens once per font object.
pub type FontCache = std::collections::HashMap<String, skia_device::StoredFont>;

/// A render decoupled from the live document (Phase E).
///
/// Owns a font cache and renders immutable [`ResolvedPage`] snapshots, so a
/// shell can stop holding its document lock across renders: resolve under a
/// short lock (an `Arc` clone on cache hit), drop it, then render here.
/// Sessions render concurrently with each other and with document mutation;
/// each session keeps its own per-object font state across its renders, while
/// the parsed font programs and glyph outlines are shared process-wide
/// (`skia_device::font_program`) — the same split the
/// [`render_resolved_pages`] worker pool uses.
///
/// Byte-identical to the doc-locked [`RenderToImage::render_page_to_image`]
/// path: both funnel into the same [`render_resolved_page`].
pub struct RenderSession {
    font_cache: FontCache,
}

impl RenderSession {
    /// Begin a session with an empty font cache.
    pub fn new() -> Self {
        Self {
            font_cache: FontCache::new(),
        }
    }

    /// Interpret and rasterize one resolved snapshot to RGBA pixels — the
    /// pure half of `render_page_to_image`.
    pub fn render(
        &mut self,
        resolved: &ResolvedPage,
        scale: Option<f32>,
    ) -> PDFResult<(u32, u32, Vec<u8>)> {
        render_resolved_page(resolved, scale, &mut self.font_cache)
    }
}

impl Default for RenderSession {
    fn default() -> Self {
        Self::new()
    }
}

/// Directory holding Liberation TTF files (set from `PDFX_LIBERATION_FONTS_DIR` env var).
static LIBERATION_FONT_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn liberation_resolver_fn(base_font: &str) -> Option<Vec<u8>> {
    let dir = LIBERATION_FONT_DIR.get()?;
    let filename = standard_font_resolvers::liberation_filename(base_font)?;
    std::fs::read(std::path::Path::new(dir).join(filename)).ok()
}
fn render_resolved_page(
    resolved: &ResolvedPage,
    scale: Option<f32>,
    font_cache: &mut FontCache,
) -> PDFResult<(u32, u32, Vec<u8>)> {
    // Reference: pdf.js/src/core/document.js - Page.view and Page.rotate
    let [x0, y0, x1, y1] = resolved.view_box();
    let rotation = resolved.rotation();

    let page_width = x1 - x0;
    let page_height = y1 - y0;

    // Apply scale
    let scale = scale.unwrap_or(1.0);
    let (width, height) = if rotation % 180 == 0 {
        (
            (page_width as f32 * scale).ceil() as u32,
            (page_height as f32 * scale).ceil() as u32,
        )
    } else {
        (
            (page_height as f32 * scale).ceil() as u32,
            (page_width as f32 * scale).ceil() as u32,
        )
    };

    // Create a white pixmap
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or_else(|| {
        PDFError::Generic(format!("Failed to create {}x{} pixmap", width, height))
    })?;

    // Fill with white background
    pixmap.fill(tiny_skia::Color::WHITE);

    // Create rendering device
    let mut device = SkiaDevice::new(pixmap.as_mut(), font_cache);
    if std::env::var_os("PDFX_NATIVE_STANDARD_FONTS").is_some() {
        device.use_system_standard_fonts();
    }
    if let Some(dir) = std::env::var_os("PDFX_LIBERATION_FONTS_DIR") {
        let dir = std::path::PathBuf::from(&dir);
        if dir.is_dir() {
            LIBERATION_FONT_DIR
                .set(dir.to_string_lossy().into_owned())
                .ok();
            device.set_standard_font_resolver(liberation_resolver_fn);
        }
    }

    // Viewport scale must be applied inside interpret (page CTM + root_ctm).
    // Setting device.set_matrix here alone is not enough: interpret used to
    // overwrite CTM with the unscaled page_initial_transform, leaving content
    // at 1× in the corner of a scaled pixmap.
    // Reference: pdf.js/src/display/display_utils.js - PageViewport
    interpret_with_scale(resolved, &mut device, scale)?;

    // Move the pixmap's backing buffer out directly (avoids a full-page copy
    // and transient 2x peak allocation per page).
    drop(device);
    let pixels = pixmap.take();

    Ok((width, height, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_basicapi() -> Option<PDFDocument> {
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../tests/fixtures/pdfs/basicapi.pdf"),
        )
        .ok()?;
        PDFDocument::open(bytes).ok()
    }

    fn pixels(result: &PDFResult<(u32, u32, Vec<u8>)>) -> (u32, u32, &[u8]) {
        let (w, h, data) = result.as_ref().expect("page renders");
        (*w, *h, data.as_slice())
    }

    #[test]
    fn pool_matches_serial_for_every_worker_count() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        let scale = Some(1.5);
        let serial: Vec<_> = (0..n).map(|i| doc.render_page_to_image(i, scale)).collect();
        let resolved: Vec<_> = (0..n).map(|i| doc.resolve_page(i)).collect();

        // Worker counts that do and do not divide the page count.
        for workers in [1, 2, 3, 16] {
            let pooled = render_on_pool(&resolved, scale, workers);
            assert_eq!(pooled.len(), n, "one result per page, in order");
            for i in 0..n {
                assert_eq!(
                    pixels(&pooled[i]),
                    pixels(&serial[i]),
                    "page {i} with {workers} workers"
                );
            }
        }
    }

    #[test]
    fn pool_reports_a_panicking_page_and_keeps_rendering() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        let scale = Some(1.0);
        let resolved: Vec<_> = (0..n).map(|i| doc.resolve_page(i)).collect();
        let bad = n / 2;
        // One worker, so every page after `bad` is rendered by the worker
        // that caught the panic, on the font cache it cleared afterwards.
        let pooled = render_on_pool_with(&resolved, 1, |i, page, font_cache| {
            if i == bad {
                panic!("test-injected render panic on page {i}");
            }
            render_resolved_page(page, scale, font_cache)
        });

        // Returning at all is the point: `thread::scope` unwinds the caller
        // when a scoped thread panics.
        assert_eq!(pooled.len(), n, "one result per page");
        match pooled[bad].as_ref() {
            Err(PDFError::Generic(message)) => assert!(
                message.contains("render thread panicked on page")
                    && message.contains("test-injected render panic"),
                "the panic text is reported, got: {message}"
            ),
            other => panic!("page {bad} should report Err, got {other:?}"),
        }
        for (i, result) in pooled.iter().enumerate() {
            if i != bad {
                assert_eq!(
                    pixels(result),
                    pixels(&doc.render_page_to_image(i, scale)),
                    "page {i} alongside a panicking page"
                );
            }
        }
    }

    #[test]
    fn streaming_matches_serial_for_every_worker_count() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        let scale = Some(1.5);
        let pages: Vec<usize> = (0..n).collect();
        let serial: Vec<_> = pages
            .iter()
            .map(|&i| doc.render_page_to_image(i, scale))
            .collect();

        type StreamSlot = Mutex<Option<(usize, PDFResult<PagePixels>)>>;
        for workers in [1, 2, 3, 16] {
            let slots: Vec<StreamSlot> = (0..n).map(|_| Mutex::new(None)).collect();
            render_streaming_on_pool_with(
                &mut doc,
                &pages,
                workers,
                |_seq, page, font_cache| render_resolved_page(page, scale, font_cache),
                |seq, page_index, result| {
                    let prev = slots[seq].lock().unwrap().replace((page_index, result));
                    assert!(prev.is_none(), "page slot {seq} delivered more than once");
                },
            );
            for (i, slot) in slots.into_iter().enumerate() {
                let (page_index, result) = slot
                    .into_inner()
                    .unwrap()
                    .expect("every requested page must be delivered");
                assert_eq!(page_index, i, "page_index matches page_indices[seq]");
                assert_eq!(
                    pixels(&result),
                    pixels(&serial[i]),
                    "streaming page {i} with {workers} workers"
                );
            }
        }
    }

    #[test]
    fn streaming_bounds_live_buffers_to_worker_count() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        // Repeat pages to build a batch much larger than the worker count.
        let pages: Vec<usize> = (0..24).map(|i| i % n).collect();
        let workers = 2;
        let live_buffers = AtomicUsize::new(0);
        let peak_buffers = AtomicUsize::new(0);
        let delivered = AtomicUsize::new(0);

        render_streaming_on_pool_with(
            &mut doc,
            &pages,
            workers,
            |_seq, page, font_cache| {
                let out = render_resolved_page(page, Some(1.0), font_cache);
                let live = live_buffers.fetch_add(1, Ordering::SeqCst) + 1;
                peak_buffers.fetch_max(live, Ordering::SeqCst);
                out
            },
            |_seq, _page_index, result| {
                assert!(result.is_ok(), "streamed page should render");
                // Buffer is dropped when `result` leaves this callback.
                drop(result);
                live_buffers.fetch_sub(1, Ordering::SeqCst);
                delivered.fetch_add(1, Ordering::SeqCst);
            },
        );

        assert_eq!(delivered.load(Ordering::SeqCst), pages.len());
        assert_eq!(live_buffers.load(Ordering::SeqCst), 0);
        assert!(
            peak_buffers.load(Ordering::SeqCst) <= workers,
            "at most {workers} RGBA buffers may exist simultaneously, peaked at {}",
            peak_buffers.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn streaming_reports_panicking_page_and_keeps_rendering() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        let pages: Vec<usize> = (0..n).collect();
        let scale = Some(1.0);
        let bad = n / 2;
        let slots: Vec<Mutex<Option<PDFResult<PagePixels>>>> =
            (0..n).map(|_| Mutex::new(None)).collect();

        render_streaming_on_pool_with(
            &mut doc,
            &pages,
            1,
            |seq, page, font_cache| {
                if seq == bad {
                    panic!("test-injected streaming panic on page {seq}");
                }
                render_resolved_page(page, scale, font_cache)
            },
            |seq, _page_index, result| {
                *slots[seq].lock().unwrap() = Some(result);
            },
        );

        let results: Vec<_> = slots
            .into_iter()
            .map(|s| s.into_inner().unwrap().expect("every page delivered"))
            .collect();
        match results[bad].as_ref() {
            Err(PDFError::Generic(message)) => assert!(
                message.contains("render thread panicked on page")
                    && message.contains("test-injected streaming panic"),
                "streaming panic text reported, got: {message}"
            ),
            other => panic!("page {bad} should report Err, got {other:?}"),
        }
        for (i, result) in results.iter().enumerate() {
            if i != bad {
                assert_eq!(
                    pixels(result),
                    pixels(&doc.render_page_to_image(i, scale)),
                    "streaming page {i} alongside a panicking page"
                );
            }
        }
    }

    #[test]
    fn streaming_callback_panic_does_not_deadlock() {
        let Some(mut doc) = open_basicapi() else {
            eprintln!("skipping: basicapi.pdf fixture not present");
            return;
        };
        let n = doc.page_count().expect("page count") as usize;
        // Many more pages than the queue bound (1) so the producer MUST block
        // if the worker dies without disconnecting the channel.
        let pages: Vec<usize> = (0..8).map(|i| i % n).collect();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            render_streaming_on_pool_with(
                &mut doc,
                &pages,
                1,
                |_seq, page, font_cache| render_resolved_page(page, Some(0.5), font_cache),
                |seq, _page_index, _result| {
                    if seq == 0 {
                        panic!("callback panic must unwind without deadlocking producer");
                    }
                },
            );
        }));
        assert!(
            outcome.is_err(),
            "a panic inside the caller's on_page callback must propagate out of the scope"
        );
    }
}
