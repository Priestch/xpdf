//! Shading fill (`Device` method).

use super::*;

impl<'a> SkiaDevice<'a> {
    pub(super) fn draw_shading(
        &mut self,
        shading: &pdf_x_core::rendering::shading::Shading,
        ctm: &[f64; 6],
    ) -> PDFResult<()> {
        // Empty clip: nothing to paint.
        if self.is_clip_empty() {
            return Ok(());
        }
        let w = self.pixmap.width();
        let h = self.pixmap.height();
        let Some(mut active_bounds) = MaskBounds::full(w, h) else {
            return Ok(());
        };
        let effective_mask = self.get_effective_mask();
        if let Some(eff) = &effective_mask
            && eff.mask.width() == w
            && eff.mask.height() == h
        {
            let Some(inter) = active_bounds.intersect(eff.bounds) else {
                return Ok(());
            };
            active_bounds = inter;
        }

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

        // The f32 inverse-CTM mapping deviates from the exact inverse by up to
        // ~E·κ·2⁻²⁴ device px (E = magnitude of CTM translation/canvas extents,
        // κ = L²/|det|). Inflate any shading-space bbox projection by this
        // conservative guard so boundary pixels are never pruned away.
        let lin = a.abs().max(b.abs()).max(c.abs()).max(d.abs()).max(1.0);
        let extents = e.abs().max(f.abs()).max(w as f32).max(h as f32);
        let kappa = (lin * lin * inv_det.abs()).max(1.0);
        let diag = ((w * w + h * h) as f32).sqrt();
        let guard_px = 2.0 + (16.0 * extents * kappa * f32::EPSILON).min(diag) as f64;

        // When there is no /Background color, points outside /BBox (or a
        // Type 1 shading's /Domain) sample to `None` and leave the canvas
        // untouched — prune the scan rectangle to the guarded device projection.
        if shading.background_rgba().is_none() {
            if let Some(bbox) = shading.bbox {
                let Some(bbox_dev) = shading_rect_to_device_bounds(bbox, ctm, guard_px, w, h)
                else {
                    return Ok(());
                };
                let Some(inter) = active_bounds.intersect(bbox_dev) else {
                    return Ok(());
                };
                active_bounds = inter;
            }
            if let pdf_x_core::rendering::shading::ShadingKind::FunctionBased { domain, .. } =
                &shading.kind
            {
                let dom_rect = [domain[0], domain[2], domain[1], domain[3]];
                let Some(dom_dev) = shading_rect_to_device_bounds(dom_rect, ctm, guard_px, w, h)
                else {
                    return Ok(());
                };
                let Some(inter) = active_bounds.intersect(dom_dev) else {
                    return Ok(());
                };
                active_bounds = inter;
            }
        }

        let clip_data = effective_mask.as_ref().map(|m| m.mask.data());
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
        // Numerically-unstable slivers (pdfjs/issue18816) scan `active_bounds`
        // individually in vector order rather than forcing the entire mesh onto
        // the linear-scan fallback.
        if let pdf_x_core::rendering::shading::ShadingKind::TriangleMesh {
            triangles,
            function,
        } = &shading.kind
        {
            self.draw_mesh_shading(
                shading,
                triangles,
                function.as_ref(),
                ctm,
                (a, b, c, d, e, f, inv_det),
                w,
                active_bounds,
                guard_px,
                clip_data,
                opacity,
                sample_offset,
            );
            return Ok(());
        }

        let w_usize = w as usize;
        for y in active_bounds.y0..=active_bounds.y1 {
            let row = y as usize * w_usize;
            let dy = y as f32 + sample_offset;
            for x in active_bounds.x0..=active_bounds.x1 {
                let pixel_idx = row + x as usize;

                // Check clip mask
                let mask_alpha = if let Some(cd) = clip_data {
                    let alpha_byte = cd[pixel_idx];
                    if alpha_byte == 0 {
                        continue;
                    }
                    alpha_byte as f32 / 255.0
                } else {
                    1.0
                };

                // Device pixel → shading space via inverse CTM
                let dx = x as f32 + sample_offset;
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
    /// barycentric containment (`PreparedShadingTriangle::sample_into`), same
    /// first-triangle-wins claim order (`Shading::sample`'s linear scan), and
    /// the same background/blend semantics for pixels no triangle covers.
    /// Normal triangles are visited over their guarded device-space bounding
    /// box intersected with `active_bounds`; numerically-unstable slivers scan
    /// `active_bounds` directly; degenerate triangles (`denom < 1e-12`) are
    /// skipped up front. A claim mask over `active_bounds` preserves the
    /// first-hit-wins rule.
    #[allow(clippy::too_many_arguments)]
    fn draw_mesh_shading(
        &mut self,
        shading: &pdf_x_core::rendering::shading::Shading,
        triangles: &[pdf_x_core::rendering::shading::ShadingTriangle],
        function: Option<&pdf_x_core::rendering::shading::ShadingFunction>,
        ctm: &[f64; 6],
        (a, b, c, d, e, f, inv_det): (f32, f32, f32, f32, f32, f32, f32),
        w: u32,
        active_bounds: MaskBounds,
        guard_px: f64,
        clip_data: Option<&[u8]>,
        opacity: f32,
        sample_offset: f32,
    ) {
        let bbox = shading.bbox;
        let background = shading.background_rgba();

        let mesh_w = (active_bounds.x1 - active_bounds.x0 + 1) as usize;
        let mesh_h = (active_bounds.y1 - active_bounds.y0 + 1) as usize;
        let mut claimed = vec![false; mesh_w * mesh_h];
        let mut components = Vec::with_capacity(4);
        let mut mapped = pdf_x_core::rendering::shading::ShadingComponents::new();
        let data = self.pixmap.data_mut();
        let w_usize = w as usize;

        for tri in triangles {
            let Some(prep) = tri.prepare() else {
                // Degenerate triangle (`denom.abs() < 1e-12` or empty components):
                // `ShadingTriangle::sample` always returns `None`.
                continue;
            };

            let (px0, py0, px1, py1) = if prep.is_unstable() {
                // Sliver triangle: its barycentric containment region can stretch
                // arbitrarily far beyond its vertex bbox (pdfjs/issue18816), so
                // scan the full active region in vector order.
                (
                    active_bounds.x0,
                    active_bounds.y0,
                    active_bounds.x1,
                    active_bounds.y1,
                )
            } else {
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
                if !min_x.is_finite()
                    || !max_x.is_finite()
                    || !min_y.is_finite()
                    || !max_y.is_finite()
                {
                    continue;
                }
                let tx0 = ((min_x - guard_px).ceil() as i64).max(active_bounds.x0 as i64);
                let tx1 = ((max_x + guard_px).floor() as i64).min(active_bounds.x1 as i64);
                let ty0 = ((min_y - guard_px).ceil() as i64).max(active_bounds.y0 as i64);
                let ty1 = ((max_y + guard_px).floor() as i64).min(active_bounds.y1 as i64);
                if tx1 < tx0 || ty1 < ty0 {
                    continue;
                }
                (tx0 as u32, ty0 as u32, tx1 as u32, ty1 as u32)
            };

            for py in py0..=py1 {
                let dy = py as f32 + sample_offset;
                let row_canvas = py as usize * w_usize;
                let row_claimed = (py - active_bounds.y0) as usize * mesh_w;
                for px in px0..=px1 {
                    let cidx = row_claimed + (px - active_bounds.x0) as usize;
                    // First-triangle-wins: once an earlier triangle claimed this
                    // pixel, no later triangle can affect it.
                    if claimed[cidx] {
                        continue;
                    }
                    let idx = row_canvas + px as usize;
                    // Pixels fully masked out never blend under any triangle or
                    // background, so skip them before inverse-CTM & barycentrics.
                    let mask_alpha = match clip_data {
                        Some(cd) => {
                            let alpha_byte = cd[idx];
                            if alpha_byte == 0 {
                                continue;
                            }
                            alpha_byte as f32 / 255.0
                        }
                        None => 1.0,
                    };

                    let dx = px as f32 + sample_offset;
                    let sx = (d * (dx - e) - c * (dy - f)) * inv_det;
                    let sy = (-b * (dx - e) + a * (dy - f)) * inv_det;

                    let sx_f = sx as f64;
                    let sy_f = sy as f64;

                    // Shading-space bbox gate, as in `Shading::sample`'s
                    // prefix: outside points get the background color, never
                    // a triangle color.
                    if let Some([bx0, by0, bx1, by1]) = bbox
                        && (sx_f < bx0 || sx_f > bx1 || sy_f < by0 || sy_f > by1)
                    {
                        continue;
                    }

                    if !prep.sample_into(tri, sx_f, sy_f, &mut components) {
                        continue;
                    }
                    claimed[cidx] = true;

                    let rgba = if let Some(function) = function {
                        let t = components.first().copied().unwrap_or(0.0);
                        function.eval_into(t, &mut mapped);
                        shading.color_space.to_rgba(&mapped)
                    } else {
                        shading.color_space.to_rgba(&components)
                    };
                    blend_shading_pixel(data, idx, rgba, opacity, mask_alpha);
                }
            }
        }

        // Pixels no triangle covers take the constant background color, as
        // `Shading::sample`'s fallback does. No background: leave them
        // untouched, as a `None` sample does.
        if let Some(rgba) = background {
            for py in active_bounds.y0..=active_bounds.y1 {
                let row_canvas = py as usize * w_usize;
                let row_claimed = (py - active_bounds.y0) as usize * mesh_w;
                for px in active_bounds.x0..=active_bounds.x1 {
                    let cidx = row_claimed + (px - active_bounds.x0) as usize;
                    if claimed[cidx] {
                        continue;
                    }
                    let idx = row_canvas + px as usize;
                    let mask_alpha = match clip_data {
                        Some(cd) => {
                            let alpha_byte = cd[idx];
                            if alpha_byte == 0 {
                                continue;
                            }
                            alpha_byte as f32 / 255.0
                        }
                        None => 1.0,
                    };
                    blend_shading_pixel(data, idx, rgba, opacity, mask_alpha);
                }
            }
        }
    }
}

/// Project a shading-space `[x0, y0, x1, y1]` rectangle through `ctm` with
/// `guard_px` inflation and clamp to `[0..w) × [0..h)`. Returns `None` if the
/// rectangle is inverted (`x0 > x1 || y0 > y1`) or lies wholly off-canvas.
fn shading_rect_to_device_bounds(
    rect: [f64; 4],
    ctm: &[f64; 6],
    guard_px: f64,
    w: u32,
    h: u32,
) -> Option<MaskBounds> {
    let [bx0, by0, bx1, by1] = rect;
    if bx0 > bx1 || by0 > by1 {
        return None;
    }
    let corners = [(bx0, by0), (bx1, by0), (bx0, by1), (bx1, by1)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (cx, cy) in corners {
        let dx = ctm[0] * cx + ctm[2] * cy + ctm[4];
        let dy = ctm[1] * cx + ctm[3] * cy + ctm[5];
        if !dx.is_finite() || !dy.is_finite() {
            return MaskBounds::full(w, h);
        }
        min_x = min_x.min(dx);
        min_y = min_y.min(dy);
        max_x = max_x.max(dx);
        max_y = max_y.max(dy);
    }
    MaskBounds::from_device_rect(min_x, min_y, max_x, max_y, guard_px, w, h)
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
    // Opaque fast path: fully opaque source over full-opacity state needs no
    // blending — the source pixel replaces the destination outright.
    if a_val == 255 && opacity == 1.0 && mask_alpha == 1.0 {
        data[offset] = r;
        data[offset + 1] = g;
        data[offset + 2] = b_val;
        data[offset + 3] = 255;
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
