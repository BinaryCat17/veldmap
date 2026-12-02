//! Headless `egui::Context::run_ui` smoke & action tests for the 5-Tier
//! Local-First Omnibar, top toolbar, and Settings Online Geocoder controls at
//! both desktop (`1440×900`) and narrow (`900×700`) viewports.
//!
//! Strictly `ui_forbidden`-compliant: consumes only presentation-only DTOs.

use eframe::egui;
use veldmap_core::geo::{LocationKind, ParsedLocation};

use crate::basemap::BasemapStatusSnapshot;
use crate::omnibar::types::{OmnibarSuggestion, OmnibarTarget, OmnibarTier, OnlineGeocodeStatus};
use crate::storage::DiskCacheStatus;
use crate::storage::settings::{AppSettings, BasemapSelection};
use crate::ui::settings::{SettingsTab, SettingsWindowState, show_settings_window};
use crate::ui::test_harness::{
    HeadlessUiHarness, VIEWPORT_DESKTOP, VIEWPORT_NARROW, assert_finite_panel_rect, find_text_rect,
    output_contains_text,
};
use crate::ui::toolbar::{ToolbarAction, ToolbarInputs, ToolbarState, show_top_toolbar};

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
            tier: OmnibarTier::Site,
            title: "Agronomy Starter".to_owned(),
            subtitle: "Starter · Field NDVI".to_owned(),
            target: OmnibarTarget::StarterSite {
                id: "starter_agronomy".to_owned(),
            },
        },
        OmnibarSuggestion {
            tier: OmnibarTier::OfflineGazetteer,
            title: "Rostov-on-Don".to_owned(),
            subtitle: "RU · City · 47.2357° N, 39.7015° E".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 47.2357,
                lon_deg: 39.7015,
                radius_deg: 0.18,
                label: "Rostov-on-Don".to_owned(),
            },
        },
    ]
}

fn render_toolbar_with_omnibar(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    suggestions: &[OmnibarSuggestion],
    online_enabled: bool,
    offline_mode: bool,
    online_status: &OnlineGeocodeStatus,
    geocoder_attribution: Option<&str>,
) -> Vec<ToolbarAction> {
    let basemap_status = BasemapStatusSnapshot::default();
    show_top_toolbar(
        ui,
        ToolbarInputs {
            active_basemap: BasemapSelection::BundledBlueMarble,
            custom_xyz_configured: false,
            show_graticule: true,
            basemap_status: &basemap_status,
            adapter_label: "Test GPU",
            layer_count: 1,
            raster_layer_count: 1,
            unavailable_layer_count: 0,
            sidebar_open: true,
            active_eo_tool: None,
            help_open: false,
            measure_active: false,
            edit_active: false,
            has_unsaved_edits: false,
            swipe_active: false,
            analytics_open: false,
            recent_files: &[],
            bookmarks: &[],
            omnibar: OmnibarInputs {
                suggestions,
                gazetteer_count: 7_342,
                online_enabled,
                offline_mode,
                online_status,
                geocoder_attribution,
            },
        },
        state,
    )
}

#[test]
fn omnibar_toolbar_and_dropdown_render_cleanly_and_select_at_desktop_and_narrow() {
    let suggestions = sample_suggestions();
    let status = OnlineGeocodeStatus::Idle;

    for (label, viewport) in [("desktop", VIEWPORT_DESKTOP), ("narrow", VIEWPORT_NARROW)] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut state = ToolbarState::default();
        state.omnibar = OmnibarUiState {
            query: "Rostov".to_owned(),
            popup_open: true,
            selected_index: 0,
            local_notice: None,
            ..OmnibarUiState::default()
        };

        let settled = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(ui, &mut state, &suggestions, false, false, &status, None)
        });
        assert!(
            output_contains_text(&settled.output.shapes, "Place (offline)"),
            "{label}: expected Tier-4 offline gazetteer badge 'Place (offline)'"
        );
        let row_rect =
            find_text_rect(&settled.output.shapes, "Rostov-on-Don").expect("Rostov-on-Don rect");
        assert_finite_panel_rect(row_rect, viewport);

        // Synthetic click on the dropdown suggestion emits SelectSuggestion and closes popup.
        let (press, release) = harness.click_at(row_rect.center(), |ui| {
            render_toolbar_with_omnibar(ui, &mut state, &suggestions, false, false, &status, None)
        });
        let emitted: Vec<ToolbarAction> = press.value.into_iter().chain(release.value).collect();
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                ToolbarAction::Omnibar(OmnibarAction::SelectSuggestion(
                    OmnibarTarget::Coordinates { label, .. }
                )) if label == "Rostov-on-Don"
            )),
            "{label}: expected SelectSuggestion for Rostov-on-Don, got {emitted:?}"
        );
        assert!(
            !state.omnibar.popup_open,
            "{label}: selecting a suggestion must close the dropdown"
        );
    }
}

fn click_go_with_empty_local_match(
    mut harness: HeadlessUiHarness,
    online_enabled: bool,
    offline_mode: bool,
) -> (HeadlessUiHarness, ToolbarState, Vec<ToolbarAction>) {
    let empty: [OmnibarSuggestion; 0] = [];
    let status = OnlineGeocodeStatus::Idle;
    let mut state = ToolbarState::default();
    state.omnibar.query = "Reykjavik".to_owned();
    state.omnibar.popup_open = true;

    let settled = harness.run_two_frames(|ui| {
        render_toolbar_with_omnibar(
            ui,
            &mut state,
            &empty,
            online_enabled,
            offline_mode,
            &status,
            None,
        )
    });
    assert!(
        output_contains_text(&settled.output.shapes, "7,342 world places"),
        "empty local match must disclose dynamic offline gazetteer count"
    );
    let go_rect = find_text_rect(&settled.output.shapes, "Go").expect("Go button rect");
    let (press, release) = harness.click_at(go_rect.center(), |ui| {
        render_toolbar_with_omnibar(
            ui,
            &mut state,
            &empty,
            online_enabled,
            offline_mode,
            &status,
            None,
        )
    });
    let emitted: Vec<ToolbarAction> = press.value.into_iter().chain(release.value).collect();
    (harness, state, emitted)
}

#[test]
fn omnibar_enter_only_online_geocoder_gates_disabled_offline_and_enabled_paths() {
    let empty: [OmnibarSuggestion; 0] = [];
    let status = OnlineGeocodeStatus::Idle;

    // 1. Online disabled: clicking "Go" with no local match NEVER emits SubmitOnlineSearch,
    //    and offers "Enable Online Geocoder…".
    let (mut harness, mut state, emitted) =
        click_go_with_empty_local_match(HeadlessUiHarness::desktop(), false, false);
    assert!(
        !emitted.iter().any(|a| matches!(
            a,
            ToolbarAction::Omnibar(OmnibarAction::SubmitOnlineSearch(_))
        )),
        "disabled geocoder must never emit SubmitOnlineSearch"
    );
    let enable_action = harness.click_text("Enable Online Geocoder…", |ui| {
        render_toolbar_with_omnibar(ui, &mut state, &empty, false, false, &status, None)
            .into_iter()
            .find(|a| {
                matches!(
                    a,
                    ToolbarAction::Omnibar(OmnibarAction::Workspace(
                        crate::ui::WorkspaceCommand::OpenSettings(SettingsTab::StacCloud)
                    ))
                )
            })
    });
    assert!(matches!(
        enable_action,
        Some(ToolbarAction::Omnibar(OmnibarAction::Workspace(
            crate::ui::WorkspaceCommand::OpenSettings(SettingsTab::StacCloud)
        )))
    ));

    // 2. Online enabled + Offline Mode: hard-blocked, never emits SubmitOnlineSearch.
    let (_, _, offline_emitted) =
        click_go_with_empty_local_match(HeadlessUiHarness::desktop(), true, true);
    assert!(
        !offline_emitted.iter().any(|a| matches!(
            a,
            ToolbarAction::Omnibar(OmnibarAction::SubmitOnlineSearch(_))
        )),
        "Offline Mode must never emit SubmitOnlineSearch"
    );

    // 3. Online enabled + Online: clicking "Go" with no local match emits SubmitOnlineSearch.
    let (_, _, online_emitted) =
        click_go_with_empty_local_match(HeadlessUiHarness::narrow(), true, false);
    assert!(
        online_emitted.iter().any(|a| matches!(
            a,
            ToolbarAction::Omnibar(OmnibarAction::SubmitOnlineSearch(q)) if q == "Reykjavik"
        )),
        "expected SubmitOnlineSearch for Reykjavik, got {online_emitted:?}"
    );
}

#[test]
fn omnibar_duplicate_titles_escape_and_many_rows_behave_cleanly() {
    let status = OnlineGeocodeStatus::Idle;

    // 1. Two suggestions sharing `(title, tier)` must have distinct widget IDs
    //    so clicking the second row selects the second target (not row 0).
    let dup_suggestions = vec![
        OmnibarSuggestion {
            tier: OmnibarTier::OnlineGeocode,
            title: "Springfield".to_owned(),
            subtitle: "Illinois, US · 39.7817° N, 89.6501° W".to_owned(),
            target: OmnibarTarget::Coordinates {
                lat_deg: 39.7817,
                lon_deg: -89.6501,
                radius_deg: 0.1,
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
                label: "Springfield, Massachusetts, US".to_owned(),
            },
        },
    ];
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = ToolbarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                Some("Results via Nominatim · © OpenStreetMap contributors (ODbL)"),
            )
        });
        assert!(
            output_contains_text(
                &settled.output.shapes,
                "Results via Nominatim · © OpenStreetMap contributors (ODbL)"
            ),
            "Tier-5 Nominatim results must display mandatory OSM ODbL attribution"
        );
        let second_rect = find_text_rect(&settled.output.shapes, "Massachusetts, US")
            .expect("second duplicate-title row rect");
        let (press, release) = harness.click_at(second_rect.center(), |ui| {
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                Some("Results via Nominatim · © OpenStreetMap contributors (ODbL)"),
            )
        });
        let emitted: Vec<ToolbarAction> = press.value.into_iter().chain(release.value).collect();
        assert!(
            emitted.iter().any(|a| matches!(
                a,
                ToolbarAction::Omnibar(OmnibarAction::SelectSuggestion(
                    OmnibarTarget::Coordinates { label, .. }
                )) if label == "Springfield, Massachusetts, US"
            )),
            "expected click on second duplicate row to select Massachusetts, got {emitted:?}"
        );
    }

    // 1b. Custom geocoder endpoint displays `"Results via <host>"`, while
    //     local-only suggestions suppress Tier-5 attribution.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = ToolbarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                Some("Results via geo.example.org"),
            )
        });
        assert!(
            output_contains_text(&settled.output.shapes, "Results via geo.example.org"),
            "custom Tier-5 endpoint must display host attribution"
        );

        let local_only = sample_suggestions();
        let settled_local = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &local_only,
                true,
                false,
                &status,
                Some("Results via Nominatim · © OpenStreetMap contributors (ODbL)"),
            )
        });
        assert!(
            !output_contains_text(&settled_local.output.shapes, "Results via Nominatim"),
            "Tier-5 attribution must only appear when OnlineGeocode results are visible"
        );
    }

    // 2. Pressing Escape closes the open Omnibar dropdown even after TextEdit
    //    loses focus in `Memory::begin_pass`.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = ToolbarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;

        let _ = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                None,
            )
        });
        let _ = harness.run_frame(
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            |ui| {
                render_toolbar_with_omnibar(
                    ui,
                    &mut state,
                    &dup_suggestions,
                    true,
                    false,
                    &status,
                    None,
                )
            },
        );
        assert!(
            !state.omnibar.popup_open,
            "Escape must close the Omnibar dropdown"
        );
    }

    // 2b. Pressing Escape while an egui::Popup is open (or with modifiers held)
    //     must NOT close the Omnibar dropdown.
    {
        let mut harness = HeadlessUiHarness::desktop();
        let mut state = ToolbarState::default();
        state.omnibar.query = "Springfield".to_owned();
        state.omnibar.popup_open = true;
        let popup_id = egui::Id::unique("omnibar_test_blocking_popup");

        let _ = harness.run_frame(Vec::new(), |ui| {
            egui::Popup::open_id(ui.ctx(), popup_id);
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                None,
            )
        });
        let _ = harness.run_frame(
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            |ui| {
                render_toolbar_with_omnibar(
                    ui,
                    &mut state,
                    &dup_suggestions,
                    true,
                    false,
                    &status,
                    None,
                )
            },
        );
        assert!(
            state.omnibar.popup_open,
            "Omnibar dropdown must remain open when an egui::Popup is open on Escape"
        );

        // Close the egui::Popup, then verify modified Shift+Escape also leaves omnibar open.
        let _ = harness.run_frame(Vec::new(), |ui| {
            egui::Popup::close_id(ui.ctx(), popup_id);
            render_toolbar_with_omnibar(
                ui,
                &mut state,
                &dup_suggestions,
                true,
                false,
                &status,
                None,
            )
        });
        let _ = harness.run_frame(
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
            |ui| {
                render_toolbar_with_omnibar(
                    ui,
                    &mut state,
                    &dup_suggestions,
                    true,
                    false,
                    &status,
                    None,
                )
            },
        );
        assert!(
            state.omnibar.popup_open,
            "Shift+Escape must not dismiss the Omnibar dropdown"
        );
    }

    // 3. Long 16-row dropdown stays bounded inside the narrow 900x700 viewport.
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
                    label: format!("Place {i:02}"),
                },
            })
            .collect();
        let mut harness = HeadlessUiHarness::narrow();
        let mut state = ToolbarState::default();
        state.omnibar.query = "Place".to_owned();
        state.omnibar.popup_open = true;

        let settled = harness.run_two_frames(|ui| {
            render_toolbar_with_omnibar(ui, &mut state, &many, true, false, &status, None)
        });
        let first_rect = find_text_rect(&settled.output.shapes, "Place 00").expect("Place 00 rect");
        assert_finite_panel_rect(first_rect, VIEWPORT_NARROW);
        // Online footer button stays visible inside the 700 pt narrow viewport.
        let footer_rect =
            find_text_rect(&settled.output.shapes, "Search online:").expect("footer button rect");
        assert_finite_panel_rect(footer_rect, VIEWPORT_NARROW);
        assert!(
            footer_rect.bottom() <= VIEWPORT_NARROW.y,
            "expected scrollable dropdown footer inside 700 pt viewport, got bottom={}",
            footer_rect.bottom()
        );
    }
}

#[test]
fn settings_stac_tab_renders_opt_in_online_geocoder_controls_at_both_viewports() {
    let settings = AppSettings::default();
    let disk_status = DiskCacheStatus::default();

    for viewport in [VIEWPORT_DESKTOP, VIEWPORT_NARROW] {
        let mut harness = HeadlessUiHarness::new(viewport);
        let mut win_state = SettingsWindowState::new(&settings);
        win_state.open_tab(&settings, SettingsTab::StacCloud);

        let settled = harness.run_two_frames(|ui| {
            show_settings_window(ui.ctx(), &settings, &disk_status, false, &mut win_state)
        });
        assert!(output_contains_text(
            &settled.output.shapes,
            "Online Geocoder (Opt-In)"
        ));
        assert!(
            output_contains_text(
                &settled.output.shapes,
                "© OpenStreetMap contributors (ODbL)"
            ),
            "STAC / Cloud settings tab must disclose OSM ODbL attribution for default Nominatim"
        );
    }
}
