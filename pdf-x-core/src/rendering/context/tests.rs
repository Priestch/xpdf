//! Unit tests for the rendering context subsystems.

use super::*;
use crate::core::parser::PDFObject;
use crate::core::parser::Ref;
use crate::rendering::device::TestDevice;
use smallvec::smallvec;
use std::sync::Arc;

struct TestResolver {
    objects: HashMap<(u32, u32), Arc<PDFObject>>,
}

impl TestResolver {
    fn new(objects: HashMap<(u32, u32), PDFObject>) -> Self {
        Self {
            objects: objects
                .into_iter()
                .map(|(key, value)| (key, Arc::new(value)))
                .collect(),
        }
    }
}

impl PageResolver for TestResolver {
    fn resolve_if_ref(&mut self, obj: &PDFObject) -> PDFResult<Arc<PDFObject>> {
        match obj {
            PDFObject::Ref(r) => self.resolve_ref(r.num, r.generation),
            _ => Ok(Arc::new(obj.clone())),
        }
    }

    fn resolve_ref(&mut self, num: u32, generation: u32) -> PDFResult<Arc<PDFObject>> {
        self.objects
            .get(&(num, generation))
            .cloned()
            .ok_or_else(|| PDFError::Generic(format!("missing test object {num} {generation}")))
    }
}

#[test]
fn test_context_creation() {
    let mut device = TestDevice::new(612.0, 792.0);
    let ctx = RenderingContext::new(&mut device);
    assert_eq!(ctx.state_stack.len(), 1);
    assert!(ctx.current_path.is_empty());
}

#[test]
fn test_save_restore() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.current_state_mut().stroke_color = Color::red();
    ctx.save().unwrap();

    ctx.current_state_mut().stroke_color = Color::blue();
    assert_eq!(ctx.current_state().stroke_color, Color::RGB(0.0, 0.0, 1.0));

    ctx.restore().unwrap();
    assert_eq!(ctx.current_state().stroke_color, Color::RGB(1.0, 0.0, 0.0));
}

#[test]
fn separation_tint_resolves_indirect_icc_alternate_profile() {
    let mut objects = HashMap::new();
    objects.insert(
        (15, 0),
        PDFObject::Stream {
            dict: HashMap::from([("N".to_string(), PDFObject::Number(3.0))]),
            data: Vec::new(),
        },
    );
    let mut resolver_impl = TestResolver::new(objects);
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);

    let color_space = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Separation".to_string())),
        Box::new(PDFObject::Name("Spot".to_string())),
        Box::new(PDFObject::Array(smallvec![
            Box::new(PDFObject::Name("ICCBased".to_string())),
            Box::new(PDFObject::Ref(Ref {
                num: 15,
                generation: 0,
            })),
        ])),
        Box::new(PDFObject::Dictionary(HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(2.0)),
            (
                "C0".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(0.2)),
                    Box::new(PDFObject::Number(0.4)),
                ]),
            ),
            (
                "C1".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(0.5)),
                    Box::new(PDFObject::Number(0.6)),
                    Box::new(PDFObject::Number(0.7)),
                ]),
            ),
            ("N".to_string(), PDFObject::Number(1.0)),
        ]))),
    ]);

    let color = color_from_color_space(&color_space, &[PDFObject::Number(1.0)], &mut resolver);

    assert_eq!(color, Some(Color::RGB(0.5, 0.6, 0.7)));
}

#[test]
fn color_space_initial_color_matches_pdf_defaults() {
    let mut resolver = None;

    assert_eq!(
        initial_color_for_color_space(
            Some(PDFObject::Name("DeviceGray".to_string())),
            &mut resolver
        ),
        Some(Color::Gray(0.0))
    );
    assert_eq!(
        initial_color_for_color_space(
            Some(PDFObject::Name("DeviceRGB".to_string())),
            &mut resolver
        ),
        Some(Color::RGB(0.0, 0.0, 0.0))
    );
    assert_eq!(
        initial_color_for_color_space(
            Some(PDFObject::Name("DeviceCMYK".to_string())),
            &mut resolver
        ),
        Some(Color::CMYK(0.0, 0.0, 0.0, 1.0))
    );
}

#[test]
fn type3_differences_preserve_base_encoding_names() {
    let encoding = PDFObject::Dictionary(HashMap::from([
        (
            "BaseEncoding".to_string(),
            PDFObject::Name("WinAnsiEncoding".to_string()),
        ),
        (
            "Differences".to_string(),
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(65.0)),
                Box::new(PDFObject::Name("CustomA".to_string())),
            ]),
        ),
    ]));

    let names = type3_difference_names(&encoding).expect("differences parsed");

    assert_eq!(names[65], Some("CustomA".to_string()));
    assert_eq!(names[66], Some("B".to_string()));
    assert_eq!(names[b' ' as usize], Some("space".to_string()));
}

#[test]
fn indexed_4bpc_expansion_resets_at_row_boundaries() {
    let lut = [
        0, 0, 0, // 0
        10, 0, 0, // 1
        20, 0, 0, // 2
        30, 0, 0, // 3
        40, 0, 0, // 4
        50, 0, 0, // 5
        60, 0, 0, // 6
    ];
    let data = [0x12, 0x30, 0x45, 0x60];

    let expanded = expand_indexed(&data, &lut, 3, 4, 3, 2, 6);

    assert_eq!(
        expanded,
        vec![10, 0, 0, 20, 0, 0, 30, 0, 0, 40, 0, 0, 50, 0, 0, 60, 0, 0,]
    );
}

#[test]
fn test_move_to_operator() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    let op = Operation::new(
        OpCode::MoveTo,
        vec![PDFObject::Number(10.0), PDFObject::Number(20.0)],
    );

    ctx.process_operation(&op).unwrap();
    assert_eq!(ctx.current_path.current_point(), Some((10.0, 20.0)));
}

#[test]
fn test_show_text_advances_text_matrix_only() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().text_matrix = [1.0, 0.0, 0.0, 1.0, 10.0, 20.0];
    ctx.current_state_mut().text_line_matrix = [1.0, 0.0, 0.0, 1.0, 10.0, 20.0];

    let op = Operation::new(OpCode::ShowText, vec![PDFObject::String(vec![b'A', b'B'])]);
    ctx.process_operation(&op).unwrap();

    assert_eq!(
        ctx.current_state().text_matrix,
        [1.0, 0.0, 0.0, 1.0, 22.0, 20.0]
    );
    assert_eq!(
        ctx.current_state().text_line_matrix,
        [1.0, 0.0, 0.0, 1.0, 10.0, 20.0]
    );
}

#[test]
fn test_show_text_hex_string_advances_text_matrix_only() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().text_matrix = [1.0, 0.0, 0.0, 1.0, 10.0, 20.0];
    ctx.current_state_mut().text_line_matrix = [1.0, 0.0, 0.0, 1.0, 10.0, 20.0];

    let op = Operation::new(
        OpCode::ShowText,
        vec![PDFObject::HexString(vec![b'A', b'B'])],
    );
    ctx.process_operation(&op).unwrap();

    assert_eq!(
        ctx.current_state().text_matrix,
        [1.0, 0.0, 0.0, 1.0, 22.0, 20.0]
    );
    assert_eq!(
        ctx.current_state().text_line_matrix,
        [1.0, 0.0, 0.0, 1.0, 10.0, 20.0]
    );
}

#[test]
fn test_show_text_respects_rotated_text_matrix() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().text_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];
    ctx.current_state_mut().text_line_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];

    let op = Operation::new(OpCode::ShowText, vec![PDFObject::String(vec![b'A'])]);
    ctx.process_operation(&op).unwrap();

    assert_eq!(
        ctx.current_state().text_matrix,
        [0.0, 1.0, -1.0, 0.0, 10.0, 26.0]
    );
}

#[test]
fn test_show_text_applies_char_and_word_spacing() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_size = Some(10.0);
    ctx.current_state_mut().character_spacing = 0.5;
    ctx.current_state_mut().word_spacing = 1.0;

    let op = Operation::new(
        OpCode::ShowText,
        vec![PDFObject::String(vec![b'A', b' ', b'B'])],
    );
    ctx.process_operation(&op).unwrap();

    // Width from TestDevice:
    // glyphs: (3 * 500 * 10) / 1000 = 15.0
    // spacing: (Tc * 3) + (Tw * 1) = 2.5
    // total: 17.5
    assert!((ctx.current_state().text_matrix[4] - 17.5).abs() < 1e-6);
    assert_eq!(ctx.current_state().text_line_matrix[4], 0.0);
}

#[test]
fn test_show_text_applies_hscale_to_char_and_word_spacing() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_size = Some(10.0);
    ctx.current_state_mut().character_spacing = 0.5;
    ctx.current_state_mut().word_spacing = 1.0;
    ctx.current_state_mut().text_horizontal_scaling = 50.0;

    let op = Operation::new(
        OpCode::ShowText,
        vec![PDFObject::String(vec![b'A', b' ', b'B'])],
    );
    ctx.process_operation(&op).unwrap();

    // Unscaled width: 17.5 (see test above), with 50% horizontal scale => 8.75.
    assert!((ctx.current_state().text_matrix[4] - 8.75).abs() < 1e-6);
}

#[test]
fn test_show_spaced_text_offset_sign_and_scaling() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_size = Some(10.0);
    ctx.current_state_mut().text_horizontal_scaling = 50.0;

    let op = Operation::new(
        OpCode::ShowSpacedText,
        vec![PDFObject::Array(smallvec![
            Box::new(PDFObject::String(vec![b'A'])),
            Box::new(PDFObject::Number(120.0))
        ])],
    );

    ctx.process_operation(&op).unwrap();

    // Width from TestDevice draw_text: ((1 * 500 * 10) / 1000) * 0.5 = 2.5
    // TJ adjustment: -(120 * 10 * 0.5) / 1000 = -0.6
    assert!((ctx.current_state().text_matrix[4] - 1.9).abs() < 1e-6);
    assert_eq!(ctx.current_state().text_line_matrix[4], 0.0);
}

#[test]
fn test_show_spaced_text_vertical_tj_adjusts_ty_without_hscale() {
    // Identity-V: TJ numbers advance along ty and ignore Tz.
    // Source: hayro TextState::apply_adjustment
    let mut device = TestDevice::new(612.0, 792.0);
    device.set_vertical_writing(true);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_name = Some("F1".to_string());
    ctx.current_state_mut().font_size = Some(10.0);
    // Tz must not affect vertical TJ adjustments.
    ctx.current_state_mut().text_horizontal_scaling = 50.0;

    let op = Operation::new(
        OpCode::ShowSpacedText,
        vec![PDFObject::Array(smallvec![Box::new(PDFObject::Number(
            120.0
        ))])],
    );
    ctx.process_operation(&op).unwrap();

    // adjust = -(120 * 10 * 1.0) / 1000 = -1.2 on ty, tx unchanged.
    assert!((ctx.current_state().text_matrix[4]).abs() < 1e-6);
    assert!((ctx.current_state().text_matrix[5] - (-1.2)).abs() < 1e-6);
    assert_eq!(ctx.current_state().text_line_matrix[5], 0.0);
}

#[test]
fn test_show_spaced_text_applies_char_word_spacing_and_tj_adjustment() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_size = Some(10.0);
    ctx.current_state_mut().character_spacing = 0.5;
    ctx.current_state_mut().word_spacing = 1.0;

    let op = Operation::new(
        OpCode::ShowSpacedText,
        vec![PDFObject::Array(smallvec![
            Box::new(PDFObject::String(vec![b'A', b' ', b'B'])),
            Box::new(PDFObject::Number(100.0))
        ])],
    );
    ctx.process_operation(&op).unwrap();

    // String width: 17.5 (with Tc/Tw), TJ adjustment: -(100 * 10 * 1.0) / 1000 = -1.0
    assert!((ctx.current_state().text_matrix[4] - 16.5).abs() < 1e-6);
}

#[test]
fn test_show_spaced_text_hex_string_offset_sign_and_scaling() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().font_size = Some(10.0);
    ctx.current_state_mut().text_horizontal_scaling = 50.0;

    let op = Operation::new(
        OpCode::ShowSpacedText,
        vec![PDFObject::Array(smallvec![
            Box::new(PDFObject::HexString(vec![b'A'])),
            Box::new(PDFObject::Number(120.0))
        ])],
    );

    ctx.process_operation(&op).unwrap();

    // Width from TestDevice draw_text: ((1 * 500 * 10) / 1000) * 0.5 = 2.5
    // TJ adjustment: -(120 * 10 * 0.5) / 1000 = -0.6
    assert!((ctx.current_state().text_matrix[4] - 1.9).abs() < 1e-6);
    assert_eq!(ctx.current_state().text_line_matrix[4], 0.0);
}

#[test]
fn test_move_text_post_concats_translation() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().text_line_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];
    ctx.current_state_mut().text_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];

    let op = Operation::new(
        OpCode::MoveText,
        vec![PDFObject::Number(5.0), PDFObject::Number(3.0)],
    );
    ctx.process_operation(&op).unwrap();

    assert_eq!(
        ctx.current_state().text_matrix,
        [0.0, 1.0, -1.0, 0.0, 7.0, 25.0]
    );
    assert_eq!(
        ctx.current_state().text_line_matrix,
        [0.0, 1.0, -1.0, 0.0, 7.0, 25.0]
    );
}

#[test]
fn test_next_line_post_concats_leading() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    ctx.begin_text().unwrap();
    ctx.current_state_mut().text_line_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];
    ctx.current_state_mut().text_matrix = [0.0, 1.0, -1.0, 0.0, 10.0, 20.0];
    ctx.current_state_mut().text_leading = 4.0;

    ctx.next_line().unwrap();

    assert_eq!(
        ctx.current_state().text_matrix,
        [0.0, 1.0, -1.0, 0.0, 14.0, 20.0]
    );
    assert_eq!(
        ctx.current_state().text_line_matrix,
        [0.0, 1.0, -1.0, 0.0, 14.0, 20.0]
    );
}

#[test]
fn test_remap_text_bytes_with_cmap_shifted_single_byte_codes() {
    let cmap = CMap::parse(
        br#"
4 beginbfchar
<2A> <0047>
<44> <0061>
<50> <006D>
<48> <0065>
endbfchar
"#,
    )
    .unwrap();

    let remapped = remap_text_bytes_with_cmap(b"*DPH", &cmap).unwrap();
    assert_eq!(remapped, b"Game");
}

#[test]
fn test_remap_text_bytes_with_cmap_prefers_two_byte_codes() {
    let cmap = CMap::parse(
        br#"
2 beginbfchar
<0102> <0041>
<0304> <0042>
endbfchar
"#,
    )
    .unwrap();

    let remapped = remap_text_bytes_with_cmap(&[0x01, 0x02, 0x03, 0x04], &cmap).unwrap();
    assert_eq!(remapped, b"AB");
}

#[test]
fn test_remap_text_bytes_with_cmap_unchanged_returns_none() {
    let cmap = CMap::parse(
        br#"
1 beginbfchar
<41> <0041>
endbfchar
"#,
    )
    .unwrap();

    assert!(remap_text_bytes_with_cmap(b"A", &cmap).is_none());
}

#[test]
fn test_font_needs_to_unicode_remap_for_simple_type1_is_false() {
    let info = crate::core::font::FontDict {
        font_type: crate::core::font::FontType::Type1,
        base_font: "Test".to_string(),
        encoding: Some(PDFObject::Name("WinAnsiEncoding".to_string())),
        to_unicode: None,
        font_descriptor: None,
        widths: None,
        first_char: None,
        last_char: None,
        default_width: 250.0,
        descendant_fonts: None,
    };

    assert!(!font_needs_to_unicode_remap(&info));
}

#[test]
fn test_font_needs_to_unicode_remap_for_descendant_font_is_true() {
    let info = crate::core::font::FontDict {
        font_type: crate::core::font::FontType::Unknown,
        base_font: "Test".to_string(),
        encoding: None,
        to_unicode: None,
        font_descriptor: None,
        widths: None,
        first_char: None,
        last_char: None,
        default_width: 250.0,
        descendant_fonts: Some(PDFObject::Array(smallvec![])),
    };

    assert!(font_needs_to_unicode_remap(&info));
}

#[test]
fn test_parse_blend_mode_from_name() {
    let mode = parse_blend_mode(&PDFObject::Name("SoftLight".to_string()));
    assert_eq!(mode, Some(crate::rendering::BlendMode::SoftLight));
}

#[test]
fn test_parse_blend_mode_from_array() {
    let mode = parse_blend_mode(&PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Multiply".to_string())),
        Box::new(PDFObject::Name("Normal".to_string())),
    ]));
    assert_eq!(mode, Some(crate::rendering::BlendMode::Multiply));
}

#[test]
fn test_text_paint_for_invisible_mode_is_transparent() {
    let paint = text_paint_for_rendering_mode(
        crate::rendering::TextRenderingMode::Invisible,
        Color::RGB(0.0, 0.0, 0.0),
    );
    assert!(matches!(paint, Paint::Transparent));
}

#[test]
fn test_text_paint_for_fill_mode_uses_fill_color() {
    let paint = text_paint_for_rendering_mode(
        crate::rendering::TextRenderingMode::Fill,
        Color::RGB(1.0, 0.0, 0.0),
    );
    assert!(matches!(paint, Paint::Solid(Color::RGB(1.0, 0.0, 0.0))));
}

#[test]
fn test_pick_fallback_standard_font_respects_style() {
    // Unembedded Garamond faces must not all collapse to Times-Roman.
    assert_eq!(
        pick_fallback_standard_font_key("Garamond-Bold"),
        "Times-Bold"
    );
    assert_eq!(
        pick_fallback_standard_font_key("Garamond-LightItalic"),
        "Times-Italic"
    );
    assert_eq!(
        pick_fallback_standard_font_key("Garamond-Book"),
        "Times-Roman"
    );
    assert_eq!(
        pick_fallback_standard_font_key("MySans-BoldOblique"),
        "Helvetica-BoldOblique"
    );
    assert_eq!(
        pick_fallback_standard_font_key("CourierNewPS-BoldMT"),
        "Courier-Bold"
    );
}

// ==========================================================================
// Lab -> RGB conversion tests (reference values from pdf.js formula)
// ==========================================================================

/// Lab tests that work regardless of whether the ICC path is active.
/// Black/white are exact; achromatic symmetry holds for either path.

#[test]
fn lab_black_is_zero() {
    let (r, g, b) = lab_components_to_rgb_u8(
        0.0, 0.0, 0.0, 0.9505, 1.0, 1.0890, -128.0, 127.0, -128.0, 127.0,
    );
    assert_eq!((r, g, b), (0, 0, 0));
}

#[test]
fn lab_white_is_255() {
    let (r, g, b) = lab_components_to_rgb_u8(
        100.0, 0.0, 0.0, 0.9505, 1.0, 1.0890, -128.0, 127.0, -128.0, 127.0,
    );
    assert_eq!((r, g, b), (255, 255, 255));
}

#[test]
fn lab_mid_gray_is_achromatic() {
    let (r, g, b) = lab_components_to_rgb_u8(
        50.0, 0.0, 0.0, 0.9505, 1.0, 1.0890, -128.0, 127.0, -128.0, 127.0,
    );
    assert_eq!(r, g, "achromatic: R == G");
    assert_eq!(g, b, "achromatic: G == B");
}

#[test]
fn lab_achromatic_is_gray() {
    // a*=0, b*=0 must produce equal R, G, B regardless of ICC vs analytical.
    let (r, g, b) = lab_components_to_rgb_u8(
        75.0, 0.0, 0.0, 0.9505, 1.0, 1.0890, -128.0, 127.0, -128.0, 127.0,
    );
    // Allow small ICC rounding differences
    assert!(
        (r as i16 - g as i16).unsigned_abs() < 3,
        "R≈G: ({},{})",
        r,
        g
    );
    assert!(
        (g as i16 - b as i16).unsigned_abs() < 3,
        "G≈B: ({},{})",
        g,
        b
    );
}

#[test]
fn tint_type4_identity_roll_index_program() {
    // Tint transform from corpus/0041790 (obj 1128): DeviceN
    // [/Cyan /Magenta /Black] → DeviceCMYK identity via index/roll/cvr —
    // the program that the old 8-operator evaluator could not run.
    // Source: 0041790.pdf obj 1128, FunctionType 4.
    let program = b"{2 index 1.000000 cvr exch sub 4 1 roll 1 index 1.000000 cvr exch sub 4 1 roll 1.000000 4 1 roll 0 index 1.000000 cvr exch sub 4 1 roll 7 -1 roll 1.000000 cvr exch sub 7 1 roll 6 -1 roll 1.000000 cvr exch sub 6 1 roll 5 -1 roll 1.000000 cvr exch sub 5 1 roll 4 -1 roll 1.000000 cvr exch sub 4 1 roll pop pop pop}";
    let function = PDFObject::Stream {
        dict: HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(4.0)),
            (
                "Domain".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                ]),
            ),
            (
                "Range".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(0.0)),
                    Box::new(PDFObject::Number(1.0)),
                ]),
            ),
        ]),
        data: program.to_vec(),
    };
    // (c, m, k) → CMYK (c, m, 0, k): identity onto the process colorants.
    for (tint, expected) in [
        ([1.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 1.0, 0.0, 0.0]),
        ([0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]),
        ([0.5, 0.25, 0.75], [0.5, 0.25, 0.0, 0.75]),
    ] {
        let out = eval_tint_function(&function, &tint, 4)
            .unwrap_or_else(|| panic!("eval failed for tint {tint:?}"));
        assert_eq!(out, expected.to_vec(), "tint {tint:?}");
    }
}

#[test]
fn tint_type4_clamps_output_to_range() {
    // pdf.js constructPostScript clamps each output to its /Range pair
    // (MathClamp(max, min, v)) — verify the tint path does too.
    let function = PDFObject::Stream {
        dict: HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(4.0)),
            (
                "Range".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(0.1)),
                    Box::new(PDFObject::Number(0.9)),
                ]),
            ),
        ]),
        data: b"{5.0}".to_vec(),
    };
    let out = eval_tint_function(&function, &[0.0], 1).expect("eval failed");
    assert_eq!(out, vec![0.9]);
}

#[test]
fn separation_image_samples_convert_through_tint() {
    // A /Separation /Black image's samples are tint values: sample 1.0 must
    // become black, not white (corpus/0289093 Im3 logo). Source: pdf.js
    // colorSpace.getRgbBuffer for Separation images.
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Separation".to_string())),
        Box::new(PDFObject::Name("Black".to_string())),
        Box::new(PDFObject::Name("DeviceGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(2.0)),
            (
                "C0".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(1.0))]),
            ),
            (
                "C1".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(0.0))]),
            ),
        ]))),
    ]);
    let mut resolver_impl = TestResolver::new(HashMap::new());
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);
    let rgb = expand_separation_cs(&[0, 255, 128], Some(&cs), &mut resolver)
        .expect("separation samples should convert");
    assert_eq!(rgb, vec![255, 255, 255, 0, 0, 0, 127, 127, 127]);
}

#[test]
fn separation_image_reports_one_component() {
    // Image dictionaries with /Separation color spaces have exactly one
    // sample component (PDF §8.9.5); corpus/0289093 Im2 was rejected by the
    // JPX decoder when it reported the alternate space's count.
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Separation".to_string())),
        Box::new(PDFObject::Name("Black".to_string())),
        Box::new(PDFObject::Name("DeviceCMYK".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::new())),
    ]);
    let info = image_color_space_obj_info(Some(&cs), &mut None);
    assert_eq!(info.components, Some(1));
}

#[test]
fn jbig2_images_expand_1bpc_samples() {
    // JBIG2 decodes to packed 1-bpp bits exactly like CCITT — the expansion
    // gate must accept it (corpus/0289093 Im3 was left packed and its SMask
    // skipped because the smask path requires 8 bpc).
    assert!(should_expand_1bpc_sampled_image(Some(&PDFObject::Name(
        "JBIG2Decode".to_string()
    ))));
    assert!(!should_expand_1bpc_sampled_image(Some(&PDFObject::Name(
        "JPXDecode".to_string()
    ))));
}

#[test]
fn calrgb_fill_matches_pdfjs_conversion() {
    // Identity WhitePoint/Gamma/Matrix with /BlackPoint [50,50,50] (a
    // torture-test parameter from pdfjs/calrgb): the conversion must run
    // through the shared CalRGBCS port instead of painting black.
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("CalRGB".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([
            (
                "WhitePoint".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(1.0)),
                ]),
            ),
            (
                "BlackPoint".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(50.0)),
                    Box::new(PDFObject::Number(50.0)),
                    Box::new(PDFObject::Number(50.0)),
                ]),
            ),
        ]))),
    ]);
    let args = [
        PDFObject::Number(1.0),
        PDFObject::Number(0.0),
        PDFObject::Number(0.0),
    ];
    let color =
        color_from_color_space(&cs, &args, &mut None).expect("CalRGB fill color should convert");
    // Pure red through the identity CalRGB ≈ red; before the fix this
    // returned None and fills stayed black.
    let Color::RGB(r, g, b) = color else {
        panic!("expected RGB color, got {color:?}");
    };
    assert!(r > 0.9, "r={r}");
    assert!(g < 0.1, "g={g}");
    assert!(b < 0.1, "b={b}");
}

#[test]
fn calgray_fill_matches_pdfjs_conversion() {
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("CalGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([(
            "WhitePoint".to_string(),
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Number(1.0)),
            ]),
        )]))),
    ]);
    // pdf.js CalGrayCS: A=1 → L=1 → val = 295.8 − 40.8 = 255.
    let color = color_from_color_space(&cs, &[PDFObject::Number(1.0)], &mut None)
        .expect("CalGray fill color should convert");
    let Color::Gray(v) = color else {
        panic!("expected gray color, got {color:?}");
    };
    assert!((v - 1.0).abs() < 0.01, "v={v}");

    // /Gamma is a single number (pdfjs/calgray p1: γ=5). A=0.5 with γ=5
    // gives val = 295.8·(0.5^5)^(1/3) − 40.8 ≈ 52 — the scalar-γ regression
    // fell back to γ=1 (≈ 167).
    let cs5 = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("CalGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([
            (
                "WhitePoint".to_string(),
                PDFObject::Array(smallvec![
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(1.0)),
                    Box::new(PDFObject::Number(1.0)),
                ]),
            ),
            ("Gamma".to_string(), PDFObject::Number(5.0)),
        ]))),
    ]);
    let color = color_from_color_space(&cs5, &[PDFObject::Number(0.5)], &mut None)
        .expect("scalar /Gamma should parse");
    let Color::Gray(v) = color else {
        panic!("expected gray color, got {color:?}");
    };
    assert!((v * 255.0 - 52.0).abs() < 2.0, "v*255={}", v * 255.0);

    // Invalid WhitePoint (Y≠1) is unusable per the pdf.js constructor.
    let bad = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("CalGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([(
            "WhitePoint".to_string(),
            PDFObject::Array(smallvec![
                Box::new(PDFObject::Number(1.0)),
                Box::new(PDFObject::Number(0.5)),
                Box::new(PDFObject::Number(1.0)),
            ]),
        )]))),
    ]);
    assert!(color_from_color_space(&bad, &[PDFObject::Number(1.0)], &mut None).is_none());
}

#[test]
fn remap_to_cids_prefers_two_byte_reading() {
    // pdfjs/bug920426: a Type0 /Encoding CMap stream maps 2-byte codes to
    // CID strings. The high 0x00 bytes of the text also "hit" as 1-byte
    // code 0, so raw-count scoring picked the 1-byte reading and doubled
    // the output; ratio scoring with a 2-byte tie-break is correct.
    let cmap_src = b"begincmap\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
        2 beginbfchar\n<0000> <0000>\n<0043> <0026>\nendbfchar\nendcmap";
    let cmap = CMap::parse(cmap_src).expect("parse");
    let out = remap_text_bytes_to_cids(&[0x00, 0x43], &cmap).expect("remap");
    assert_eq!(out, vec![0x00, 0x26], "code 0x0043 -> CID 0x26 (GID 38)");
}

#[test]
fn indexed_over_separation_base_expands_through_tint() {
    // pdfbox/682: /Indexed [/Separation /Black /DeviceGray {1 exch sub}] 2
    // <00 df ff> — palette entries are TINT samples. Index 0 (tint 0 →
    // gray 1) must expand to white, not be misread as an RGB triplet.
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Indexed".to_string())),
        Box::new(PDFObject::Array(smallvec![
            Box::new(PDFObject::Name("Separation".to_string())),
            Box::new(PDFObject::Name("Black".to_string())),
            Box::new(PDFObject::Name("DeviceGray".to_string())),
            // Type 2 with C0=[1] C1=[0] inverts like {1 exch sub}.
            Box::new(PDFObject::Dictionary(HashMap::from([
                ("FunctionType".to_string(), PDFObject::Number(2.0)),
                (
                    "C0".to_string(),
                    PDFObject::Array(smallvec![Box::new(PDFObject::Number(1.0))]),
                ),
                (
                    "C1".to_string(),
                    PDFObject::Array(smallvec![Box::new(PDFObject::Number(0.0))]),
                ),
            ]))),
        ])),
        Box::new(PDFObject::Number(2.0)),
        Box::new(PDFObject::HexString(vec![0x00, 0xdf, 0xff])),
    ]);
    let mut resolver_impl = TestResolver::new(HashMap::new());
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);
    let (rgb, expanded) = expand_indexed_cs(&[0, 2, 1], Some(&cs), &mut resolver, 8, 3, 1);
    assert!(expanded, "should expand");
    assert_eq!(rgb, vec![255, 255, 255, 0, 0, 0, 32, 32, 32]);
}

#[test]
fn devicen_image_multi_component_tints_evaluate_per_pixel() {
    // pdfjs/colorspace_sin: a 3-colorant DeviceN image — each PIXEL is a
    // 3-component tint vector, so per-byte LUT lookups are meaningless.
    // Program: { pop exch 360 mul sin 2 add 4 div ... } — output depends on
    // the SECOND component; use a simple identity to check grouping.
    let cs = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("DeviceN".to_string())),
        Box::new(PDFObject::Array(smallvec![
            Box::new(PDFObject::Name("A".to_string())),
            Box::new(PDFObject::Name("B".to_string())),
            Box::new(PDFObject::Name("C".to_string())),
        ])),
        Box::new(PDFObject::Name("DeviceRGB".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([(
            "FunctionType".to_string(),
            PDFObject::Number(4.0)
        ),]))),
    ]);
    // Program: swap the last two components ({exch}): out = (a, c, b).
    let program = b"{ exch }";
    let cs = match cs {
        PDFObject::Array(mut arr) => {
            arr[3] = Box::new(PDFObject::Stream {
                dict: HashMap::from([
                    ("FunctionType".to_string(), PDFObject::Number(4.0)),
                    (
                        "Range".to_string(),
                        PDFObject::Array(smallvec![
                            Box::new(PDFObject::Number(0.0)),
                            Box::new(PDFObject::Number(1.0)),
                            Box::new(PDFObject::Number(0.0)),
                            Box::new(PDFObject::Number(1.0)),
                            Box::new(PDFObject::Number(0.0)),
                            Box::new(PDFObject::Number(1.0)),
                        ]),
                    ),
                ]),
                data: program.to_vec(),
            });
            PDFObject::Array(arr)
        }
        _ => unreachable!(),
    };
    let mut resolver_impl = TestResolver::new(HashMap::new());
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);
    let rgb = expand_separation_cs(&[0, 128, 255, 255, 0, 128], Some(&cs), &mut resolver)
        .expect("DeviceN image should convert");
    // Pixel 1 = (0, 128, 255) → {exch} → (0, 255, 128)
    // Pixel 2 = (255, 0, 128) → (255, 128, 0)
    assert_eq!(rgb, vec![0, 255, 128, 255, 128, 0]);
}

#[test]
fn indexed_image_decode_inverts_palette_indices() {
    // pdfjs/issue10339: /Indexed image with /Decode [255 0] — the decode
    // pair maps the palette INDEX (v → 255 − v) before lookup, not the
    // expanded RGB afterwards.
    assert!(indexed_decode_inverts(None) == false);
    let dmax = Box::new(PDFObject::Number(255.0));
    let dmin = Box::new(PDFObject::Number(0.0));
    let decode = vec![dmax, dmin];
    assert!(indexed_decode_inverts(Some(&decode)));
    // Default order [0 255] is NOT an inversion.
    let normal = vec![
        Box::new(PDFObject::Number(0.0)),
        Box::new(PDFObject::Number(255.0)),
    ];
    assert!(!indexed_decode_inverts(Some(&normal)));
    assert_eq!(
        invert_indexed_samples(&[0, 3, 255], &decode),
        vec![255, 252, 0]
    );
}

#[test]
fn indexed_color_space_truncates_and_rejects_out_of_range() {
    // PDFium CPDF_IndexedCS::GetRGB (core/fpdfapi/page/cpdf_indexedcs.cpp:80-99):
    // truncate toward zero; indices outside [0, hival] or past the lookup
    // table are rejected (0xFFFFFFFF → no paint). Palette: entry i =
    // (i*32, 255-i*32, i*16).
    let lookup: Vec<u8> = (0u8..=7)
        .flat_map(|i| [i * 32, 255 - i * 32, i * 16])
        .collect();
    let color_space = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Indexed".to_string())),
        Box::new(PDFObject::Name("DeviceRGB".to_string())),
        Box::new(PDFObject::Number(7.0)),
        Box::new(PDFObject::String(lookup.clone())),
    ]);
    let mut resolver_impl = TestResolver::new(HashMap::new());
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);

    let entry = |i: usize| {
        Color::RGB(
            lookup[i * 3] as f64 / 255.0,
            lookup[i * 3 + 1] as f64 / 255.0,
            lookup[i * 3 + 2] as f64 / 255.0,
        )
    };
    // Negative and > hival indices are rejected, never clamped.
    assert!(
        color_from_color_space(&color_space, &[PDFObject::Number(-17.0)], &mut resolver).is_none()
    );
    // trunc(6.5) = 6.
    let high = color_from_color_space(&color_space, &[PDFObject::Number(6.5)], &mut resolver)
        .expect("6.5 truncates to 6");
    assert_eq!(high, entry(6));
    assert!(
        color_from_color_space(&color_space, &[PDFObject::Number(17.0)], &mut resolver).is_none()
    );
    let zero = color_from_color_space(&color_space, &[PDFObject::Number(0.0)], &mut resolver)
        .expect("0 is a valid index");
    assert_eq!(zero, entry(0));
    let seven = color_from_color_space(&color_space, &[PDFObject::Number(7.0)], &mut resolver)
        .expect("hival itself is valid");
    assert_eq!(seven, entry(7));

    let initial = initial_color_for_color_space(Some(color_space.clone()), &mut resolver)
        .expect("Indexed initial color resolves via lookup index 0");
    assert_eq!(initial, entry(0));
}

/// Indirect `/DecodeParms 17 0 R` must resolve before reading predictor or
/// CCITT parameters (ISO 32000-1 §7.4.7 allows refs on /DecodeParms itself
/// and on elements of its array).
#[test]
#[cfg(feature = "hayro-ccitt")]
fn indirect_decode_parms_predictor_and_ccitt() {
    // Two rows of 2 gray bytes, PNG Up predictor applied to row 2.
    let raw: Vec<u8> = vec![
        2, 10, 20, // row 1: filter 2 (Up), deltas from row 0 (all zeros)
        2, 5, 5, // row 2: adds 5 to each byte of row 1
    ];
    let dict = HashMap::from([
        (
            "Filter".to_string(),
            PDFObject::Name("FlateDecode".to_string()),
        ),
        ("DecodeParms".to_string(), PDFObject::Ref(Ref::new(17, 0))),
        ("Width".to_string(), PDFObject::Number(2.0)),
        ("Height".to_string(), PDFObject::Number(2.0)),
    ]);
    let parms = PDFObject::Dictionary(HashMap::from([
        ("Predictor".to_string(), PDFObject::Number(12.0)),
        ("Colors".to_string(), PDFObject::Number(1.0)),
        ("BitsPerComponent".to_string(), PDFObject::Number(8.0)),
        ("Columns".to_string(), PDFObject::Number(2.0)),
    ]));
    let mut resolver_impl = TestResolver::new(HashMap::from([((17, 0), parms)]));
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);

    let (decoded, predictor_bpc) = apply_predictor_from_parms(raw, &dict, 2, &mut resolver);
    assert_eq!(
        decoded,
        vec![10, 20, 15, 25],
        "indirect /DecodeParms must feed the PNG Up predictor"
    );
    assert_eq!(predictor_bpc, Some(8));

    // CCITT with indirect /DecodeParms 12 0 R (/K -1 Group4, 2x1).
    let ccitt_dict = HashMap::from([
        (
            "Filter".to_string(),
            PDFObject::Name("CCITTFaxDecode".to_string()),
        ),
        ("DecodeParms".to_string(), PDFObject::Ref(Ref::new(12, 0))),
        ("Width".to_string(), PDFObject::Number(2.0)),
        ("Height".to_string(), PDFObject::Number(1.0)),
    ]);
    let ccitt_parms = PDFObject::Dictionary(HashMap::from([
        ("K".to_string(), PDFObject::Number(-1.0)),
        ("Columns".to_string(), PDFObject::Number(2.0)),
        ("Rows".to_string(), PDFObject::Number(1.0)),
    ]));
    let mut resolver_impl = TestResolver::new(HashMap::from([((12, 0), ccitt_parms)]));
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);

    let parms = ccitt_decode_parms(&ccitt_dict, &mut resolver)
        .expect("indirect /DecodeParms must resolve for CCITT");
    let (k, columns) = match &parms {
        PDFObject::Dictionary(d) => {
            let g = |key: &str| -> Option<i64> {
                d.get(key).and_then(|v| v.as_number()).map(|n| n as i64)
            };
            (g("K"), g("Columns"))
        }
        _ => (None, None),
    };
    assert_eq!(k, Some(-1));
    assert_eq!(columns, Some(2));

    // A Group4 all-white 2x1 bitmap decodes to one white byte.
    let data: &[u8] = &[0x80]; // single white run covering both columns
    let out = decode_ccitt(data, &ccitt_dict, 2, 1, &mut resolver)
        .expect("Group4 with indirect parms decodes");
    assert!(!out.is_empty());
}

#[test]
fn devicen_none_evaluates_tint_unlike_separation_none() {
    // PDFium CPDF_SeparationCS (cpdf_colorspace.cpp:1110) suppresses output
    // for /None; CPDF_DeviceNCS (1180-1222) still runs the tint transform,
    // so DeviceN [/None] paints via its alternate space.
    let separation_none = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("Separation".to_string())),
        Box::new(PDFObject::Name("None".to_string())),
        Box::new(PDFObject::Name("DeviceGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(2.0)),
            (
                "C0".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(0.0))]),
            ),
            (
                "C1".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(1.0))]),
            ),
        ]))),
    ]);
    assert!(is_none_colorant(&separation_none));

    let devicen_none = PDFObject::Array(smallvec![
        Box::new(PDFObject::Name("DeviceN".to_string())),
        Box::new(PDFObject::Array(smallvec![Box::new(PDFObject::Name(
            "None".to_string()
        ))])),
        Box::new(PDFObject::Name("DeviceGray".to_string())),
        Box::new(PDFObject::Dictionary(HashMap::from([
            ("FunctionType".to_string(), PDFObject::Number(2.0)),
            (
                "C0".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(0.0))]),
            ),
            (
                "C1".to_string(),
                PDFObject::Array(smallvec![Box::new(PDFObject::Number(1.0))]),
            ),
        ]))),
    ]);
    assert!(!is_none_colorant(&devicen_none));

    let mut resolver_impl = TestResolver::new(HashMap::new());
    let mut resolver: Option<&mut dyn PageResolver> = Some(&mut resolver_impl);
    let color = color_from_color_space(&devicen_none, &[PDFObject::Number(0.5)], &mut resolver)
        .expect("DeviceN [/None] evaluates the tint transform");
    // Type 2 lerp with C0=0, C1=1: tint 0.5 → gray 0.5.
    assert_eq!(color, Color::Gray(0.5));

    assert!(
        color_from_color_space(&separation_none, &[PDFObject::Number(0.5)], &mut resolver)
            .is_none()
    );
}

#[test]
fn type0_one_byte_identity_h_keeps_single_byte_codes() {
    use crate::core::cmap::CMap;

    let cmap_data = b"\
/CMapName /OneByteIdentityH def
1 begincodespacerange
<00> <FF>
endcodespacerange
1 begincidrange
<00> <FF> 0
endcidrange
";
    let cmap = CMap::parse(cmap_data).unwrap();

    // Even byte length must NOT be collapsed into one 2-byte code: the
    // 1-byte codespace range forces per-byte decoding.
    let out = remap_text_bytes_to_cids(&[0x00, 0x05], &cmap).expect("identity CMap remaps bytes");
    assert_eq!(out, vec![0x00, 0x00, 0x00, 0x05]);
}

#[test]
fn test_show_text_outside_text_object_is_not_fatal() {
    // pdf.js's showText has no in-text-object gate (src/core/evaluator.js
    // checks only that a font is set), and the MAX_INVALID_PATH_OPS port
    // made BT-less Tj reachable (pdfbox/3686: content resumes after an
    // invalid path op). No font outside BT → skip; a font set by Tf still
    // renders — neither may error the stream.
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    let op = Operation::new(OpCode::ShowText, vec![PDFObject::String(vec![b'A'])]);
    ctx.process_operation(&op)
        .expect("BT-less Tj without a font is skipped, not fatal");

    let tf = Operation::new(
        OpCode::SetFont,
        vec![PDFObject::Name("F1".into()), PDFObject::Number(12.0)],
    );
    ctx.process_operation(&tf).unwrap();
    ctx.process_operation(&op)
        .expect("BT-less Tj with a font renders leniently");
}

#[test]
fn test_show_spaced_text_outside_text_object_is_not_fatal() {
    let mut device = TestDevice::new(612.0, 792.0);
    let mut ctx = RenderingContext::new(&mut device);

    let op = Operation::new(
        OpCode::ShowSpacedText,
        vec![PDFObject::Array(
            std::iter::once(Box::new(PDFObject::String(vec![b'A'])))
                .chain(std::iter::once(Box::new(PDFObject::Number(-100.0))))
                .collect(),
        )],
    );
    ctx.process_operation(&op)
        .expect("BT-less TJ without a font is skipped, not fatal");
}
