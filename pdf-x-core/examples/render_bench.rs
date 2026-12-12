//! Quick serial-vs-parallel render benchmark with a correctness gate.
//!
//! ```text
//! render_bench <file.pdf> [scale] [max_pages]
//! ```
//!
//! Times `render_page_to_image` in a loop (serial) against
//! `render_pages_to_images` (resolve serially, interpret + rasterize on a
//! bounded worker pool — `pdf_x_device_tinyskia::render_thread_count()`
//! workers claiming pages from a shared cursor). Both passes run on
//! a warm document (pages pre-resolved + serially rendered once, untimed),
//! so the numbers isolate interpret/raster work:
//!
//! - serial keeps its persistent font cache (its design advantage);
//! - each pool worker starts with an empty font cache and keeps it across
//!   the pages it renders; parsed font programs and glyph outlines are
//!   shared process-wide.
//!
//! Each timed pass also reports process CPU time (user + sys over all
//! threads, exited ones included). A parallel pass that burns far more CPU
//! than the serial one for the same pixels is contending for something
//! (SMT siblings, memory), not doing extra work — pin it with `taskset` to
//! tell the two apart.
//!
//! `PDFX_RENDER_THREADS` sets the pool size; `PDFX_BENCH_PAR_REPEAT=<n>`
//! appends `n` untimed parallel passes (for profiling the parallel phase).
//!
//! Fails (exit 1) if any page's pixels differ between the two paths.
use pdf_x_core::core::PDFDocument;
use pdf_x_device_tinyskia::RenderToImage;
use std::env;
use std::fs;
use std::time::Instant;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: render_bench <file.pdf> [scale] [max_pages]");
        std::process::exit(2);
    }
    let path = &args[1];
    let scale: f32 = args.get(2).map(|s| s.parse().unwrap_or(1.0)).unwrap_or(1.0);
    let max_pages: Option<usize> = args.get(3).and_then(|s| s.parse().ok());

    let data = fs::read(path).expect("read pdf");
    let t0 = Instant::now();
    let mut doc = PDFDocument::open(data).expect("open");
    println!("open: {:>8.1} ms", t0.elapsed().as_secs_f64() * 1e3);

    let n = doc.page_count().expect("page count") as usize;
    let n = max_pages.map_or(n, |m| n.min(m));
    let pages: Vec<usize> = (0..n).collect();
    println!(
        "pages: {n}  scale: {scale}  threads available: {}",
        num_threads()
    );

    // Warm the document: resolve + serial-render every page once, untimed.
    // Both timed passes then share hot DocStore/xref caches. KEEP the cold
    // render output — comparing cold-serial vs warm-serial vs parallel is
    // how we tell a cache-semantics difference from a parallel race.
    let t1 = Instant::now();
    let cold: Vec<_> = pages
        .iter()
        .map(|&i| doc.render_page_to_image(i, Some(scale)))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|r| r.ok())
        .collect::<Vec<_>>();
    println!(
        "warmup (serial, untimed): {:>8.1} ms",
        t1.elapsed().as_secs_f64() * 1e3
    );

    // Serial, timed (persistent font cache is now hot — its design perk).
    let t2 = Instant::now();
    let cpu2 = proc_cpu_seconds();
    let serial: Vec<_> = pages
        .iter()
        .map(|&i| doc.render_page_to_image(i, Some(scale)))
        .collect();
    let serial_ms = t2.elapsed().as_secs_f64() * 1e3;
    let (su, ss) = proc_cpu_seconds();
    let serial_cpu = su - cpu2.0 + ss - cpu2.1;
    println!(
        "serial:  {:>8.1} ms  ({:.1} ms/page)  cpu {:.1}s",
        serial_ms,
        serial_ms / n as f64,
        serial_cpu
    );

    // Parallel, timed (each worker starts with an empty font cache).
    let t3 = Instant::now();
    let cpu3 = proc_cpu_seconds();
    let parallel = doc.render_pages_to_images(&pages, Some(scale));
    let parallel_ms = t3.elapsed().as_secs_f64() * 1e3;
    let (pu, ps) = proc_cpu_seconds();
    let parallel_cpu = pu - cpu3.0 + ps - cpu3.1;
    let cpu4 = proc_cpu_seconds();
    let parallel2 = doc.render_pages_to_images(&pages, Some(scale));
    let (p2u, p2s) = proc_cpu_seconds();
    let parallel2_cpu = p2u - cpu4.0 + p2s - cpu4.1;
    println!(
        "parallel:{:>8.1} ms  ({:.1} ms/page)  speedup: {:.2}x  cpu {:.1}s = {:.1}x serial (user {:.1} sys {:.1}) [par2 cpu {:.1}s]",
        parallel_ms,
        parallel_ms / n as f64,
        serial_ms / parallel_ms,
        parallel_cpu,
        parallel_cpu / serial_cpu,
        pu - cpu3.0,
        ps - cpu3.1,
        parallel2_cpu
    );

    fn diff_count(
        a: &Vec<Option<(u32, u32, Vec<u8>)>>,
        b: &Vec<Option<(u32, u32, Vec<u8>)>>,
    ) -> usize {
        a.iter()
            .zip(b)
            .filter(|(x, y)| match (x, y) {
                (Some((w1, h1, d1)), Some((w2, h2, d2))) => w1 != w2 || h1 != h2 || d1 != d2,
                _ => true,
            })
            .count()
    }
    let par2opts: Vec<Option<(u32, u32, Vec<u8>)>> =
        parallel2.iter().map(|r| r.as_ref().ok().cloned()).collect();
    let seropts: Vec<Option<(u32, u32, Vec<u8>)>> =
        serial.iter().map(|r| r.as_ref().ok().cloned()).collect();
    println!(
        "diag: cold-serial vs warm-serial differ on {} pages",
        diff_count(&cold, &seropts)
    );
    println!(
        "diag: cold-serial vs parallel-1  differ on {} pages",
        diff_count(&cold, &par2opts)
    );
    println!(
        "diag: parallel-1 vs parallel-2  differ on {} pages (nonzero => RACE)",
        parallel
            .iter()
            .zip(parallel2.iter())
            .filter(|(x, y)| match (x, y) {
                (Ok((w1, h1, d1)), Ok((w2, h2, d2))) => w1 != w2 || h1 != h2 || d1 != d2,
                _ => true,
            })
            .count()
    );

    // Adjudication dump: write both sides' raw pages when DUMP_DIR is set.
    if let Ok(dir) = env::var("DUMP_DIR") {
        for (i, r) in serial.iter().enumerate() {
            if let Ok((w, h, d)) = r {
                let mut buf = Vec::with_capacity(8 + d.len());
                buf.extend_from_slice(&(w.to_le_bytes()));
                buf.extend_from_slice(&(h.to_le_bytes()));
                buf.extend_from_slice(d);
                let _ = fs::write(format!("{dir}/serial_{i}.raw"), buf);
            }
        }
        for (i, r) in parallel.iter().enumerate() {
            if let Ok((w, h, d)) = r {
                let mut buf = Vec::with_capacity(8 + d.len());
                buf.extend_from_slice(&(w.to_le_bytes()));
                buf.extend_from_slice(&(h.to_le_bytes()));
                buf.extend_from_slice(d);
                let _ = fs::write(format!("{dir}/parallel_{i}.raw"), buf);
            }
        }
    }

    // Correctness gate: identical pixels, page by page.
    let mut mismatches = 0;
    for (i, (s, p)) in serial.iter().zip(parallel.iter()).enumerate() {
        match (s, p) {
            (Ok((w1, h1, d1)), Ok((w2, h2, d2))) => {
                if w1 != w2 || h1 != h2 || d1 != d2 {
                    mismatches += 1;
                    if mismatches <= 3 {
                        eprintln!(
                            "MISMATCH page {i}: {w1}x{h1} vs {w2}x{h2}, bytes {} vs {}",
                            d1.len(),
                            d2.len()
                        );
                    }
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                mismatches += 1;
                eprintln!("ERROR page {i}: {e}");
            }
        }
    }
    if mismatches > 0 {
        eprintln!("{mismatches}/{n} pages differ between serial and parallel");
        std::process::exit(1);
    }
    println!("pixels: identical on all {n} pages");

    // Optional steady-state parallel passes, for profiling the parallel phase.
    if let Some(reps) = env::var("PDFX_BENCH_PAR_REPEAT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        for _ in 0..reps {
            let _ = doc.render_pages_to_images(&pages, Some(scale));
        }
    }
}

fn num_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Process CPU time (user, sys; seconds) from /proc/self/stat — aggregates
/// every thread, including ones that already exited.
fn proc_cpu_seconds() -> (f64, f64) {
    let stat = fs::read_to_string("/proc/self/stat").expect("read /proc/self/stat");
    let fields = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>();
    // fields[11]=utime, [12]=stime (0-based after the comm split), clock ticks.
    let ut: f64 = fields[11].parse().unwrap();
    let st: f64 = fields[12].parse().unwrap();
    (ut / 100.0, st / 100.0)
}
