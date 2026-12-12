//! Shading fill (`Device` method).

use super::*;

impl<'a> SkiaDevice<'a> {
    pub(super) fn draw_shading(
        &mut self,
        shading: &pdf_x_core::rendering::shading::Shading,
        ctm: &[f64; 6],
    ) -> PDFResult<()> {
        // Empty clip: nothing to paint.
        if self.current_state().clip_empty {
            return Ok(());
        }
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        let clip_mask = self.get_clip_mask();

        // Inverse CTM to map device pixels → shading space.
        let (a, b, c, d, e, f) = (
            ctm[0] as f32,
            ctm[1] as f32,
            ctm[2] as f32,
            ctm[3] as f32,
            ctm[4] as f32,
            ctm[5] as f32,
        );
        let det = a * d - b * c;
        if det.abs() < 1e-12 {
            return Ok(());
        }
        let inv_det = 1.0 / det;

        let clip_data = clip_mask.as_ref().map(|m| m.data());
        let opacity = self.current_state().opacity.clamp(0.0, 1.0);
        let sample_offset = if shading.uses_pixel_center_sampling() {
            0.5
        } else {
            0.0
        };

        // Mesh shadings (types 4-7) rasterize per triangle over its device
        // bbox — the pdf.js `drawTriangle` shape (display/pattern_helper.js):
        // O(Σ triangle bboxes) instead of the O(canvas pixels × triangles)
        // linear scan that `Shading::sample` performs per pixel below.
        // A mesh containing a numerically-unstable sliver triangle keeps the
        // generic path: a sliver's stretched containment region cannot be
        // bbox-pruned without changing output (pdfjs/issue18816).
        if let pdf_x_core::rendering::shading::ShadingKind::TriangleMesh {
            triangles,
            function,
        } = &shading.kind
            && triangles.iter().all(|t| !t.numerically_unstable())
        {
            self.draw_mesh_shading(
                shading,
                triangles,
                function.as_ref(),
                ctm,
                (a, b, c, d, e, f, inv_det),
                w,
                h,
                clip_data,
                opacity,
                sample_offset,
            );
            return Ok(());
        }

        for y in 0..h {
            for x in 0..w {
                let px = x as usize;
                let py = y as usize;
                let pixel_idx = py * w as usize + px;

                // Check clip mask
                let mask_alpha = if let Some(cd) = &clip_data {
                    let alpha = cd[pixel_idx] as f32 / 255.0;
                    if alpha <= 0.0 {
                        continue;
                    }
                    alpha
                } else {
                    1.0
                };

                // Device pixel → shading space via inverse CTM
                let dx = x as f32 + sample_offset;
                let dy = y as f32 + sample_offset;
                let sx = (d * (dx - e) - c * (dy - f)) * inv_det;
                let sy = (-b * (dx - e) + a * (dy - f)) * inv_det;

                if let Some(rgba) = shading.sample(sx as f64, sy as f64) {
                    blend_shading_pixel(
                        self.pixmap.data_mut(),
                        pixel_idx,
                        rgba,
                        opacity,
                        mask_alpha,
                    );
                }
            }
        }

        Ok(())
    }

    /// Per-triangle rasterization for mesh shadings, byte-identical to the
    /// generic per-pixel path above: same f32 inverse-CTM mapping, same f64
    /// barycentric containment (`ShadingTriangle::sample`), same
    /// first-triangle-wins claim order (`Shading::sample`'s linear scan), and
    /// the same background/blend semantics for pixels no triangle covers.
    /// Triangles are visited in vector order over their device-space bounding
    /// boxes (+2px guard for the pixel sample offset and f32 inverse-mapping
    /// rounding); a claim mask preserves the first-hit-wins rule.
    #[allow(clippy::too_many_arguments)]
    fn draw_mesh_shading(
        &mut self,
        shading: &pdf_x_core::rendering::shading::Shading,
        triangles: &[pdf_x_core::rendering::shading::ShadingTriangle],
        function: Option<&pdf_x_core::rendering::shading::ShadingFunction>,
        ctm: &[f64; 6],
        (a, b, c, d, e, f, inv_det): (f32, f32, f32, f32, f32, f32, f32),
        w: u32,
        h: u32,
        clip_data: Option<&[u8]>,
        opacity: f32,
        sample_offset: f32,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        let bbox = shading.bbox;
        let background = shading.background_rgba();

        let mut claimed = vec![false; w as usize * h as usize];
        let data = self.pixmap.data_mut();

        // The containment test runs on the f32 inverse-CTM-mapped sample
        // point, which deviates from the exact inverse by up to ~E·κ·2⁻²⁴
        // device px (E = magnitude of the CTM translation/canvas extents,
        // κ = L²/|det| the linear part's conditioning; the `dx − e`
        // cancellation inside the mapping is the error source). A pixel can
        // therefore pass containment while sitting OUTSIDE the f64 forward
        // bbox of its triangle — a fixed guard misses it and a LATER
        // triangle wrongly claims the pixel (found on issue18816: probe
        // showed the linear scan picking triangle 6519 where the bbox-pruned
        // pass claimed 7963). Over-inclusion is harmless (containment still
        // filters); under-inclusion is a behavior change.
        let lin = a.abs().max(b.abs()).max(c.abs()).max(d.abs()).max(1.0);
        let extents = e.abs().max(f.abs()).max(w as f32).max(h as f32);
        let kappa = (lin * lin * inv_det.abs()).max(1.0);
        let diag = ((w * w + h * h) as f32).sqrt();
        let guard_px = 2.0 + (16.0 * extents * kappa * f32::EPSILON).min(diag) as f64;

        for tri in triangles {
            // Shading-space vertices → device-space bbox of this triangle.
            let dev = |vx: f64, vy: f64| {
                (
                    ctm[0] * vx + ctm[2] * vy + ctm[4],
                    ctm[1] * vx + ctm[3] * vy + ctm[5],
                )
            };
            let (x0, y0) = dev(tri.p0.x, tri.p0.y);
            let (x1, y1) = dev(tri.p1.x, tri.p1.y);
            let (x2, y2) = dev(tri.p2.x, tri.p2.y);
            let (min_x, max_x) = (x0.min(x1).min(x2), x0.max(x1).max(x2));
            let (min_y, max_y) = (y0.min(y1).min(y2), y0.max(y1).max(y2));
            // Non-finite vertices can never pass the barycentric containment
            // test, matching `ShadingTriangle::sample`'s behavior on NaN.
            if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite()
            {
                continue;
            }
            let px0 = ((min_x - guard_px).ceil() as i64).clamp(0, w as i64 - 1) as u32;
            let px1 = ((max_x + guard_px).floor() as i64).clamp(0, w as i64 - 1) as u32;
            let py0 = ((min_y - guard_px).ceil() as i64).clamp(0, h as i64 - 1) as u32;
            let py1 = ((max_y + guard_px).floor() as i64).clamp(0, h as i64 - 1) as u32;
            if px1 < px0 || py1 < py0 {
                continue;
            }

            for py in py0..=py1 {
                let dy = py as f32 + sample_offset;
                for px in px0..=px1 {
                    let dx = px as f32 + sample_offset;
                    let sx = (d * (dx - e) - c * (dy - f)) * inv_det;
                    let sy = (-b * (dx - e) + a * (dy - f)) * inv_det;

                    let sx_f = sx as f64;
                    let sy_f = sy as f64;

                    let idx = py as usize * w as usize + px as usize;

                    // Shading-space bbox gate, as in `Shading::sample`'s
                    // prefix: outside points get the background color, never
                    // a triangle color.
                    if let Some([bx0, by0, bx1, by1]) = bbox
                        && (sx_f < bx0 || sx_f > bx1 || sy_f < by0 || sy_f > by1)
                    {
                        continue;
                    }

                    let Some(mut components) = tri.sample(sx_f, sy_f) else {
                        continue;
                    };
                    // First-triangle-wins, as `Shading::sample`'s per-pixel
                    // linear scan takes the FIRST hit in vector order.
                    // Triangles sharing an edge both contain the boundary
                    // pixel; only the earlier one blends.
                    if claimed[idx] {
                        continue;
                    }
                    if let Some(function) = function {
                        let t = components.first().copied().unwrap_or(0.0);
                        components = function.eval(t);
                    }
                    claimed[idx] = true;

                    // The clip mask gates the blend only (pixels fully masked
                    // stay untouched), exactly as the generic path's early
                    // `continue` does.
                    let mask_alpha = match clip_data {
                        Some(cd) => {
                            let alpha = cd[idx] as f32 / 255.0;
                            if alpha <= 0.0 {
                                continue;
                            }
                            alpha
                        }
                        None => 1.0,
                    };
                    let rgba = shading.color_space.to_rgba(&components);
                    blend_shading_pixel(data, idx, rgba, opacity, mask_alpha);
                }
            }
        }

        // Pixels no triangle covers take the constant background color, as
        // `Shading::sample`'s fallback does. No background: leave them
        // untouched, as a `None` sample does.
        if let Some(rgba) = background {
            for idx in 0..claimed.len() {
                if claimed[idx] {
                    continue;
                }
                let mask_alpha = match clip_data {
                    Some(cd) => {
                        let alpha = cd[idx] as f32 / 255.0;
                        if alpha <= 0.0 {
                            continue;
                        }
                        alpha
                    }
                    None => 1.0,
                };
                blend_shading_pixel(data, idx, rgba, opacity, mask_alpha);
            }
        }
    }
}

/// Source-over blend of one shaded sample into the pixmap — identical math to
/// the generic per-pixel path.
fn blend_shading_pixel(
    data: &mut [u8],
    pixel_idx: usize,
    rgba: (u8, u8, u8, u8),
    opacity: f32,
    mask_alpha: f32,
) {
    let (r, g, b_val, a_val) = rgba;
    let offset = pixel_idx * 4;
    if offset + 3 >= data.len() {
        return;
    }
    // Alpha blend with existing pixel (source-over)
    let alpha = (a_val as f32 / 255.0) * opacity * mask_alpha;
    if alpha <= 0.0 {
        return;
    }
    let inv_alpha = 1.0 - alpha;
    data[offset] = (r as f32 * alpha + data[offset] as f32 * inv_alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    data[offset + 1] = (g as f32 * alpha + data[offset + 1] as f32 * inv_alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    data[offset + 2] = (b_val as f32 * alpha + data[offset + 2] as f32 * inv_alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    data[offset + 3] = ((alpha + (data[offset + 3] as f32 / 255.0) * inv_alpha) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
}
