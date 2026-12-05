use eframe::egui;
use veldmap_core::geo::FootprintBounds;

use crate::stac::{
    RedactedUrl, StacCogAssetView, StacCogAuthMode, StacCogStreamSpec, StacItemView,
    StacViewSnapshot,
};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, assert_finite_panel_rect, base_vector_summary,
    output_contains_text,
};
use crate::vectors::VectorLayerId;

use super::{
    STAC_DIALOG_MAX_WIDTH_PT, StacDatePreset, StacUiAction, StacUiState, should_render_stac_dialog,
    show_stac_dialog,
};

fn sample_asset(key: &str, gsd: f64) -> StacCogAssetView {
    StacCogAssetView {
        key: key.to_owned(),
        title: Some(format!("Band {key}")),
        href: RedactedUrl::new(format!("https://example.org/{key}.tif")),
        gsd: Some(gsd),
        external_bands: Vec::new(),
        is_scl: false,
    }
}

fn sample_stac_item() -> StacItemView {
    StacItemView {
        id: "S2A_32TMR_20260715".to_owned(),
        self_href: Some("https://earth-search.aws.element84.com/v1/items/S2A".to_owned()),
        meta_line: Some("2026-07-15 · 4% cloud".to_owned()),
        platform: Some("sentinel-2a".to_owned()),
        processing_level: Some("L2A".to_owned()),
        is_surface_reflectance: true,
        preferred_cog: Some(sample_asset("visual", 10.0)),
        recipes: Vec::new(),
        cog_assets: vec![
            sample_asset("visual", 10.0),
            sample_asset("red", 10.0),
            sample_asset("nir", 10.0),
        ],
        zoom_bounds: Some(FootprintBounds {
            lat: 46.5,
            lon: 7.9,
            radius_deg: 0.25,
        }),
    }
}

fn empty_stac_snapshot<'a>(items: &'a [StacItemView]) -> StacViewSnapshot<'a> {
    StacViewSnapshot {
        is_searching: false,
        is_loading_more: false,
        can_load_more: false,
        reached_page_cap: false,
        matched: Some(items.len() as u64),
        last_error: None,
        has_aoi: false,
        aoi_bbox: None,
        aoi_label: None,
        items,
        selected_idx: None,
        hovered_idx: None,
        custom_profiles: Vec::new(),
        timeline_groups: &[],
    }
}

#[test]
fn stac_ui_debug_redacts_url_userinfo_and_query_tokens() {
    let state = StacUiState {
        direct_cog_url: RedactedUrl::new("https://user:pw@blob.example/a.tif?sig=top_secret"),
        ..StacUiState::default()
    };
    let state_dbg = format!("{state:?}");
    assert!(
        !state_dbg.contains("top_secret"),
        "leaked query: {state_dbg}"
    );
    assert!(!state_dbg.contains("pw"), "leaked userinfo: {state_dbg}");

    let action = StacUiAction::StreamCog(StacCogStreamSpec::direct(
        RedactedUrl::new("https://user:pw@blob.example/a.tif?sig=top_secret"),
        "Test".to_owned(),
        StacCogAuthMode::DirectCustom,
    ));
    let action_dbg = format!("{action:?}");
    assert!(
        !action_dbg.contains("top_secret"),
        "leaked query: {action_dbg}"
    );
    assert!(!action_dbg.contains("pw"), "leaked userinfo: {action_dbg}");
}

#[test]
fn stac_dialog_auto_collapses_while_drawing_box_and_restores_immediately() {
    assert!(should_render_stac_dialog(true, false));
    assert!(!should_render_stac_dialog(true, true));
    assert!(!should_render_stac_dialog(false, false));

    let mut harness = HeadlessUiHarness::desktop();
    let mut open = true;
    let mut state = StacUiState::default();
    let snap = empty_stac_snapshot(&[]);
    let vectors = vec![base_vector_summary(
        VectorLayerId::from_raw_for_test(1),
        "Fields",
    )];

    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    // 1. Open and not drawing -> right-docked panel renders bounded <= 420 pt,
    //    anchored to the right slot, uses "From Layer ▾", and has ZERO legacy
    //    sample scenes / Global Live Mosaics.
    let visible = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &vectors, false, &mut state)
    });
    let rect = visible.value.1.expect("STAC panel must render when open");
    assert_finite_panel_rect(rect, VIEWPORT_DESKTOP);
    assert!(rect.width() <= STAC_DIALOG_MAX_WIDTH_PT + 2.0);
    assert!(
        rect.right() >= vp.right() - 16.0,
        "STAC panel must be docked on the right side, got rect={rect:?}"
    );
    assert!(output_contains_text(&visible.output.shapes, "From Layer ▾"));
    assert!(!output_contains_text(
        &visible.output.shapes,
        "From GeoJSON"
    ));
    assert!(!output_contains_text(
        &visible.output.shapes,
        "Global Live Mosaics"
    ));

    // 2. While draw_aoi_active == true -> panel collapses cleanly without clearing `open`.
    let collapsed = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &vectors, true, &mut state)
    });
    assert!(open, "auto-collapse must preserve stac_dialog_open = true");
    assert!(collapsed.value.1.is_none());

    // 3. As soon as draw_aoi_active returns to false -> panel immediately restores.
    let restored = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &vectors, false, &mut state)
    });
    assert!(restored.value.1.is_some());
}

#[test]
fn stac_date_preset_chips_and_bands_toggle_work_in_headless_ui() {
    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut open = true;
    let mut state = StacUiState::default();
    let items = vec![sample_stac_item()];
    let snap = empty_stac_snapshot(&items);

    assert_eq!(state.date_preset(), StacDatePreset::Days30);

    // Preset mode shows clean "YYYY-MM-DD → YYYY-MM-DD" summary and hides raw RFC3339 timestamps.
    let initial_frame = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state)
    });
    assert!(output_contains_text(&initial_frame.output.shapes, "→"));
    assert!(output_contains_text(
        &initial_frame.output.shapes,
        "True Color"
    ));
    // Human-first STAC item card places date & cloud headline above muted granule ID.
    let headline_rect = crate::ui::test_harness::find_text_rect(
        &initial_frame.output.shapes,
        "2026-07-15 · 4% cloud",
    )
    .expect("human-first STAC headline");
    let id_rect =
        crate::ui::test_harness::find_text_rect(&initial_frame.output.shapes, "S2A_32TMR_20260715")
            .expect("muted STAC granule ID");
    assert!(
        headline_rect.top() < id_rect.top(),
        "STAC date/cloud headline ({headline_rect:?}) must appear above raw granule ID ({id_rect:?})"
    );
    assert!(
        !output_contains_text(&initial_frame.output.shapes, "T00:00:00Z"),
        "preset date summary must hide raw RFC3339 timestamps"
    );

    // Click Any chip -> clears datetime_input.
    let _ = harness.click_text("Any", |ui| {
        let _ = show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state);
        Option::<()>::None
    });
    assert_eq!(state.date_preset(), StacDatePreset::Any);
    assert!(state.datetime_input().is_empty());

    // Click 30d chip -> updates preset & datetime interval.
    let _ = harness.click_text("30d", |ui| {
        let _ = show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state);
        Option::<()>::None
    });
    assert_eq!(state.date_preset(), StacDatePreset::Days30);
    assert!(state.datetime_input().contains('/'));

    // Click 1y chip -> updates preset.
    let _ = harness.click_text("1y", |ui| {
        let _ = show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state);
        Option::<()>::None
    });
    assert_eq!(state.date_preset(), StacDatePreset::Year1);

    // Click Custom chip -> reveals editable raw interval input.
    let _ = harness.click_text("Custom", |ui| {
        let _ = show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state);
        Option::<()>::None
    });
    assert_eq!(state.date_preset(), StacDatePreset::Custom);

    // Click `▸ Bands (3)` -> toggles to `▾ Bands (3)` and reveals `nir (10m)`.
    let settled_before = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state)
    });
    assert!(output_contains_text(
        &settled_before.output.shapes,
        "▸ Bands (3)"
    ));
    assert!(!output_contains_text(
        &settled_before.output.shapes,
        "nir (10m)"
    ));

    let _ = harness.click_text("▸ Bands (3)", |ui| {
        let _ = show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state);
        Option::<()>::None
    });
    let settled_after = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state)
    });
    assert!(output_contains_text(
        &settled_after.output.shapes,
        "▾ Bands (3)"
    ));
    assert!(output_contains_text(
        &settled_after.output.shapes,
        "nir (10m)"
    ));

    // Clicking Search with no AOI still emits StacUiAction::Search (app auto-captures viewport).
    let search_act = harness.click_text("Search", |ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state)
            .0
            .into_iter()
            .find(|a| matches!(a, StacUiAction::Search(_)))
    });
    assert!(matches!(search_act, Some(StacUiAction::Search(_))));
}

#[test]
fn stac_timeline_builder_handles_empty_available_modes_without_panicking() {
    use crate::stac::StacTimelineGroupView;

    let mut harness = HeadlessUiHarness::desktop();
    let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);
    let mut open = true;
    let mut state = StacUiState::default();
    let items = vec![sample_stac_item()];
    let empty_groups = vec![StacTimelineGroupView {
        group_key: "32TMR".to_owned(),
        scene_count: 2,
        date_span: "2026-07-01..2026-07-15".to_owned(),
        available_modes: Vec::new(),
    }];
    let mut snap = empty_stac_snapshot(&items);
    snap.timeline_groups = &empty_groups;

    let settled = harness.run_two_frames(|ui| {
        show_stac_dialog(ui.ctx(), vp, &mut open, &snap, &[], false, &mut state)
    });
    assert!(settled.value.1.is_some());
    assert!(!output_contains_text(
        &settled.output.shapes,
        "Build Timeline"
    ));
}
