use veldmap_raster::{MAX_PNG_ENCODE_BYTES, MAX_PNG_ENCODE_SIDE};

use crate::colormap::{ColorbarInfo, ColormapId};

use super::super::font::DejaVuRasterizer;
use super::super::png_types::{
    CartographicExportOptions, CartographicOverlaySpec, ExportCrsProvenance, ExportKpiColumn,
    ExportKpiTable, ExportLegend, ExportLegendSwatch, ExportMapLayout, PendingPngExport,
};
use super::{
    composite_cartographic_export, composite_cartographic_overlays, plan_template_layout,
    validate_png_canvas_bounds,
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
