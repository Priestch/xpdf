//! Path construction, painting, and clipping (`Device` methods).

use super::*;

/// Path-coordinate guard band (user space, 2^24). tiny-skia's scan
/// converter works on i32 points: a vertex beyond this band saturates
/// there, turning a fuzzed far-away coordinate (pdfbox/4778 carries `m`
/// operands around 5e12) into page-spanning edges — the whole page fills
/// with the current paint. A browser canvas guard-band-clips the same
/// geometry (pdf.js relies on that; Skia intersects with the device clip
/// before scanning). Pinning out-of-band vertices to the band edge
/// reproduces it: a canvas is at most ~32767 px, so a vertex 512× beyond
/// it is visually indistinguishable from infinitely far away.
const PATH_GUARD_BAND: f64 = 16_777_216.0;

fn guard_band(v: f64) -> f64 {
    v.clamp(-PATH_GUARD_BAND, PATH_GUARD_BAND)
}

/// Device-space guard band (f32 twin of [`PATH_GUARD_BAND`]).
const DEVICE_GUARD_BAND: f32 = 16_777_216.0;

fn guard_band_point(p: Point) -> Point {
    Point::from_xy(
        p.x.clamp(-DEVICE_GUARD_BAND, DEVICE_GUARD_BAND),
        p.y.clamp(-DEVICE_GUARD_BAND, DEVICE_GUARD_BAND),
    )
}

/// Rebuild `path` in device space when the CTM pushes its geometry beyond
/// tiny-skia's i32 comfort zone: the user-space guard band above cannot
/// help when a (still finite) fuzzed `cm` chain scales in-band points to
/// ~1e14 device px (pdfbox/4778). Sane geometry takes the fast path and
/// rasterizes exactly as before; only out-of-band paths come back
/// pre-transformed with an identity transform (the caller's stroke params
/// must then be converted to device space — see [`device_space_stroke`]).
fn guard_band_device_path(path: &Path, transform: Transform) -> (Path, Transform) {
    let bounds = path.bounds();
    // The transformed path lies inside the transformed bounds rect, so its
    // device bbox is covered by the four mapped corners.
    let mut corners = [
        Point::from_xy(bounds.left(), bounds.top()),
        Point::from_xy(bounds.right(), bounds.top()),
        Point::from_xy(bounds.left(), bounds.bottom()),
        Point::from_xy(bounds.right(), bounds.bottom()),
    ];
    for c in &mut corners {
        transform.map_point(c);
    }
    let in_band = corners.iter().all(|p| {
        p.x.is_finite()
            && p.y.is_finite()
            && p.x.abs() <= DEVICE_GUARD_BAND
            && p.y.abs() <= DEVICE_GUARD_BAND
    });
    if in_band {
        return (path.clone(), transform);
    }

    let mut pb = PathBuilder::new();
    let map = |p: &Point| {
        let mut q = *p;
        transform.map_point(&mut q);
        guard_band_point(q)
    };
    for seg in path.segments() {
        match seg {
            PathSegment::MoveTo(p) => pb.move_to(map(&p).x, map(&p).y),
            PathSegment::LineTo(p) => pb.line_to(map(&p).x, map(&p).y),
            PathSegment::QuadTo(p1, p) => {
                pb.quad_to(map(&p1).x, map(&p1).y, map(&p).x, map(&p).y);
            }
            PathSegment::CubicTo(p1, p2, p) => {
                pb.cubic_to(
                    map(&p1).x,
                    map(&p1).y,
                    map(&p2).x,
                    map(&p2).y,
                    map(&p).x,
                    map(&p).y,
                );
            }
            PathSegment::Close => pb.close(),
        }
    }
    match pb.finish() {
        Some(p) => (p, Transform::identity()),
        // Degenerate rebuild: keep the original call shape.
        None => (path.clone(), transform),
    }
}

/// Convert a user-space stroke (for the original path/CTM pair) to device
/// space, for use with a pre-transformed path + identity transform. The
/// dash pattern is rebuilt from the PDF stroke props — tiny-skia's
/// `StrokeDash` internals are private.
fn device_space_stroke(
    stroke: &Stroke,
    stroke_props: &StrokeProps,
    transform: Transform,
) -> Stroke {
    let scale_x = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let scale_y = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    let scale = ((scale_x + scale_y) * 0.5).max(1e-6);
    Stroke {
        width: stroke.width * scale,
        miter_limit: stroke.miter_limit,
        line_cap: stroke.line_cap,
        line_join: stroke.line_join,
        dash: build_skia_dash(stroke_props, scale),
    }
}

impl<'a> SkiaDevice<'a> {
    pub(super) fn begin_path(&mut self) {
        self.path_builder = PathBuilder::new();
        self.path_subpath_open = false;
        self.path_has_ops = false;
    }

    pub(super) fn move_to(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            // NaN/inf coordinates (malformed charstrings) would poison the
            // whole path: tiny-skia's finish() rejects paths whose bounds
            // cannot be computed. Drop the segment.
            self.path_subpath_open = false;
            return;
        }
        self.path_builder
            .move_to(guard_band(x) as f32, guard_band(y) as f32);
        self.path_has_ops = true;
        self.path_subpath_open = true;
    }

    pub(super) fn line_to(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.ensure_subpath(x, y);
        self.path_builder
            .line_to(guard_band(x) as f32, guard_band(y) as f32);
        self.path_has_ops = true;
    }

    pub(super) fn curve_to(&mut self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, x: f64, y: f64) {
        if ![cp1x, cp1y, cp2x, cp2y, x, y].iter().all(|v| v.is_finite()) {
            return;
        }
        self.ensure_subpath(x, y);
        self.path_builder.cubic_to(
            guard_band(cp1x) as f32,
            guard_band(cp1y) as f32,
            guard_band(cp2x) as f32,
            guard_band(cp2y) as f32,
            guard_band(x) as f32,
            guard_band(y) as f32,
        );
        self.path_has_ops = true;
    }

    /// Dangling line/curve segments (no open subpath — e.g. a Type1
    /// charstring whose outline starts with a line after `closepath`) would
    /// make `PathBuilder::finish()` return None; implicitly open a subpath
    /// at the target point instead, like the canvas 2D `lineTo`-as-`moveTo`
    /// tolerance.
    fn ensure_subpath(&mut self, x: f64, y: f64) {
        if !self.path_subpath_open {
            self.path_builder
                .move_to(guard_band(x) as f32, guard_band(y) as f32);
            self.path_subpath_open = true;
        }
    }

    pub(super) fn rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        // Handle invalid rectangles gracefully
        // PDFs may have negative or zero dimensions, or NaN values
        if x.is_finite()
            && y.is_finite()
            && width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
        {
            // Clamp the corners (not x/y/w/h independently) so a rect that
            // covers the universe still covers the whole guard band.
            let x1 = guard_band(x + width);
            let y1 = guard_band(y + height);
            if let Some(rect) = Rect::from_ltrb(
                guard_band(x) as f32,
                guard_band(y) as f32,
                x1 as f32,
                y1 as f32,
            ) {
                self.path_builder.push_rect(rect);
                self.path_has_ops = true;
                return;
            }
        }

        // Fallback: draw rectangle using lines for invalid rects
        self.move_to(x, y);
        self.line_to(x + width, y);
        self.line_to(x + width, y + height);
        self.line_to(x, y + height);
        self.close_path();
    }

    pub(super) fn close_path(&mut self) {
        self.path_builder.close();
        // After a close there is no current point: a following line/curve
        // needs an implicit move-to.
        self.path_subpath_open = false;
    }

    pub(super) fn draw_path(
        &mut self,
        mode: PathDrawMode,
        paint: &Paint,
        stroke_props: &StrokeProps,
    ) -> PDFResult<()> {
        // Empty clip: nothing to paint (skip before any path/mask work).
        if self.is_clip_empty() {
            self.path_builder = PathBuilder::new();
            self.path_subpath_open = false;
            self.path_has_ops = false;
            return Ok(());
        }

        // Take ownership of the path_builder and create a new one
        // (an empty or lone-move path paints nothing — not an error).
        self.path_subpath_open = false;
        self.path_has_ops = false;
        let path = match std::mem::replace(&mut self.path_builder, PathBuilder::new()).finish() {
            Some(path) => path,
            None => return Ok(()),
        };

        let transform = self.current_state().transform;

        // Debug logging for path info
        #[cfg(feature = "debug-logging")]
        {
            if self.draw_count < 5 {
                eprintln!(
                    "DEBUG: draw_path #{} path.bounds={:?}",
                    self.draw_count,
                    path.bounds()
                );
                eprintln!(
                    "DEBUG: draw_path #{} transform={:?}",
                    self.draw_count, transform
                );
                eprintln!(
                    "DEBUG: draw_path #{} pixmap.size={}x{}",
                    self.draw_count,
                    self.pixmap.width(),
                    self.pixmap.height()
                );
            }
        }

        // Debug logging (first 20 draws only, always log non-white)
        #[cfg(feature = "debug-logging")]
        {
            let color_str = format!("{:?}", paint);
            *self.colors_seen.entry(color_str.clone()).or_insert(0) += 1;
            let is_white = matches!(
                paint,
                Paint::Solid(pdf_x_core::rendering::Color::RGB(1.0, 1.0, 1.0))
            );
            if self.draw_count < 20 || !is_white {
                eprintln!(
                    "DEBUG: draw_path #{} mode={:?}, paint={}",
                    self.draw_count, mode, color_str
                );
            }

            // Milestone logging
            if self.draw_count == 100 || self.draw_count == 500 || self.draw_count == 1000 {
                eprintln!("DEBUG: {} draws completed, color summary:", self.draw_count);
                let mut colors: Vec<_> = self.colors_seen.iter().collect();
                colors.sort_by(|a, b| b.1.cmp(a.1));
                for (color, count) in colors.iter().take(5) {
                    eprintln!("  {}: {} draws", color, count);
                }
            }

            self.draw_count += 1;
        }

        let blend_mode = self.current_state().blend_mode;
        let sk_paint = to_skia_paint(paint, blend_mode, self.current_state().opacity);
        let clip_mask = self.get_clip_mask();

        // Guard-band the geometry: unchanged fast path for sane bounds,
        // pre-transformed device-space path + identity for wild CTMs.
        let (path, raster_transform) = guard_band_device_path(&path, transform);
        // Strokes are always built against the ORIGINAL CTM (user-space
        // width + min-width bump relative to its scale); a guard-band
        // rebuild then rescales to device space.
        let build_stroke = || {
            let s = to_skia_stroke(
                stroke_props,
                transform,
                stroke_props.min_device_width as f32,
            );
            if raster_transform.is_identity() && !transform.is_identity() {
                device_space_stroke(&s, stroke_props, transform)
            } else {
                s
            }
        };

        match mode {
            PathDrawMode::Fill(fill_rule) => {
                self.pixmap.fill_path(
                    &path,
                    &sk_paint,
                    to_skia_fill_rule(fill_rule),
                    raster_transform,
                    clip_mask.as_deref(),
                );
            }
            PathDrawMode::Stroke => {
                let sk_stroke = build_stroke();
                self.pixmap.stroke_path(
                    &path,
                    &sk_paint,
                    &sk_stroke,
                    raster_transform,
                    clip_mask.as_deref(),
                );
            }
            PathDrawMode::FillStroke(fill_rule) => {
                self.pixmap.fill_path(
                    &path,
                    &sk_paint,
                    to_skia_fill_rule(fill_rule),
                    raster_transform,
                    clip_mask.as_deref(),
                );
                let sk_stroke = build_stroke();
                self.pixmap.stroke_path(
                    &path,
                    &sk_paint,
                    &sk_stroke,
                    raster_transform,
                    clip_mask.as_deref(),
                );
            }
        }

        Ok(())
    }

    pub(super) fn clip_path(&mut self, rule: FillRule) -> PDFResult<()> {
        // Take ownership of the path_builder and create a new one
        // (an empty path clips nothing — not an error).
        self.path_subpath_open = false;
        let had_ops = std::mem::take(&mut self.path_has_ops);
        let path = match std::mem::replace(&mut self.path_builder, PathBuilder::new()).finish() {
            Some(path) => path,
            None => {
                // Path operations were issued but tiny-skia cannot finish
                // the path (lone move-to, NaN points): every subpath is
                // empty, so the fill region — and thus the clip — is EMPTY,
                // hiding everything until the matching Q. Canvas `clip()`
                // semantics; pdf.js bug 1791583's `m W n` wash suppression
                // depends on it. With no path ops at all the clip is simply
                // unchanged (PDF §8.5.4).
                if had_ops {
                    // Empty clip region: use the flag, NOT an all-zero Mask —
                    // get_clip_mask() clones+pixel-mins the full mask on every
                    // subsequent draw call (quadratic on pdfjs/bug1791583's
                    // thousands of degenerate `m W n` wash suppressions).
                    self.current_state_mut().clip_empty = true;
                }
                return Ok(());
            }
        };

        // A real clip intersected with the empty region stays empty.
        if self.current_state().clip_empty {
            return Ok(());
        }

        // Create the clip mask immediately using the current CTM
        // This ensures the mask is in the correct coordinate space
        let transform = self.current_state().transform;
        let (path, raster_transform) = guard_band_device_path(&path, transform);
        let fill_rule = match rule {
            FillRule::NonZero => SkiaFillRule::Winding,
            FillRule::EvenOdd => SkiaFillRule::EvenOdd,
        };

        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let Some(new_bounds) = MaskBounds::from_path(&path, raster_transform, w, h) else {
            self.current_state_mut().clip_empty = true;
            return Ok(());
        };
        let existing = self.current_state().clip_mask.clone();
        let final_bounds = match &existing {
            Some(ex) => match ex.bounds.intersect(new_bounds) {
                Some(inter) => inter,
                None => {
                    self.current_state_mut().clip_empty = true;
                    return Ok(());
                }
            },
            None => new_bounds,
        };

        if let Some(mut mask) = self.acquire_clean_mask() {
            mask.fill_path(&path, fill_rule, true, raster_transform);
            if let Some(ex) = existing {
                if ex.mask.width() == w && ex.mask.height() == h {
                    intersect_mask_in_place(&mut mask, new_bounds, &ex.mask, final_bounds);
                } else {
                    self.set_clip_mask_bounded(None);
                    return Ok(());
                }
            }
            self.set_clip_mask_bounded(Some(BoundedMask {
                mask: Arc::new(mask),
                bounds: final_bounds,
            }));
        } else {
            // If mask creation failed, just don't clip
            self.set_clip_mask_bounded(None);
        }

        Ok(())
    }

    pub(super) fn clip_stroke_path(&mut self, stroke_props: &StrokeProps) -> PDFResult<()> {
        self.path_subpath_open = false;
        let had_ops = std::mem::take(&mut self.path_has_ops);
        let path = match std::mem::replace(&mut self.path_builder, PathBuilder::new()).finish() {
            Some(path) => path,
            None => {
                // Degenerate but non-empty path: empty clip region (see
                // clip_path).
                if had_ops {
                    // Empty clip region: use the flag, NOT an all-zero Mask —
                    // get_clip_mask() clones+pixel-mins the full mask on every
                    // subsequent draw call (quadratic on pdfjs/bug1791583's
                    // thousands of degenerate `m W n` wash suppressions).
                    self.current_state_mut().clip_empty = true;
                }
                return Ok(());
            }
        };

        // A real stroke clip intersected with the empty region stays empty.
        if self.current_state().clip_empty {
            return Ok(());
        }
        let transform = self.current_state().transform;
        let (path, raster_transform) = guard_band_device_path(&path, transform);
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        let Some(mut stroke_pixmap) = Pixmap::new(w, h) else {
            self.set_clip_mask_bounded(None);
            return Ok(());
        };

        let mut paint = SkiaPaint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        paint.anti_alias = true;
        let stroke = to_skia_stroke(
            stroke_props,
            transform,
            stroke_props.min_device_width as f32,
        );
        let stroke = if raster_transform.is_identity() && !transform.is_identity() {
            device_space_stroke(&stroke, stroke_props, transform)
        } else {
            stroke
        };
        stroke_pixmap.stroke_path(&path, &paint, &stroke, raster_transform, None);

        let mut stroke_mask = Mask::from_pixmap(stroke_pixmap.as_ref(), MaskType::Alpha);
        let Some(full_bounds) = MaskBounds::full(w, h) else {
            self.current_state_mut().clip_empty = true;
            return Ok(());
        };
        let existing = self.current_state().clip_mask.clone();
        let next = match existing {
            Some(ex)
                if ex.mask.width() == stroke_mask.width()
                    && ex.mask.height() == stroke_mask.height() =>
            {
                intersect_mask_in_place(&mut stroke_mask, full_bounds, &ex.mask, ex.bounds);
                Some(BoundedMask {
                    mask: Arc::new(stroke_mask),
                    bounds: ex.bounds,
                })
            }
            _ => Some(BoundedMask {
                mask: Arc::new(stroke_mask),
                bounds: full_bounds,
            }),
        };
        self.set_clip_mask_bounded(next);

        Ok(())
    }
}
