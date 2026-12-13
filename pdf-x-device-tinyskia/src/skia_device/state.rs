//! Graphics state, matrix, blend, soft mask, opacity (`Device` methods).

use super::*;

impl<'a> SkiaDevice<'a> {
    pub(super) fn save_state(&mut self) {
        let current_state = self.current_state().clone();
        self.state_stack.push(current_state);
    }

    pub(super) fn restore_state(&mut self) {
        if self.state_stack.len() > 1
            && let Some(popped) = self.state_stack.pop()
        {
            // Recycle `effective_mask` first so an aliased `clip_mask` or
            // `soft_mask` drops to strong_count == 1 when no parent state
            // shares it.
            if let Some(bm) = popped.effective_mask {
                self.recycle_bounded_mask(bm);
            }
            if let Some(bm) = popped.clip_mask {
                self.recycle_bounded_mask(bm);
            }
            if let Some(bm) = popped.soft_mask {
                self.recycle_bounded_mask(bm);
            }
        }
    }

    pub(super) fn concat_matrix(&mut self, matrix: &[f64; 6]) {
        // Non-finite matrix components are ignored, keeping the previous
        // transform — the HTML-canvas contract every transform-mutating
        // method follows ("If any of the arguments are infinite or NaN,
        // then return") and pdf.js relies on for fuzzed content. Letting
        // NaN through poisons the device CTM: tiny-skia then maps all
        // points to NaN and fills whole pages with the current paint
        // (pdfbox/4778's glued fuzz tokens reach this via `cm`, form
        // matrices, and the text/glyph CTM alike).
        if matrix.iter().any(|v| !v.is_finite()) {
            #[cfg(feature = "debug-logging")]
            eprintln!("DEBUG: concat_matrix ignored non-finite matrix");
            return;
        }
        let transform = Transform::from_row(
            matrix[0] as f32,
            matrix[1] as f32,
            matrix[2] as f32,
            matrix[3] as f32,
            matrix[4] as f32,
            matrix[5] as f32,
        );
        // PDF spec: CTM' = M × CTM (multiply on the LEFT)
        let new_transform = self.current_state().transform.pre_concat(transform);
        // A finite concat can still overflow to inf/NaN through chained
        // wild matrices; tiny-skia cannot rasterize such a CTM, so keep
        // the last good one (a browser draws nothing under a broken
        // matrix — keeping the previous CTM stays closest to pdf.js).
        if !transform_is_finite(new_transform) {
            #[cfg(feature = "debug-logging")]
            eprintln!("DEBUG: concat_matrix ignored overflowed result");
            return;
        }
        self.current_state_mut().transform = new_transform;
        #[cfg(feature = "debug-logging")]
        eprintln!(
            "DEBUG: concat_matrix: [{:.1},{:.1},{:.1},{:.1},{:.1},{:.1}] -> {:?}",
            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5], new_transform
        );
    }

    pub(super) fn set_matrix(&mut self, matrix: &[f64; 6]) {
        // See concat_matrix: non-finite matrices are ignored (canvas
        // setTransform contract).
        if matrix.iter().any(|v| !v.is_finite()) {
            #[cfg(feature = "debug-logging")]
            eprintln!("DEBUG: set_matrix ignored non-finite matrix");
            return;
        }
        let new_transform = Transform::from_row(
            matrix[0] as f32,
            matrix[1] as f32,
            matrix[2] as f32,
            matrix[3] as f32,
            matrix[4] as f32,
            matrix[5] as f32,
        );
        if !transform_is_finite(new_transform) {
            #[cfg(feature = "debug-logging")]
            eprintln!("DEBUG: set_matrix ignored non-finite result");
            return;
        }
        self.current_state_mut().transform = new_transform;
        #[cfg(feature = "debug-logging")]
        eprintln!(
            "DEBUG: set_matrix: [{:.1},{:.1},{:.1},{:.1},{:.1},{:.1}] -> {:?}",
            matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5], new_transform
        );
    }

    pub(super) fn set_blend_mode(&mut self, mode: BlendMode) {
        self.current_state_mut().blend_mode = mode;
    }

    pub(super) fn page_bounds(&self) -> (f64, f64) {
        (self.pixmap.width() as f64, self.pixmap.height() as f64)
    }

    pub(super) fn set_soft_mask(&mut self, mask: Option<(&[u8], u32, u32)>) -> PDFResult<()> {
        match mask {
            None => self.set_soft_mask_bounded(None),
            Some((data, w, h)) => {
                if let Some(size) = tiny_skia::IntSize::from_wh(w, h)
                    && let Some(bounds) = MaskBounds::full(w, h)
                    && let Some(m) = Mask::from_vec(data.to_vec(), size)
                {
                    self.set_soft_mask_bounded(Some(BoundedMask {
                        mask: Arc::new(m),
                        bounds,
                    }));
                }
            }
        }
        Ok(())
    }

    pub(super) fn set_opacity(&mut self, opacity: f64) {
        self.current_state_mut().opacity = opacity as f32;
    }
}

/// All six components finite (f32: inf/NaN both count as broken —
/// tiny-skia's scan conversion cannot rasterize such a CTM).
fn transform_is_finite(t: Transform) -> bool {
    t.sx.is_finite()
        && t.kx.is_finite()
        && t.ky.is_finite()
        && t.sy.is_finite()
        && t.tx.is_finite()
        && t.ty.is_finite()
}
