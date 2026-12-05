//! Headless `egui::Context::run_ui` smoke & action tests for the 5-Tier
//! Local-First Omnibar, floating 3-zone Top Bar, and Settings Online Geocoder
//! controls at both desktop (`1440×900`) and narrow (`900×700`) viewports.

use eframe::egui;
use veldmap_core::geo::{LocationKind, ParsedLocation};

use crate::omnibar::types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus};
use crate::storage::DiskCacheStatus;
use crate::storage::session::{CameraBookmark, SavedCameraPose};
use crate::storage::settings::AppSettings;
use crate::ui::dialogs::settings::{SettingsTab, SettingsWindowState, show_settings_window};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
    output_contains_text,
};
use crate::ui::top_bar::{
    TopBarAction, TopBarInputs, TopBarState, format_layers_badge, show_top_bar,
};

use super::{OmnibarAction, OmnibarInputs, OmnibarUiState};

fn sample_suggestions() -> Vec<OmnibarSuggestion> {
    vec![
        OmnibarSuggestion {
            tier: OmnibarTier::Coordinates,
            title: "47.2357° N, 39.7015° E".to_owned(),
            subtitle: "Decimal Degrees (WGS84)".to_owned(),
            target: OmnibarTarget::Location(ParsedLocation {
                lat_deg: 47.2357,
                lon_deg: 39.7015,
                radius_deg: 0.05,
                kind: LocationKind::DecimalDegrees,
            }),
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rostov-on-Don".to_owned(),
            subtitle: "RU · City · 47.2357° N, 39.7015° E".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 47.2357,
                lon_deg: 39.7015,
                radius_deg: 0.18,
                max_height_m: Some(22_000.0),
                label: "Rostov-on-Don".to_owned(),
            },
        },
    ]
}

fn render_top_bar_with_omnibar(
    ui: &mut egui::Ui,
    viewport: egui::Vec2,
    state: &mut TopBarState,
    omnibar: OmnibarInputs<'_>,
) -> Vec<TopBarAction> {
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
    let (actions, _rect) = show_top_bar(
        ui.ctx(),
        vp_rect,
        TopBarInputs {
            adapter_label: "Test GPU",
            visible_source_count: 1,
            total_source_count: 1,
            raster_layer_count: 1,
            unavailable_layer_count: 0,
            layers_open: true,
            inspector_open: false,
            settings_open: false,
            help_open: false,
            recent_files: &[],
            bookmarks: &[],
            omnibar,
        },
        state,
    );
    actions
}

fn test_omnibar_inputs<'a>(
    suggestions: &'a [OmnibarSuggestion],
    online_enabled: bool,
    offline_mode: bool,
    online_status: &'a OnlineGeocodeStatus,
    geocoder_attribution: Option<&'a str>,
) -> OmnibarInputs<'a> {
    OmnibarInputs {
        suggestions,
        gazetteer_count: 7_342,
        online_enabled,
        offline_mode,
        online_status,
        geocoder_attribution,
    }
}

#[test]
fn floating_top_bar_is_non_wrapping_has_no_go_button_and_selects_suggestions() {
    let suggestions = sample_suggestions();
    let status = OnlineGeocodeStatus::Idle;

    for (label, viewport) in [("desktop", VIEWPORT_DESKTOP), ("narrow", VIEWPORT_NARROW)] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut state = TopBarState::default();
        state.omnibar = OmnibarUiState {
            query: "Rostov".to_owned(),
            popup_open: true,
            selected_index: 0,
            local_notice: None,
            ..OmnibarUiState::default()
        };

        let settled = harness.run_two_frames(|ui| {
            let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
            let (_, rect) = show_top_bar(
                ui.ctx(),
                vp_rect,
                TopBarInputs {
                    adapter_label: "Test GPU",
                    visible_source_count: 1,
                    total_source_count: 1,
                    raster_layer_count: 1,
                    unavailable_layer_count: 0,
                    layers_open: true,
                    inspector_open: false,
                    settings_open: false,
                    help_open: false,
                    recent_files: &[],
                    bookmarks: &[],
                    omnibar: OmnibarInputs {
                        suggestions: &suggestions,
                        gazetteer_count: 7_342,
                        online_enabled: false,
                        offline_mode: false,
                        online_status: &status,
                        geocoder_attribution: None,
                    },
                },
                &mut state,
            );
            rect
        });
        assert!(
            settled.value.height() <= 44.0,
            "{label}: floating Top Bar must stay strictly single-row (~38 pt), got height={}",
            settled.value.height()
        );
        assert!(
            find_text_rect(&settled.output.shapes, "Go").is_none(),
            "{label}: Omnibar must NOT render a redundant 'Go' button"
        );
        assert!(
            output_contains_text(&settled.output.shapes, "Place (offline)"),
            "{label}: expected Tier-4 offline gazetteer badge"
        );
        let row_rect =
            find_text_rect(&settled.output.shapes, "Rostov-on-Don").expect("Rostov-on-Don rect");
        assert_finite_panel_rect(row_rect, viewport);

        let (press, release) = harness.click_at(row_rect.center(), |ui| {
            render_top_bar_with_omnibar(
                ui,
                viewport,
                &mut state,
                test_omnibar_inputs(&suggestions, false, false, &status, None),
            )
        });
        let emitted: Vec<TopBarAction> = press.value.into_iter().chain(release.value).collect();
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                TopBarAction::Omnibar(OmnibarAction::SelectSuggestion(
                    OmnibarTarget::Coordinates { label, .. }
                )) if label == "Rostov-on-Don"
            )),
            "{label}: expected SelectSuggestion for Rostov-on-Don, got {emitted:?}"
        );
        assert!(!state.omnibar.popup_open);
    }
}

#[test]
fn omnibar_one_click_enable_online_search_and_enter_submit_gate_offline() {
    let empty: [OmnibarSuggestion; 0] = [];
    let status = OnlineGeocodeStatus::Idle;

    // 1. Online disabled: popup renders a crisp single-line action row
    //    ("Search worldwide with OpenStreetMap ↗") instead of a multi-line
    //    gazetteer wall of text, emitting EnableOnlineSearchAndSubmit(query).
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = TopBarState::default();
        state.omnibar.query = "Reykjavik".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(&empty, false, false, &status, None),
            )
        });
        assert!(
            output_contains_text(
                &settled.output.shapes,
                "Search worldwide with OpenStreetMap ↗"
            ),
            "empty local match with geocoder disabled must render crisp single-line OSM search row"
        );
        assert!(
            !output_contains_text(&settled.output.shapes, "Offline gazetteer covers"),
            "verbose multi-line offline gazetteer wall of text must be replaced"
        );

        let enable_action = harness.click_text("Search worldwide with OpenStreetMap ↗", |ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(&empty, false, false, &status, None),
            )
            .into_iter()
            .find(|a| {
                matches!(
                    a,
                    TopBarAction::Omnibar(OmnibarAction::EnableOnlineSearchAndSubmit(_))
                )
            })
        });
        assert!(matches!(
            enable_action,
            Some(TopBarAction::Omnibar(
                OmnibarAction::EnableOnlineSearchAndSubmit(q)
            )) if q == "Reykjavik"
        ));
    }

    // 2. Online enabled + Online: clicking "Search online" emits SubmitOnlineSearch.
    {
        let mut harness = HeadlessUiHarness::narrow();
        let mut state = TopBarState::default();
        state.omnibar.query = "Reykjavik".to_owned();
        state.omnibar.popup_open = true;

        let _ = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_NARROW,
                &mut state,
                test_omnibar_inputs(&empty, true, false, &status, None),
            )
        });
        let submit = harness.click_text("Search online:", |ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_NARROW,
                &mut state,
                test_omnibar_inputs(&empty, true, false, &status, None),
            )
            .into_iter()
            .find(|a| {
                matches!(
                    a,
                    TopBarAction::Omnibar(OmnibarAction::SubmitOnlineSearch(_))
                )
            })
        });
        assert!(matches!(
            submit,
            Some(TopBarAction::Omnibar(OmnibarAction::SubmitOnlineSearch(q))) if q == "Reykjavik"
        ));
    }

    // 3. Online enabled + Offline Mode: hard-blocked, never offers Search online button.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = TopBarState::default();
        state.omnibar.query = "Reykjavik".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(&empty, true, true, &status, None),
            )
        });
        assert!(!output_contains_text(
            &settled.output.shapes,
            "Search online:"
        ));
        assert!(output_contains_text(&settled.output.shapes, "Offline Mode"));
    }
}

#[test]
fn omnibar_duplicate_titles_escape_and_many_rows_behave_cleanly() {
    let status = OnlineGeocodeStatus::Idle;
    let dup_suggestions = vec![
        OmnibarSuggestion {
            tier: OmnibarTier::OnlineGeocode,
            title: "Springfield".to_owned(),
            subtitle: "Illinois, US · 39.7817° N, 89.6501° W".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 39.7817,
                lon_deg: -89.6501,
                radius_deg: 0.1,
                max_height_m: Some(22_000.0),
                label: "Springfield, Illinois, US".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OnlineGeocode,
            title: "Springfield".to_owned(),
            subtitle: "Massachusetts, US · 42.1015° N, 72.5898° W".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 42.1015,
                lon_deg: -72.5898,
                radius_deg: 0.1,
                max_height_m: Some(22_000.0),
                label: "Springfield, Massachusetts, US".to_owned(),
            },
        },
    ];

    // Duplicate-title distinct rows + OSM ODbL attribution.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = TopBarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(
                    &dup_suggestions,
                    true,
                    false,
                    &status,
                    Some("Results via Nominatim · © OpenStreetMap contributors (ODbL)"),
                ),
            )
        });
        assert!(output_contains_text(
            &settled.output.shapes,
            "Results via Nominatim · © OpenStreetMap contributors (ODbL)"
        ));
        let second_rect = find_text_rect(&settled.output.shapes, "Massachusetts, US")
            .expect("second duplicate-title row rect");
        let (press, release) = harness.click_at(second_rect.center(), |ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(
                    &dup_suggestions,
                    true,
                    false,
                    &status,
                    Some("Results via Nominatim · © OpenStreetMap contributors (ODbL)"),
                ),
            )
        });
        let emitted: Vec<TopBarAction> = press.value.into_iter().chain(release.value).collect();
        assert!(emitted.iter().any(|a| matches!(
            a,
            TopBarAction::Omnibar(OmnibarAction::SelectSuggestion(
                OmnibarTarget::Coordinates { label, .. }
            )) if label == "Springfield, Massachusetts, US"
        )));
    }

    // Pressing Escape closes the open Omnibar dropdown.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = TopBarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;

        let _ = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_DESKTOP,
                &mut state,
                test_omnibar_inputs(&dup_suggestions, true, false, &status, None),
            )
        });
        let escape_frame = harness.run_frame(
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            |ui| {
                render_top_bar_with_omnibar(
                    ui,
                    VIEWPORT_DESKTOP,
                    &mut state,
                    test_omnibar_inputs(&dup_suggestions, true, false, &status, None),
                )
            },
        );
        assert!(!state.omnibar.popup_open);
        assert!(
            state.omnibar.query.is_empty(),
            "Escape dismissal must clear stale Omnibar query text, got {:?}",
            state.omnibar.query
        );
        assert!(
            escape_frame
                .value
                .iter()
                .any(|a| matches!(a, TopBarAction::Omnibar(OmnibarAction::Clear))),
            "Escape dismissal must emit OmnibarAction::Clear"
        );
    }

    // Long 16-row dropdown stays bounded inside narrow 900x700 viewport.
    {
        let many: Vec<OmnibarSuggestion> = (0..16)
            .map(|i| OmnibarSuggestion {
                tier: OmnibarTier::OfflineGazetteer,
                title: format!("Place {i:02}"),
                subtitle: format!("Region {i:02} · 10.0000° N, 20.0000° E"),
                target: OmnibarTarget::Coordinates {
                    lat_deg: 10.0,
                    lon_deg: 20.0,
                    radius_deg: 0.1,
                    max_height_m: Some(22_000.0),
                    label: format!("Place {i:02}"),
                },
            })
            .collect();
        let mut harness = HeadlessUiHarness::narrow();
        let mut state = TopBarState::default();
        state.omnibar.query = "Place".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_top_bar_with_omnibar(
                ui,
                VIEWPORT_NARROW,
                &mut state,
                test_omnibar_inputs(&many, true, false, &status, None),
            )
        });
        let first_rect = find_text_rect(&settled.output.shapes, "Place 00").expect("Place 00 rect");
        assert_finite_panel_rect(first_rect, VIEWPORT_NARROW);
        let footer_rect =
            find_text_rect(&settled.output.shapes, "Search online:").expect("footer button rect");
        assert_finite_panel_rect(footer_rect, VIEWPORT_NARROW);
        assert!(footer_rect.bottom() <= VIEWPORT_NARROW.y);
    }
}

#[test]
fn top_bar_omnibar_and_right_zone_never_overlap_at_1024_with_missing_badge_or_900() {
    let status = OnlineGeocodeStatus::Idle;
    let empty: [OmnibarSuggestion; 0] = [];

    for (label, viewport, unavailable_count) in [
        ("1024x700 with missing badge", egui::vec2(1024.0, 700.0), 1),
        ("900x700 without missing badge", egui::vec2(900.0, 700.0), 0),
        ("900x700 with missing badge", egui::vec2(900.0, 700.0), 1),
    ] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut state = TopBarState::default();
        let settled = harness.run_two_frames(|ui| {
            let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, viewport);
            let (_, rect) = show_top_bar(
                ui.ctx(),
                vp_rect,
                TopBarInputs {
                    adapter_label: "Test GPU",
                    visible_source_count: 2,
                    total_source_count: 2,
                    raster_layer_count: 2,
                    unavailable_layer_count: unavailable_count,
                    layers_open: true,
                    inspector_open: false,
                    settings_open: false,
                    help_open: false,
                    recent_files: &[],
                    bookmarks: &[],
                    omnibar: test_omnibar_inputs(&empty, false, false, &status, None),
                },
                &mut state,
            );
            rect
        });

        assert!(
            settled.value.height() <= 44.0,
            "{label}: top bar must stay single-row, got height={}",
            settled.value.height()
        );
        let omnibar_rect = state.last_omnibar_rect.expect("omnibar input well rect");
        let layers_rect =
            find_text_rect(&settled.output.shapes, "Layers (2)").expect("Layers (2) label rect");
        assert!(
            omnibar_rect.right() < layers_rect.left(),
            "{label}: Omnibar right ({:.1}) must stay strictly left of Layers chip ({:.1})",
            omnibar_rect.right(),
            layers_rect.left()
        );
        if unavailable_count > 0 {
            let missing_rect =
                find_text_rect(&settled.output.shapes, "1 missing").expect("1 missing badge rect");
            assert!(
                omnibar_rect.right() < missing_rect.left(),
                "{label}: Omnibar right ({:.1}) must stay strictly left of missing badge ({:.1})",
                omnibar_rect.right(),
                missing_rect.left()
            );
        }
    }
}

#[test]
fn settings_general_tab_renders_opt_in_online_geocoder_controls_at_both_viewports() {
    let settings = AppSettings::default();
    let disk_status = DiskCacheStatus::default();

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut win_state = SettingsWindowState::new(&settings);
        win_state.open_tab(&settings, SettingsTab::GeneralNetwork);

        let settled = harness.run_two_frames(|ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut win_state)
        });
        assert!(output_contains_text(
            &settled.output.shapes,
            "Online Place Search (Opt-In)"
        ));
        assert!(output_contains_text(
            &settled.output.shapes,
            "© OpenStreetMap contributors (ODbL)"
        ));
    }
}

#[test]
fn top_bar_omits_map_menu_shows_layers_visible_total_badge_and_bookmarks_popover() {
    assert_eq!(format_layers_badge(0, 0), "Layers");
    assert_eq!(format_layers_badge(3, 3), "Layers (3)");
    assert_eq!(format_layers_badge(1, 3), "Layers (1/3)");
    assert_eq!(format_layers_badge(0, 3), "Layers (0/3)");

    let status = OnlineGeocodeStatus::Idle;
    let empty: [OmnibarSuggestion; 0] = [];
    let bookmarks = vec![CameraBookmark {
        name: "Matterhorn".to_owned(),
        pose: SavedCameraPose {
            lat_deg: 45.9763,
            lon_deg: 7.6586,
            height_m: 14_000.0,
            heading_deg: 0.0,
        },
    }];

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TopBarState::default();
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    let run = |ui: &mut egui::Ui, state: &mut TopBarState, bms: &[CameraBookmark]| {
        show_top_bar(
            ui.ctx(),
            vp_rect,
            TopBarInputs {
                adapter_label: "Test GPU",
                visible_source_count: 1,
                total_source_count: 3,
                raster_layer_count: 3,
                unavailable_layer_count: 0,
                layers_open: true,
                inspector_open: false,
                settings_open: false,
                help_open: false,
                recent_files: &[],
                bookmarks: bms,
                omnibar: test_omnibar_inputs(&empty, false, false, &status, None),
            },
            state,
        )
        .0
    };

    // 1. Top bar renders "Layers (1/3)", NO "Map ▾", and "★" bookmarks button.
    let settled = harness.run_two_frames(|ui| run(ui, &mut state, &bookmarks));
    assert!(output_contains_text(&settled.output.shapes, "Layers (1/3)"));
    assert!(
        !output_contains_text(&settled.output.shapes, "Map ▾"),
        "Map ▾ menu must be removed from Top Bar"
    );
    assert!(output_contains_text(&settled.output.shapes, "★"));

    // 2. Clicking "★" opens CAMERA BOOKMARKS popover and clicking "Matterhorn" emits GoToBookmark.
    let _ = harness.click_text("★", |ui| {
        let _ = run(ui, &mut state, &bookmarks);
        Option::<()>::None
    });
    let pop = harness.run_frame(Vec::new(), |ui| run(ui, &mut state, &bookmarks));
    assert!(output_contains_text(&pop.output.shapes, "CAMERA BOOKMARKS"));
    assert!(output_contains_text(&pop.output.shapes, "Matterhorn"));
    // Compact coordinates + altitude subtitle appears underneath each saved Bookmark name.
    assert!(
        output_contains_text(&pop.output.shapes, "45.98° N, 7.66° E · 14.0 km"),
        "Bookmark popover must render compact lat/lon · altitude subtitle"
    );

    // 2-step delete confirmation: clicking × shows "Delete?" without immediately deleting.
    let first_del = harness.click_text("×", |ui| {
        run(ui, &mut state, &bookmarks)
            .into_iter()
            .find(|a| matches!(a, TopBarAction::DeleteBookmark(_)))
    });
    assert!(
        first_del.is_none(),
        "first click on × must ask confirmation instead of deleting immediately"
    );
    let confirm_del = harness.click_text("Delete?", |ui| {
        run(ui, &mut state, &bookmarks)
            .into_iter()
            .find(|a| matches!(a, TopBarAction::DeleteBookmark(_)))
    });
    assert!(matches!(confirm_del, Some(TopBarAction::DeleteBookmark(0))));

    let jump = harness.click_text("Matterhorn", |ui| {
        run(ui, &mut state, &bookmarks)
            .into_iter()
            .find(|a| matches!(a, TopBarAction::GoToBookmark(_)))
    });
    assert!(matches!(
        jump,
        Some(TopBarAction::GoToBookmark(bm)) if bm.name == "Matterhorn"
    ));
}

#[test]
fn bookmarks_popover_stays_fixed_width_even_with_long_typed_input_and_long_labels() {
    let status = OnlineGeocodeStatus::Idle;
    let empty: [OmnibarSuggestion; 0] = [];
    let long_bookmarks = vec![CameraBookmark {
        name: "SuperLongAgriculturalParcelAndWatershedMonitoringStationName_2026_RegionA_Sector42_ExtraSuffix"
            .to_owned(),
        pose: SavedCameraPose {
            lat_deg: 42.036,
            lon_deg: -93.628,
            height_m: 22_000.0,
            heading_deg: 0.0,
        },
    }];

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TopBarState::default();
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    let run = |ui: &mut egui::Ui, state: &mut TopBarState| {
        show_top_bar(
            ui.ctx(),
            vp_rect,
            TopBarInputs {
                adapter_label: "Test GPU",
                visible_source_count: 1,
                total_source_count: 1,
                raster_layer_count: 1,
                unavailable_layer_count: 0,
                layers_open: false,
                inspector_open: false,
                settings_open: false,
                help_open: false,
                recent_files: &[],
                bookmarks: &long_bookmarks,
                omnibar: test_omnibar_inputs(&empty, false, false, &status, None),
            },
            state,
        )
    };

    let _ = harness.run_two_frames(|ui| run(ui, &mut state));
    let _ = harness.click_text("★", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });

    // Type a very long bookmark name and run 8 frames to catch any feedback-loop horizontal drift.
    state.set_bookmark_name_for_test(
        "ExtremelyLongTypedCameraBookmarkNameThatWouldPreviouslyExplodeThePopoverOffScreen1234567890",
    );
    for _ in 0..8 {
        let _ = harness.run_frame(Vec::new(), |ui| run(ui, &mut state));
    }
    let popup_rect = state
        .last_bookmarks_popup_rect
        .expect("bookmarks popup must be open");
    assert!(
        popup_rect.width() <= 320.0,
        "bookmarks popover width must stay bounded <= 320 pt, got {:.1} ({popup_rect:?})",
        popup_rect.width()
    );
    assert!(
        popup_rect.left() >= 0.0 && popup_rect.right() <= VIEWPORT_DESKTOP.x,
        "bookmarks popover must stay inside viewport: {popup_rect:?}"
    );
}

#[test]
fn file_menu_displays_new_workspace_shortcut_hints_and_emits_actions() {
    let empty = Vec::new();
    let status = OnlineGeocodeStatus::default();
    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TopBarState::default();
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    let run = |ui: &mut egui::Ui, state: &mut TopBarState| {
        show_top_bar(
            ui.ctx(),
            vp_rect,
            TopBarInputs {
                adapter_label: "Test GPU",
                visible_source_count: 1,
                total_source_count: 1,
                raster_layer_count: 1,
                unavailable_layer_count: 0,
                layers_open: false,
                inspector_open: false,
                settings_open: false,
                help_open: false,
                recent_files: &[],
                bookmarks: &[],
                omnibar: test_omnibar_inputs(&empty, false, false, &status, None),
            },
            state,
        )
    };

    let _ = harness.run_two_frames(|ui| run(ui, &mut state));
    let _ = harness.click_text("File ▾", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let menu_frame = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(
        &menu_frame.output.shapes,
        "New Workspace"
    ));
    assert!(output_contains_text(&menu_frame.output.shapes, "Ctrl+O"));
    assert!(output_contains_text(&menu_frame.output.shapes, "Ctrl+S"));
    assert!(output_contains_text(&menu_frame.output.shapes, "Ctrl+Q"));
    assert!(output_contains_text(&menu_frame.output.shapes, "Quit"));

    let clicked = harness.click_text("New Workspace", |ui| {
        run(ui, &mut state).0.into_iter().next()
    });
    assert!(matches!(clicked, Some(TopBarAction::NewWorkspace)));
}

#[test]
fn omnibar_dropdown_expands_cleanly_from_empty_frame1_to_five_rows_on_frame2() {
    let status = OnlineGeocodeStatus::Idle;
    let empty: [OmnibarSuggestion; 0] = [];
    let five_items = vec![
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rostov-on-Don".to_owned(),
            subtitle: "Rostov-na-Donu · RU · 47.24° N, 39.71° E".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 47.2357,
                lon_deg: 39.7015,
                radius_deg: 0.18,
                max_height_m: Some(22_000.0),
                label: "Rostov-on-Don".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rostov".to_owned(),
            subtitle: "Rostov Veliky · RU · 57.19° N, 39.41° E".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 57.1914,
                lon_deg: 39.4139,
                radius_deg: 0.12,
                max_height_m: Some(22_000.0),
                label: "Rostov".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rostock".to_owned(),
            subtitle: "DE · City · 54.09° N, 12.14° E".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 54.0924,
                lon_deg: 12.1400,
                radius_deg: 0.12,
                max_height_m: Some(22_000.0),
                label: "Rostock".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rosthern".to_owned(),
            subtitle: "CA · Town · 52.67° N, 106.33° W".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 52.6667,
                lon_deg: -106.3333,
                radius_deg: 0.1,
                max_height_m: Some(22_000.0),
                label: "Rosthern".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Roscommon".to_owned(),
            subtitle: "IE · Town · 53.63° N, 8.19° W".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 53.6333,
                lon_deg: -8.1833,
                radius_deg: 0.1,
                max_height_m: Some(22_000.0),
                label: "Roscommon".to_owned(),
            },
        },
    ];

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TopBarState::default();
    state.omnibar.query = "Rostov".to_owned();
    state.omnibar.popup_open = true;

    // Frame 1: popup opens with 0 suggestions (compact empty height).
    let _ = harness.run_frame(Vec::new(), |ui| {
        render_top_bar_with_omnibar(
            ui,
            VIEWPORT_DESKTOP,
            &mut state,
            test_omnibar_inputs(&empty, false, false, &status, None),
        )
    });
    let frame1_rect = state
        .omnibar
        .last_popup_rect
        .expect("Frame 1 popup rect must exist");
    assert!(
        frame1_rect.height() < 120.0,
        "Frame 1 empty popup should start compact, got {:?}",
        frame1_rect.size()
    );

    // Frame 2: 5 suggestions arrive immediately -> dropdown must expand to full
    // 5-row height (>= 200 pt), NEVER ratcheting down to egui's 64 pt floor,
    // and both full 2-line "Rostov" rows (including E hemisphere) stay visible!
    let frame2 = harness.run_frame(Vec::new(), |ui| {
        render_top_bar_with_omnibar(
            ui,
            VIEWPORT_DESKTOP,
            &mut state,
            test_omnibar_inputs(&five_items, false, false, &status, None),
        )
    });
    let dropdown_rect = state
        .omnibar
        .last_popup_rect
        .expect("Frame 2 popup rect must exist");
    assert!(
        dropdown_rect.height() >= 200.0,
        "Frame 2 dropdown must expand cleanly for 5 two-line rows (>= 200 pt), got {:.1} pt ({dropdown_rect:?})",
        dropdown_rect.height()
    );
    let sub1 = find_text_rect(
        &frame2.output.shapes,
        "Rostov-na-Donu · RU · 47.24° N, 39.71° E",
    )
    .expect("first Rostov full subtitle with E must be visible");
    let sub2 = find_text_rect(
        &frame2.output.shapes,
        "Rostov Veliky · RU · 57.19° N, 39.41° E",
    )
    .expect("second Rostov full subtitle with E must be visible");
    assert!(
        sub1.bottom() <= dropdown_rect.bottom() && sub2.bottom() <= dropdown_rect.bottom(),
        "both Rostov subtitles ({sub1:?}, {sub2:?}) must fit inside dropdown ({dropdown_rect:?})"
    );
    assert!(
        output_contains_text(&frame2.output.shapes, "Roscommon"),
        "5th suggestion row must also be visible without premature vertical clipping"
    );
}

#[test]
fn bookmark_inline_rename_autofocuses_escape_keeps_popover_open_and_close_clears_stale_state() {
    let status = OnlineGeocodeStatus::Idle;
    let empty: [OmnibarSuggestion; 0] = [];
    let bookmarks = vec![CameraBookmark {
        name: "Matterhorn".to_owned(),
        pose: SavedCameraPose {
            lat_deg: 45.9766,
            lon_deg: 7.6585,
            height_m: 14_000.0,
            heading_deg: 0.0,
        },
    }];

    let mut harness = HeadlessUiHarness::desktop();
    let mut state = TopBarState::default();
    let vp_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT_DESKTOP);

    let run = |ui: &mut egui::Ui, state: &mut TopBarState| {
        show_top_bar(
            ui.ctx(),
            vp_rect,
            TopBarInputs {
                adapter_label: "Test GPU",
                visible_source_count: 1,
                total_source_count: 1,
                raster_layer_count: 1,
                unavailable_layer_count: 0,
                layers_open: false,
                inspector_open: false,
                settings_open: false,
                help_open: false,
                recent_files: &[],
                bookmarks: &bookmarks,
                omnibar: test_omnibar_inputs(&empty, false, false, &status, None),
            },
            state,
        )
        .0
    };

    let has_exact_text = |shapes: &[egui::epaint::ClippedShape], exact: &str| -> bool {
        fn visit(shape: &egui::Shape, exact: &str) -> bool {
            match shape {
                egui::Shape::Text(t) => t.galley.text().trim() == exact,
                egui::Shape::Vec(children) => children.iter().any(|c| visit(c, exact)),
                _ => false,
            }
        }
        shapes.iter().any(|cs| visit(&cs.shape, exact))
    };

    // 1. Open Bookmarks popover via "★".
    let _ = harness.run_two_frames(|ui| run(ui, &mut state));
    let _ = harness.click_text("★", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let opened = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(
        &opened.output.shapes,
        "CAMERA BOOKMARKS"
    ));
    assert!(state.last_bookmarks_popup_rect.is_some());

    // 2. Clicking "✎" mounts inline rename TextEdit and auto-focuses it so typed
    //    text appends directly without clicking inside the TextEdit.
    let _ = harness.click_text("✎", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    // Settle mount + focus grant across two frames, then type text directly.
    let _ = harness.run_two_frames(|ui| run(ui, &mut state));
    let typed = harness.run_frame(vec![egui::Event::Text(" Peak".to_owned())], |ui| {
        run(ui, &mut state)
    });
    assert!(
        output_contains_text(&typed.output.shapes, "Matterhorn Peak"),
        "clicking ✎ must auto-focus the inline rename TextEdit so typing works immediately"
    );
    assert!(has_exact_text(&typed.output.shapes, "OK"));
    assert!(!has_exact_text(&typed.output.shapes, "✎"));

    // 3. Pressing Escape cancels ONLY the inline rename without closing the Bookmarks popover.
    let esc_event = egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let after_esc = harness.run_frame(vec![esc_event.clone()], |ui| run(ui, &mut state));
    assert!(
        !after_esc
            .value
            .iter()
            .any(|a| matches!(a, TopBarAction::RenameBookmark(..))),
        "Escape during rename must not emit RenameBookmark"
    );
    let settled_after_esc = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(
        state.last_bookmarks_popup_rect.is_some()
            && output_contains_text(&settled_after_esc.output.shapes, "CAMERA BOOKMARKS"),
        "Escape during inline rename must keep the Bookmarks popover open"
    );
    assert!(
        !has_exact_text(&settled_after_esc.output.shapes, "OK")
            && !output_contains_text(&settled_after_esc.output.shapes, "Matterhorn Peak"),
        "Escape must exit inline rename mode"
    );
    assert!(has_exact_text(&settled_after_esc.output.shapes, "✎"));

    // 4. Pressing Escape while delete confirmation is armed cancels ONLY delete confirmation.
    let _ = harness.click_text("×", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let armed = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(&armed.output.shapes, "Delete?"));
    let _ = harness.run_frame(vec![esc_event.clone()], |ui| run(ui, &mut state));
    let after_del_esc = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(
        state.last_bookmarks_popup_rect.is_some()
            && output_contains_text(&after_del_esc.output.shapes, "CAMERA BOOKMARKS"),
        "Escape during delete confirm must keep the Bookmarks popover open"
    );
    assert!(!output_contains_text(
        &after_del_esc.output.shapes,
        "Delete?"
    ));

    // 5. Closing the popover while rename or delete confirmation is active clears stale state.
    let _ = harness.click_text("✎", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let rename_open = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(has_exact_text(&rename_open.output.shapes, "OK"));
    // Click outside the popover to dismiss it.
    let _ = harness.click_at(egui::pos2(40.0, 400.0), |ui| run(ui, &mut state));
    let closed = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(state.last_bookmarks_popup_rect.is_none());
    assert!(!output_contains_text(
        &closed.output.shapes,
        "CAMERA BOOKMARKS"
    ));

    // Re-open via "★": inline rename must be cleared (no stale "OK" button).
    let _ = harness.click_text("★", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let reopened = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(
        &reopened.output.shapes,
        "CAMERA BOOKMARKS"
    ));
    assert!(
        !has_exact_text(&reopened.output.shapes, "OK")
            && has_exact_text(&reopened.output.shapes, "✎"),
        "closing bookmarks popover must clear stale inline rename state"
    );

    // Same stale-reset check for armed delete confirmation via outside click.
    let _ = harness.click_text("×", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let del_armed = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(&del_armed.output.shapes, "Delete?"));
    let _ = harness.click_at(egui::pos2(40.0, 400.0), |ui| run(ui, &mut state));
    let _ = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(state.last_bookmarks_popup_rect.is_none());
    let _ = harness.click_text("★", |ui| {
        let _ = run(ui, &mut state);
        Option::<()>::None
    });
    let reopened_after_del = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(output_contains_text(
        &reopened_after_del.output.shapes,
        "CAMERA BOOKMARKS"
    ));
    assert!(
        !output_contains_text(&reopened_after_del.output.shapes, "Delete?"),
        "closing bookmarks popover must clear stale delete confirmation state"
    );

    // 6. Pressing Escape with no active inline edit/confirm closes the Bookmarks popover.
    let _ = harness.run_frame(vec![esc_event], |ui| run(ui, &mut state));
    let final_closed = harness.run_two_frames(|ui| run(ui, &mut state));
    assert!(state.last_bookmarks_popup_rect.is_none());
    assert!(!output_contains_text(
        &final_closed.output.shapes,
        "CAMERA BOOKMARKS"
    ));
}
