use veldmap_raster::{MAX_PNG_ENCODE_BYTES, MAX_PNG_ENCODE_SIDE};

use crate::colormap::{ColorbarInfo, ColormapId};

use super::super::font::DejaVuRasterizer;
use super::super::png_types::{
    CartographicExportOptions, CartographicOverlaySpec, ExportCrsProvenance, ExportKpiColumn,
    ExportKpiTable, ExportLegend, ExportLegendSwatch, ExportMapLayout, ExportSwipeDivider,
    ExportVectorLabel, MAX_EXPORT_VECTOR_LABELS, PendingPngExport,
};
use super::{
    INK_PRIMARY, SHEET_BG, composite_cartographic_export, composite_cartographic_overlays,
    plan_template_layout, validate_png_canvas_bounds,
};

fn sample_colorbar() -> ColorbarInfo {
    ColorbarInfo {
        title: "\u{0394}NDVI (\u{00B0}C / \u{00B5}m)".to_owned(),
        min: -0.2,
        max: 0.85,
        colormap: ColormapId::RdYlGn,
        invert_colormap: false,
        units: None,
        log10_db: false,
    }
}

fn sample_kpi_table(total_rows: usize) -> ExportKpiTable {
    let shown = total_rows.min(16);
    let rows = (0..shown)
        .map(|i| {
            vec![
                format!("F-{:03}", 101 + i),
                format!("{:.1}", 12.4 + i as f64),
                format!("{:.2}", 0.72 - (i as f64) * 0.02),
                format!("{:+.2}", -0.04 - (i as f64) * 0.01),
            ]
        })
        .collect();
    ExportKpiTable {
        title: "Agronomy Field Leaderboard".to_owned(),
        subtitle: Some("Sentinel-2 L2A NDVI · Single Pass".to_owned()),
        columns: vec![
            ExportKpiColumn {
                label: "Field".to_owned(),
                align_right: false,
                monospace: false,
            },
            ExportKpiColumn {
                label: "Area ha".to_owned(),
                align_right: true,
                monospace: true,
            },
            ExportKpiColumn {
                label: "Mean".to_owned(),
                align_right: true,
                monospace: true,
            },
            ExportKpiColumn {
                label: "\u{0394} Ref".to_owned(),
                align_right: true,
                monospace: true,
            },
        ],
        rows,
        total_rows,
    }
}

fn sample_legend() -> ExportLegend {
    ExportLegend {
        colorbar: Some(sample_colorbar()),
        vector_title: Some("Parcel Zoning".to_owned()),
        swatches: vec![
            ExportLegendSwatch {
                label: "Agricultural".to_owned(),
                rgb: [96, 178, 92],
                outline_only: false,
            },
            ExportLegendSwatch {
                label: "Forestry".to_owned(),
                rgb: [52, 130, 88],
                outline_only: false,
            },
            ExportLegendSwatch {
                label: "Field Boundary".to_owned(),
                rgb: [224, 152, 74],
                outline_only: true,
            },
        ],
        extra_swatches: 2,
    }
}

fn solid_rgba(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for px in rgba.chunks_exact_mut(4) {
        px.copy_from_slice(&color);
    }
    rgba
}

#[test]
fn cartographic_compositor_renders_dejavu_unicode_overlays_and_encodes_valid_png() {
    let width = 360;
    let height = 240;
    let mut rgba = solid_rgba(width, height, [20, 40, 60, 255]);

    // Exercise ASCII, GIS symbols (° µ ² Δ), Greek (α), accented Latin (é ü),
    // and Cyrillic via Unicode escapes (keeping source strictly English-only).
    let unicode_caption = "2026-11-27 \u{00B7} \u{0394}NDVI \u{00B5}m\u{00B2} \u{03B1} caf\u{00E9} \u{041F}\u{043E}\u{043B}\u{0435}";
    let opts = CartographicExportOptions {
        layout: ExportMapLayout::ViewportOverlay,
        include_scale_bar: true,
        include_north_arrow: true,
        include_colorbar: true,
        include_kpi_table: false,
        include_crs_badge: false,
        include_caption: true,
        caption_text: unicode_caption.to_owned(),
    };
    let spec =
        CartographicOverlaySpec::from_options(&opts, 1.0, 10.0, 25.0, Some(sample_colorbar()));

    composite_cartographic_overlays(width, height, &mut rgba, &spec);

    let modified_pixels = rgba
        .chunks_exact(4)
        .filter(|px| *px != [20, 40, 60, 255])
        .count();
    assert!(
        modified_pixels > 4_000,
        "expected overlays to paint > 4000 pixels, got {modified_pixels}"
    );

    let png_bytes =
        veldmap_raster::encode_png_rgba8(width, height, &rgba).expect("encode cartographic png");
    assert!(veldmap_raster::has_png_magic(&png_bytes));

    // Verify non-ASCII glyphs and bundled monospace numerals actually paint ink pixels.
    let font = DejaVuRasterizer::new().expect("dejavu sans loads");
    let mono = DejaVuRasterizer::mono().expect("dejavu sans mono loads");
    for sample in [
        "\u{0394}\u{00B5}\u{00B2}\u{00B0}",
        "\u{041F}\u{043E}\u{043B}\u{0435}",
        "caf\u{00E9} \u{03B1}\u{03B2}",
    ] {
        let mut ink = 0usize;
        font.draw_text(4, 4, sample, 16.0, |_x, _y, cov| {
            if cov > 0.2 {
                ink += 1;
            }
        });
        assert!(
            ink > 20,
            "expected DejaVu rasterizer to paint > 20 ink pixels for {sample:?}, got {ink}"
        );
    }
    let mut mono_ink = 0usize;
    mono.draw_text(4, 4, "12.40 +0.18", 14.0, |_x, _y, cov| {
        if cov > 0.2 {
            mono_ink += 1;
        }
    });
    assert!(
        mono_ink > 30,
        "expected DejaVu Sans Mono to paint ink pixels"
    );

    // Non-finite metrics and compact 2x HiDPI viewports must never panic or
    // paint out-of-bounds.
    let mut hidpi_rgba = vec![0u8; (300 * 270 * 4) as usize];
    let edge_opts = CartographicExportOptions {
        caption_text: "2026-11-28 \u{00B7} 500 m".to_owned(),
        ..CartographicExportOptions::default()
    };
    let edge_spec = CartographicOverlaySpec::from_options(
        &edge_opts,
        f32::NAN,
        25_000.0,
        f64::NAN,
        Some(sample_colorbar()),
    );
    composite_cartographic_overlays(300, 270, &mut hidpi_rgba, &edge_spec);
}

#[test]
fn printable_template_layout_has_zero_overlapping_cards_and_blits_map_1to1() {
    let map_w = 480u32;
    let map_h = 320u32;
    let pending = PendingPngExport {
        options: CartographicExportOptions {
            layout: ExportMapLayout::PrintableTemplate,
            include_scale_bar: true,
            include_north_arrow: true,
            include_colorbar: true,
            include_kpi_table: true,
            include_crs_badge: true,
            include_caption: true,
            caption_text: "Agronomy Scouting \u{00B7} Central Iowa".to_owned(),
        },
        legend: Some(sample_legend()),
        kpi_table: Some(sample_kpi_table(24)),
        provenance: Some("Sentinel-2 L2A \u{00B7} Single Pass \u{00B7} 2024-07-15 UTC".to_owned()),
        crs: ExportCrsProvenance {
            map_crs_label: "MGRS UTM (Live STAC)".to_owned(),
            vector_crs_label: Some("EPSG:32632".to_owned()),
            datum_warning: Some("Helmert 7-param approx".to_owned()),
            is_web_mercator: false,
        },
    };
    let spec = CartographicOverlaySpec::from_pending(&pending, 1.0, 15.0, 18.0);

    let plan = plan_template_layout(map_w, map_h, &spec).expect("valid template layout");
    assert!(plan.out_width > map_w);
    assert!(plan.out_height > map_h);
    assert_eq!(plan.map_rect.w, map_w as i32);
    assert_eq!(plan.map_rect.h, map_h as i32);
    assert!(plan.header_rect.is_some());
    assert!(plan.north_arrow_rect.is_some());
    assert!(plan.legend_rect.is_some());
    assert!(plan.kpi_table_rect.is_some());
    assert!(plan.scale_bar_rect.is_some());
    assert!(plan.crs_badge_rect.is_some());

    // Assert every placed card fits inside the output canvas and has zero
    // pairwise overlap with the 1:1 map viewport or any sibling card.
    let rects = plan.all_placed_rects();
    for (name, r) in &rects {
        assert!(
            r.fits_in(plan.out_width, plan.out_height),
            "card '{name}' {r:?} out of bounds for {}x{}",
            plan.out_width,
            plan.out_height
        );
    }
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            assert!(
                !rects[i].1.intersects(rects[j].1),
                "cards '{}' ({:?}) and '{}' ({:?}) must not overlap",
                rects[i].0,
                rects[i].1,
                rects[j].0,
                rects[j].1
            );
        }
    }

    // Paint distinct sentinel pixels across the map viewport and confirm
    // every single pixel inside `map_rect` survives 1:1 untouched.
    let mut map_pixels = vec![0u8; (map_w * map_h * 4) as usize];
    for y in 0..map_h {
        for x in 0..map_w {
            let idx = ((y * map_w + x) * 4) as usize;
            map_pixels[idx] = (x % 251) as u8;
            map_pixels[idx + 1] = (y % 241) as u8;
            map_pixels[idx + 2] = ((x + y) % 239) as u8;
            map_pixels[idx + 3] = 255;
        }
    }
    let expected_copy = map_pixels.clone();

    let (out_w, out_h, out_rgba) =
        composite_cartographic_export(map_w, map_h, map_pixels, &spec).expect("template composite");
    assert_eq!((out_w, out_h), (plan.out_width, plan.out_height));

    for y in 0..map_h {
        let src_off = ((y * map_w) * 4) as usize;
        let dst_off =
            (((plan.map_rect.y as u32 + y) * out_w + plan.map_rect.x as u32) * 4) as usize;
        let row_bytes = (map_w * 4) as usize;
        assert_eq!(
            &out_rgba[dst_off..dst_off + row_bytes],
            &expected_copy[src_off..src_off + row_bytes],
            "map row {y} must be blitted 1:1 without obscuring overlays"
        );
    }

    let encoded = veldmap_raster::encode_png_rgba8(out_w, out_h, &out_rgba)
        .expect("encode printable template PNG");
    assert!(veldmap_raster::has_png_magic(&encoded));
}

#[test]
fn png_canvas_bounds_enforce_side_and_64mipx_limits() {
    assert!(validate_png_canvas_bounds(0, 100).is_err());
    assert!(validate_png_canvas_bounds(100, 0).is_err());
    assert!(validate_png_canvas_bounds(MAX_PNG_ENCODE_SIDE + 1, 64).is_err());
    assert!(validate_png_canvas_bounds(64, MAX_PNG_ENCODE_SIDE + 1).is_err());
    // 10_000 * 7_000 = 70 MiPx (> 64 MiPx / 256 MiB RGBA8) even though both
    // sides are <= 16_384.
    assert!(validate_png_canvas_bounds(10_000, 7_000).is_err());
    assert_eq!(
        validate_png_canvas_bounds(8_192, 8_192).expect("exact 64 MiPx passes") as u64,
        MAX_PNG_ENCODE_BYTES
    );

    // Template margins pushing an 8192x8192 viewport over 64 MiPx must fail
    // cleanly before allocation.
    let opts = CartographicExportOptions {
        layout: ExportMapLayout::PrintableTemplate,
        ..CartographicExportOptions::default()
    };
    let spec = CartographicOverlaySpec::from_options(&opts, 1.0, 10.0, 0.0, None);
    let err = plan_template_layout(8_192, 8_192, &spec)
        .expect_err("framed margins over 8192x8192 must reject > 64 MiPx");
    assert!(err.contains("MiPx") || err.contains("exceed"));

    // Template margins pushing width past MAX_PNG_ENCODE_SIDE must also fail.
    let err_side = plan_template_layout(MAX_PNG_ENCODE_SIDE - 8, 256, &spec)
        .expect_err("framed margins pushing width past 16384 must fail");
    assert!(err_side.contains("maximum side length"));
}

#[test]
fn crs_provenance_formats_dual_crs_and_web_mercator_warning() {
    let dual = ExportCrsProvenance {
        map_crs_label: "MGRS UTM (Live STAC)".to_owned(),
        vector_crs_label: Some("EPSG:32632".to_owned()),
        datum_warning: None,
        is_web_mercator: true,
    };
    assert_eq!(
        dual.primary_line(),
        "CRS: MGRS UTM (Live STAC) \u{00B7} Vectors: EPSG:32632"
    );
    assert!(dual.warning_line().is_some_and(|w| w.contains("EPSG:3857")));

    let same = ExportCrsProvenance {
        map_crs_label: "EPSG:32632".to_owned(),
        vector_crs_label: Some("EPSG:32632".to_owned()),
        datum_warning: Some("no NADCON5 grid".to_owned()),
        is_web_mercator: false,
    };
    assert_eq!(same.primary_line(), "CRS: EPSG:32632");
    assert!(
        same.warning_line()
            .is_some_and(|w| w.contains("no NADCON5 grid"))
    );
}

#[test]
fn printable_template_gates_provenance_on_include_caption_and_keeps_tiny_viewports_in_bounds() {
    let pending = PendingPngExport {
        options: CartographicExportOptions {
            layout: ExportMapLayout::PrintableTemplate,
            include_scale_bar: true,
            include_north_arrow: true,
            include_colorbar: false,
            include_kpi_table: false,
            include_crs_badge: true,
            include_caption: false,
            caption_text: "Suppressed Title".to_owned(),
        },
        legend: None,
        kpi_table: None,
        provenance: Some("Suppressed Provenance".to_owned()),
        crs: ExportCrsProvenance::default(),
    };
    let spec = CartographicOverlaySpec::from_pending(&pending, 1.0, 10.0, 0.0);
    assert!(spec.caption.is_none());
    assert!(spec.provenance.is_none());
    let plan = plan_template_layout(320, 240, &spec).expect("valid layout");
    assert!(
        plan.header_rect.is_none(),
        "header card must be omitted when include_caption is false"
    );
    assert!(plan.north_arrow_rect.is_some());

    // Tiny viewports (narrower than the North arrow badge) must never place
    // any card outside `0..out_width` x `0..out_height` or overlap.
    for (w, h, ppp) in [
        (24u32, 24u32, 1.0f32),
        (32, 32, 1.0),
        (48, 32, 2.0),
        (64, 48, 2.0),
    ] {
        let tiny_spec = CartographicOverlaySpec::from_pending(&pending, ppp, 10.0, 15.0);
        let tiny_plan = plan_template_layout(w, h, &tiny_spec).expect("tiny layout succeeds");
        let rects = tiny_plan.all_placed_rects();
        for (name, r) in &rects {
            assert!(
                r.fits_in(tiny_plan.out_width, tiny_plan.out_height),
                "tiny ({w}x{h} @{ppp}x) card '{name}' {r:?} out of bounds for {}x{}",
                tiny_plan.out_width,
                tiny_plan.out_height
            );
        }
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                assert!(!rects[i].1.intersects(rects[j].1));
            }
        }
    }
}

fn bare_options(layout: ExportMapLayout) -> CartographicExportOptions {
    CartographicExportOptions {
        layout,
        include_scale_bar: false,
        include_north_arrow: false,
        include_colorbar: false,
        include_kpi_table: false,
        include_crs_badge: false,
        include_caption: false,
        caption_text: String::new(),
    }
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

#[test]
fn vector_labels_render_non_ascii_pills_and_clip_strictly_to_map_frame() {
    let map_w = 360u32;
    let map_h = 220u32;
    let bg = [30, 50, 70, 255];
    let labels = vec![
        ExportVectorLabel {
            // Cyrillic + GIS symbols via Unicode escapes (English-only source).
            text: "\u{041F}\u{043E}\u{043B}\u{0435} #1 \u{00B7} \u{0394}NDVI".to_owned(),
            norm_pos: [0.5, 0.5],
            font_size_pt: 12.0,
            accent_rgb: [220, 80, 40],
        },
        ExportVectorLabel {
            text: "Left Edge Clipped Parcel Label".to_owned(),
            norm_pos: [0.0, 0.5],
            font_size_pt: 12.0,
            accent_rgb: [90, 200, 120],
        },
        ExportVectorLabel {
            text: "Right Edge Clipped Parcel Label".to_owned(),
            norm_pos: [1.0, 0.5],
            font_size_pt: 12.0,
            accent_rgb: [80, 160, 240],
        },
    ];

    // 1. ViewportOverlay mode renders pill + non-ASCII ink pixels and clips edges safely.
    let mut vp_spec = CartographicOverlaySpec::from_options(
        &bare_options(ExportMapLayout::ViewportOverlay),
        1.0,
        10.0,
        0.0,
        None,
    );
    vp_spec.vector_labels = labels.clone();
    let (_, _, vp_rgba) =
        composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &vp_spec)
            .expect("viewport overlay composite");

    let mut center_painted = 0usize;
    let mut center_bright_ink = 0usize;
    for y in (map_h / 2 - 20)..(map_h / 2 + 20) {
        for x in (map_w / 2 - 70)..(map_w / 2 + 70) {
            let px = pixel_at(&vp_rgba, map_w, x, y);
            if px != bg {
                center_painted += 1;
            }
            if px[0] > 180 && px[1] > 180 && px[2] > 170 {
                center_bright_ink += 1;
            }
        }
    }
    assert!(
        center_painted > 400,
        "expected non-empty label pill pixels around center, got {center_painted}"
    );
    assert!(
        center_bright_ink > 30,
        "expected legible non-ASCII DejaVu ink pixels around center, got {center_bright_ink}"
    );
    // Edge-straddling labels paint cleanly up to x = 0 and x = map_w - 1.
    assert_ne!(pixel_at(&vp_rgba, map_w, 0, map_h / 2), bg);
    assert_ne!(pixel_at(&vp_rgba, map_w, map_w - 1, map_h / 2), bg);

    // 2. PrintableTemplate mode clips edge-straddling labels strictly to map_rect
    //    BEFORE blit_rgba_1to1 so zero pixels bleed into the surrounding sheet.
    let mut tpl_spec = CartographicOverlaySpec::from_options(
        &bare_options(ExportMapLayout::PrintableTemplate),
        1.0,
        10.0,
        0.0,
        None,
    );
    tpl_spec.vector_labels = labels;
    let plan = plan_template_layout(map_w, map_h, &tpl_spec).expect("template plan");
    let (out_w, out_h, out_rgba) =
        composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &tpl_spec)
            .expect("template composite");

    let mx0 = plan.map_rect.x as u32;
    let my0 = plan.map_rect.y as u32;
    let mx1 = mx0 + map_w;
    let my1 = my0 + map_h;

    let mut inside_painted = 0usize;
    for y in my0..my1 {
        for x in mx0..mx1 {
            if pixel_at(&out_rgba, out_w, x, y) != bg {
                inside_painted += 1;
            }
        }
    }
    assert!(
        inside_painted > 500,
        "expected vector labels inside template map_rect, got {inside_painted}"
    );

    // Every pixel outside the 1 px map frame border must remain pristine SHEET_BG.
    let border_x0 = mx0.saturating_sub(1);
    let border_y0 = my0.saturating_sub(1);
    let border_x1 = mx1 + 1;
    let border_y1 = my1 + 1;
    for y in 0..out_h {
        for x in 0..out_w {
            if x >= border_x0 && x < border_x1 && y >= border_y0 && y < border_y1 {
                continue;
            }
            assert_eq!(
                pixel_at(&out_rgba, out_w, x, y),
                SHEET_BG,
                "label pixel bled outside map frame at ({x}, {y})"
            );
        }
    }
}

#[test]
fn vector_labels_enforce_160_cap_during_compositing() {
    let map_w = 400u32;
    let map_h = 300u32;
    let bg = [24, 42, 62, 255];

    let mut labels = Vec::with_capacity(MAX_EXPORT_VECTOR_LABELS + 15);
    for i in 0..MAX_EXPORT_VECTOR_LABELS {
        labels.push(ExportVectorLabel {
            text: format!("L{i}"),
            norm_pos: [0.22, 0.22],
            font_size_pt: 11.0,
            accent_rgb: [120, 210, 140],
        });
    }
    // Labels beyond index 159 target the isolated bottom-right quadrant and
    // must be dropped by the `MAX_EXPORT_VECTOR_LABELS` (160) cap.
    for i in 0..15 {
        labels.push(ExportVectorLabel {
            text: format!("OVERFLOW-{i}"),
            norm_pos: [0.82, 0.82],
            font_size_pt: 12.0,
            accent_rgb: [240, 80, 80],
        });
    }

    let mut spec = CartographicOverlaySpec::from_options(
        &bare_options(ExportMapLayout::ViewportOverlay),
        1.0,
        10.0,
        0.0,
        None,
    );
    spec.vector_labels = labels;

    let (_, _, rgba) =
        composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &spec)
            .expect("composite capped labels");

    let top_left_modified = (0..140u32)
        .flat_map(|y| (0..180u32).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel_at(&rgba, map_w, x, y) != bg)
        .count();
    assert!(
        top_left_modified > 100,
        "expected labels 0..160 to paint in top-left quadrant"
    );

    let bottom_right_modified = (200..map_h)
        .flat_map(|y| (240..map_w).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel_at(&rgba, map_w, x, y) != bg)
        .count();
    assert_eq!(
        bottom_right_modified, 0,
        "labels beyond MAX_EXPORT_VECTOR_LABELS ({MAX_EXPORT_VECTOR_LABELS}) must not render"
    );
}

#[test]
fn swipe_divider_places_line_at_snap_split_x_with_side_badges_and_no_drag_handle() {
    let map_w = 401u32;
    let map_h = 240u32;
    let bg = [20, 40, 60, 255];
    let split_t = 0.37_f32;
    let expected_x = crate::render::snap_split_x(split_t, map_w);
    let divider = ExportSwipeDivider {
        split_t,
        left_label: "2024-06-01".to_owned(),
        right_label: "2024-07-15".to_owned(),
    };

    // 1. ViewportOverlay mode.
    let mut vp_spec = CartographicOverlaySpec::from_options(
        &bare_options(ExportMapLayout::ViewportOverlay),
        1.0,
        10.0,
        0.0,
        None,
    );
    vp_spec.swipe_divider = Some(divider.clone());
    let (_, _, vp_rgba) =
        composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &vp_spec)
            .expect("viewport swipe composite");

    let mid_y = map_h / 2;
    assert_eq!(
        pixel_at(&vp_rgba, map_w, expected_x, mid_y),
        INK_PRIMARY,
        "swipe divider core line must align with snap_split_x({split_t}, {map_w}) = {expected_x}"
    );
    // Verify no circular drag handle was painted around vertical midpoint.
    assert_eq!(
        pixel_at(&vp_rgba, map_w, expected_x - 10, mid_y),
        bg,
        "left of divider midpoint must remain free of interactive drag handle"
    );
    assert_eq!(
        pixel_at(&vp_rgba, map_w, expected_x + 10, mid_y),
        bg,
        "right of divider midpoint must remain free of interactive drag handle"
    );

    // Both Left and Right side badges must paint inside their respective halves near the top.
    let left_badge_px = (0..60u32)
        .flat_map(|y| (8..(expected_x - 8)).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel_at(&vp_rgba, map_w, x, y) != bg)
        .count();
    let right_badge_px = (0..60u32)
        .flat_map(|y| ((expected_x + 8)..(map_w - 8)).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel_at(&vp_rgba, map_w, x, y) != bg)
        .count();
    assert!(
        left_badge_px > 200,
        "expected left swipe badge pixels, got {left_badge_px}"
    );
    assert!(
        right_badge_px > 200,
        "expected right swipe badge pixels, got {right_badge_px}"
    );

    // 2. PrintableTemplate mode aligns divider inside map_rect and clips strictly to map_rect.
    let mut tpl_spec = CartographicOverlaySpec::from_options(
        &bare_options(ExportMapLayout::PrintableTemplate),
        1.0,
        10.0,
        0.0,
        None,
    );
    tpl_spec.swipe_divider = Some(divider);
    let plan = plan_template_layout(map_w, map_h, &tpl_spec).expect("template plan");
    let (out_w, out_h, out_rgba) =
        composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &tpl_spec)
            .expect("template swipe composite");

    let map_x = plan.map_rect.x as u32;
    let map_y = plan.map_rect.y as u32;
    assert_eq!(
        pixel_at(&out_rgba, out_w, map_x + expected_x, map_y + mid_y),
        INK_PRIMARY,
        "template swipe divider must sit at map_rect.x + snap_split_x"
    );
    // Above and below map_rect (outside the 1 px border) must remain SHEET_BG.
    assert_eq!(
        pixel_at(&out_rgba, out_w, map_x + expected_x, 0),
        SHEET_BG,
        "swipe divider must not bleed above template map frame"
    );
    assert_eq!(
        pixel_at(&out_rgba, out_w, map_x + expected_x, out_h - 1),
        SHEET_BG,
        "swipe divider must not bleed below template map frame"
    );

    // Edge/non-finite split_t values must never panic.
    for edge_t in [0.0_f32, 1.0, f32::NAN, -2.0, 5.0] {
        let mut edge_spec = vp_spec.clone();
        edge_spec.swipe_divider = Some(ExportSwipeDivider {
            split_t: edge_t,
            left_label: "Left".to_owned(),
            right_label: "Right".to_owned(),
        });
        let _ =
            composite_cartographic_export(map_w, map_h, solid_rgba(map_w, map_h, bg), &edge_spec)
                .expect("edge split_t composite succeeds");
    }
}
