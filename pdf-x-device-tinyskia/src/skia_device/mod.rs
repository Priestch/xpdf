//! A tiny-skia based rendering device.

use crate::type1_font::Type1Font;
use fast_image_resize::{PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image as FirImage};
use pdf_x_core::core::error::{PDFError, PDFResult};
use pdf_x_core::rendering::device::{Device, ImageData, Paint, PathDrawMode, Type0GlyphRun};
use pdf_x_core::rendering::{
    BlendMode, Color, FillRule, LineCap, LineJoin, StrokeProps, TextRenderingMode,
};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, Engine, HintingInstance, HintingOptions, OutlinePen, Target};
use skrifa::{FontRef, GlyphId as SkrifaGlyphId, MetadataProvider};
use std::collections::HashMap;
use std::sync::Arc;
use tiny_skia::{
    BlendMode as SkiaBlendMode, FillRule as SkiaFillRule, FilterQuality, LineCap as SkiaLineCap,
    LineJoin as SkiaLineJoin, Mask, MaskType, Paint as SkiaPaint, Path, PathBuilder, PathSegment,
    Pixmap, PixmapMut, PixmapRef, Point, Rect, Stroke, StrokeDash, Transform,
};
use ttf_parser::OutlineBuilder;

mod font;
mod font_program;
mod image;
mod offscreen;
mod path;
mod pattern;
mod shading;
pub mod standard_font_resolvers;
mod state;
mod text;
mod type3;

use font_program::{FontProgram, FontType};

// --- Conversion helpers ---

fn to_skia_color(color: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(color.r(), color.g(), color.b(), color.a())
}

fn to_skia_blend_mode(mode: BlendMode) -> SkiaBlendMode {
    match mode {
        BlendMode::Normal => SkiaBlendMode::SourceOver,
        BlendMode::Multiply => SkiaBlendMode::Multiply,
        BlendMode::Screen => SkiaBlendMode::Screen,
        BlendMode::Overlay => SkiaBlendMode::Overlay,
        BlendMode::Darken => SkiaBlendMode::Darken,
        BlendMode::Lighten => SkiaBlendMode::Lighten,
        BlendMode::ColorDodge => SkiaBlendMode::ColorDodge,
        BlendMode::ColorBurn => SkiaBlendMode::ColorBurn,
        BlendMode::HardLight => SkiaBlendMode::HardLight,
        BlendMode::SoftLight => SkiaBlendMode::SoftLight,
        BlendMode::Difference => SkiaBlendMode::Difference,
        BlendMode::Exclusion => SkiaBlendMode::Exclusion,
        BlendMode::Hue => SkiaBlendMode::Hue,
        BlendMode::Saturation => SkiaBlendMode::Saturation,
        BlendMode::Color => SkiaBlendMode::Color,
        BlendMode::Luminosity => SkiaBlendMode::Luminosity,
    }
}

fn to_skia_paint(paint: &Paint, blend_mode: BlendMode, opacity: f32) -> SkiaPaint {
    let mut sk_paint = SkiaPaint::default();
    match paint {
        Paint::Solid(color) => {
            let (r, g, b, a) = color.rgba();
            let adj_a = ((a as f32) * opacity) as u8;
            sk_paint.set_color(tiny_skia::Color::from_rgba8(r, g, b, adj_a));
        }
        Paint::Transparent => {
            sk_paint.set_color_rgba8(0, 0, 0, 0);
        }
    }
    sk_paint.blend_mode = to_skia_blend_mode(blend_mode);
    sk_paint.anti_alias = true;
    sk_paint
}

fn to_skia_line_cap(line_cap: LineCap) -> SkiaLineCap {
    match line_cap {
        LineCap::Butt => SkiaLineCap::Butt,
        LineCap::Round => SkiaLineCap::Round,
        LineCap::ProjectingSquare => SkiaLineCap::Square,
    }
}

fn to_skia_line_join(line_join: LineJoin) -> SkiaLineJoin {
    match line_join {
        LineJoin::Miter => SkiaLineJoin::Miter,
        LineJoin::Round => SkiaLineJoin::Round,
        LineJoin::Bevel => SkiaLineJoin::Bevel,
    }
}

fn to_skia_fill_rule(fill_rule: FillRule) -> SkiaFillRule {
    match fill_rule {
        FillRule::NonZero => SkiaFillRule::Winding,
        FillRule::EvenOdd => SkiaFillRule::EvenOdd,
    }
}

#[allow(dead_code)]
fn build_type3_mask_outline_path(image: &ImageData) -> Option<tiny_skia::Path> {
    const POINT_TYPES: [u8; 16] = [0, 2, 4, 0, 1, 0, 5, 4, 8, 10, 0, 8, 0, 2, 1, 0];

    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 {
        return None;
    }

    let width1 = width + 1;
    let row_bytes = (width + 7) / 8;
    let mut painted = vec![false; width * height];
    for y in 0..height {
        let row_start = y.saturating_mul(row_bytes);
        let row = image
            .data
            .get(row_start..row_start.saturating_add(row_bytes))
            .unwrap_or(&[]);
        for x in 0..width {
            let byte = row.get(x / 8).copied().unwrap_or(0);
            let bit = 7 - (x % 8);
            let set = ((byte >> bit) & 1) != 0;
            painted[y * width + x] = set == image.mask_paint_one;
        }
    }

    let mut points = vec![0u8; width1 * (height + 1)];
    let mut count = 0usize;

    if painted[0] {
        points[0] = 1;
        count += 1;
    }
    for j in 1..width {
        if painted[j - 1] != painted[j] {
            points[j] = if painted[j - 1] { 2 } else { 1 };
            count += 1;
        }
    }
    if painted[width - 1] {
        points[width] = 2;
        count += 1;
    }

    for i in 1..height {
        let row = i * width;
        let prev_row = (i - 1) * width;
        let point_row = i * width1;
        if painted[prev_row] != painted[row] {
            points[point_row] = if painted[row] { 1 } else { 8 };
            count += 1;
        }

        let mut sum = (if painted[row] { 4 } else { 0 }) + (if painted[prev_row] { 8 } else { 0 });
        for j in 1..width {
            sum = (sum >> 2)
                + (if painted[row + j] { 4 } else { 0 })
                + (if painted[prev_row + j] { 8 } else { 0 });
            let point_type = POINT_TYPES[sum];
            if point_type != 0 {
                points[point_row + j] = point_type;
                count += 1;
            }
        }

        if painted[prev_row + width - 1] != painted[row + width - 1] {
            points[point_row + width] = if painted[row + width - 1] { 2 } else { 4 };
            count += 1;
        }
    }

    let last_row = (height - 1) * width;
    let point_row = height * width1;
    if painted[last_row] {
        points[point_row] = 8;
        count += 1;
    }
    for j in 1..width {
        if painted[last_row + j - 1] != painted[last_row + j] {
            points[point_row + j] = if painted[last_row + j - 1] { 4 } else { 8 };
            count += 1;
        }
    }
    if painted[last_row + width - 1] {
        points[point_row + width] = 4;
        count += 1;
    }

    let steps = [
        0isize,
        width1 as isize,
        -1,
        0,
        -(width1 as isize),
        0,
        0,
        0,
        1,
    ];
    let mut pb = PathBuilder::new();
    let mut remaining = count;

    for i in 0..=height {
        let mut p = i * width1;
        let end = p + width;
        while p < end {
            while p < end && points[p] == 0 {
                p += 1;
            }
            if p == end {
                break;
            }

            let x = p % width1;
            let y = i;
            pb.move_to(x as f32 / width as f32, 1.0 - y as f32 / height as f32);

            let p0 = p;
            let mut point_type = points[p];
            loop {
                let step = steps[point_type as usize];
                loop {
                    p = p.checked_add_signed(step)?;
                    if p >= points.len() {
                        return None;
                    }
                    if points[p] != 0 {
                        break;
                    }
                }

                let pp = points[p];
                if pp != 5 && pp != 10 {
                    point_type = pp;
                    points[p] = 0;
                } else {
                    point_type = pp & (((0x33u16 * u16::from(point_type)) >> 4) as u8);
                    points[p] &= (point_type >> 2) | (point_type << 2);
                }

                let x = p % width1;
                let y = p / width1;
                pb.line_to(x as f32 / width as f32, 1.0 - y as f32 / height as f32);

                if points[p] == 0 {
                    remaining = remaining.saturating_sub(1);
                }
                if p == p0 {
                    pb.close();
                    break;
                }
            }
        }
        if remaining == 0 {
            break;
        }
    }

    pb.finish()
}

/// Average linear scale factor of a 2D affine transform (similar to MuPDF's
/// `fz_matrix_expansion`).
fn transform_expansion(t: Transform) -> f32 {
    let scale_x = (t.sx * t.sx + t.ky * t.ky).sqrt();
    let scale_y = (t.kx * t.kx + t.sy * t.sy).sqrt();
    ((scale_x + scale_y) * 0.5).max(1e-6)
}

/// Resolve a simple-font byte code to a TrueType glyph id.
///
/// PDF 1.7 §9.6.6.4: with `/Encoding`, map code → character → Unicode cmap;
/// without Encoding (common for symbolic/subset TT, Flags bit 3), use the
/// font's cmap subtables including non-Unicode (Mac 1,0 / Symbol 3,0).
/// `ttf_parser::Face::glyph_index` only walks Unicode subtables, which fails
/// for Arabic/Persian subsets that only ship a Mac cmap (e.g. BTitr, BNazanin
/// in image_mask_missing_bpc.pdf).
fn true_type_glyph_id_for_code(
    face: &ttf_parser::Face<'_>,
    code: u8,
    encoding: Option<&pdf_x_core::core::encoding::Encoding>,
) -> Option<ttf_parser::GlyphId> {
    if let Some(enc) = encoding {
        let ch = enc.char_to_unicode(code);
        if let Some(gid) = face.glyph_index(ch) {
            if gid.0 != 0 {
                return Some(gid);
            }
        }
    } else if let Some(gid) = face.glyph_index(char::from(code)) {
        if gid.0 != 0 {
            return Some(gid);
        }
    }

    // Non-Unicode / symbolic cmaps: map character code directly.
    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if let Some(gid) = subtable.glyph_index(u32::from(code)) {
                if gid.0 != 0 {
                    return Some(gid);
                }
            }
        }
    }
    None
}

/// Build a dash pattern from PDF stroke props, scaling every interval and
/// the offset by `scale` (1.0 for user space; the CTM's mean scale when
/// the path was rebuilt in device space by the guard band).
pub(super) fn build_skia_dash(stroke_props: &StrokeProps, scale: f32) -> Option<StrokeDash> {
    if stroke_props.dash_array.is_empty() {
        return None;
    }
    let mut intervals = Vec::with_capacity(stroke_props.dash_array.len() + 1);
    for (i, &value) in stroke_props.dash_array.iter().enumerate() {
        let mut value = value as f32;
        if i % 2 == 0 && value <= 0.000001 {
            value = 0.1;
        } else if i % 2 == 1 {
            value = value.max(0.0);
        }
        intervals.push(value * scale);
    }
    if intervals.len() % 2 == 1 {
        intervals.push(*intervals.last().unwrap());
    }
    Some(StrokeDash::new(
        intervals,
        stroke_props.dash_offset as f32 * scale,
    )?)
}

fn to_skia_stroke(
    stroke_props: &StrokeProps,
    transform: Transform,
    min_device_width: f32,
) -> Stroke {
    let dash = build_skia_dash(stroke_props, 1.0);
    let mut width = stroke_props.line_width as f32;
    let scale_x = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let scale_y = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    let scale = ((scale_x + scale_y) * 0.5).max(1e-6);
    let device_width = width * scale;
    if width > 0.0 && device_width < min_device_width {
        width = min_device_width / scale;
    }

    Stroke {
        width,
        miter_limit: stroke_props.miter_limit as f32,
        line_cap: to_skia_line_cap(stroke_props.line_cap),
        line_join: to_skia_line_join(stroke_props.line_join),
        dash,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn system_standard_font_data(base_font: &str) -> Option<Vec<u8>> {
    let clean = base_font
        .rsplit_once('+')
        .map_or(base_font, |(_, name)| name);
    let candidates: &[&str] = match clean {
        "Helvetica" | "ArialMT" | "Arial" | "LiberationSans" | "NimbusSanL-Regu" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Arial.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ],
        "Helvetica-Bold"
        | "Arial-BoldMT"
        | "Arial-Bold"
        | "Arial,Bold"
        | "LiberationSans-Bold"
        | "NimbusSanL-Bold" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Arial_Bold.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ],
        "Helvetica-Oblique"
        | "Arial-ItalicMT"
        | "Arial-Italic"
        | "Helvetica-Italic"
        | "LiberationSans-Italic"
        | "NimbusSanL-ReguItal" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Arial_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Italic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Italic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",
        ],
        "Helvetica-BoldOblique"
        | "Arial-BoldItalicMT"
        | "Helvetica-BoldItalic"
        | "LiberationSans-BoldItalic"
        | "NimbusSanL-BoldItal" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Arial_Bold_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-BoldItalic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-BoldItalic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-BoldOblique.ttf",
        ],
        "Times-Roman" | "Times" | "Times New Roman" | "TimesNewRomanPSMT" | "TimesNewRoman"
        | "TimesNewRomanPS" | "LiberationSerif" | "NimbusRomNo9L-Regu" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Times_New_Roman.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
        ],
        "Times-Bold"
        | "TimesNewRomanPS-BoldMT"
        | "TimesNewRomanPS-Bold"
        | "TimesNewRoman-Bold"
        | "LiberationSerif-Bold"
        | "NimbusRomNo9L-Medi" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Times_New_Roman_Bold.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif-Bold.ttf",
        ],
        "Times-Italic"
        | "TimesNewRomanPS-ItalicMT"
        | "TimesNewRomanPS-Italic"
        | "TimesNewRoman-Italic"
        | "LiberationSerif-Italic"
        | "NimbusRomNo9L-ReguItal" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Times_New_Roman_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Italic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Italic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif-Italic.ttf",
        ],
        "Times-BoldItalic"
        | "TimesNewRomanPS-BoldItalicMT"
        | "TimesNewRomanPS-BoldItalic"
        | "TimesNewRoman-BoldItalic"
        | "LiberationSerif-BoldItalic"
        | "NimbusRomNo9L-MediItal" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Times_New_Roman_Bold_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-BoldItalic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-BoldItalic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif-BoldItalic.ttf",
        ],
        "Courier" | "CourierNew" | "CourierNewPSMT" | "LiberationMono" | "NimbusMonL-Regu" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Courier_New.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        ],
        "Courier-Bold"
        | "CourierNewPS-BoldMT"
        | "CourierNew-Bold"
        | "LiberationMono-Bold"
        | "NimbusMonL-Bold" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Courier_New_Bold.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf",
        ],
        "Courier-Oblique"
        | "CourierNewPS-ItalicMT"
        | "CourierNew-Italic"
        | "LiberationMono-Italic"
        | "NimbusMonL-ReguObli" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Courier_New_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Italic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Italic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-Oblique.ttf",
        ],
        "Courier-BoldOblique"
        | "CourierNewPS-BoldItalicMT"
        | "CourierNew-BoldItalic"
        | "LiberationMono-BoldItalic"
        | "NimbusMonL-BoldObli" => &[
            "/usr/share/fonts/truetype/msttcorefonts/Courier_New_Bold_Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-BoldItalic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-BoldItalic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono-BoldOblique.ttf",
        ],
        _ => return None,
    };

    candidates.iter().find_map(|path| std::fs::read(path).ok())
}

#[cfg(target_arch = "wasm32")]
fn system_standard_font_data(_base_font: &str) -> Option<Vec<u8>> {
    None
}

/// Compose the text-space transform used for glyph drawing.
///
/// This mirrors hayro's text transform model:
/// full = text_matrix * temp(font_size, horizontal_scaling, text_rise) * scale(1 / units_per_em).
fn compose_text_transform(
    text_matrix: &[f64; 6],
    font_size: f64,
    horizontal_scaling: f64,
    text_rise: f64,
    units_per_em: f32,
) -> Transform {
    let tm_a = text_matrix[0] as f32;
    let tm_b = text_matrix[1] as f32;
    let tm_c = text_matrix[2] as f32;
    let tm_d = text_matrix[3] as f32;
    let tm_e = text_matrix[4] as f32;
    let tm_f = text_matrix[5] as f32;

    let upem = units_per_em.max(1.0);
    let font_scale = font_size as f32 / upem;
    let h_scale = horizontal_scaling as f32 / 100.0; // Tz is a percentage.
    let rise = text_rise as f32;

    // Compose text_matrix * temp(font, rise) * scale(1/upem).
    Transform::from_row(
        tm_a * font_scale * h_scale,
        tm_b * font_scale * h_scale,
        tm_c * font_scale,
        tm_d * font_scale,
        tm_c * rise + tm_e,
        tm_d * rise + tm_f,
    )
}

struct DecodedTextRun {
    text: String,
    spacing_codes: Vec<u32>,
    is_multibyte_codes: bool,
}

fn decode_utf16_pairs(pairs: impl Iterator<Item = u16>) -> DecodedTextRun {
    let mut text = String::new();
    let mut spacing_codes = Vec::new();

    for code in pairs {
        spacing_codes.push(code as u32);
        if let Some(ch) = char::from_u32(code as u32) {
            text.push(ch);
        } else {
            text.push('\u{FFFD}');
        }
    }

    DecodedTextRun {
        text,
        spacing_codes,
        is_multibyte_codes: true,
    }
}

fn looks_like_utf16be(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes.len() % 2 != 0 {
        return false;
    }

    let zero_high_bytes = bytes.iter().step_by(2).filter(|&&b| b == 0).count();
    let high_count = bytes.len() / 2;

    // Heuristic for common ASCII-ish UTF-16BE text where most high bytes are zero.
    zero_high_bytes * 2 >= high_count
}

fn decode_text_run(text_bytes: &[u8]) -> DecodedTextRun {
    if text_bytes.len() >= 2 && text_bytes.len() % 2 == 0 {
        if text_bytes.starts_with(&[0xFE, 0xFF]) {
            let pairs = text_bytes[2..]
                .chunks_exact(2)
                .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]));
            return decode_utf16_pairs(pairs);
        }

        if text_bytes.starts_with(&[0xFF, 0xFE]) {
            let pairs = text_bytes[2..]
                .chunks_exact(2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]));
            return decode_utf16_pairs(pairs);
        }

        if looks_like_utf16be(text_bytes) {
            let pairs = text_bytes
                .chunks_exact(2)
                .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]));
            return decode_utf16_pairs(pairs);
        }
    }

    DecodedTextRun {
        text: text_bytes.iter().map(|&b| b as char).collect(),
        spacing_codes: text_bytes.iter().map(|&b| b as u32).collect(),
        is_multibyte_codes: false,
    }
}

fn decode_be_cids(text_bytes: &[u8]) -> Vec<u16> {
    text_bytes
        .chunks(2)
        .map(|chunk| match chunk {
            [hi, lo] => u16::from_be_bytes([*hi, *lo]),
            [byte] => *byte as u16,
            _ => 0,
        })
        .collect()
}

/// Inclusive device-pixel bounding box `[x0..=x1] × [y0..=y1]` guaranteed to
/// enclose every non-zero pixel of its paired `Mask`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MaskBounds {
    pub(super) x0: u32,
    pub(super) y0: u32,
    pub(super) x1: u32,
    pub(super) y1: u32,
}

impl MaskBounds {
    pub(super) fn full(width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self {
            x0: 0,
            y0: 0,
            x1: width - 1,
            y1: height - 1,
        })
    }

    pub(super) fn intersect(self, other: Self) -> Option<Self> {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        (x0 <= x1 && y0 <= y1).then_some(Self { x0, y0, x1, y1 })
    }

    /// Conservative device-space pixel bounding box of `path` under `transform`
    /// (with a +2px anti-aliasing/rounding guard), clamped to the canvas.
    /// Returns `None` when the path lies completely outside `[0..width) × [0..height)`.
    /// Falls back to `full` if any transformed corner is non-finite.
    pub(super) fn from_path(
        path: &tiny_skia::Path,
        transform: Transform,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let r = path.bounds();
        let corners = [
            (r.left() as f64, r.top() as f64),
            (r.right() as f64, r.top() as f64),
            (r.left() as f64, r.bottom() as f64),
            (r.right() as f64, r.bottom() as f64),
        ];
        let (sx, ky, kx, sy, tx, ty) = (
            transform.sx as f64,
            transform.ky as f64,
            transform.kx as f64,
            transform.sy as f64,
            transform.tx as f64,
            transform.ty as f64,
        );
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (px, py) in corners {
            let dx = sx * px + kx * py + tx;
            let dy = ky * px + sy * py + ty;
            if !dx.is_finite() || !dy.is_finite() {
                return Self::full(width, height);
            }
            min_x = min_x.min(dx);
            min_y = min_y.min(dy);
            max_x = max_x.max(dx);
            max_y = max_y.max(dy);
        }
        Self::from_device_rect(min_x, min_y, max_x, max_y, 2.0, width, height)
    }

    /// Clamp a device-space float rect inflated by `guard_px` to canvas pixel
    /// bounds. Returns `None` when completely outside the canvas.
    pub(super) fn from_device_rect(
        min_x: f64,
        min_y: f64,
        max_x: f64,
        max_y: f64,
        guard_px: f64,
        width: u32,
        height: u32,
    ) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
            return Self::full(width, height);
        }
        let x0 = (min_x - guard_px).floor();
        let y0 = (min_y - guard_px).floor();
        let x1 = (max_x + guard_px).ceil();
        let y1 = (max_y + guard_px).ceil();
        let max_w = (width - 1) as f64;
        let max_h = (height - 1) as f64;
        if x1 < 0.0 || y1 < 0.0 || x0 > max_w || y0 > max_h {
            return None;
        }
        Some(Self {
            x0: x0.clamp(0.0, max_w) as u32,
            y0: y0.clamp(0.0, max_h) as u32,
            x1: x1.clamp(0.0, max_w) as u32,
            y1: y1.clamp(0.0, max_h) as u32,
        })
    }
}

#[derive(Clone)]
pub(super) struct BoundedMask {
    pub(super) mask: Arc<Mask>,
    pub(super) bounds: MaskBounds,
}

#[derive(Clone)]
struct SkiaGraphicsState {
    transform: Transform,
    clip_mask: Option<BoundedMask>,
    /// Set when a degenerate, off-canvas, or disjoint clip path produces the
    /// EMPTY clip region (pdf.js bug 1791583 `m W n`). Drawing under an empty
    /// clip is skipped outright.
    clip_empty: bool,
    blend_mode: BlendMode,
    soft_mask: Option<BoundedMask>,
    /// Cached `min(clip_mask, soft_mask)` (or whichever mask is active),
    /// recomputed only when `clip_mask` or `soft_mask` changes so every draw
    /// call and `save_state` (`q`) takes an O(1) `Arc::clone` instead of
    /// copying a full-canvas `Mask`.
    effective_mask: Option<BoundedMask>,
    /// Set when `clip_mask` and `soft_mask` have disjoint bounds (so their
    /// intersection is empty, without permanently setting `clip_empty` in case
    /// `soft_mask` is cleared later).
    effective_empty: bool,
    opacity: f32,
}

#[derive(Clone)]
struct TextDrawOverride {
    stroke_paint: Paint,
    stroke_props: StrokeProps,
    rendering_mode: TextRenderingMode,
}

impl Default for SkiaGraphicsState {
    fn default() -> Self {
        SkiaGraphicsState {
            transform: Transform::identity(),
            clip_mask: None,
            clip_empty: false,
            blend_mode: BlendMode::Normal,
            soft_mask: None,
            effective_mask: None,
            effective_empty: false,
            opacity: 1.0,
        }
    }
}

/// Font entry for one PDF font object: the shared parsed
/// [`FontProgram`] (deduplicated by bytes — see `font_program.rs`) plus the
/// per-object PDF state the resource dict layers on top of it.
pub struct StoredFont {
    /// The parsed program (faces + glyph-path caches), shared across PDF
    /// font objects with identical bytes + custom encoding, and across
    /// render threads.
    program: Arc<FontProgram>,
    /// Optional PDF width table (character code/CID -> width in 1/1000 text-space units).
    /// See PDF 32000-1:2008 §9.7.4.3 (`/W`, `/DW`).
    pdf_widths: Option<Vec<f32>>,
    /// Default width for CIDs/codes missing from `pdf_widths` (`/DW` or Type1 default).
    /// PDF units (thousandths of text space), not font units-per-em.
    pdf_default_width: f32,
    /// Simple-font encoding (WinAnsi/MacRoman/…) for single-byte → Unicode mapping
    /// when outlining TrueType substitutes. Type1 uses its own glyph-name encoding.
    simple_encoding: Option<pdf_x_core::core::encoding::Encoding>,
    /// Render composite text bytes as raw big-endian CIDs/GIDs.
    raw_cid_codes: bool,
    /// Whether raw CID text uses vertical writing metrics.
    cid_vertical: bool,
    /// Default vertical metrics from `/DW2`: (v1, w1).
    cid_dw2: (f32, f32),
    /// Per-CID vertical metrics from `/W2`: CID -> [w1, v1, v2].
    cid_widths2: HashMap<u16, [f32; 3]>,
    /// CIDFontType2 `/CIDToGIDMap`, indexed by CID.
    cid_to_gid_map: Option<Vec<u16>>,
    /// Native FreeType charmap target used only for CIDFontType2 charmap lookup.
    #[cfg(feature = "native-freetype")]
    native_charmap_target: freetype::ffi::FT_Encoding,
    /// True when the font program is a Base-14 substitute for a non-embedded
    /// PDF font. Gates per-glyph width-stretch compensation so embedded fonts
    /// are never stretched.
    substituted: bool,
    /// Whether the embedded font actually has a FreeType charmap to query.
    #[cfg(feature = "native-freetype")]
    native_charmap_available: bool,
    /// Worker-local L1 mirrors of `FontProgram`'s shared outline caches.
    /// Steady-state glyph draws hit here with zero locks or atomic traffic;
    /// misses fall through to `FontProgram`'s shared `RwLock` L2 caches so
    /// each glyph is still outlined at most once across threads.
    local_type1_glyphs: HashMap<u8, Option<tiny_skia::Path>>,
    local_cid_glyphs: HashMap<u16, Option<tiny_skia::Path>>,
    local_gid_glyphs: HashMap<u16, Option<tiny_skia::Path>>,
}

impl StoredFont {
    /// Wrap a shared program with the default per-object state.
    fn from_program(program: Arc<FontProgram>) -> Self {
        StoredFont {
            program,
            pdf_widths: None,
            pdf_default_width: 1000.0,
            simple_encoding: None,
            raw_cid_codes: false,
            cid_vertical: false,
            cid_dw2: (880.0, -1000.0),
            cid_widths2: HashMap::new(),
            cid_to_gid_map: None,
            #[cfg(feature = "native-freetype")]
            native_charmap_target: freetype::ffi::FT_ENCODING_UNICODE,
            #[cfg(feature = "native-freetype")]
            native_charmap_available: false,
            substituted: false,
            local_type1_glyphs: HashMap::new(),
            local_cid_glyphs: HashMap::new(),
            local_gid_glyphs: HashMap::new(),
        }
    }

    /// Shape text with this font (TrueType only).
    pub fn shape(&self, text: &str) -> Option<rustybuzz::GlyphBuffer> {
        match self.program.font_type() {
            FontType::TrueType { buzz_face, .. } => {
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(text);
                buffer.guess_segment_properties();
                // PDF content streams already provide per-glyph positioning (e.g. TJ),
                // so enabling OpenType kerning/ligature features can double-apply
                // spacing and make characters look overlapped.
                let mut features = Vec::with_capacity(4);
                for feature in ["kern=0", "liga=0", "clig=0", "rlig=0"] {
                    if let Ok(parsed) = feature.parse::<rustybuzz::Feature>() {
                        features.push(parsed);
                    }
                }
                Some(rustybuzz::shape(buzz_face, &features, buffer))
            }
            FontType::Type1 { .. } => None, // Type1 doesn't use rustybuzz shaping
        }
    }

    /// Get the ttf_parser Face (TrueType only).
    pub fn face(&self) -> Option<&ttf_parser::Face> {
        match self.program.font_type() {
            FontType::TrueType { face, .. } => Some(face),
            FontType::Type1 { .. } => None,
        }
    }

    /// Get the Type1 font (Type1 only).
    pub fn type1_font(&self) -> Option<&Type1Font> {
        match self.program.font_type() {
            FontType::Type1 { font } => Some(font),
            FontType::TrueType { .. } => None,
        }
    }

    /// Check if this is a Type1 font
    pub fn is_type1(&self) -> bool {
        matches!(self.program.font_type(), FontType::Type1 { .. })
    }

    /// Whether this font should be rendered from raw two-byte CIDs.
    ///
    /// Holds for OTTO/CFF (CFF-in-sfnt) programs too: composite glyph
    /// selection is `CIDToGidMap[cid] ?? cid` and the resulting GID indexes
    /// the CFF charstrings directly — the font's cmap never mediates.
    /// Source: pdf.js fonts.js composite branch of the CIDFontType2 glyph
    /// mapping (bug 1186827, upstream fix 0a024b505).
    pub fn uses_raw_cid_codes(&self) -> bool {
        match self.program.font_type() {
            FontType::Type1 { font } => self.raw_cid_codes || font.is_cid_cff(),
            FontType::TrueType { .. } => self.raw_cid_codes,
        }
    }

    /// Enable or disable raw CID/GID rendering for composite fonts.
    pub fn set_raw_cid_codes(&mut self, enabled: bool) {
        if self.raw_cid_codes != enabled {
            self.raw_cid_codes = enabled;
            self.local_cid_glyphs.clear();
        }
    }

    pub fn set_cid_vertical_metrics(
        &mut self,
        vertical: bool,
        dw2: (f64, f64),
        widths2: &[(u32, f64, f64, f64)],
    ) {
        self.cid_vertical = vertical;
        self.cid_dw2 = (dw2.0 as f32, dw2.1 as f32);
        self.cid_widths2.clear();
        for &(cid, w1, v1, v2) in widths2 {
            if cid <= u16::MAX as u32 {
                self.cid_widths2
                    .insert(cid as u16, [w1 as f32, v1 as f32, v2 as f32]);
            }
        }
    }

    pub fn set_cid_to_gid_map(&mut self, map: &[u16]) {
        self.cid_to_gid_map = Some(map.to_vec());
        self.local_cid_glyphs.clear();
    }

    #[cfg(feature = "native-freetype")]
    pub fn select_native_charmap(
        &mut self,
        encoding: Option<&pdf_x_core::core::parser::PDFObject>,
    ) {
        self.native_charmap_target = native_charmap_target(encoding);
        self.native_charmap_available =
            native_freetype_has_charmap(self.program.data(), self.native_charmap_target);
        self.local_cid_glyphs.clear();
    }

    pub fn cid_vertical(&self) -> bool {
        self.cid_vertical
    }

    fn cid_vertical_advance(&self, cid: u16) -> f32 {
        self.cid_widths2
            .get(&cid)
            .map(|metrics| metrics[0])
            .unwrap_or(self.cid_dw2.1)
    }

    fn cid_vertical_origin(&self, cid: u16, horizontal_width: f32) -> (f32, f32) {
        // PDF / W2 position vector (v1, v2); hayro uses (-v1, -v2).
        // Default without W2: (-w0/2, -DW2.v1).
        if let Some([_, v1, v2]) = self.cid_widths2.get(&cid).copied() {
            (-v1, -v2)
        } else {
            (-horizontal_width / 2.0, -self.cid_dw2.0)
        }
    }

    fn cid_to_gid(&self, cid: u16) -> Option<u16> {
        match self.cid_to_gid_map.as_ref() {
            // Stream map present: a missing or zero entry is a missing
            // glyph — pdf.js `readCidToGidMap` leaves those unmapped instead
            // of falling back to GID = CID.
            Some(map) => map.get(cid as usize).copied().filter(|&g| g != 0),
            // Default identity map: GID = CID, with the FreeType charmap as
            // a rescue for non-identity fonts that ship no explicit map.
            None => self.native_cid_to_gid(cid).or(Some(cid)),
        }
    }

    #[cfg(feature = "native-freetype")]
    fn native_cid_to_gid(&self, cid: u16) -> Option<u16> {
        native_freetype_char_index(
            self.program.data(),
            self.native_charmap_target,
            cid as usize,
        )
        .and_then(|gid| u16::try_from(gid).ok())
    }

    #[cfg(not(feature = "native-freetype"))]
    fn native_cid_to_gid(&self, _cid: u16) -> Option<u16> {
        None
    }

    /// Get a cached glyph outline for a Type1 font byte code.
    ///
    /// Steady-state calls hit the worker-local L1 map with zero locking;
    /// misses populate L1 from the shared [`FontProgram`] L2 cache.
    pub fn cached_glyph_path(&mut self, byte: u8) -> Option<tiny_skia::Path> {
        if let Some(cached) = self.local_type1_glyphs.get(&byte) {
            return cached.clone();
        }
        let path = self.program.cached_type1_glyph_path(byte);
        self.local_type1_glyphs.insert(byte, path.clone());
        path
    }

    /// Get a cached glyph outline for a CID-keyed composite font.
    ///
    /// Steady-state calls hit the worker-local L1 map with zero locking (and
    /// skip repeat `/CIDToGIDMap` lookups); misses run the per-object CID→GID
    /// mapping and fetch the outline from the shared [`FontProgram`] L2 cache.
    pub fn cached_cid_glyph_path(&mut self, cid: u16) -> Option<tiny_skia::Path> {
        if let Some(cached) = self.local_cid_glyphs.get(&cid) {
            return cached.clone();
        }
        let path = match self.program.font_type() {
            FontType::Type1 { .. } => self.program.cached_cff_cid_glyph_path(cid),
            FontType::TrueType { face, .. } => {
                // Prefer explicit /CIDToGIDMap, then native charmap fallback for
                // non-identity fonts. When raw CID codes are enabled (Identity
                // CID→GID, including the PDF default when the map is omitted),
                // do NOT treat CID as a Unicode codepoint — that mis-maps subset
                // TT CIDFonts such as Gargi under Identity-H.
                // Reference: PDF 32000-1:2008 §9.7.4.2 (CIDToGIDMap default Identity).
                let gid = if self.raw_cid_codes {
                    self.cid_to_gid(cid)
                } else {
                    Some(
                        self.cid_to_gid_map
                            .as_ref()
                            .and_then(|map| map.get(cid as usize).copied())
                            .or_else(|| self.native_cid_to_gid(cid))
                            .or_else(|| {
                                char::from_u32(cid as u32)
                                    .and_then(|ch| face.glyph_index(ch))
                                    .map(|gid| gid.0)
                            })
                            .unwrap_or(cid),
                    )
                };
                gid.and_then(|gid| self.program.cached_gid_glyph_path(gid))
            }
        };
        self.local_cid_glyphs.insert(cid, path.clone());
        path
    }

    /// Get a cached glyph outline by explicit glyph id.
    ///
    /// Steady-state calls hit the worker-local L1 map with zero locking;
    /// misses populate L1 from the shared [`FontProgram`] L2 cache.
    pub fn cached_gid_glyph_path(&mut self, glyph_id: u16) -> Option<tiny_skia::Path> {
        if let Some(cached) = self.local_gid_glyphs.get(&glyph_id) {
            return cached.clone();
        }
        let path = self.program.cached_gid_glyph_path(glyph_id);
        self.local_gid_glyphs.insert(glyph_id, path.clone());
        path
    }

    /// Set PDF character widths (from /FirstChar + /Widths or CID `/W` + `/DW`).
    ///
    /// Widths are in thousandths of a unit of text space (PDF §9.7.4.3), not the
    /// TrueType units-per-em of the embedded face.
    pub fn set_pdf_widths(&mut self, first_char: u32, widths: &[f64], default_width: f64) {
        self.pdf_default_width = if default_width.is_finite() {
            default_width as f32
        } else {
            1000.0
        };

        if widths.is_empty() {
            return;
        }

        let dw = self.pdf_default_width;
        let mut table = vec![dw; first_char as usize + widths.len()];
        let start = first_char as usize;

        for (i, width) in widths.iter().enumerate() {
            let code = start + i;
            if code >= table.len() {
                table.resize(code + 1, dw);
            }

            if width.is_finite() {
                table[code] = *width as f32;
            }
        }

        self.pdf_widths = Some(table);
    }

    /// PDF glyph width for a character code or CID, in 1/1000 text-space units.
    pub fn pdf_width_for_code(&self, code: u16) -> f32 {
        self.pdf_widths
            .as_ref()
            .and_then(|w| w.get(code as usize).copied())
            .unwrap_or(self.pdf_default_width)
    }

    pub fn mark_substituted(&mut self) {
        self.substituted = true;
    }

    pub fn is_substituted(&self) -> bool {
        self.substituted
    }

    /// Horizontal stretch factor aligning a substitute TrueType glyph's outline
    /// with the PDF /Widths advance. Both widths in native font units (upem).
    /// Returns 1.0 when no compensation applies.
    /// Reference: hayro hayro-interpret/src/font/type1.rs:202-221.
    pub fn truetype_glyph_stretch(&self, pdf_width: f32, gid: ttf_parser::GlyphId) -> f32 {
        if !self.substituted {
            return 1.0;
        }
        if gid.0 == 0 {
            return 1.0;
        }
        let Some(face) = self.face() else {
            return 1.0;
        };
        let intrinsic = match face.glyph_hor_advance(gid) {
            Some(w) if w > 0 => w as f32,
            _ => return 1.0,
        };
        let pdf_width_font_units = pdf_width * face.units_per_em() as f32 / 1000.0;
        if pdf_width_font_units <= 0.0 {
            return 1.0;
        }
        let stretch = pdf_width_font_units / intrinsic;
        if stretch.is_finite() { stretch } else { 1.0 }
    }

    /// Horizontal stretch factor for a substitute Type1/CFF glyph.
    /// Both widths are in 1000-unit glyph space, so this is a plain ratio.
    pub fn type1_glyph_stretch(&self, pdf_width: f32, byte: u8) -> f32 {
        if !self.substituted {
            return 1.0;
        }
        let Some(t1) = self.type1_font() else {
            return 1.0;
        };
        let intrinsic = t1.glyph_width(char::from(byte)) as f32;
        if intrinsic <= 0.0 || pdf_width <= 0.0 {
            return 1.0;
        }
        let stretch = pdf_width / intrinsic;
        if stretch.is_finite() { stretch } else { 1.0 }
    }

    /// When the PDF omits `/Widths` (common for Base-14 fonts), synthesize a
    /// 256-entry PDF-unit width table from the TrueType face + simple encoding.
    ///
    /// This forces the single-byte advance path (PDF model: no OpenType shaping)
    /// instead of harfbuzz, which can still introduce micro-spacing differences
    /// even with kern/liga disabled. Liberation metrics match Adobe AFM at 1000
    /// units for Helvetica/Courier ASCII, so layout tracks mutool Base-14.
    pub fn ensure_simple_widths_from_face(&mut self) {
        if self.pdf_widths.is_some() || self.raw_cid_codes {
            return;
        }
        let FontType::TrueType { face, .. } = self.program.font_type() else {
            return;
        };
        let upem = face.units_per_em() as f32;
        if upem <= 0.0 {
            return;
        }
        let scale = 1000.0 / upem;
        let encoding = self.simple_encoding.clone();

        let mut table = vec![0.0f32; 256];
        for code in 0u8..=255 {
            if let Some(gid) = true_type_glyph_id_for_code(face, code, encoding.as_ref()) {
                if let Some(adv) = face.glyph_hor_advance(gid) {
                    table[code as usize] = adv as f32 * scale;
                }
            }
        }

        // Prefer space width as default; otherwise mean of non-zero advances.
        let mut default_w = table[b' ' as usize];
        if default_w <= 0.0 {
            let (sum, n) = table.iter().fold((0.0f32, 0u32), |(s, n), &w| {
                if w > 0.0 { (s + w, n + 1) } else { (s, n) }
            });
            default_w = if n > 0 { sum / n as f32 } else { 500.0 };
        }
        for w in &mut table {
            if *w <= 0.0 {
                *w = default_w;
            }
        }
        self.pdf_default_width = default_w;
        self.pdf_widths = Some(table);
    }
}

#[cfg(feature = "native-freetype")]
fn native_charmap_target(
    encoding: Option<&pdf_x_core::core::parser::PDFObject>,
) -> freetype::ffi::FT_Encoding {
    let Some(pdf_x_core::core::parser::PDFObject::Name(name)) = encoding else {
        return freetype::ffi::FT_ENCODING_UNICODE;
    };

    let name = name.as_str();
    if name.contains("GB") || name.contains("UniGB") {
        freetype::ffi::FT_ENCODING_GB2312
    } else if name.contains("Big5") || name.contains("B5") || name.contains("CNS") {
        freetype::ffi::FT_ENCODING_BIG5
    } else if name.contains("Japan")
        || name.contains("JIS")
        || name.contains("RKSJ")
        || name.contains("90ms")
        || name.contains("90pv")
        || name.contains("83pv")
    {
        freetype::ffi::FT_ENCODING_SJIS
    } else if name.contains("Korea") || name.contains("KSC") || name.contains("UniKS") {
        freetype::ffi::FT_ENCODING_JOHAB
    } else {
        freetype::ffi::FT_ENCODING_UNICODE
    }
}

#[cfg(feature = "native-freetype")]
fn native_freetype_char_index(
    data: &[u8],
    target: freetype::ffi::FT_Encoding,
    charcode: usize,
) -> Option<u32> {
    let library = freetype::Library::init().ok()?;
    let face = library.new_memory_face(data.to_vec(), 0).ok()?;
    select_freetype_charmap(&face, target);
    face.get_char_index(charcode)
}

#[cfg(feature = "native-freetype")]
fn native_freetype_has_charmap(data: &[u8], target: freetype::ffi::FT_Encoding) -> bool {
    let Some(face) = freetype::Library::init()
        .ok()
        .and_then(|library| library.new_memory_face(data.to_vec(), 0).ok())
    else {
        return false;
    };

    selected_freetype_charmap_index(&face, target).is_some()
}

#[cfg(feature = "native-freetype")]
fn select_freetype_charmap(face: &freetype::Face, target: freetype::ffi::FT_Encoding) {
    let Some(index) = selected_freetype_charmap_index(face, target) else {
        return;
    };
    let charmap = face.get_charmap(index as isize);
    let _ = face.set_charmap(&charmap);
}

#[cfg(feature = "native-freetype")]
fn selected_freetype_charmap_index(
    face: &freetype::Face,
    target: freetype::ffi::FT_Encoding,
) -> Option<i32> {
    let first_charmap_index = (face.num_charmaps() > 0).then_some(0);
    let mut unicode_charmap_index = None;

    for i in 0..face.num_charmaps() {
        let charmap = face.get_charmap(i as isize);

        if charmap.encoding() == freetype::ffi::FT_ENCODING_UNICODE {
            unicode_charmap_index = Some(i);
        }

        if charmap.encoding() == target {
            return Some(i);
        }
    }

    unicode_charmap_index.or(first_charmap_index)
}

/// Parse a PDF Encoding dictionary into a byte-to-glyph-name mapping.
///
/// This handles both named encodings (like "WinAnsiEncoding") and custom
/// encodings with a Differences array.
fn parse_encoding_dictionary(
    enc_obj: &pdf_x_core::core::parser::PDFObject,
) -> Option<std::collections::HashMap<u8, String>> {
    use pdf_x_core::core::parser::PDFObject;
    use std::collections::HashMap;

    match enc_obj {
        PDFObject::Name(name) => {
            // Named encoding - use predefined glyph name mappings
            #[cfg(feature = "debug-logging")]
            eprintln!(
                "DEBUG: Named encoding '{}', loading predefined mapping",
                name
            );
            Some(get_predefined_encoding(name.as_str()))
        }
        PDFObject::Dictionary(dict) => {
            // PDF 32000-1 §9.6.6.1: start from BaseEncoding (or leave sparse and
            // let the font's built-in encoding fill gaps), then apply Differences.
            // Previously Differences alone replaced the base map, so unmapped codes
            // fell through to the CFF/Type1 built-in encoding instead of BaseEncoding
            // (WinAnsi/MacRoman). Source: pdf.js `getEncoding` + Differences merge.
            let mut encoding = if let Some(PDFObject::Name(base_name)) = dict.get("BaseEncoding") {
                #[cfg(feature = "debug-logging")]
                eprintln!(
                    "DEBUG: BaseEncoding '{}', loading predefined mapping",
                    base_name
                );
                get_predefined_encoding(base_name.as_str())
            } else {
                HashMap::new()
            };

            if let Some(PDFObject::Array(arr)) = dict.get("Differences") {
                #[cfg(feature = "debug-logging")]
                eprintln!("DEBUG: Parsing Differences with {} entries", arr.len());

                let mut current_code: Option<u8> = None;
                for item in arr {
                    match &**item {
                        PDFObject::Number(n) => {
                            if *n >= 0.0 && *n <= 255.0 {
                                current_code = Some(*n as u8);
                            }
                        }
                        PDFObject::Name(name) => {
                            if let Some(code) = current_code {
                                #[cfg(feature = "debug-logging")]
                                eprintln!("DEBUG: Encoding[{}] = '{}'", code, name);
                                encoding.insert(code, name.clone());
                                current_code = code.checked_add(1);
                            }
                        }
                        _ => {}
                    }
                }
            }

            if encoding.is_empty() {
                None
            } else {
                #[cfg(feature = "debug-logging")]
                eprintln!("DEBUG: Encoding map has {} entries", encoding.len());
                Some(encoding)
            }
        }
        _ => None,
    }
}

/// Predefined glyph-name tables for PDF simple encodings.
/// Source: pdf.js `src/core/encodings.js` (MacRomanEncoding / WinAnsiEncoding /
/// StandardEncoding). Used when substituting Base-14 faces for unembedded Type1.

const MAC_ROMAN_GLYPHS: &[(u8, &str)] = &[
    (0x20, "space"),
    (0x21, "exclam"),
    (0x22, "quotedbl"),
    (0x23, "numbersign"),
    (0x24, "dollar"),
    (0x25, "percent"),
    (0x26, "ampersand"),
    (0x27, "quotesingle"),
    (0x28, "parenleft"),
    (0x29, "parenright"),
    (0x2A, "asterisk"),
    (0x2B, "plus"),
    (0x2C, "comma"),
    (0x2D, "hyphen"),
    (0x2E, "period"),
    (0x2F, "slash"),
    (0x30, "zero"),
    (0x31, "one"),
    (0x32, "two"),
    (0x33, "three"),
    (0x34, "four"),
    (0x35, "five"),
    (0x36, "six"),
    (0x37, "seven"),
    (0x38, "eight"),
    (0x39, "nine"),
    (0x3A, "colon"),
    (0x3B, "semicolon"),
    (0x3C, "less"),
    (0x3D, "equal"),
    (0x3E, "greater"),
    (0x3F, "question"),
    (0x40, "at"),
    (0x41, "A"),
    (0x42, "B"),
    (0x43, "C"),
    (0x44, "D"),
    (0x45, "E"),
    (0x46, "F"),
    (0x47, "G"),
    (0x48, "H"),
    (0x49, "I"),
    (0x4A, "J"),
    (0x4B, "K"),
    (0x4C, "L"),
    (0x4D, "M"),
    (0x4E, "N"),
    (0x4F, "O"),
    (0x50, "P"),
    (0x51, "Q"),
    (0x52, "R"),
    (0x53, "S"),
    (0x54, "T"),
    (0x55, "U"),
    (0x56, "V"),
    (0x57, "W"),
    (0x58, "X"),
    (0x59, "Y"),
    (0x5A, "Z"),
    (0x5B, "bracketleft"),
    (0x5C, "backslash"),
    (0x5D, "bracketright"),
    (0x5E, "asciicircum"),
    (0x5F, "underscore"),
    (0x60, "grave"),
    (0x61, "a"),
    (0x62, "b"),
    (0x63, "c"),
    (0x64, "d"),
    (0x65, "e"),
    (0x66, "f"),
    (0x67, "g"),
    (0x68, "h"),
    (0x69, "i"),
    (0x6A, "j"),
    (0x6B, "k"),
    (0x6C, "l"),
    (0x6D, "m"),
    (0x6E, "n"),
    (0x6F, "o"),
    (0x70, "p"),
    (0x71, "q"),
    (0x72, "r"),
    (0x73, "s"),
    (0x74, "t"),
    (0x75, "u"),
    (0x76, "v"),
    (0x77, "w"),
    (0x78, "x"),
    (0x79, "y"),
    (0x7A, "z"),
    (0x7B, "braceleft"),
    (0x7C, "bar"),
    (0x7D, "braceright"),
    (0x7E, "asciitilde"),
    (0x80, "Adieresis"),
    (0x81, "Aring"),
    (0x82, "Ccedilla"),
    (0x83, "Eacute"),
    (0x84, "Ntilde"),
    (0x85, "Odieresis"),
    (0x86, "Udieresis"),
    (0x87, "aacute"),
    (0x88, "agrave"),
    (0x89, "acircumflex"),
    (0x8A, "adieresis"),
    (0x8B, "atilde"),
    (0x8C, "aring"),
    (0x8D, "ccedilla"),
    (0x8E, "eacute"),
    (0x8F, "egrave"),
    (0x90, "ecircumflex"),
    (0x91, "edieresis"),
    (0x92, "iacute"),
    (0x93, "igrave"),
    (0x94, "icircumflex"),
    (0x95, "idieresis"),
    (0x96, "ntilde"),
    (0x97, "oacute"),
    (0x98, "ograve"),
    (0x99, "ocircumflex"),
    (0x9A, "odieresis"),
    (0x9B, "otilde"),
    (0x9C, "uacute"),
    (0x9D, "ugrave"),
    (0x9E, "ucircumflex"),
    (0x9F, "udieresis"),
    (0xA0, "dagger"),
    (0xA1, "degree"),
    (0xA2, "cent"),
    (0xA3, "sterling"),
    (0xA4, "section"),
    (0xA5, "bullet"),
    (0xA6, "paragraph"),
    (0xA7, "germandbls"),
    (0xA8, "registered"),
    (0xA9, "copyright"),
    (0xAA, "trademark"),
    (0xAB, "acute"),
    (0xAC, "dieresis"),
    (0xAD, "notequal"),
    (0xAE, "AE"),
    (0xAF, "Oslash"),
    (0xB0, "infinity"),
    (0xB1, "plusminus"),
    (0xB2, "lessequal"),
    (0xB3, "greaterequal"),
    (0xB4, "yen"),
    (0xB5, "mu"),
    (0xB6, "partialdiff"),
    (0xB7, "summation"),
    (0xB8, "product"),
    (0xB9, "pi"),
    (0xBA, "integral"),
    (0xBB, "ordfeminine"),
    (0xBC, "ordmasculine"),
    (0xBD, "Omega"),
    (0xBE, "ae"),
    (0xBF, "oslash"),
    (0xC0, "questiondown"),
    (0xC1, "exclamdown"),
    (0xC2, "logicalnot"),
    (0xC3, "radical"),
    (0xC4, "florin"),
    (0xC5, "approxequal"),
    (0xC6, "Delta"),
    (0xC7, "guillemotleft"),
    (0xC8, "guillemotright"),
    (0xC9, "ellipsis"),
    (0xCA, "space"),
    (0xCB, "Agrave"),
    (0xCC, "Atilde"),
    (0xCD, "Otilde"),
    (0xCE, "OE"),
    (0xCF, "oe"),
    (0xD0, "endash"),
    (0xD1, "emdash"),
    (0xD2, "quotedblleft"),
    (0xD3, "quotedblright"),
    (0xD4, "quoteleft"),
    (0xD5, "quoteright"),
    (0xD6, "divide"),
    (0xD7, "lozenge"),
    (0xD8, "ydieresis"),
    (0xD9, "Ydieresis"),
    (0xDA, "fraction"),
    (0xDB, "currency"),
    (0xDC, "guilsinglleft"),
    (0xDD, "guilsinglright"),
    (0xDE, "fi"),
    (0xDF, "fl"),
    (0xE0, "daggerdbl"),
    (0xE1, "periodcentered"),
    (0xE2, "quotesinglbase"),
    (0xE3, "quotedblbase"),
    (0xE4, "perthousand"),
    (0xE5, "Acircumflex"),
    (0xE6, "Ecircumflex"),
    (0xE7, "Aacute"),
    (0xE8, "Edieresis"),
    (0xE9, "Egrave"),
    (0xEA, "Iacute"),
    (0xEB, "Icircumflex"),
    (0xEC, "Idieresis"),
    (0xED, "Igrave"),
    (0xEE, "Oacute"),
    (0xEF, "Ocircumflex"),
    (0xF0, "apple"),
    (0xF1, "Ograve"),
    (0xF2, "Uacute"),
    (0xF3, "Ucircumflex"),
    (0xF4, "Ugrave"),
    (0xF5, "dotlessi"),
    (0xF6, "circumflex"),
    (0xF7, "tilde"),
    (0xF8, "macron"),
    (0xF9, "breve"),
    (0xFA, "dotaccent"),
    (0xFB, "ring"),
    (0xFC, "cedilla"),
    (0xFD, "hungarumlaut"),
    (0xFE, "ogonek"),
    (0xFF, "caron"),
];

const WIN_ANSI_GLYPHS: &[(u8, &str)] = &[
    (0x20, "space"),
    (0x21, "exclam"),
    (0x22, "quotedbl"),
    (0x23, "numbersign"),
    (0x24, "dollar"),
    (0x25, "percent"),
    (0x26, "ampersand"),
    (0x27, "quotesingle"),
    (0x28, "parenleft"),
    (0x29, "parenright"),
    (0x2A, "asterisk"),
    (0x2B, "plus"),
    (0x2C, "comma"),
    (0x2D, "hyphen"),
    (0x2E, "period"),
    (0x2F, "slash"),
    (0x30, "zero"),
    (0x31, "one"),
    (0x32, "two"),
    (0x33, "three"),
    (0x34, "four"),
    (0x35, "five"),
    (0x36, "six"),
    (0x37, "seven"),
    (0x38, "eight"),
    (0x39, "nine"),
    (0x3A, "colon"),
    (0x3B, "semicolon"),
    (0x3C, "less"),
    (0x3D, "equal"),
    (0x3E, "greater"),
    (0x3F, "question"),
    (0x40, "at"),
    (0x41, "A"),
    (0x42, "B"),
    (0x43, "C"),
    (0x44, "D"),
    (0x45, "E"),
    (0x46, "F"),
    (0x47, "G"),
    (0x48, "H"),
    (0x49, "I"),
    (0x4A, "J"),
    (0x4B, "K"),
    (0x4C, "L"),
    (0x4D, "M"),
    (0x4E, "N"),
    (0x4F, "O"),
    (0x50, "P"),
    (0x51, "Q"),
    (0x52, "R"),
    (0x53, "S"),
    (0x54, "T"),
    (0x55, "U"),
    (0x56, "V"),
    (0x57, "W"),
    (0x58, "X"),
    (0x59, "Y"),
    (0x5A, "Z"),
    (0x5B, "bracketleft"),
    (0x5C, "backslash"),
    (0x5D, "bracketright"),
    (0x5E, "asciicircum"),
    (0x5F, "underscore"),
    (0x60, "grave"),
    (0x61, "a"),
    (0x62, "b"),
    (0x63, "c"),
    (0x64, "d"),
    (0x65, "e"),
    (0x66, "f"),
    (0x67, "g"),
    (0x68, "h"),
    (0x69, "i"),
    (0x6A, "j"),
    (0x6B, "k"),
    (0x6C, "l"),
    (0x6D, "m"),
    (0x6E, "n"),
    (0x6F, "o"),
    (0x70, "p"),
    (0x71, "q"),
    (0x72, "r"),
    (0x73, "s"),
    (0x74, "t"),
    (0x75, "u"),
    (0x76, "v"),
    (0x77, "w"),
    (0x78, "x"),
    (0x79, "y"),
    (0x7A, "z"),
    (0x7B, "braceleft"),
    (0x7C, "bar"),
    (0x7D, "braceright"),
    (0x7E, "asciitilde"),
    (0x7F, "bullet"),
    (0x80, "Euro"),
    (0x81, "bullet"),
    (0x82, "quotesinglbase"),
    (0x83, "florin"),
    (0x84, "quotedblbase"),
    (0x85, "ellipsis"),
    (0x86, "dagger"),
    (0x87, "daggerdbl"),
    (0x88, "circumflex"),
    (0x89, "perthousand"),
    (0x8A, "Scaron"),
    (0x8B, "guilsinglleft"),
    (0x8C, "OE"),
    (0x8D, "bullet"),
    (0x8E, "Zcaron"),
    (0x8F, "bullet"),
    (0x90, "bullet"),
    (0x91, "quoteleft"),
    (0x92, "quoteright"),
    (0x93, "quotedblleft"),
    (0x94, "quotedblright"),
    (0x95, "bullet"),
    (0x96, "endash"),
    (0x97, "emdash"),
    (0x98, "tilde"),
    (0x99, "trademark"),
    (0x9A, "scaron"),
    (0x9B, "guilsinglright"),
    (0x9C, "oe"),
    (0x9D, "bullet"),
    (0x9E, "zcaron"),
    (0x9F, "Ydieresis"),
    (0xA0, "space"),
    (0xA1, "exclamdown"),
    (0xA2, "cent"),
    (0xA3, "sterling"),
    (0xA4, "currency"),
    (0xA5, "yen"),
    (0xA6, "brokenbar"),
    (0xA7, "section"),
    (0xA8, "dieresis"),
    (0xA9, "copyright"),
    (0xAA, "ordfeminine"),
    (0xAB, "guillemotleft"),
    (0xAC, "logicalnot"),
    (0xAD, "hyphen"),
    (0xAE, "registered"),
    (0xAF, "macron"),
    (0xB0, "degree"),
    (0xB1, "plusminus"),
    (0xB2, "twosuperior"),
    (0xB3, "threesuperior"),
    (0xB4, "acute"),
    (0xB5, "mu"),
    (0xB6, "paragraph"),
    (0xB7, "periodcentered"),
    (0xB8, "cedilla"),
    (0xB9, "onesuperior"),
    (0xBA, "ordmasculine"),
    (0xBB, "guillemotright"),
    (0xBC, "onequarter"),
    (0xBD, "onehalf"),
    (0xBE, "threequarters"),
    (0xBF, "questiondown"),
    (0xC0, "Agrave"),
    (0xC1, "Aacute"),
    (0xC2, "Acircumflex"),
    (0xC3, "Atilde"),
    (0xC4, "Adieresis"),
    (0xC5, "Aring"),
    (0xC6, "AE"),
    (0xC7, "Ccedilla"),
    (0xC8, "Egrave"),
    (0xC9, "Eacute"),
    (0xCA, "Ecircumflex"),
    (0xCB, "Edieresis"),
    (0xCC, "Igrave"),
    (0xCD, "Iacute"),
    (0xCE, "Icircumflex"),
    (0xCF, "Idieresis"),
    (0xD0, "Eth"),
    (0xD1, "Ntilde"),
    (0xD2, "Ograve"),
    (0xD3, "Oacute"),
    (0xD4, "Ocircumflex"),
    (0xD5, "Otilde"),
    (0xD6, "Odieresis"),
    (0xD7, "multiply"),
    (0xD8, "Oslash"),
    (0xD9, "Ugrave"),
    (0xDA, "Uacute"),
    (0xDB, "Ucircumflex"),
    (0xDC, "Udieresis"),
    (0xDD, "Yacute"),
    (0xDE, "Thorn"),
    (0xDF, "germandbls"),
    (0xE0, "agrave"),
    (0xE1, "aacute"),
    (0xE2, "acircumflex"),
    (0xE3, "atilde"),
    (0xE4, "adieresis"),
    (0xE5, "aring"),
    (0xE6, "ae"),
    (0xE7, "ccedilla"),
    (0xE8, "egrave"),
    (0xE9, "eacute"),
    (0xEA, "ecircumflex"),
    (0xEB, "edieresis"),
    (0xEC, "igrave"),
    (0xED, "iacute"),
    (0xEE, "icircumflex"),
    (0xEF, "idieresis"),
    (0xF0, "eth"),
    (0xF1, "ntilde"),
    (0xF2, "ograve"),
    (0xF3, "oacute"),
    (0xF4, "ocircumflex"),
    (0xF5, "otilde"),
    (0xF6, "odieresis"),
    (0xF7, "divide"),
    (0xF8, "oslash"),
    (0xF9, "ugrave"),
    (0xFA, "uacute"),
    (0xFB, "ucircumflex"),
    (0xFC, "udieresis"),
    (0xFD, "yacute"),
    (0xFE, "thorn"),
    (0xFF, "ydieresis"),
];

const STANDARD_ENCODING_GLYPHS: &[(u8, &str)] = &[
    (0x20, "space"),
    (0x21, "exclam"),
    (0x22, "quotedbl"),
    (0x23, "numbersign"),
    (0x24, "dollar"),
    (0x25, "percent"),
    (0x26, "ampersand"),
    (0x27, "quoteright"),
    (0x28, "parenleft"),
    (0x29, "parenright"),
    (0x2A, "asterisk"),
    (0x2B, "plus"),
    (0x2C, "comma"),
    (0x2D, "hyphen"),
    (0x2E, "period"),
    (0x2F, "slash"),
    (0x30, "zero"),
    (0x31, "one"),
    (0x32, "two"),
    (0x33, "three"),
    (0x34, "four"),
    (0x35, "five"),
    (0x36, "six"),
    (0x37, "seven"),
    (0x38, "eight"),
    (0x39, "nine"),
    (0x3A, "colon"),
    (0x3B, "semicolon"),
    (0x3C, "less"),
    (0x3D, "equal"),
    (0x3E, "greater"),
    (0x3F, "question"),
    (0x40, "at"),
    (0x41, "A"),
    (0x42, "B"),
    (0x43, "C"),
    (0x44, "D"),
    (0x45, "E"),
    (0x46, "F"),
    (0x47, "G"),
    (0x48, "H"),
    (0x49, "I"),
    (0x4A, "J"),
    (0x4B, "K"),
    (0x4C, "L"),
    (0x4D, "M"),
    (0x4E, "N"),
    (0x4F, "O"),
    (0x50, "P"),
    (0x51, "Q"),
    (0x52, "R"),
    (0x53, "S"),
    (0x54, "T"),
    (0x55, "U"),
    (0x56, "V"),
    (0x57, "W"),
    (0x58, "X"),
    (0x59, "Y"),
    (0x5A, "Z"),
    (0x5B, "bracketleft"),
    (0x5C, "backslash"),
    (0x5D, "bracketright"),
    (0x5E, "asciicircum"),
    (0x5F, "underscore"),
    (0x60, "quoteleft"),
    (0x61, "a"),
    (0x62, "b"),
    (0x63, "c"),
    (0x64, "d"),
    (0x65, "e"),
    (0x66, "f"),
    (0x67, "g"),
    (0x68, "h"),
    (0x69, "i"),
    (0x6A, "j"),
    (0x6B, "k"),
    (0x6C, "l"),
    (0x6D, "m"),
    (0x6E, "n"),
    (0x6F, "o"),
    (0x70, "p"),
    (0x71, "q"),
    (0x72, "r"),
    (0x73, "s"),
    (0x74, "t"),
    (0x75, "u"),
    (0x76, "v"),
    (0x77, "w"),
    (0x78, "x"),
    (0x79, "y"),
    (0x7A, "z"),
    (0x7B, "braceleft"),
    (0x7C, "bar"),
    (0x7D, "braceright"),
    (0x7E, "asciitilde"),
    (0xA1, "exclamdown"),
    (0xA2, "cent"),
    (0xA3, "sterling"),
    (0xA4, "fraction"),
    (0xA5, "yen"),
    (0xA6, "florin"),
    (0xA7, "section"),
    (0xA8, "currency"),
    (0xA9, "quotesingle"),
    (0xAA, "quotedblleft"),
    (0xAB, "guillemotleft"),
    (0xAC, "guilsinglleft"),
    (0xAD, "guilsinglright"),
    (0xAE, "fi"),
    (0xAF, "fl"),
    (0xB1, "endash"),
    (0xB2, "dagger"),
    (0xB3, "daggerdbl"),
    (0xB4, "periodcentered"),
    (0xB6, "paragraph"),
    (0xB7, "bullet"),
    (0xB8, "quotesinglbase"),
    (0xB9, "quotedblbase"),
    (0xBA, "quotedblright"),
    (0xBB, "guillemotright"),
    (0xBC, "ellipsis"),
    (0xBD, "perthousand"),
    (0xBF, "questiondown"),
    (0xC1, "grave"),
    (0xC2, "acute"),
    (0xC3, "circumflex"),
    (0xC4, "tilde"),
    (0xC5, "macron"),
    (0xC6, "breve"),
    (0xC7, "dotaccent"),
    (0xC8, "dieresis"),
    (0xCA, "ring"),
    (0xCB, "cedilla"),
    (0xCD, "hungarumlaut"),
    (0xCE, "ogonek"),
    (0xCF, "caron"),
    (0xD0, "emdash"),
    (0xE1, "AE"),
    (0xE3, "ordfeminine"),
    (0xE8, "Lslash"),
    (0xE9, "Oslash"),
    (0xEA, "OE"),
    (0xEB, "ordmasculine"),
    (0xF1, "ae"),
    (0xF5, "dotlessi"),
    (0xF8, "lslash"),
    (0xF9, "oslash"),
    (0xFA, "oe"),
    (0xFB, "germandbls"),
];

/// Get predefined byte-to-glyph-name mapping for standard PDF encodings.
///
/// This provides glyph name mappings for common PDF encodings like
/// WinAnsiEncoding, StandardEncoding, MacRomanEncoding, etc.
fn get_predefined_encoding(name: &str) -> HashMap<u8, String> {
    let table: &[(u8, &str)] = match name {
        "MacRomanEncoding" => MAC_ROMAN_GLYPHS,
        "StandardEncoding" => STANDARD_ENCODING_GLYPHS,
        // WinAnsiEncoding and unknown names: PDF viewers often fall back to WinAnsi
        // for simple text. Keep that default for robustness.
        _ => WIN_ANSI_GLYPHS,
    };
    let mut encoding = HashMap::new();
    for &(code, glyph) in table {
        encoding.insert(code, glyph.to_string());
    }
    #[cfg(feature = "debug-logging")]
    eprintln!(
        "DEBUG: predefined encoding '{}' with {} entries",
        name,
        encoding.len()
    );
    encoding
}

pub struct SkiaDevice<'a> {
    pixmap: PixmapMut<'a>,
    state_stack: Vec<SkiaGraphicsState>,
    path_builder: PathBuilder,
    /// Whether the builder has a current point (a subpath open for
    /// continuation). tiny-skia's `finish()` rejects dangling line/curve
    /// segments, so `line_to`/`curve_to` implicitly open a subpath when none
    /// is open (canvas-style tolerance for malformed glyph outlines).
    path_subpath_open: bool,
    /// Whether any path construction op reached the builder since it was
    /// last consumed. Distinguishes "no clip path issued" (clip unchanged)
    /// from a degenerate path (lone move-to → empty clip region).
    path_has_ops: bool,
    pending_text_clip: Option<PathBuilder>,
    /// Font cache — borrowed from PDFDocument's font_cache so parsed fonts
    /// persist across renders. Keyed by resource name (e.g. "F1").
    font_cache: &'a mut HashMap<String, StoredFont>,
    #[cfg(feature = "debug-logging")]
    draw_count: usize,
    #[cfg(feature = "debug-logging")]
    colors_seen: std::collections::HashMap<String, usize>,
    /// Saved pixel data stack during offscreen rendering (for nested soft masks).
    offscreen_stack: Vec<(Vec<u8>, pdf_x_core::rendering::budget::BudgetPermit<'static>)>,
    /// Recycled all-zero full-canvas masks, cleared only within their dirty
    /// `MaskBounds` on return so repeated `q <clip> ... Q` pairs avoid
    /// multi-megabyte allocations and full-canvas zeroing.
    mask_pool: Vec<Mask>,
    type3_glyph_depth: usize,
    standard_font_resolver: Option<fn(&str) -> Option<Vec<u8>>>,
    text_draw_override: Option<TextDrawOverride>,
}

struct PathConverter(PathBuilder);

impl OutlineBuilder for PathConverter {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

/// skrifa outline sink (same coordinate space as ttf_parser OutlineBuilder).
impl OutlinePen for PathConverter {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.0.quad_to(cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.0.cubic_to(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.0.close();
    }
}

/// Hayro/PDF text-space em for outline placement (§9.2.4 / hayro UNITS_PER_EM).
const OUTLINE_UPEM: f32 = 1000.0;

/// ttf_parser outline scaled from face design units into 1000-em space so it
/// shares the same placement transform as skrifa outlines.
fn outline_truetype_glyph_ttf_parser_1000(
    face: &ttf_parser::Face<'_>,
    glyph_id: u16,
    face_upem: f32,
) -> Option<Path> {
    let mut converter = PathConverter(PathBuilder::new());
    let _ = face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut converter);
    let path = converter.0.finish()?;
    let upem = face_upem.max(1.0);
    if (upem - OUTLINE_UPEM).abs() < 0.5 {
        Some(path)
    } else {
        path.transform(Transform::from_scale(
            OUTLINE_UPEM / upem,
            OUTLINE_UPEM / upem,
        ))
    }
}

/// Outline a TrueType/CFF-in-OT glyph via skrifa, with TT interpreter when the
/// font requires it (hint-reliant fonts). Unhinted ttf_parser alone produces
/// wrong CJK composites for some CID TrueType subsets (pdftc_900k_0319 MingLiU).
///
/// Coordinates are returned in **hayro's 1000-unit em space** (not the face's
/// native `units_per_em`). Callers that place these paths must compose with
/// `compose_text_transform(..., units_per_em = 1000)` so the net scale is
/// `font_size/1000`, matching hayro (`UNITS_PER_EM = 1000`).
///
/// Source: hayro/hayro-interpret/src/font/blob.rs OpenTypeFontBlob::outline_glyph.
fn outline_truetype_glyph_skrifa(data: &[u8], glyph_id: u16) -> Option<Path> {
    let font_ref = FontRef::from_index(data, 0).ok()?;
    let outlines = font_ref.outline_glyphs();
    let outline = outlines.get(SkrifaGlyphId::new(u32::from(glyph_id)))?;

    // Match hayro: always outline at Size(1000); path stays in 1000-em coords.
    // Source: hayro UNITS_PER_EM = 1000 in font/blob.rs / font/mod.rs.
    let size = Size::new(OUTLINE_UPEM);

    let mut converter = PathConverter(PathBuilder::new());

    // Hayro enables the TT interpreter when `require_interpreter()` is set —
    // some fonts render incorrect path geometry without it (not just worse AA).
    // Source: hayro OpenTypeFontBlob::new / outline_glyph.
    let drew = if outlines.require_interpreter() {
        if let Ok(instance) = HintingInstance::new(
            &outlines,
            size,
            LocationRef::default(),
            HintingOptions {
                engine: Engine::Interpreter,
                target: Target::Mono,
            },
        ) {
            outline
                .draw(DrawSettings::hinted(&instance, false), &mut converter)
                .is_ok()
        } else {
            outline
                .draw(
                    DrawSettings::unhinted(size, LocationRef::default()),
                    &mut converter,
                )
                .is_ok()
        }
    } else {
        outline
            .draw(
                DrawSettings::unhinted(size, LocationRef::default()),
                &mut converter,
            )
            .is_ok()
    };
    if !drew {
        return None;
    }
    converter.0.finish()
}

impl<'a> SkiaDevice<'a> {
    pub fn new(pixmap: PixmapMut<'a>, font_cache: &'a mut HashMap<String, StoredFont>) -> Self {
        SkiaDevice {
            pixmap,
            state_stack: vec![SkiaGraphicsState::default()],
            path_builder: PathBuilder::new(),
            path_subpath_open: false,
            path_has_ops: false,
            pending_text_clip: None,
            font_cache,
            #[cfg(feature = "debug-logging")]
            draw_count: 0,
            #[cfg(feature = "debug-logging")]
            colors_seen: std::collections::HashMap::new(),
            offscreen_stack: Vec::new(),
            mask_pool: Vec::new(),
            type3_glyph_depth: 0,
            standard_font_resolver: None,
            text_draw_override: None,
        }
    }

    /// Enable native standard-font lookup for non-embedded Base14 fonts.
    ///
    /// This is intentionally adapter-side: core remains deterministic and WASM-clean,
    /// while native callers can opt into platform fonts for PDFium-like behavior.
    pub fn use_system_standard_fonts(&mut self) {
        self.standard_font_resolver = Some(system_standard_font_data);
    }

    /// Install a custom standard-font resolver.
    pub fn set_standard_font_resolver(&mut self, resolver: fn(&str) -> Option<Vec<u8>>) {
        self.standard_font_resolver = Some(resolver);
    }

    /// Debug-only color histogram; no callers outside `debug-logging` builds.
    #[cfg(feature = "debug-logging")]
    pub fn print_color_summary(&self) {
        eprintln!(
            "DEBUG: Color summary ({} unique colors):",
            self.colors_seen.len()
        );
        let mut colors: Vec<_> = self.colors_seen.iter().collect();
        colors.sort_by(|a, b| b.1.cmp(a.1)); // Sort by count descending
        for (color, count) in colors {
            eprintln!("  {}: {} draws", color, count);
        }
    }

    /// Load a font from raw font data.
    ///
    /// # Arguments
    /// * `name` - The name to identify this font (e.g., the PDF font name)
    /// * `data` - The raw font data (TrueType, CFF, etc.)
    pub fn load_font(
        &mut self,
        name: &str,
        data: Vec<u8>,
        encoding: Option<&pdf_x_core::core::parser::PDFObject>,
    ) -> PDFResult<()> {
        // The custom `/Encoding` dictionary is part of the program identity
        // (it bakes byte→glyph-name mapping into Type1 fonts), so parse it
        // before fetching the shared program.
        let custom_encoding = encoding.and_then(parse_encoding_dictionary);
        #[cfg(feature = "debug-logging")]
        if let Some(map) = &custom_encoding {
            eprintln!(
                "DEBUG: Setting custom encoding for font '{}' with {} entries",
                name,
                map.len()
            );
        }

        let program = font_program::shared_font_program(data, custom_encoding.as_ref())
            .map_err(|e| PDFError::Generic(format!("Failed to load font: {}", e)))?;
        let mut font = StoredFont::from_program(program);

        // Named / dictionary encodings for simple fonts (MacRoman, WinAnsi, …).
        if let Some(enc_obj) = encoding {
            font.simple_encoding = pdf_x_core::core::encoding::Encoding::from_pdf_object(enc_obj);
        }
        #[cfg(feature = "native-freetype")]
        font.select_native_charmap(encoding);

        // Base-14 / other substitutes often omit `/Widths`. Seed PDF-unit advances
        // from the face so draw_text uses the single-byte path (not harfbuzz).
        font.ensure_simple_widths_from_face();

        self.font_cache.insert(name.to_string(), font);
        Ok(())
    }

    /// Get a font by name.
    pub fn get_font(&self, name: &str) -> Option<&StoredFont> {
        self.font_cache.get(name)
    }

    fn current_state(&self) -> &SkiaGraphicsState {
        self.state_stack.last().unwrap()
    }

    fn current_state_mut(&mut self) -> &mut SkiaGraphicsState {
        self.state_stack.last_mut().unwrap()
    }

    pub(super) fn is_clip_empty(&self) -> bool {
        let s = self.current_state();
        s.clip_empty || s.effective_empty
    }

    fn get_clip_mask(&self) -> Option<Arc<Mask>> {
        self.current_state()
            .effective_mask
            .as_ref()
            .map(|b| Arc::clone(&b.mask))
    }

    pub(super) fn get_effective_mask(&self) -> Option<BoundedMask> {
        self.current_state().effective_mask.clone()
    }

    /// Pop a guaranteed all-zero canvas-sized `Mask` from the pool, or allocate
    /// a fresh one if the pool is empty.
    pub(super) fn acquire_clean_mask(&mut self) -> Option<Mask> {
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        if let Some(mask) = self.mask_pool.pop() {
            debug_assert_eq!(mask.width(), w);
            debug_assert_eq!(mask.height(), h);
            return Some(mask);
        }
        Mask::new(w, h)
    }

    /// Return a `BoundedMask` to the pool if this is the sole remaining `Arc`
    /// owner, zeroing only the pixels inside `bm.bounds`.
    pub(super) fn recycle_bounded_mask(&mut self, bm: BoundedMask) {
        const MAX_POOLED_MASKS: usize = 8;
        if self.mask_pool.len() >= MAX_POOLED_MASKS {
            return;
        }
        let (w, h) = (self.pixmap.width(), self.pixmap.height());
        if let Ok(mut mask) = Arc::try_unwrap(bm.mask)
            && mask.width() == w
            && mask.height() == h
        {
            clear_mask_rect(&mut mask, bm.bounds);
            self.mask_pool.push(mask);
        }
    }

    pub(super) fn set_clip_mask_bounded(&mut self, mask: Option<BoundedMask>) {
        // Drop `effective_mask` before replacing `clip_mask` so that when
        // `effective_mask` was an alias of `clip_mask`, `Arc::try_unwrap` sees
        // strong_count == 1 and can recycle the buffer.
        let old_eff = self.current_state_mut().effective_mask.take();
        let old_clip = std::mem::replace(&mut self.current_state_mut().clip_mask, mask);
        if let Some(bm) = old_eff {
            self.recycle_bounded_mask(bm);
        }
        if let Some(bm) = old_clip {
            self.recycle_bounded_mask(bm);
        }
        self.recompute_effective_mask();
    }

    pub(super) fn set_soft_mask_bounded(&mut self, mask: Option<BoundedMask>) {
        let old_eff = self.current_state_mut().effective_mask.take();
        let old_soft = std::mem::replace(&mut self.current_state_mut().soft_mask, mask);
        if let Some(bm) = old_eff {
            self.recycle_bounded_mask(bm);
        }
        if let Some(bm) = old_soft {
            self.recycle_bounded_mask(bm);
        }
        self.recompute_effective_mask();
    }

    fn recompute_effective_mask(&mut self) {
        let old_eff = self.current_state_mut().effective_mask.take();
        if let Some(bm) = old_eff {
            self.recycle_bounded_mask(bm);
        }

        let (clip, soft) = {
            let s = self.current_state();
            (s.clip_mask.clone(), s.soft_mask.clone())
        };
        let (next_eff, next_empty) = match (clip, soft) {
            (Some(c), Some(s)) => {
                if c.mask.width() == s.mask.width() && c.mask.height() == s.mask.height() {
                    if let Some(inter) = c.bounds.intersect(s.bounds) {
                        if c.mask.width() == self.pixmap.width()
                            && c.mask.height() == self.pixmap.height()
                            && let Some(mut out) = self.acquire_clean_mask()
                        {
                            intersect_masks_into(&mut out, &c.mask, &s.mask, inter);
                            (
                                Some(BoundedMask {
                                    mask: Arc::new(out),
                                    bounds: inter,
                                }),
                                false,
                            )
                        } else if let Some(m) = intersect_masks(&c.mask, &s.mask) {
                            (
                                Some(BoundedMask {
                                    mask: Arc::new(m),
                                    bounds: inter,
                                }),
                                false,
                            )
                        } else {
                            (Some(c), false)
                        }
                    } else {
                        (None, true)
                    }
                } else {
                    (Some(c), false)
                }
            }
            (Some(c), None) => (Some(c), false),
            (None, Some(s)) => (Some(s), false),
            (None, None) => (None, false),
        };
        let s = self.current_state_mut();
        s.effective_mask = next_eff;
        s.effective_empty = next_empty;
    }

    fn paint_text_path(
        &mut self,
        path: &tiny_skia::Path,
        default_paint: &Paint,
        // Path-local (font unit) → device (`text_matrix * font_scale * CTM`).
        path_to_device: Transform,
        // User space → device (CTM). PDF line width is user-space (§8.4.3.2);
        // MuPDF scales stroked-glyph linewidth by CTM expansion only, not font size.
        user_to_device: Transform,
        clip_mask: Option<&Mask>,
    ) {
        if self.is_clip_empty() {
            return;
        }
        let blend_mode = self.current_state().blend_mode;
        let opacity = self.current_state().opacity;
        let fill_rule = SkiaFillRule::Winding;

        // Convert user-space line width into path-local units so that after
        // `path_to_device` the device width equals `line_width * |CTM|`.
        // path_to_device = font_to_user * CTM ⇒ local_w = user_w * |CTM| / |path_to_device|.
        let stroke_props_for_path = |props: &StrokeProps| -> StrokeProps {
            let path_scale = transform_expansion(path_to_device);
            let user_scale = transform_expansion(user_to_device);
            let mut adjusted = props.clone();
            if path_scale > 1e-6 {
                adjusted.line_width *= (user_scale / path_scale) as f64;
            }
            adjusted
        };

        if let Some(text_override) = &self.text_draw_override {
            match text_override.rendering_mode {
                TextRenderingMode::Invisible | TextRenderingMode::Clip => {}
                // Match hayro text min device width (hayro/src/renderer.rs
                // set_stroke_properties is_text threshold=0.25). Spec wants
                // ≥1 device px for paths, but that over-bolds text at 72 DPI.
                TextRenderingMode::Stroke | TextRenderingMode::StrokeClip => {
                    let sk_paint = to_skia_paint(&text_override.stroke_paint, blend_mode, opacity);
                    let props = stroke_props_for_path(&text_override.stroke_props);
                    let sk_stroke = to_skia_stroke(&props, path_to_device, 0.25);
                    self.pixmap
                        .stroke_path(path, &sk_paint, &sk_stroke, path_to_device, clip_mask);
                }
                TextRenderingMode::FillStroke | TextRenderingMode::FillStrokeClip => {
                    let fill_paint = to_skia_paint(default_paint, blend_mode, opacity);
                    self.pixmap
                        .fill_path(path, &fill_paint, fill_rule, path_to_device, clip_mask);

                    let stroke_paint =
                        to_skia_paint(&text_override.stroke_paint, blend_mode, opacity);
                    let props = stroke_props_for_path(&text_override.stroke_props);
                    let sk_stroke = to_skia_stroke(&props, path_to_device, 0.25);
                    self.pixmap.stroke_path(
                        path,
                        &stroke_paint,
                        &sk_stroke,
                        path_to_device,
                        clip_mask,
                    );
                }
                TextRenderingMode::Fill | TextRenderingMode::FillClip => {
                    let sk_paint = to_skia_paint(default_paint, blend_mode, opacity);
                    self.pixmap
                        .fill_path(path, &sk_paint, fill_rule, path_to_device, clip_mask);
                }
            }
        } else {
            let sk_paint = to_skia_paint(default_paint, blend_mode, opacity);
            self.pixmap
                .fill_path(path, &sk_paint, fill_rule, path_to_device, clip_mask);
        }
    }
}

/// Zero every pixel inside `bounds` (inclusive).
fn clear_mask_rect(mask: &mut Mask, bounds: MaskBounds) {
    let w = mask.width() as usize;
    let data = mask.data_mut();
    let x0 = bounds.x0 as usize;
    let x1 = bounds.x1 as usize;
    for y in bounds.y0 as usize..=bounds.y1 as usize {
        let row = y * w;
        data[row + x0..=row + x1].fill(0);
    }
}

/// Write `min(a, b)` into an all-zero `out` mask strictly within `inter`.
fn intersect_masks_into(out: &mut Mask, a: &Mask, b: &Mask, inter: MaskBounds) {
    let w = out.width() as usize;
    let out_data = out.data_mut();
    let a_data = a.data();
    let b_data = b.data();
    let x0 = inter.x0 as usize;
    let x1 = inter.x1 as usize;
    for y in inter.y0 as usize..=inter.y1 as usize {
        let row = y * w;
        let dst = &mut out_data[row + x0..=row + x1];
        let sa = &a_data[row + x0..=row + x1];
        let sb = &b_data[row + x0..=row + x1];
        for i in 0..dst.len() {
            dst[i] = sa[i].min(sb[i]);
        }
    }
}

/// Intersect `dst` (which is guaranteed zero outside `dst_dirty`) with `src`
/// (which is guaranteed zero outside `inter ⊆ dst_dirty`) in place, leaving
/// `dst` zero everywhere outside `inter` and `min(dst, src)` inside `inter`.
pub(super) fn intersect_mask_in_place(
    dst: &mut Mask,
    dst_dirty: MaskBounds,
    src: &Mask,
    inter: MaskBounds,
) {
    debug_assert_eq!(dst.width(), src.width());
    debug_assert_eq!(dst.height(), src.height());
    let w = dst.width() as usize;
    let dst_data = dst.data_mut();
    let src_data = src.data();

    let dx0 = dst_dirty.x0 as usize;
    let dx1 = dst_dirty.x1 as usize;
    let ix0 = inter.x0 as usize;
    let ix1 = inter.x1 as usize;

    // Rows strictly above `inter`
    for y in dst_dirty.y0 as usize..inter.y0 as usize {
        let row = y * w;
        dst_data[row + dx0..=row + dx1].fill(0);
    }
    // Rows inside `inter`: zero left/right strips, min the middle
    for y in inter.y0 as usize..=inter.y1 as usize {
        let row = y * w;
        if dx0 < ix0 {
            dst_data[row + dx0..row + ix0].fill(0);
        }
        let d_mid = &mut dst_data[row + ix0..=row + ix1];
        let s_mid = &src_data[row + ix0..=row + ix1];
        for i in 0..d_mid.len() {
            d_mid[i] = d_mid[i].min(s_mid[i]);
        }
        if ix1 < dx1 {
            dst_data[row + ix1 + 1..=row + dx1].fill(0);
        }
    }
    // Rows strictly below `inter`
    for y in (inter.y1 as usize + 1)..=dst_dirty.y1 as usize {
        let row = y * w;
        dst_data[row + dx0..=row + dx1].fill(0);
    }
}

/// Intersect two masks (AND operation). Returns None if dimensions don't match.
fn intersect_masks(a: &Mask, b: &Mask) -> Option<Mask> {
    // Masks are 8-bit alpha. Intersect = min(a, b) per pixel.
    let a_data = a.data();
    let b_data = b.data();
    if a_data.len() != b_data.len() || a.width() != b.width() || a.height() != b.height() {
        return None;
    }
    let merged: Vec<u8> = a_data
        .iter()
        .zip(b_data.iter())
        .map(|(&x, &y)| x.min(y))
        .collect();
    let size = tiny_skia::IntSize::from_wh(a.width(), a.height())?;
    Mask::from_vec(merged, size)
}

fn transform_rect(bbox: (f64, f64, f64, f64), matrix: &[f64; 6]) -> (f64, f64, f64, f64) {
    let corners = [
        transform_point(matrix, bbox.0, bbox.1),
        transform_point(matrix, bbox.2, bbox.1),
        transform_point(matrix, bbox.2, bbox.3),
        transform_point(matrix, bbox.0, bbox.3),
    ];

    corners.iter().fold(
        (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
        |(min_x, min_y, max_x, max_y), (x, y)| {
            (min_x.min(*x), min_y.min(*y), max_x.max(*x), max_y.max(*y))
        },
    )
}

fn transform_point(matrix: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (
        matrix[0] * x + matrix[2] * y + matrix[4],
        matrix[1] * x + matrix[3] * y + matrix[5],
    )
}

#[cfg(feature = "debug-logging")]
fn trace_pattern_cell_fill(
    rgba: &[u8],
    width: u32,
    height: u32,
    image_to_device: &[f64; 6],
    path_bounds: Rect,
    current_transform: Transform,
) {
    let mut alpha_sum = 0u64;
    let mut color_sum = [0u64; 4];
    let mut nonzero = 0usize;
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..height {
        for x in 0..width {
            let i = (y as usize * width as usize + x as usize) * 4;
            let Some(px) = rgba.get(i..i + 4) else {
                continue;
            };
            for c in 0..4 {
                color_sum[c] += px[c] as u64;
            }
            let alpha = px[3] as u64;
            alpha_sum += alpha;
            if alpha != 0 {
                nonzero += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    let alpha_bbox = if nonzero == 0 {
        None
    } else {
        Some((min_x, min_y, max_x + 1, max_y + 1))
    };
    eprintln!(
        "[tiling-cell] size={}x{} nonzero={} alpha_sum={} rgba_sum={:?} alpha_bbox={:?}",
        width, height, nonzero, alpha_sum, color_sum, alpha_bbox
    );
    eprintln!(
        "[tiling-cell] image_to_device={:?} path_bounds={:?} current_transform={:?}",
        image_to_device, path_bounds, current_transform
    );
}

fn premultiply_rgba(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for pixel in data.chunks_exact(4) {
        let alpha = pixel[3];
        out.push(premultiply_channel(pixel[0], alpha));
        out.push(premultiply_channel(pixel[1], alpha));
        out.push(premultiply_channel(pixel[2], alpha));
        out.push(alpha);
    }
    out
}

/// Expand a device-space image transform so the painted footprint is at least
/// `min_px` device pixels on each axis (when that axis was already non-zero).
/// Used for 1×1 ImageMask hairlines stretched to sub-pixel widths/heights.
fn expand_image_mask_to_min_device_pixels(t: &mut Transform, width: u32, height: u32, min_px: f32) {
    let w = width as f32;
    let h = height as f32;
    if w <= 0.0 || h <= 0.0 || min_px <= 0.0 {
        return;
    }

    // Device-space vectors of the image X and Y edges.
    let x_len = (t.sx * t.sx + t.ky * t.ky).sqrt() * w;
    let y_len = (t.kx * t.kx + t.sy * t.sy).sqrt() * h;

    let boost_x = if x_len > 1e-6 && x_len < min_px {
        min_px / x_len
    } else {
        1.0
    };
    let boost_y = if y_len > 1e-6 && y_len < min_px {
        min_px / y_len
    } else {
        1.0
    };
    if (boost_x - 1.0).abs() < 1e-6 && (boost_y - 1.0).abs() < 1e-6 {
        return;
    }

    // Scale linear part about the image center in image pixel space.
    let cx = w * 0.5;
    let cy = h * 0.5;
    let mid_x = t.sx * cx + t.kx * cy + t.tx;
    let mid_y = t.ky * cx + t.sy * cy + t.ty;

    t.sx *= boost_x;
    t.ky *= boost_x;
    t.kx *= boost_y;
    t.sy *= boost_y;

    // Keep center fixed: M' * c + t' = mid  ⇒  t' = mid - M' * c
    t.tx = mid_x - (t.sx * cx + t.kx * cy);
    t.ty = mid_y - (t.ky * cx + t.sy * cy);
}

fn should_prefilter_downsample(data: &[u8], width: u32, height: u32, transform: Transform) -> bool {
    if width == 0 || height == 0 || data.len() < width as usize * height as usize * 4 {
        return false;
    }
    // The resize crate treats RGBA as independent channels. Resampling
    // premultiplied alpha this way creates halos around SMask edges; leave
    // transparent images to the backend sampler.
    if data
        .chunks_exact(4)
        .take(width as usize * height as usize)
        .any(|pixel| pixel[3] != 255)
    {
        return false;
    }

    downsample_scales(transform).is_some()
}

/// Type3 binary stencils allow alpha≠255; coverage is the alpha channel.
fn should_prefilter_type3_mask(width: u32, height: u32, transform: Transform) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    downsample_scales(transform).is_some()
}

fn downsample_scales(transform: Transform) -> Option<(f32, f32)> {
    let x_scale = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let y_scale = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    if !x_scale.is_finite() || !y_scale.is_finite() || (x_scale >= 1.0 && y_scale >= 1.0) {
        return None;
    }
    Some((x_scale, y_scale))
}

fn catmull_rom_resize_rgba(
    data: Vec<u8>,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> Result<Vec<u8>, Vec<u8>> {
    if data.len() != src_width as usize * src_height as usize * 4 {
        return Err(data);
    }
    let src_image = FirImage::from_vec_u8(src_width, src_height, data, PixelType::U8x4)
        .expect("validated RGBA image buffer length");
    let mut dst_image = FirImage::new(dst_width, dst_height, PixelType::U8x4);

    let mut resizer = Resizer::new();
    resizer
        .resize(
            &src_image,
            &mut dst_image,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(
                fast_image_resize::FilterType::CatmullRom,
            )),
        )
        .map_err(|_| src_image.into_vec())?;

    Ok(dst_image.into_vec())
}

fn mupdf_simple_resize_rgba(
    data: Vec<u8>,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> Result<Vec<u8>, Vec<u8>> {
    if data.len() != src_width as usize * src_height as usize * 4 {
        return Err(data);
    }
    if src_width == dst_width && src_height == dst_height {
        return Ok(data);
    }

    let horizontal =
        mupdf_simple_resize_axis(&data, src_width, src_height, dst_width, true).ok_or(data)?;
    let vertical = mupdf_simple_resize_axis(&horizontal, dst_width, src_height, dst_height, false)
        .ok_or(horizontal)?;
    Ok(vertical)
}

fn mupdf_simple_resize_axis(
    data: &[u8],
    width: u32,
    height: u32,
    dst_len: u32,
    horizontal: bool,
) -> Option<Vec<u8>> {
    let src_len = if horizontal { width } else { height };
    if src_len == 0 || dst_len == 0 {
        return None;
    }
    if src_len == dst_len {
        return Some(data.to_vec());
    }

    let out_width = if horizontal { dst_len } else { width };
    let out_height = if horizontal { height } else { dst_len };
    let mut out = vec![0; out_width as usize * out_height as usize * 4];
    let scale = dst_len as f32 / src_len as f32;
    let window = if dst_len < src_len {
        1.0 / scale
    } else {
        scale.recip()
    };
    let f = if dst_len < src_len { scale } else { 1.0 };
    let g = if dst_len < src_len {
        1.0
    } else {
        src_len as f32 / dst_len as f32
    };

    for j in 0..dst_len {
        let centre = (j as f32 + 0.5) * src_len as f32 / dst_len as f32 - 0.5;
        let left = (centre - window).ceil() as i32;
        let right = (centre + window).floor() as i32;
        let mut weights = Vec::new();
        let mut sum = 0i32;
        for i in left..=right {
            if i < 0 || i >= src_len as i32 {
                continue;
            }
            let mut dist = j as f32 + 0.5 - ((i as f32 + 0.5) * dst_len as f32 / src_len as f32);
            dist = (dist * g).abs();
            let value = mupdf_simple_filter(dist) * f;
            let weight = (256.0 * value + 0.5) as i32;
            if weight != 0 {
                weights.push((i as u32, weight));
                sum += weight;
            }
        }
        if weights.is_empty() {
            weights.push((centre.floor().clamp(0.0, (src_len - 1) as f32) as u32, 256));
            sum = 256;
        }
        if sum != 256 {
            if let Some((_, max_weight)) = weights.iter_mut().max_by_key(|(_, weight)| *weight) {
                *max_weight += 256 - sum;
            }
        }

        let cross_len = if horizontal { height } else { width };
        for k in 0..cross_len {
            let (dst_x, dst_y) = if horizontal { (j, k) } else { (k, j) };
            for channel in 0..4usize {
                let mut value = 0i32;
                for (i, weight) in &weights {
                    let (src_x, src_y) = if horizontal { (*i, k) } else { (k, *i) };
                    let src_idx =
                        ((src_y as usize * width as usize + src_x as usize) * 4) + channel;
                    value += data[src_idx] as i32 * *weight;
                }
                let dst_idx =
                    ((dst_y as usize * out_width as usize + dst_x as usize) * 4) + channel;
                out[dst_idx] = ((value + 128) >> 8).clamp(0, 255) as u8;
            }
        }
    }

    Some(out)
}

fn mupdf_simple_filter(x: f32) -> f32 {
    if x >= 1.0 {
        0.0
    } else {
        1.0 + (2.0 * x - 3.0) * x * x
    }
}

fn mupdf_subsample_rgba(
    data: &[u8],
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> Option<(Vec<u8>, u32)> {
    let mut factor = 0u32;
    while (src_width >> (factor + 1)) >= dst_width.saturating_add(2)
        && (src_height >> (factor + 1)) >= dst_height.saturating_add(2)
        && factor < 6
    {
        factor += 1;
    }
    if factor == 0 {
        return None;
    }

    let block = 1u32 << factor;
    let out_width = src_width.div_ceil(block);
    let out_height = src_height.div_ceil(block);
    let expected = src_width as usize * src_height as usize * 4;
    if data.len() < expected {
        return None;
    }

    let mut out = Vec::with_capacity(out_width as usize * out_height as usize * 4);
    for oy in 0..out_height {
        let y0 = oy * block;
        let y1 = (y0 + block).min(src_height);
        for ox in 0..out_width {
            let x0 = ox * block;
            let x1 = (x0 + block).min(src_width);
            let count = (x1 - x0) * (y1 - y0);
            for channel in 0..4usize {
                let mut sum = 0u32;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let idx = ((y as usize * src_width as usize + x as usize) * 4) + channel;
                        sum += data[idx] as u32;
                    }
                }
                out.push((sum / count).min(255) as u8);
            }
        }
    }

    Some((out, factor))
}

fn should_auto_bilinear(image: &ImageData, transform: Transform) -> bool {
    if image.is_mask
        || image.original_bits_per_component == 1
        || image.width == 0
        || image.height == 0
    {
        return false;
    }

    let x_scale = (transform.sx * transform.sx + transform.ky * transform.ky).sqrt();
    let y_scale = (transform.kx * transform.kx + transform.sy * transform.sy).sqrt();
    if !x_scale.is_finite() || !y_scale.is_finite() {
        return false;
    }

    let dest_width = (x_scale * image.width as f32).abs().round() as i32;
    let dest_height = (y_scale * image.height as f32).abs().round() as i32;
    if dest_width == 0 || dest_height == 0 {
        return false;
    }

    // Mirrors PDFium CStretchEngine::UseInterpolateBilinear.
    ((dest_height.abs() / 8) as i64)
        < (image.width as i64 * image.height as i64) / dest_width.abs() as i64
}

fn premultiply_channel(component: u8, alpha: u8) -> u8 {
    let value = component as u32 * alpha as u32 + 127;
    ((value + (value >> 8)) >> 8) as u8
}

impl<'a> Device for SkiaDevice<'a> {
    fn supports_native_cid_to_gid(&self) -> bool {
        self.supports_native_cid_to_gid()
    }

    fn font_has_native_cid_to_gid(&self, name: &str) -> bool {
        self.font_has_native_cid_to_gid(name)
    }

    fn begin_path(&mut self) {
        self.begin_path();
    }

    fn move_to(&mut self, x: f64, y: f64) {
        self.move_to(x, y);
    }

    fn line_to(&mut self, x: f64, y: f64) {
        self.line_to(x, y);
    }

    fn curve_to(&mut self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, x: f64, y: f64) {
        self.curve_to(cp1x, cp1y, cp2x, cp2y, x, y);
    }

    fn rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.rect(x, y, width, height);
    }

    fn close_path(&mut self) {
        self.close_path();
    }

    fn draw_path(
        &mut self,
        mode: PathDrawMode,
        paint: &Paint,
        stroke_props: &StrokeProps,
    ) -> PDFResult<()> {
        // tiny-skia's scan converter can hit debug asserts on degenerate
        // stroked geometry (pdfbox/4778's fuzzed paths); a panic here would
        // kill the whole page render. pdf.js's canvas never crashes on
        // content — skip the pathological draw instead.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.draw_path(mode, paint, stroke_props)
        }))
        .unwrap_or_else(|_| {
            eprintln!("warning: skipping pathological path draw (scan converter)");
            Ok(())
        })
    }

    fn clip_path(&mut self, rule: FillRule) -> PDFResult<()> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.clip_path(rule)))
            .unwrap_or_else(|_| {
                eprintln!("warning: skipping pathological clip path (scan converter)");
                Ok(())
            })
    }

    fn clip_stroke_path(&mut self, stroke_props: &StrokeProps) -> PDFResult<()> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.clip_stroke_path(stroke_props)
        }))
        .unwrap_or_else(|_| {
            eprintln!("warning: skipping pathological stroke clip (scan converter)");
            Ok(())
        })
    }

    fn save_state(&mut self) {
        self.save_state();
    }

    fn restore_state(&mut self) {
        self.restore_state();
    }

    fn concat_matrix(&mut self, matrix: &[f64; 6]) {
        self.concat_matrix(matrix);
    }

    fn set_matrix(&mut self, matrix: &[f64; 6]) {
        self.set_matrix(matrix);
    }

    fn set_blend_mode(&mut self, mode: BlendMode) {
        self.set_blend_mode(mode);
    }

    fn draw_text(
        &mut self,
        text_bytes: &[u8],
        font_name: &str,
        font_size: f64,
        paint: &Paint,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
        char_spacing: f64,
        word_spacing: f64,
    ) -> PDFResult<f64> {
        self.draw_text(
            text_bytes,
            font_name,
            font_size,
            paint,
            text_matrix,
            horizontal_scaling,
            text_rise,
            char_spacing,
            word_spacing,
        )
    }

    fn draw_image(&mut self, image: ImageData, _transform: &[f64; 6]) -> PDFResult<()> {
        self.draw_image(image, _transform)
    }

    fn begin_type3_glyph(&mut self) {
        self.begin_type3_glyph();
    }

    fn end_type3_glyph(&mut self) {
        self.end_type3_glyph();
    }

    fn page_bounds(&self) -> (f64, f64) {
        self.page_bounds()
    }

    fn load_font_data(
        &mut self,
        name: &str,
        data: Vec<u8>,
        encoding: Option<&pdf_x_core::core::parser::PDFObject>,
    ) -> PDFResult<()> {
        self.load_font_data(name, data, encoding)
    }

    fn resolve_standard_font_data(&mut self, base_font: &str) -> Option<Vec<u8>> {
        self.resolve_standard_font_data(base_font)
    }

    fn set_font_widths(
        &mut self,
        name: &str,
        first_char: u32,
        widths: &[f64],
        default_width: f64,
    ) -> PDFResult<()> {
        self.set_font_widths(name, first_char, widths, default_width)
    }

    fn mark_font_substituted(&mut self, name: &str) -> PDFResult<()> {
        if let Some(font) = self.font_cache.get_mut(name) {
            font.mark_substituted();
        }
        Ok(())
    }

    fn set_font_raw_cid_codes(&mut self, name: &str, enabled: bool) -> PDFResult<()> {
        self.set_font_raw_cid_codes(name, enabled)
    }

    fn has_font(&self, name: &str) -> bool {
        self.has_font(name)
    }

    fn font_wants_raw_cid_codes(&self, name: &str) -> bool {
        self.font_wants_raw_cid_codes(name)
    }

    fn font_is_vertical(&self, name: &str) -> bool {
        self.font_is_vertical(name)
    }

    fn set_font_cid_vertical_metrics(
        &mut self,
        name: &str,
        vertical: bool,
        dw2: (f64, f64),
        widths2: &[(u32, f64, f64, f64)],
    ) -> PDFResult<()> {
        self.set_font_cid_vertical_metrics(name, vertical, dw2, widths2)
    }

    fn set_font_cid_to_gid_map(&mut self, name: &str, map: &[u16]) -> PDFResult<()> {
        self.set_font_cid_to_gid_map(name, map)
    }

    fn draw_text_advance(
        &mut self,
        text_bytes: &[u8],
        font_name: &str,
        font_size: f64,
        paint: &pdf_x_core::rendering::Paint,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
        char_spacing: f64,
        word_spacing: f64,
    ) -> PDFResult<(f64, f64)> {
        self.draw_text_advance(
            text_bytes,
            font_name,
            font_size,
            paint,
            text_matrix,
            horizontal_scaling,
            text_rise,
            char_spacing,
            word_spacing,
        )
    }

    fn draw_text_advance_with_mode(
        &mut self,
        text_bytes: &[u8],
        font_name: &str,
        font_size: f64,
        fill_paint: &Paint,
        stroke_paint: &Paint,
        stroke_props: &StrokeProps,
        rendering_mode: TextRenderingMode,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
        char_spacing: f64,
        word_spacing: f64,
    ) -> PDFResult<(f64, f64)> {
        self.draw_text_advance_with_mode(
            text_bytes,
            font_name,
            font_size,
            fill_paint,
            stroke_paint,
            stroke_props,
            rendering_mode,
            text_matrix,
            horizontal_scaling,
            text_rise,
            char_spacing,
            word_spacing,
        )
    }

    fn draw_type0_glyph_run(
        &mut self,
        run: &Type0GlyphRun,
        font_name: &str,
        font_size: f64,
        paint: &Paint,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
    ) -> PDFResult<Option<(f64, f64)>> {
        self.draw_type0_glyph_run(
            run,
            font_name,
            font_size,
            paint,
            text_matrix,
            horizontal_scaling,
            text_rise,
        )
    }

    fn draw_type0_glyph_run_with_mode(
        &mut self,
        run: &Type0GlyphRun,
        font_name: &str,
        font_size: f64,
        fill_paint: &Paint,
        stroke_paint: &Paint,
        stroke_props: &StrokeProps,
        rendering_mode: TextRenderingMode,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
    ) -> PDFResult<Option<(f64, f64)>> {
        self.draw_type0_glyph_run_with_mode(
            run,
            font_name,
            font_size,
            fill_paint,
            stroke_paint,
            stroke_props,
            rendering_mode,
            text_matrix,
            horizontal_scaling,
            text_rise,
        )
    }

    fn clip_text(
        &mut self,
        text_bytes: &[u8],
        font_name: &str,
        font_size: f64,
        text_matrix: &[f64; 6],
        horizontal_scaling: f64,
        text_rise: f64,
        char_spacing: f64,
        word_spacing: f64,
    ) {
        self.clip_text(
            text_bytes,
            font_name,
            font_size,
            text_matrix,
            horizontal_scaling,
            text_rise,
            char_spacing,
            word_spacing,
        );
    }

    fn flush_text_clip(&mut self) -> PDFResult<()> {
        self.flush_text_clip()
    }

    fn draw_shading(
        &mut self,
        shading: &pdf_x_core::rendering::shading::Shading,
        ctm: &[f64; 6],
    ) -> PDFResult<()> {
        self.draw_shading(shading, ctm)
    }

    fn begin_offscreen(&mut self) -> PDFResult<()> {
        self.begin_offscreen()
    }

    fn end_offscreen_as_mask(
        &mut self,
        luminosity: bool,
        backdrop: Option<[u8; 3]>,
    ) -> Option<(Vec<u8>, u32, u32)> {
        self.end_offscreen_as_mask(luminosity, backdrop)
    }

    fn end_offscreen_as_rgba_region(&mut self, width: u32, height: u32) -> Option<Vec<u8>> {
        self.end_offscreen_as_rgba_region(width, height)
    }

    fn end_offscreen_composite(&mut self, opacity: f64) -> PDFResult<()> {
        self.end_offscreen_composite(opacity)
    }

    fn set_soft_mask(&mut self, mask: Option<(&[u8], u32, u32)>) -> PDFResult<()> {
        self.set_soft_mask(mask)
    }

    fn set_opacity(&mut self, opacity: f64) {
        self.set_opacity(opacity);
    }

    fn supports_pattern_cell_fill(&self) -> bool {
        self.supports_pattern_cell_fill()
    }

    fn fill_path_with_pattern_cell(
        &mut self,
        rule: FillRule,
        rgba: &[u8],
        width: u32,
        height: u32,
        _image_to_device: &[f64; 6],
        pattern_to_device: &[f64; 6],
        bbox: &[f64; 4],
        x_step: f64,
        y_step: f64,
        tile_bounds: (i32, i32, i32, i32),
    ) -> PDFResult<bool> {
        self.fill_path_with_pattern_cell(
            rule,
            rgba,
            width,
            height,
            _image_to_device,
            pattern_to_device,
            bbox,
            x_step,
            y_step,
            tile_bounds,
        )
    }
}

#[cfg(test)]
mod mask_and_shading_tests {
    use super::*;
    use pdf_x_core::rendering::shading::{
        Shading, ShadingColorSpace, ShadingFunction, ShadingKind, ShadingTriangle, ShadingVertex,
    };

    #[test]
    fn mask_pool_recycles_clean_zero_buffers_and_handles_nested_and_disjoint_clips() {
        let mut pixmap = Pixmap::new(64, 64).expect("failed to allocate test pixmap");
        pixmap.fill(tiny_skia::Color::WHITE);
        let mut font_cache = HashMap::new();
        let mut dev = SkiaDevice::new(pixmap.as_mut(), &mut font_cache);

        // Save, clip to [8..24, 10..30], restore -> mask is recycled and all-zero.
        dev.save_state();
        dev.begin_path();
        dev.rect(8.0, 10.0, 16.0, 20.0);
        dev.clip_path(FillRule::NonZero)
            .expect("clip_path unexpectedly failed");
        dev.restore_state();

        assert_eq!(
            dev.mask_pool.len(),
            1,
            "restored sole-owner clip mask was not recycled into mask_pool"
        );
        assert!(
            dev.mask_pool[0].data().iter().all(|&b| b == 0),
            "recycled mask retained non-zero pixels outside cleared MaskBounds"
        );

        // Nested intersecting clip: [10..30, 10..30] ∩ [20..40, 20..40] = [20..30, 20..30].
        dev.save_state();
        dev.begin_path();
        dev.rect(10.0, 10.0, 20.0, 20.0);
        dev.clip_path(FillRule::NonZero)
            .expect("outer clip_path failed");
        dev.begin_path();
        dev.rect(20.0, 20.0, 20.0, 20.0);
        dev.clip_path(FillRule::NonZero)
            .expect("inner clip_path failed");
        dev.begin_path();
        dev.rect(0.0, 0.0, 64.0, 64.0);
        dev.draw_path(
            PathDrawMode::Fill(FillRule::NonZero),
            &pdf_x_core::rendering::Paint::from_color(pdf_x_core::rendering::Color::rgb(255, 0, 0)),
            &StrokeProps::default(),
        )
        .expect("fill under nested clip failed");

        // Disjoint nested clip should mark clip_empty without painting.
        dev.save_state();
        dev.begin_path();
        dev.rect(45.0, 45.0, 10.0, 10.0);
        dev.clip_path(FillRule::NonZero)
            .expect("disjoint clip_path failed");
        assert!(
            dev.is_clip_empty(),
            "disjoint clip intersection failed to set empty clip state"
        );
        dev.begin_path();
        dev.rect(0.0, 0.0, 64.0, 64.0);
        dev.draw_path(
            PathDrawMode::Fill(FillRule::NonZero),
            &pdf_x_core::rendering::Paint::from_color(pdf_x_core::rendering::Color::rgb(0, 255, 0)),
            &StrokeProps::default(),
        )
        .expect("fill under disjoint clip failed");
        dev.restore_state();
        dev.restore_state();

        for m in &dev.mask_pool {
            assert!(
                m.data().iter().all(|&b| b == 0),
                "pooled mask retained non-zero pixels after nested clip restore"
            );
        }
        drop(dev);

        // Inside [20..30, 20..30]: red; inside [10..20, 10..20] and [45..55, 45..55]: white.
        let px = |x: u32, y: u32| {
            let i = (y * 64 + x) as usize * 4;
            &pixmap.data()[i..i + 4]
        };
        assert_eq!(
            px(25, 25),
            &[255, 0, 0, 255],
            "pixel inside nested clip intersection was not painted red"
        );
        assert_eq!(
            px(15, 15),
            &[255, 255, 255, 255],
            "pixel outside inner clip was unexpectedly painted"
        );
        assert_eq!(
            px(50, 50),
            &[255, 255, 255, 255],
            "pixel under disjoint clip was unexpectedly painted"
        );
    }

    #[test]
    fn non_mesh_shading_respects_bbox_clip_and_background() {
        let mk_shading = |background: Option<Vec<f64>>| Shading {
            n_components: 3,
            color_space: ShadingColorSpace::DeviceRGB,
            bbox: Some([10.0, 10.0, 20.0, 20.0]),
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            background,
            use_root_ctm: false,
            kind: ShadingKind::Axial {
                x0: 10.0,
                y0: 10.0,
                x1: 20.0,
                y1: 10.0,
                t0: 0.0,
                t1: 1.0,
                function: ShadingFunction::Exponential {
                    c0: vec![1.0, 0.0, 0.0],
                    c1: vec![0.0, 0.0, 1.0],
                    n: 1.0,
                },
                extend_start: true,
                extend_end: true,
            },
        };
        let ctm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

        // Without /Background: pixels outside /BBox stay white.
        let mut pix_no_bg = Pixmap::new(40, 40).expect("failed to allocate pixmap");
        pix_no_bg.fill(tiny_skia::Color::WHITE);
        let mut fc = HashMap::new();
        {
            let mut dev = SkiaDevice::new(pix_no_bg.as_mut(), &mut fc);
            dev.draw_shading(&mk_shading(None), &ctm)
                .expect("draw_shading without background failed");
        }
        let px_no_bg = |x: u32, y: u32| {
            let i = (y * 40 + x) as usize * 4;
            &pix_no_bg.data()[i..i + 4]
        };
        assert_eq!(
            px_no_bg(5, 5),
            &[255, 255, 255, 255],
            "pixel outside /BBox without /Background was unexpectedly painted"
        );
        assert_ne!(
            px_no_bg(15, 15),
            &[255, 255, 255, 255],
            "pixel inside /BBox was not shaded"
        );

        // With /Background (green) + clip [0..30, 0..30]: outside /BBox inside clip is green,
        // outside clip stays white.
        let mut pix_bg = Pixmap::new(40, 40).expect("failed to allocate pixmap");
        pix_bg.fill(tiny_skia::Color::WHITE);
        {
            let mut dev = SkiaDevice::new(pix_bg.as_mut(), &mut fc);
            dev.begin_path();
            dev.rect(0.0, 0.0, 30.0, 30.0);
            dev.clip_path(FillRule::NonZero).expect("clip_path failed");
            dev.draw_shading(&mk_shading(Some(vec![0.0, 1.0, 0.0])), &ctm)
                .expect("draw_shading with background failed");
        }
        let px_bg = |x: u32, y: u32| {
            let i = (y * 40 + x) as usize * 4;
            &pix_bg.data()[i..i + 4]
        };
        assert_eq!(
            px_bg(5, 5),
            &[0, 255, 0, 255],
            "pixel outside /BBox inside clip did not receive /Background color"
        );
        assert_eq!(
            px_bg(35, 35),
            &[255, 255, 255, 255],
            "pixel outside clip received /Background color"
        );
    }

    #[test]
    fn mixed_mesh_with_degenerate_and_sliver_matches_direct_sample_byte_for_byte() {
        let shading = Shading {
            n_components: 3,
            color_space: ShadingColorSpace::DeviceRGB,
            bbox: None,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            background: Some(vec![0.1, 0.2, 0.3]),
            use_root_ctm: false,
            kind: ShadingKind::TriangleMesh {
                triangles: vec![
                    // Zero-area degenerate triangle (must be skipped)
                    ShadingTriangle {
                        p0: ShadingVertex {
                            x: 2.0,
                            y: 2.0,
                            components: smallvec::smallvec![1.0, 1.0, 0.0],
                        },
                        p1: ShadingVertex {
                            x: 10.0,
                            y: 10.0,
                            components: smallvec::smallvec![1.0, 1.0, 0.0],
                        },
                        p2: ShadingVertex {
                            x: 18.0,
                            y: 18.0,
                            components: smallvec::smallvec![1.0, 1.0, 0.0],
                        },
                    },
                    // Near-parallel sliver triangle (unstable)
                    ShadingTriangle {
                        p0: ShadingVertex {
                            x: 0.0,
                            y: 5.0,
                            components: smallvec::smallvec![0.0, 1.0, 0.0],
                        },
                        p1: ShadingVertex {
                            x: 40.0,
                            y: 5.0,
                            components: smallvec::smallvec![0.0, 0.5, 0.5],
                        },
                        p2: ShadingVertex {
                            x: 40.0,
                            y: 5.0 + 1e-5,
                            components: smallvec::smallvec![0.0, 0.0, 1.0],
                        },
                    },
                    // Normal triangles (overlapping to verify first-triangle-wins)
                    ShadingTriangle {
                        p0: ShadingVertex {
                            x: 5.0,
                            y: 5.0,
                            components: smallvec::smallvec![1.0, 0.0, 0.0],
                        },
                        p1: ShadingVertex {
                            x: 35.0,
                            y: 5.0,
                            components: smallvec::smallvec![0.0, 1.0, 0.0],
                        },
                        p2: ShadingVertex {
                            x: 20.0,
                            y: 35.0,
                            components: smallvec::smallvec![0.0, 0.0, 1.0],
                        },
                    },
                    ShadingTriangle {
                        p0: ShadingVertex {
                            x: 10.0,
                            y: 10.0,
                            components: smallvec::smallvec![0.9, 0.9, 0.9],
                        },
                        p1: ShadingVertex {
                            x: 38.0,
                            y: 10.0,
                            components: smallvec::smallvec![0.9, 0.9, 0.9],
                        },
                        p2: ShadingVertex {
                            x: 25.0,
                            y: 38.0,
                            components: smallvec::smallvec![0.9, 0.9, 0.9],
                        },
                    },
                ],
                function: None,
            },
        };
        let ctm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let (w, h) = (40u32, 40u32);

        // Reference: direct per-pixel `Shading::sample` over clipped region [4..36, 4..36].
        let mut expected = Pixmap::new(w, h).expect("failed to allocate expected pixmap");
        expected.fill(tiny_skia::Color::WHITE);
        let mut actual = Pixmap::new(w, h).expect("failed to allocate actual pixmap");
        actual.fill(tiny_skia::Color::WHITE);
        let mut fc = HashMap::new();
        {
            let mut dev = SkiaDevice::new(actual.as_mut(), &mut fc);
            dev.begin_path();
            dev.rect(4.0, 4.0, 32.0, 32.0);
            dev.clip_path(FillRule::NonZero).expect("clip_path failed");
            let mask_copy = dev
                .get_clip_mask()
                .expect("clip_path unexpectedly left no clip mask");
            dev.draw_shading(&shading, &ctm)
                .expect("draw_shading failed");

            let mask_data = mask_copy.data();
            let offset = if shading.uses_pixel_center_sampling() {
                0.5f32
            } else {
                0.0f32
            };
            for y in 0..h {
                for x in 0..w {
                    let idx = (y * w + x) as usize;
                    let a = mask_data[idx];
                    if a == 0 {
                        continue;
                    }
                    if let Some(rgba) =
                        shading.sample((x as f32 + offset) as f64, (y as f32 + offset) as f64)
                    {
                        let off = idx * 4;
                        let alpha = (rgba.3 as f32 / 255.0) * (a as f32 / 255.0);
                        let inv = 1.0 - alpha;
                        let d = expected.data_mut();
                        d[off] = (rgba.0 as f32 * alpha + d[off] as f32 * inv).round() as u8;
                        d[off + 1] =
                            (rgba.1 as f32 * alpha + d[off + 1] as f32 * inv).round() as u8;
                        d[off + 2] =
                            (rgba.2 as f32 * alpha + d[off + 2] as f32 * inv).round() as u8;
                        d[off + 3] = ((alpha + (d[off + 3] as f32 / 255.0) * inv) * 255.0)
                            .round()
                            .min(255.0) as u8;
                    }
                }
            }
        }

        assert_eq!(
            actual.data(),
            expected.data(),
            "draw_mesh_shading with degenerate+sliver+overlapping triangles diverged from direct Shading::sample"
        );
    }
}
