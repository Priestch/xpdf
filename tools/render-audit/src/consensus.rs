//! PDFium-Primary multi-oracle consensus arbitration.
//!
//! Policy ("以 PDFium 为准"):
//! - **PDFium (`P`) is the #1 Ground Truth** whenever it renders a page
//!   successfully. `pdf.js` (`J`) and `hayro` (`H`) are diagnostic peers, used
//!   as fallback primary oracles ONLY when PDFium itself failed/timed out.
//! - If `pdf-x` matches `pdf.js` or `hayro`, **but diverges from PDFium**, the
//!   page MUST NOT pass; it is classified as `MatchesPeerNotPdfium` (with
//!   `outlier_score` measured strictly against PDFium) so we align `pdf-x` to
//!   PDFium rather than silently inheriting `pdf.js`/`hayro` quirks.

use serde::{Deserialize, Serialize};

use crate::metrics::{PairMetrics, RgbBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Pixel-exact or pure anti-aliasing/sub-pixel difference vs the primary
    /// oracle (PDFium when available).
    PassExactOrAa,
    /// Small acceptable difference vs the primary oracle (cosmetic).
    PassMinor,
    /// pdf-x matches pdf.js or hayro, but diverges significantly from PDFium.
    MatchesPeerNotPdfium,
    /// Strict 4-way chaotic split where PDFium, pdf.js, hayro, and pdf-x all
    /// disagree substantially with each other.
    EngineVariance,
    /// Indisputable pdf-x content defect vs PDFium (or fallback primary).
    PdfxBugDefect,
    /// pdf-x crashed/errored, blanked the page, or diverged catastrophically
    /// (>= 10% BT-sig or viewport size mismatch) from PDFium.
    PdfxBugCritical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbitrationResult {
    pub verdict: Verdict,
    /// Ranking for the report (higher = more severe divergence from PDFium).
    pub outlier_score: f64,
    pub reason: String,
    pub primary_oracle: Option<String>,
}

fn is_close(m: &PairMetrics) -> bool {
    !m.size_mismatch && m.bt_sig_pct < 0.50 && m.max_tile_bt_pct < 20.0
}

fn is_acceptable(m: &PairMetrics) -> bool {
    !m.size_mismatch && m.bt_sig_pct < 2.00 && m.max_tile_bt_pct < 35.0
}

fn is_peer_match(m: &PairMetrics) -> bool {
    !m.size_mismatch && m.bt_sig_pct < 1.50 && m.max_tile_bt_pct < 30.0
}

/// Arbitrate one page with strict PDFium-first priority (`P -> J -> H`).
#[allow(clippy::too_many_arguments)]
pub fn arbitrate(
    x: Option<&RgbBuf>,
    x_error: Option<&str>,
    j: Option<&RgbBuf>,
    p: Option<&RgbBuf>,
    h: Option<&RgbBuf>,
    x_j: &PairMetrics,
    x_p: &PairMetrics,
    x_h: &PairMetrics,
    j_p: &PairMetrics,
    j_h: &PairMetrics,
    p_h: &PairMetrics,
) -> ArbitrationResult {
    // 1. pdf-x produced no render at all.
    if x.is_none() {
        let err = x_error.unwrap_or("no pdf-x output");
        if p.is_some() || j.is_some() || h.is_some() {
            let primary = if p.is_some() {
                "pdfium"
            } else if j.is_some() {
                "pdfjs"
            } else {
                "hayro"
            };
            return ArbitrationResult {
                verdict: Verdict::PdfxBugCritical,
                outlier_score: 100.0,
                reason: format!("pdf-x failed: {err}"),
                primary_oracle: Some(primary.to_string()),
            };
        }
        return ArbitrationResult {
            verdict: Verdict::EngineVariance,
            outlier_score: 0.0,
            reason: format!("all engines failed (pdf-x: {err})"),
            primary_oracle: None,
        };
    }
    let x = x.unwrap();

    // 2. Choose primary oracle in strict priority order: P -> J -> H.
    let (primary_name, primary_buf, x_ref): (&str, &RgbBuf, &PairMetrics) = if let Some(pb) = p {
        ("pdfium", pb, x_p)
    } else if let Some(jb) = j {
        ("pdfjs", jb, x_j)
    } else if let Some(hb) = h {
        ("hayro", hb, x_h)
    } else {
        return ArbitrationResult {
            verdict: Verdict::EngineVariance,
            outlier_score: 0.0,
            reason: "no oracle render available".to_string(),
            primary_oracle: None,
        };
    };

    // 3. Catastrophic blank / content loss vs primary oracle.
    let primary_ink = primary_buf.ink_pct();
    if primary_ink >= 1.0 && x.ink_pct() < 0.10 * primary_ink {
        return ArbitrationResult {
            verdict: Verdict::PdfxBugCritical,
            outlier_score: 95.0,
            reason: format!(
                "pdf-x ink {:.2}% vs {primary_name} ink {:.2}% (blank/lost content)",
                x.ink_pct(),
                primary_ink
            ),
            primary_oracle: Some(primary_name.to_string()),
        };
    }

    // 4. Direct match vs primary oracle.
    if is_close(x_ref) {
        return ArbitrationResult {
            verdict: Verdict::PassExactOrAa,
            outlier_score: 0.0,
            reason: format!(
                "close to {primary_name} (bt {:.2}%, worst tile {:.1}%)",
                x_ref.bt_sig_pct, x_ref.max_tile_bt_pct
            ),
            primary_oracle: Some(primary_name.to_string()),
        };
    }
    if is_acceptable(x_ref) {
        return ArbitrationResult {
            verdict: Verdict::PassMinor,
            outlier_score: x_ref.bt_sig_pct,
            reason: format!(
                "acceptable vs {primary_name} (bt {:.2}%, worst tile {:.1}%)",
                x_ref.bt_sig_pct, x_ref.max_tile_bt_pct
            ),
            primary_oracle: Some(primary_name.to_string()),
        };
    }

    // 5. Diverges from primary: compute outlier score strictly against primary.
    let mut score = (x_ref.bt_sig_pct * 2.0 + 0.35 * x_ref.max_tile_bt_pct).max(1.0);
    if x_ref.size_mismatch {
        score += 50.0;
    }
    let outlier_score = score.clamp(1.0, 99.0);

    // 6. MatchesPeerNotPdfium: pdf-x matches pdf.js or hayro, but NOT PDFium.
    if primary_name == "pdfium" {
        let matched_j = j.is_some() && is_peer_match(x_j);
        let matched_h = h.is_some() && is_peer_match(x_h);
        if matched_j || matched_h {
            let peers = match (matched_j, matched_h) {
                (true, true) => format!(
                    "pdf.js (bt {:.2}%) & hayro (bt {:.2}%)",
                    x_j.bt_sig_pct, x_h.bt_sig_pct
                ),
                (true, false) => format!("pdf.js (bt {:.2}%)", x_j.bt_sig_pct),
                (false, true) => format!("hayro (bt {:.2}%)", x_h.bt_sig_pct),
                (false, false) => unreachable!(),
            };
            return ArbitrationResult {
                verdict: Verdict::MatchesPeerNotPdfium,
                outlier_score,
                reason: format!(
                    "pdf-x matches {peers} but diverges from pdfium (bt {:.2}%, worst tile {:.1}%)",
                    x_ref.bt_sig_pct, x_ref.max_tile_bt_pct
                ),
                primary_oracle: Some("pdfium".to_string()),
            };
        }
    }

    // 7. Strict 4-way chaotic EngineVariance (only when !size_mismatch and all 3 oracles exist).
    if !x_ref.size_mismatch
        && p.is_some()
        && j.is_some()
        && h.is_some()
        && j_p.bt_sig_pct >= 5.0
        && p_h.bt_sig_pct >= 5.0
        && j_h.bt_sig_pct >= 4.0
        && x_ref.bt_sig_pct <= 1.3 * j_p.bt_sig_pct.max(p_h.bt_sig_pct) + 2.0
    {
        return ArbitrationResult {
            verdict: Verdict::EngineVariance,
            outlier_score: x_ref.bt_sig_pct.clamp(1.0, 99.0),
            reason: format!(
                "4-way engine variance (J-P {:.2}%, P-H {:.2}%, J-H {:.2}%, X-P {:.2}%)",
                j_p.bt_sig_pct, p_h.bt_sig_pct, j_h.bt_sig_pct, x_ref.bt_sig_pct
            ),
            primary_oracle: Some("pdfium".to_string()),
        };
    }

    // 8. Indisputable pdf-x bug vs primary oracle.
    if x_ref.bt_sig_pct >= 10.0 || x_ref.size_mismatch {
        return ArbitrationResult {
            verdict: Verdict::PdfxBugCritical,
            outlier_score,
            reason: format!(
                "pdf-x critical divergence vs {primary_name} (bt {:.2}%, worst tile {:.1}%{})",
                x_ref.bt_sig_pct,
                x_ref.max_tile_bt_pct,
                if x_ref.size_mismatch { ", size mismatch" } else { "" }
            ),
            primary_oracle: Some(primary_name.to_string()),
        };
    }

    ArbitrationResult {
        verdict: Verdict::PdfxBugDefect,
        outlier_score,
        reason: format!(
            "pdf-x defect vs {primary_name} (bt {:.2}%, worst tile {:.1}%)",
            x_ref.bt_sig_pct, x_ref.max_tile_bt_pct
        ),
        primary_oracle: Some(primary_name.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(w: u32, h: u32) -> RgbBuf {
        RgbBuf { width: w, height: h, rgb: vec![255; (w * h * 3) as usize] }
    }

    fn black(w: u32, h: u32) -> RgbBuf {
        RgbBuf { width: w, height: h, rgb: vec![0; (w * h * 3) as usize] }
    }

    fn m(bt: f64, tile: f64) -> PairMetrics {
        PairMetrics { bt_sig_pct: bt, max_tile_bt_pct: tile, ..Default::default() }
    }

    fn sized(bt: f64, tile: f64) -> PairMetrics {
        PairMetrics { bt_sig_pct: bt, max_tile_bt_pct: tile, size_mismatch: true, ..Default::default() }
    }

    const Z: PairMetrics = PairMetrics {
        size_mismatch: false,
        width_a: 0,
        height_a: 0,
        width_b: 0,
        height_b: 0,
        raw_max_delta: 0,
        raw_diff_pct: 0.0,
        raw_sig_pct: 0.0,
        bt_sig_pct: 0.0,
        max_tile_bt_pct: 0.0,
        max_tile_mean_delta: 0.0,
        worst_tile_bbox: [0, 0, 0, 0],
        bad_tile_count: 0,
    };

    fn page() -> RgbBuf {
        white(64, 64)
    }

    #[test]
    fn pass_exact_or_aa_prefers_pdfium() {
        let r = arbitrate(
            Some(&page()),
            None,
            Some(&page()),
            Some(&page()),
            Some(&page()),
            &m(12.0, 40.0),
            &m(0.1, 2.0),
            &m(12.0, 40.0),
            &m(12.0, 40.0),
            &Z,
            &m(12.0, 40.0),
        );
        assert_eq!(r.verdict, Verdict::PassExactOrAa);
        assert_eq!(r.primary_oracle.as_deref(), Some("pdfium"));
        assert_eq!(r.outlier_score, 0.0);
    }

    #[test]
    fn fallback_to_pdfjs_then_hayro_only_when_pdfium_absent() {
        let r_j = arbitrate(Some(&page()), None, Some(&page()), None, Some(&page()), &m(0.2, 5.0), &Z, &m(9.0, 30.0), &Z, &Z, &Z);
        assert_eq!(r_j.verdict, Verdict::PassExactOrAa);
        assert_eq!(r_j.primary_oracle.as_deref(), Some("pdfjs"));

        let r_h = arbitrate(Some(&page()), None, None, None, Some(&page()), &Z, &Z, &m(0.2, 5.0), &Z, &Z, &Z);
        assert_eq!(r_h.verdict, Verdict::PassExactOrAa);
        assert_eq!(r_h.primary_oracle.as_deref(), Some("hayro"));
    }

    #[test]
    fn pass_minor_against_pdfium() {
        let r = arbitrate(Some(&page()), None, None, Some(&page()), None, &Z, &m(1.2, 25.0), &Z, &Z, &Z, &Z);
        assert_eq!(r.verdict, Verdict::PassMinor);
        assert_eq!(r.primary_oracle.as_deref(), Some("pdfium"));
        assert!((r.outlier_score - 1.2).abs() < 1e-9);
    }

    #[test]
    fn matches_pdfjs_but_not_pdfium_must_not_pass() {
        // Core policy: X == J, J != P -> MatchesPeerNotPdfium, scored vs PDFium!
        let r = arbitrate(
            Some(&page()),
            None,
            Some(&page()),
            Some(&page()),
            None,
            &m(0.1, 2.0),
            &m(15.0, 60.0),
            &Z,
            &m(15.0, 60.0),
            &Z,
            &Z,
        );
        assert_eq!(r.verdict, Verdict::MatchesPeerNotPdfium);
        assert_eq!(r.primary_oracle.as_deref(), Some("pdfium"));
        assert!((r.outlier_score - (15.0 * 2.0 + 0.35 * 60.0)).abs() < 1e-9);
    }

    #[test]
    fn matches_hayro_but_not_pdfium_must_not_pass() {
        let r = arbitrate(
            Some(&page()),
            None,
            Some(&page()),
            Some(&page()),
            Some(&page()),
            &m(8.0, 40.0),
            &m(8.0, 40.0),
            &m(0.2, 5.0),
            &m(0.5, 5.0),
            &m(8.0, 40.0),
            &m(8.0, 40.0),
        );
        assert_eq!(r.verdict, Verdict::MatchesPeerNotPdfium);
        assert_eq!(r.primary_oracle.as_deref(), Some("pdfium"));
        assert!((r.outlier_score - (8.0 * 2.0 + 0.35 * 40.0)).abs() < 1e-9);
    }

    #[test]
    fn strict_four_way_engine_variance() {
        let r = arbitrate(
            Some(&page()),
            None,
            Some(&page()),
            Some(&page()),
            Some(&page()),
            &m(6.0, 40.0),
            &m(8.0, 40.0),
            &m(7.0, 40.0),
            &m(8.0, 40.0),
            &m(6.0, 40.0),
            &m(7.0, 40.0),
        );
        assert_eq!(r.verdict, Verdict::EngineVariance);
    }

    #[test]
    fn pdfx_bug_defect_vs_pdfium() {
        let r = arbitrate(
            Some(&page()),
            None,
            Some(&page()),
            Some(&page()),
            None,
            &m(5.0, 30.0),
            &m(6.0, 30.0),
            &Z,
            &m(0.5, 5.0),
            &Z,
            &Z,
        );
        assert_eq!(r.verdict, Verdict::PdfxBugDefect);
        assert_eq!(r.primary_oracle.as_deref(), Some("pdfium"));
        assert!((r.outlier_score - (6.0 * 2.0 + 0.35 * 30.0)).abs() < 1e-9);
    }

    #[test]
    fn pdfx_bug_critical_on_error_and_all_failed() {
        let r = arbitrate(None, Some("open: bad xref"), None, Some(&page()), None, &Z, &Z, &Z, &Z, &Z, &Z);
        assert_eq!(r.verdict, Verdict::PdfxBugCritical);
        assert_eq!(r.outlier_score, 100.0);

        let all_fail = arbitrate(None, Some("bad"), None, None, None, &Z, &Z, &Z, &Z, &Z, &Z);
        assert_eq!(all_fail.verdict, Verdict::EngineVariance);
        assert_eq!(all_fail.outlier_score, 0.0);
    }

    #[test]
    fn pdfx_bug_critical_on_blank_and_size_mismatch() {
        let r_blank = arbitrate(
            Some(&white(64, 64)),
            None,
            None,
            Some(&black(64, 64)),
            None,
            &Z,
            &m(100.0, 100.0),
            &Z,
            &Z,
            &Z,
            &Z,
        );
        assert_eq!(r_blank.verdict, Verdict::PdfxBugCritical);
        assert_eq!(r_blank.outlier_score, 95.0);

        let r_size = arbitrate(
            Some(&page()),
            None,
            None,
            Some(&page()),
            None,
            &Z,
            &sized(1.0, 5.0),
            &Z,
            &Z,
            &Z,
            &Z,
        );
        assert_eq!(r_size.verdict, Verdict::PdfxBugCritical);
        assert!(r_size.outlier_score >= 50.0);
    }
}
