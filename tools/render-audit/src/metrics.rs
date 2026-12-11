//! Image comparison metrics for the render audit.
//!
//! Two families, deliberately:
//! - **raw** per-channel deltas: sensitive to sub-pixel shifts and
//!   anti-aliasing differences (a 1px shifted stroke lights up even though
//!   every human would call the renders identical);
//! - **Birchfield-Tomasi** dissimilarity (`bt_*`): the classic stereo-matching
//!   measure that tolerates small shifts by comparing each pixel against the
//!   intensity *range* of the other image's 3x3 neighborhood, so pure
//!   sub-pixel/AA variance scores ~0 while missing (or added) content does
//!   not. pdfium's image_diff only thresholds raw deltas; we need both to
//!   separate "engine convention" from "pdf-x lost something".
//!
//! Tile metrics localize *where* the divergence is: a missing 8x8 glyph on a
//! 600x800 page is only 0.013% of pixels (invisible in a global threshold)
//! but fills 25% of its 16x16 tile.

use serde::{Deserialize, Serialize};

/// Channel delta above which a pixel counts as "significantly" different
/// (pdfium image_diff's default perceptual slack).
const SIGNIFICANT_DELTA: u8 = 16;

/// Tile edge for the localizing metrics.
const TILE: u32 = 16;

/// Opaque-white-composited RGB raster, the common denominator all four
/// engines' output is normalized into before comparison.
#[derive(Debug, Clone)]
pub struct RgbBuf {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

impl RgbBuf {
    /// Composite straight-alpha RGBA over white (pdf.js / PDFium PNG output).
    pub fn from_straight_rgba(width: u32, height: u32, rgba: &[u8]) -> RgbBuf {
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for px in rgba.chunks_exact(4) {
            let a = px[3] as u32;
            for c in 0..3 {
                let v = px[c] as u32;
                rgb.push(((v * a + 255 * (255 - a) + 127) / 255) as u8);
            }
        }
        RgbBuf { width, height, rgb }
    }

    /// Composite premultiplied-alpha RGBA over white (tiny-skia output).
    pub fn from_premultiplied_rgba(width: u32, height: u32, rgba: &[u8]) -> RgbBuf {
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for px in rgba.chunks_exact(4) {
            let a = px[3] as u32;
            for c in 0..3 {
                rgb.push((px[c] as u32 + (255 - a)).min(255) as u8);
            }
        }
        RgbBuf { width, height, rgb }
    }

    fn px(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.width + x) * 3) as usize;
        [self.rgb[i], self.rgb[i + 1], self.rgb[i + 2]]
    }

    /// Share of pixels carrying any ink (any channel < 245, i.e. not white
    /// enough to be paper). Used to detect catastrophic blank/lost-content
    /// renders where diff metrics against oracles are meaningless.
    pub fn ink_pct(&self) -> f64 {
        if self.rgb.is_empty() {
            return 0.0;
        }
        let ink = self
            .rgb
            .chunks_exact(3)
            .filter(|c| c[0].min(c[1]).min(c[2]) < 245)
            .count();
        100.0 * ink as f64 / (self.width * self.height) as f64
    }
}

/// Per-pixel-pair comparison result between two `RgbBuf`s (a = oracle,
/// b = candidate; the metrics are symmetric except for the width/height
/// bookkeeping).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PairMetrics {
    /// Raster dims differ by more than 2px on either axis.
    pub size_mismatch: bool,
    pub width_a: u32,
    pub height_a: u32,
    pub width_b: u32,
    pub height_b: u32,
    /// Max per-channel |a-b| over the intersection.
    pub raw_max_delta: u8,
    /// % intersection pixels with any channel differing at all.
    pub raw_diff_pct: f64,
    /// % intersection pixels with a channel delta > 16.
    pub raw_sig_pct: f64,
    /// % intersection pixels that are BT-dissimilar (bt_delta > 16).
    pub bt_sig_pct: f64,
    /// Max over 16x16 tiles of the tile's BT-significant share.
    pub max_tile_bt_pct: f64,
    /// Max over 16x16 tiles of the tile's mean bt_delta.
    pub max_tile_mean_delta: f64,
    /// [x, y, w, h] of the tile with the highest tile_bt_pct.
    pub worst_tile_bbox: [u32; 4],
    /// Tiles whose BT-significant share reaches 15%.
    pub bad_tile_count: u32,
}

/// Min/max of one channel over a 3x3 neighborhood clamped to the image.
fn neighborhood_range(img: &RgbBuf, x: u32, y: u32, c: usize) -> (u8, u8) {
    let x0 = x.saturating_sub(1);
    let y0 = y.saturating_sub(1);
    let x1 = (x + 1).min(img.width - 1);
    let y1 = (y + 1).min(img.height - 1);
    let mut lo = u8::MAX;
    let mut hi = u8::MIN;
    for ny in y0..=y1 {
        for nx in x0..=x1 {
            let v = img.px(nx, ny)[c];
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    (lo, hi)
}

/// Distance of `v` outside the interval [lo, hi], 0 when inside.
fn interval_distance(v: u8, lo: u8, hi: u8) -> u32 {
    if v < lo {
        lo as u32 - v as u32
    } else if v > hi {
        v as u32 - hi as u32
    } else {
        0
    }
}

/// Compare two rasters; when `need_bt_map` is set, also return the per-pixel
/// symmetric BT delta over the intersection (for the diff-heatmap panel).
pub fn compare_with_bt_map(
    a: &RgbBuf,
    b: &RgbBuf,
    need_bt_map: bool,
) -> (PairMetrics, Option<Vec<u8>>) {
    // Compare over the intersection only: engines round raster dims
    // differently (pdf-x ceil, hayro floor); ±2px edges are convention.
    let w = a.width.min(b.width);
    let h = a.height.min(b.height);
    let mut m = PairMetrics {
        size_mismatch: a.width.abs_diff(b.width) > 2 || a.height.abs_diff(b.height) > 2,
        width_a: a.width,
        height_a: a.height,
        width_b: b.width,
        height_b: b.height,
        ..Default::default()
    };

    let mut raw_diff = 0u64;
    let mut raw_sig = 0u64;
    let mut bt_sig = 0u64;
    let mut bt_map = need_bt_map.then(|| vec![0u8; (w * h) as usize]);
    // Always materialized for the tile pass; cheap relative to the BT scan.
    let mut bt_all = vec![0u8; (w * h) as usize];

    for y in 0..h {
        for x in 0..w {
            let pa = a.px(x, y);
            let pb = b.px(x, y);
            let i = (y * w + x) as usize;
            let mut raw_delta = 0u32;
            let mut bt_delta = 0u32;
            for c in 0..3 {
                raw_delta = raw_delta.max(pa[c].abs_diff(pb[c]) as u32);
                // Symmetric BT: a's sample vs b's neighborhood range, and
                // vice versa; take the worse of the two directions.
                let (lo_b, hi_b) = neighborhood_range(b, x, y, c);
                let d_ab = interval_distance(pa[c], lo_b, hi_b);
                let (lo_a, hi_a) = neighborhood_range(a, x, y, c);
                let d_ba = interval_distance(pb[c], lo_a, hi_a);
                bt_delta = bt_delta.max(d_ab).max(d_ba);
            }
            let bt_delta = bt_delta.min(255) as u8;
            if raw_delta > 0 {
                raw_diff += 1;
            }
            if raw_delta > SIGNIFICANT_DELTA as u32 {
                raw_sig += 1;
            }
            if bt_delta > SIGNIFICANT_DELTA {
                bt_sig += 1;
            }
            bt_all[i] = bt_delta;
            if let Some(map) = bt_map.as_mut() {
                map[i] = bt_delta;
            }
            m.raw_max_delta = m.raw_max_delta.max(raw_delta.min(255) as u8);
        }
    }

    let total = (w * h) as f64;
    if total > 0.0 {
        m.raw_diff_pct = 100.0 * raw_diff as f64 / total;
        m.raw_sig_pct = 100.0 * raw_sig as f64 / total;
        m.bt_sig_pct = 100.0 * bt_sig as f64 / total;
    }

    // 16x16 tile pass over the intersection; sliver tiles at the right/bottom
    // edge carry no signal unless the page itself is tiny.
    let keep_edge_tiles = total < 64.0;
    let mut ty = 0;
    while ty < h {
        let mut tx = 0;
        while tx < w {
            let (ox, oy) = (tx, ty);
            let tw = TILE.min(w - tx);
            let th = TILE.min(h - ty);
            tx += TILE;
            if (tw * th) < 64 && !keep_edge_tiles {
                continue;
            }
            let mut tile_sig = 0u64;
            let mut tile_sum = 0u64;
            for y in oy..oy + th {
                let row = &bt_all[(y * w + ox) as usize..];
                for x in 0..tw {
                    let d = row[x as usize];
                    tile_sum += d as u64;
                    if d > SIGNIFICANT_DELTA {
                        tile_sig += 1;
                    }
                }
            }
            let tile_total = (tw * th) as f64;
            let tile_bt_pct = 100.0 * tile_sig as f64 / tile_total;
            let tile_mean = tile_sum as f64 / tile_total;
            if tile_bt_pct >= m.max_tile_bt_pct {
                m.max_tile_bt_pct = tile_bt_pct;
                m.worst_tile_bbox = [ox, oy, tw, th];
            }
            m.max_tile_mean_delta = m.max_tile_mean_delta.max(tile_mean);
            if tile_bt_pct >= 15.0 {
                m.bad_tile_count += 1;
            }
        }
        ty += TILE;
    }

    (m, bt_map)
}

/// Convenience wrapper dropping the BT map.
pub fn compare(a: &RgbBuf, b: &RgbBuf) -> PairMetrics {
    compare_with_bt_map(a, b, false).0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(w: u32, h: u32) -> RgbBuf {
        RgbBuf { width: w, height: h, rgb: vec![255; (w * h * 3) as usize] }
    }

    fn draw(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> RgbBuf {
        let mut buf = white(w, h);
        for y in 0..h {
            for x in 0..w {
                let c = f(x, y);
                let i = ((y * w + x) * 3) as usize;
                buf.rgb[i..i + 3].copy_from_slice(&c);
            }
        }
        buf
    }

    #[test]
    fn straight_and_premultiplied_composite_over_white() {
        // 50% transparent black: straight = 127ish, premultiplied = 0.
        let straight =
            RgbBuf::from_straight_rgba(1, 1, &[0, 0, 0, 128]);
        assert_eq!(straight.rgb[0] as u32, (0 * 128 + 255 * 127 + 127) / 255);
        let premul = RgbBuf::from_premultiplied_rgba(1, 1, &[0, 0, 0, 128]);
        assert_eq!(premul.rgb[0], 127);
        let opaque = RgbBuf::from_premultiplied_rgba(1, 1, &[10, 20, 30, 255]);
        assert_eq!(&opaque.rgb[..], &[10, 20, 30]);
    }

    #[test]
    fn ink_pct_counts_non_white_pixels() {
        let all_white = white(10, 10);
        assert_eq!(all_white.ink_pct(), 0.0);
        let mut one_black = white(10, 10);
        one_black.rgb[0] = 0;
        assert!((one_black.ink_pct() - 1.0).abs() < 1e-9);
    }

    /// (a) a 1px-shifted stroke with AA fringe: raw metrics fire, BT does not.
    #[test]
    fn shifted_aa_stroke_is_bt_clean_but_raw_noisy() {
        let a = draw(32, 32, |x, _| match x {
            9 | 11 => [128, 128, 128],
            10 => [0, 0, 0],
            _ => [255, 255, 255],
        });
        let b = draw(32, 32, |x, _| match x {
            10 | 12 => [128, 128, 128],
            11 => [0, 0, 0],
            _ => [255, 255, 255],
        });
        let m = compare(&a, &b);
        assert_eq!(m.bt_sig_pct, 0.0);
        assert!(m.raw_sig_pct > 0.0, "raw metrics must flag the shift");
        assert!(m.raw_max_delta > SIGNIFICANT_DELTA);
        assert!(!m.size_mismatch);
    }

    /// (b) a missing 1px black line is BT-visible.
    #[test]
    fn missing_thin_line_is_bt_significant() {
        let a = draw(32, 32, |x, _| if x == 16 { [0, 0, 0] } else { [255, 255, 255] });
        let b = white(32, 32);
        let m = compare(&a, &b);
        assert!(m.bt_sig_pct > 0.0);
    }

    /// (c) an 8x8 missing block hides in the global percentage but not in
    /// tiles — exactly the case the tile metrics exist for.
    #[test]
    fn small_missing_block_global_small_tile_large() {
        let a = draw(600, 800, |x, y| {
            if (100..108).contains(&x) && (100..108).contains(&y) {
                [0, 0, 0]
            } else {
                [255, 255, 255]
            }
        });
        let b = white(600, 800);
        let m = compare(&a, &b);
        assert!(m.bt_sig_pct < 0.05, "got {}", m.bt_sig_pct);
        assert!(m.max_tile_bt_pct >= 25.0, "got {}", m.max_tile_bt_pct);
        assert!(m.bad_tile_count >= 1);
        assert_eq!(m.worst_tile_bbox, [96, 96, 16, 16]);
    }

    #[test]
    fn size_mismatch_flagged_beyond_two_px() {
        let a = white(100, 100);
        let b = white(102, 100);
        assert!(!compare(&a, &b).size_mismatch);
        let c = white(103, 100);
        assert!(compare(&a, &c).size_mismatch);
    }
}
