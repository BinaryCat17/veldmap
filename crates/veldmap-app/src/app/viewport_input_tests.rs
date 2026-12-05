use super::super::viewport_geo::minimal_circular_bbox;
use super::*;

#[test]
fn zoom_steps_prefers_active_pinch_over_residual_scroll() {
    assert!((zoom_steps_from_input(48.0, 1.0) - 1.0).abs() < 1e-12);
    assert!((zoom_steps_from_input(-24.0, 1.0) + 0.5).abs() < 1e-12);
    let pinch = zoom_steps_from_input(96.0, ZOOM_PER_CLICK as f32);
    assert!((pinch - 1.0).abs() < 1e-6, "pinch={pinch}");
    assert_eq!(zoom_steps_from_input(f32::NAN, 1.0), 0.0);
    assert_eq!(zoom_steps_from_input(0.0, f32::NAN), 0.0);
}

#[test]
fn circular_bbox_and_aoi_drag_handle_wide_views_and_antimeridian() {
    // Wide non-antimeridian view (-95..+95 = 190 deg) must stay [-95, +95],
    // never collapsing to a 10 deg patch.
    let wide = minimal_circular_bbox(&[
        (-20.0, -95.0),
        (-20.0, -30.0),
        (0.0, 0.0),
        (20.0, 30.0),
        (20.0, 95.0),
    ])
    .expect("wide");
    assert_eq!(wide, [-95.0, -20.0, 95.0, 20.0]);

    // True antimeridian crossing (+170..-170 = 20 deg span across 180).
    let pac =
        minimal_circular_bbox(&[(-10.0, 170.0), (0.0, 178.0), (10.0, -172.0), (10.0, -170.0)])
            .expect("antimeridian");
    assert_eq!(pac, [170.0, -10.0, -170.0, 10.0]);

    // Antimeridian drag eastbound and westbound.
    assert_eq!(
        aoi_drag_bbox((-5.0, 175.0), (5.0, -175.0)),
        Some([175.0, -5.0, -175.0, 5.0])
    );
    assert_eq!(
        aoi_drag_bbox((5.0, -175.0), (-5.0, 175.0)),
        Some([175.0, -5.0, -175.0, 5.0])
    );
}

#[test]
fn viewport_bbox_traces_earth_limb_and_visible_pole() {
    let vp = ViewportInteraction::default();

    // Earth-scale equatorial view: limb tracing must span close to the full
    // visible hemisphere (not collapse to an inset 5x5 core).
    let eq_cam = Camera::at(0.0, 20.0, 12_000_000.0);
    let eq_bbox = vp.viewport_bbox(&eq_cam).expect("equatorial globe bbox");
    assert!(
        (eq_bbox[3] - eq_bbox[1]) > 100.0,
        "expected wide latitude span on full-globe view, got {eq_bbox:?}"
    );
    assert!(
        (eq_bbox[2] - eq_bbox[0]) > 100.0,
        "expected wide longitude span on full-globe view, got {eq_bbox:?}"
    );

    // High-latitude globe view where North Pole is visible inside viewport:
    // must span full [-180, 180] longitude and reach +90.0 deg latitude.
    let pole_cam = Camera::at(80.0, 60.0, 5_000_000.0);
    let pole_bbox = vp.viewport_bbox(&pole_cam).expect("polar globe bbox");
    assert_eq!(pole_bbox[0], -180.0);
    assert_eq!(pole_bbox[2], 180.0);
    assert_eq!(pole_bbox[3], 90.0);

    // Rotated mid-latitude globe view with visible North Pole.
    let mut rot_cam = Camera::at(48.84, 65.66, 7_404_000.0);
    rot_cam.rotate_heading((-78.8_f64).to_radians());
    let rot_bbox = vp
        .viewport_bbox(&rot_cam)
        .expect("rotated polar globe bbox");
    assert_eq!(rot_bbox[0], -180.0);
    assert_eq!(rot_bbox[2], 180.0);
    assert_eq!(rot_bbox[3], 90.0);

    // Pole sitting between 0.98 and 1.0 NDC must still be detected cleanly
    // (matching the [0.0, 1.0] radial probe range).
    let edge_pole_cam = Camera::at(49.2, 65.7, 7_404_000.0);
    let edge_bbox = vp.viewport_bbox(&edge_pole_cam).expect("edge pole bbox");
    assert_eq!(edge_bbox[0], -180.0);
    assert_eq!(edge_bbox[2], 180.0);
    assert_eq!(edge_bbox[3], 90.0);

    // Zoomed-in directly over the North Pole (5 km altitude): must NEVER
    // invert south > north when all probes are above 89.9°.
    let over_north_cam = Camera::at(90.0, 0.0, 5_000.0);
    let over_north_bbox = vp.viewport_bbox(&over_north_cam).expect("over-pole bbox");
    assert_eq!(over_north_bbox[0], -180.0);
    assert_eq!(over_north_bbox[2], 180.0);
    assert_eq!(over_north_bbox[3], 90.0);
    assert!(
        over_north_bbox[1] > 89.9 && over_north_bbox[1] < over_north_bbox[3],
        "expected non-inverted tight polar cap, got {over_north_bbox:?}"
    );

    // South Pole visible: full longitude and south == -90.0.
    let south_cam = Camera::at(-85.0, -30.0, 3_000_000.0);
    let south_bbox = vp.viewport_bbox(&south_cam).expect("south pole bbox");
    assert_eq!(south_bbox[0], -180.0);
    assert_eq!(south_bbox[2], 180.0);
    assert_eq!(south_bbox[1], -90.0);
    assert!(south_bbox[3] > south_bbox[1]);

    // Deep orbit (80,000 km): 18-step limb bisection reaches close to true
    // ~85.8° horizon angular radius (not falling >6° short).
    let deep_cam = Camera::at(0.0, 0.0, 80_000_000.0);
    let deep_bbox = vp.viewport_bbox(&deep_cam).expect("deep orbit bbox");
    assert!(
        (deep_bbox[3] - deep_bbox[1]) > 165.0,
        "expected deep-orbit limb span > 165°, got {deep_bbox:?}"
    );

    // Extreme close zoom (2 m altitude) stays valid and finite.
    let close_cam = Camera::at(46.0, 7.7, 2.0);
    let close_bbox = vp.viewport_bbox(&close_cam).expect("2m zoom bbox");
    assert!(close_bbox.iter().all(|v| v.is_finite()));
    assert!((close_bbox[3] - close_bbox[1]) > 0.0 && (close_bbox[3] - close_bbox[1]) < 0.01);
}

#[test]
fn floating_card_and_painted_hud_block_globe_scroll_drag_and_click_isolation() {
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let painted_hud_rect =
        egui::Rect::from_min_size(egui::pos2(310.0, 700.0), egui::vec2(180.0, 48.0));

    let mut vp = ViewportInteraction::default();
    let mut cam = Camera::at(45.0, 10.0, 5_000_000.0);
    let initial_cam = cam;
    let mut time = 1.0_f64;

    let mut run_step = |events: Vec<egui::Event>,
                        vp: &mut ViewportInteraction,
                        cam: &mut Camera|
     -> (Option<ViewportEvent>, egui::Rect) {
        time += 0.016;
        let mut emitted = None;
        let mut card_rect = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let (resp, _) =
                            ui.allocate_painter(ui.available_size(), egui::Sense::click_and_drag());
                        vp.record_viewport(resp.rect, 800, 1.6);
                        emitted = vp.handle_viewport_input(
                            cam,
                            ViewportInputCtx {
                                ctx: ui.ctx(),
                                response: &resp,
                                rect: resp.rect,
                                tool_mode: ViewportToolMode::Navigate,
                                swipe_divider_x: None,
                                edit_handles: &[],
                                edit_draw_crosshair: false,
                            },
                        );
                        vp.clear_hud_rects();
                        vp.push_hud_rect(painted_hud_rect);
                    });
                // Floating dark-glass card registered AFTER CentralPanel on Order::Background.
                let area = egui::Area::new(egui::Id::unique("test_floating_glass_card"))
                    .order(egui::Order::Background)
                    .fixed_pos(egui::pos2(10.0, 54.0))
                    .interactable(true)
                    .show(ui.ctx(), |ui| {
                        egui::Frame::NONE
                            .fill(crate::ui::theme::GLASS_PANEL_BG)
                            .show(ui, |ui| {
                                ui.set_min_size(egui::vec2(276.0, 600.0));
                                ui.label("Floating Layers Card");
                            })
                            .response
                            .rect
                    });
                card_rect = area.inner;
                vp.push_hud_rect(card_rect);
            },
        );
        out.textures_delta.clear();
        (emitted, card_rect)
    };

    // Frame 1: settle CentralPanel + floating card layout.
    let (_, card_rect) = run_step(Vec::new(), &mut vp, &mut cam);
    assert!(card_rect.is_positive());

    // 1. Scroll over floating card -> 0 camera movement.
    let card_center = card_rect.center();
    let _ = run_step(
        vec![egui::Event::PointerMoved(card_center)],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        vec![
            egui::Event::PointerMoved(card_center),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 120.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut vp,
        &mut cam,
    );
    assert_eq!(
        cam, initial_cam,
        "scrolling over floating card must never zoom globe"
    );

    // 2. Drag starting on floating card -> 0 camera orbit.
    let _ = run_step(
        vec![
            egui::Event::PointerMoved(card_center),
            egui::Event::PointerButton {
                pos: card_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        vec![egui::Event::PointerMoved(
            card_center + egui::vec2(120.0, 80.0),
        )],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        vec![egui::Event::PointerButton {
            pos: card_center + egui::vec2(120.0, 80.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut vp,
        &mut cam,
    );
    assert_eq!(
        cam, initial_cam,
        "dragging over floating card must never orbit globe"
    );

    // 3. Scroll and click over painted HUD rect (on LayerId::background but in hud_rects) -> blocked!
    let hud_center = painted_hud_rect.center();
    let _ = run_step(
        vec![egui::Event::PointerMoved(hud_center)],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        vec![
            egui::Event::PointerMoved(hud_center),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 120.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut vp,
        &mut cam,
    );
    assert_eq!(
        cam, initial_cam,
        "scrolling over painted HUD rect must never zoom globe"
    );

    // 4. Scroll on unobstructed globe -> DOES zoom camera!
    let globe_center = egui::pos2(760.0, 400.0);
    let _ = run_step(
        vec![egui::Event::PointerMoved(globe_center)],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        vec![
            egui::Event::PointerMoved(globe_center),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 96.0),
                phase: egui::TouchPhase::Start,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 96.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut vp,
        &mut cam,
    );
    assert!(
        cam.height_m() < initial_cam.height_m(),
        "scrolling over unobstructed globe must zoom in"
    );
}

#[test]
fn inspector_left_resize_handle_drag_resizes_inspector_without_orbiting_globe() {
    use crate::analytics::AnalyticsViewConfig;
    use crate::ui::inspector::{InspectorInputs, InspectorState, show_inspector_floating};

    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let desktop = egui::vec2(1440.0, 900.0);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, desktop);
    let mut camera = Camera::at(46.52, 7.98, 50_000.0);
    let initial_camera = camera;
    let mut viewport = ViewportInteraction::default();
    let mut av = AnalyticsViewConfig::default();
    let mut state = InspectorState::default();
    state.open = true;
    state.width_pt = 340.0;
    let mut time = 1.0_f64;

    let mut run_scene_frame = |events: Vec<egui::Event>,
                               camera: &mut Camera,
                               viewport: &mut ViewportInteraction,
                               av: &mut AnalyticsViewConfig,
                               state: &mut InspectorState|
     -> egui::Rect {
        time += 0.016;
        let mut out_rect = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                let mut vp_rect = screen;
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let avail = ui.available_size();
                        let (resp, _) = ui.allocate_painter(avail, egui::Sense::click_and_drag());
                        vp_rect = resp.rect;
                        let aspect =
                            f64::from(vp_rect.width()) / f64::from(vp_rect.height()).max(1.0);
                        viewport.record_viewport(vp_rect, vp_rect.height() as u32, aspect);
                        let _ = viewport.handle_viewport_input(
                            camera,
                            ViewportInputCtx {
                                ctx: ui.ctx(),
                                response: &resp,
                                rect: vp_rect,
                                tool_mode: ViewportToolMode::Navigate,
                                swipe_divider_x: None,
                                edit_handles: &[],
                                edit_draw_crosshair: false,
                            },
                        );
                        viewport.clear_hud_rects();
                    });
                let (_, card_rect) = show_inspector_floating(
                    ui.ctx(),
                    vp_rect,
                    InspectorInputs {
                        offline_mode: false,
                        layer_summaries: &[],
                        layers: &[],
                        aois: &[],
                        vector_summaries: &[],
                        parcel_table: None,
                        running: false,
                        progress: None,
                        result: None,
                        result_vector_id: None,
                        last_error: None,
                        picked_point: None,
                        selected_feature: None,
                        selected_polygon: None,
                        hovered_polygon: None,
                    },
                    av,
                    state,
                );
                let rect = card_rect.expect("open inspector rect");
                viewport.push_hud_rect(rect);
                out_rect = rect;
            },
        );
        out.textures_delta.clear();
        out_rect
    };

    // Settle initial geometry and HUD bounds.
    let _ = run_scene_frame(Vec::new(), &mut camera, &mut viewport, &mut av, &mut state);
    let card_rect = run_scene_frame(Vec::new(), &mut camera, &mut viewport, &mut av, &mut state);
    let handle_start = egui::pos2(card_rect.left() + 2.0, card_rect.center().y);
    let drag_end = egui::pos2(handle_start.x - 40.0, handle_start.y);

    // Secondary-button drag on handle must NOT resize Inspector.
    let _ = run_scene_frame(
        vec![
            egui::Event::PointerMoved(handle_start),
            egui::Event::PointerButton {
                pos: handle_start,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    let _ = run_scene_frame(
        vec![
            egui::Event::PointerMoved(drag_end),
            egui::Event::PointerButton {
                pos: drag_end,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    assert_eq!(
        state.width_pt, 340.0,
        "secondary drag must not resize Inspector"
    );
    assert_eq!(
        camera, initial_camera,
        "secondary drag over Inspector handle must not rotate globe"
    );

    // Pre-hover handle before primary press so egui hit-testing arms the handle.
    let _ = run_scene_frame(
        vec![egui::Event::PointerMoved(handle_start)],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    // Primary-button drag left by 40 pt widens Inspector AND never orbits the globe camera.
    let _ = run_scene_frame(
        vec![egui::Event::PointerButton {
            pos: handle_start,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    let _ = run_scene_frame(
        vec![egui::Event::PointerMoved(drag_end)],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    let _ = run_scene_frame(
        vec![egui::Event::PointerButton {
            pos: drag_end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut camera,
        &mut viewport,
        &mut av,
        &mut state,
    );
    assert!(
        state.width_pt >= 375.0,
        "dragging left resize handle by -40 pt should widen Inspector from 340 pt, got {}",
        state.width_pt
    );
    assert_eq!(
        camera, initial_camera,
        "dragging Inspector left resize handle must NEVER orbit the globe camera"
    );
}

#[test]
fn edit_vector_double_click_with_micro_jitter_and_first_vertex_snap_finish_draft() {
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut vp = ViewportInteraction::default();
    let mut cam = Camera::at(46.52, 7.98, 50_000.0);
    let initial_cam = cam;
    let mut time = 1.0_f64;

    let mut run_step = |dt: f64,
                        events: Vec<egui::Event>,
                        handles: &[ProjectedEditHandle],
                        vp: &mut ViewportInteraction,
                        cam: &mut Camera|
     -> Option<ViewportEvent> {
        time += dt;
        let mut emitted = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let (resp, _) =
                            ui.allocate_painter(ui.available_size(), egui::Sense::click_and_drag());
                        vp.record_viewport(resp.rect, 800, 1.6);
                        emitted = vp.handle_viewport_input(
                            cam,
                            ViewportInputCtx {
                                ctx: ui.ctx(),
                                response: &resp,
                                rect: resp.rect,
                                tool_mode: ViewportToolMode::EditVector,
                                swipe_divider_x: None,
                                edit_handles: handles,
                                edit_draw_crosshair: true,
                            },
                        );
                        vp.clear_hud_rects();
                    });
            },
        );
        out.textures_delta.clear();
        emitted
    };

    // Settle layout.
    let _ = run_step(0.04, Vec::new(), &[], &mut vp, &mut cam);

    // 1. Double-click with 2.5 pt micro-jitter (below 5.0 pt deadzone):
    //    must NOT orbit globe and MUST emit EditVectorFinishDraft on the 2nd click.
    let p1 = egui::pos2(640.0, 400.0);
    let p1_jitter = egui::pos2(642.5, 401.0);
    let _ = run_step(
        0.04,
        vec![egui::Event::PointerMoved(p1)],
        &[],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: p1,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        &[],
        &mut vp,
        &mut cam,
    );
    let _ = run_step(
        0.04,
        vec![egui::Event::PointerMoved(p1_jitter)],
        &[],
        &mut vp,
        &mut cam,
    );
    let ev_first = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: p1_jitter,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &[],
        &mut vp,
        &mut cam,
    );
    assert!(
        matches!(ev_first, Some(ViewportEvent::EditVectorClick { .. })),
        "first click must add vertex, got {ev_first:?}"
    );
    assert_eq!(
        cam, initial_cam,
        "micro-jitter below 5 pt deadzone must not orbit globe"
    );

    let _ = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: p1_jitter,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        &[],
        &mut vp,
        &mut cam,
    );
    let ev_second = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: p1_jitter,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &[],
        &mut vp,
        &mut cam,
    );
    assert!(
        matches!(ev_second, Some(ViewportEvent::EditVectorFinishDraft { .. })),
        "double-click must emit EditVectorFinishDraft, got {ev_second:?}"
    );
    assert_eq!(
        cam, initial_cam,
        "double-click with micro-jitter must never orbit globe"
    );

    // 2. First-vertex snap-to-close (<= 12.0 pt from DraftCloseAnchor):
    //    clicking within snap radius emits EditVectorFinishDraft; clicking far emits EditVectorClick.
    let anchor = ProjectedEditHandle {
        kind: EditHandleKind::DraftCloseAnchor,
        screen_pos: [500.0, 320.0],
        selected: false,
        dragging: false,
    };
    let snap_pos = egui::pos2(508.0, 325.0); // distance ~9.4 pt <= 12.0 pt
    let _ = run_step(
        1.0,
        vec![
            egui::Event::PointerMoved(snap_pos),
            egui::Event::PointerButton {
                pos: snap_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &[anchor],
        &mut vp,
        &mut cam,
    );
    let snap_ev = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: snap_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &[anchor],
        &mut vp,
        &mut cam,
    );
    assert!(
        matches!(
            snap_ev,
            Some(ViewportEvent::EditVectorFinishDraft { final_point: None })
        ),
        "clicking within 12 pt of DraftCloseAnchor must emit EditVectorFinishDraft, got {snap_ev:?}"
    );

    let far_pos = egui::pos2(530.0, 320.0); // distance 30 pt > 12 pt
    let _ = run_step(
        1.0,
        vec![
            egui::Event::PointerMoved(far_pos),
            egui::Event::PointerButton {
                pos: far_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &[anchor],
        &mut vp,
        &mut cam,
    );
    let far_ev = run_step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: far_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &[anchor],
        &mut vp,
        &mut cam,
    );
    assert!(
        matches!(far_ev, Some(ViewportEvent::EditVectorClick { .. })),
        "clicking >12 pt away from DraftCloseAnchor must emit EditVectorClick, got {far_ev:?}"
    );
}

#[test]
fn edit_vector_three_clicks_and_double_click_on_new_fourth_vertex_commits_four_vertex_polygon() {
    use crate::vectors::{VectorEditTool, VectorManager};
    use std::sync::Arc;
    use veldmap_core::geo::{CrsSpec, GeoJsonGeometry};
    use veldmap_core::sync::CancelToken;

    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let vp = ViewportInteraction::default();
    let cam = Camera::at(46.52, 7.98, 50_000.0);
    let mut vm = VectorManager::new(Arc::new(|| {}), CancelToken::new());
    let layer_id = vm.create_editable_layer(Some("Test AOI".to_owned()), CrsSpec::wgs84());
    let mut ed = VectorEditSession::default();
    ed.start_editing(layer_id, &vm, VectorEditTool::DrawPolygon);
    struct DrawHarness {
        ctx: egui::Context,
        screen: egui::Rect,
        vp: ViewportInteraction,
        cam: Camera,
        vm: VectorManager,
        ed: VectorEditSession,
        time: f64,
    }
    impl DrawHarness {
        fn step(&mut self, dt: f64, events: Vec<egui::Event>) {
            self.time += dt;
            let mut emitted = None;
            let handles =
                self.ed
                    .project_handles(&self.cam, [0.0, 0.0, 1280.0, 800.0], 1.6, &self.vm);
            let mut out = self.ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(self.screen),
                    time: Some(self.time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            let (resp, _) = ui.allocate_painter(
                                ui.available_size(),
                                egui::Sense::click_and_drag(),
                            );
                            self.vp.record_viewport(resp.rect, 800, 1.6);
                            emitted = self.vp.handle_viewport_input(
                                &mut self.cam,
                                ViewportInputCtx {
                                    ctx: ui.ctx(),
                                    response: &resp,
                                    rect: resp.rect,
                                    tool_mode: ViewportToolMode::EditVector,
                                    swipe_divider_x: None,
                                    edit_handles: &handles,
                                    edit_draw_crosshair: self.ed.tool()
                                        != VectorEditTool::SelectAndEdit,
                                },
                            );
                            self.vp.clear_hud_rects();
                        });
                },
            );
            out.textures_delta.clear();
            if let Some(ev) = emitted {
                match ev {
                    ViewportEvent::EditVectorClick { point, screen_pos } => {
                        let _ = self.ed.handle_map_click(
                            point,
                            [screen_pos.x, screen_pos.y],
                            100.0,
                            &handles,
                            &mut self.vm,
                        );
                    }
                    ViewportEvent::EditVectorFinishDraft { final_point } => {
                        let _ = self.ed.finish_draft_with_point(final_point, &mut self.vm);
                    }
                    _ => {}
                }
            }
        }

        fn click(&mut self, pos: egui::Pos2) {
            self.step(0.10, vec![egui::Event::PointerMoved(pos)]);
            self.step(
                0.04,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            self.step(
                0.04,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    let mut h = DrawHarness {
        ctx,
        screen,
        vp,
        cam,
        vm,
        ed,
        time: 1.0,
    };

    // Settle layout.
    h.step(0.04, Vec::new());

    // 1. Place 3 corners via single clicks.
    h.click(egui::pos2(540.0, 320.0));
    h.click(egui::pos2(720.0, 320.0));
    h.click(egui::pos2(720.0, 480.0));
    assert_eq!(h.vm.table(layer_id).map_or(0, |t| t.len()), 0);

    // 2. Move to brand-new 4th corner and double-click (even with 0.36s between clicks).
    let p4 = egui::pos2(540.0, 480.0);
    h.click(p4);
    h.step(
        0.32,
        vec![egui::Event::PointerButton {
            pos: p4,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    h.step(
        0.04,
        vec![egui::Event::PointerButton {
            pos: p4,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );

    let table = h.vm.table(layer_id).expect("edited table");
    assert_eq!(
        table.len(),
        1,
        "FIRST double-click at brand-new 4th corner must commit polygon immediately"
    );
    let Some(GeoJsonGeometry::Polygon(poly)) = table.geometry(0) else {
        panic!("expected committed Polygon geometry");
    };
    assert_eq!(
        poly.exterior.points.len(),
        4,
        "committed polygon must contain all 4 distinct vertices"
    );

    // 3. Also verify single-frame batched double-click on brand-new 4th corner adds 4th vertex and commits!
    h.ed.set_tool(VectorEditTool::DrawPolygon, &h.vm);
    h.click(egui::pos2(600.0, 340.0));
    h.click(egui::pos2(680.0, 340.0));
    h.click(egui::pos2(680.0, 420.0));
    let p4_batched = egui::pos2(600.0, 420.0);
    h.step(0.10, vec![egui::Event::PointerMoved(p4_batched)]);
    h.step(
        0.04,
        vec![
            egui::Event::PointerButton {
                pos: p4_batched,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p4_batched,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p4_batched,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: p4_batched,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let table2 = h.vm.table(layer_id).expect("edited table");
    assert_eq!(
        table2.len(),
        2,
        "batched single-frame double-click on brand-new 4th corner must commit polygon"
    );
    let Some(GeoJsonGeometry::Polygon(poly2)) = table2.geometry(1) else {
        panic!("expected 2nd committed Polygon geometry");
    };
    assert_eq!(
        poly2.exterior.points.len(),
        4,
        "batched double-click must include the 4th corner vertex before committing"
    );
}

#[test]
fn bracket_and_alt_arrow_shortcuts_emit_timeline_step_without_panning_globe() {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut vp = ViewportInteraction::default();

    let mut dispatch = |key: egui::Key,
                        modifiers: egui::Modifiers,
                        timeline_active: bool,
                        editing_pre_a: bool|
     -> (Option<TimelineAction>, bool, Camera) {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let mut cam = Camera::at(45.0, 10.0, 50_000.0);
        let mut nav_active = false;
        let mut emitted = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            },
            |ui| {
                nav_active = vp.handle_keyboard_navigation(ui.ctx(), &mut cam, 0.016);
                emitted = timeline_step_action_from_input(ui.ctx(), timeline_active, editing_pre_a);
            },
        );
        out.textures_delta.clear();
        (emitted, nav_active, cam)
    };

    let base_cam = Camera::at(45.0, 10.0, 50_000.0);

    // 1. `[` and `]` emit StepAcquisition(-1 / +1) without panning the globe.
    let (act_prev, nav_prev, cam_prev) =
        dispatch(egui::Key::OpenBracket, egui::Modifiers::NONE, true, false);
    assert_eq!(act_prev, Some(TimelineAction::StepAcquisition(-1)));
    assert!(!nav_prev);
    assert_eq!(cam_prev, base_cam);

    let (act_next, nav_next, cam_next) =
        dispatch(egui::Key::CloseBracket, egui::Modifiers::NONE, true, false);
    assert_eq!(act_next, Some(TimelineAction::StepAcquisition(1)));
    assert!(!nav_next);
    assert_eq!(cam_next, base_cam);

    // 2. `Alt+Left` and `Alt+Right` emit StepAcquisition(-1 / +1) and MUST NOT pan globe.
    let (act_alt_l, nav_alt_l, cam_alt_l) =
        dispatch(egui::Key::ArrowLeft, egui::Modifiers::ALT, true, false);
    assert_eq!(act_alt_l, Some(TimelineAction::StepAcquisition(-1)));
    assert!(!nav_alt_l);
    assert_eq!(cam_alt_l, base_cam);

    let (act_alt_r, nav_alt_r, cam_alt_r) =
        dispatch(egui::Key::ArrowRight, egui::Modifiers::ALT, true, false);
    assert_eq!(act_alt_r, Some(TimelineAction::StepAcquisition(1)));
    assert!(!nav_alt_r);
    assert_eq!(cam_alt_r, base_cam);

    // 3. Unmodified ArrowLeft still pans the globe and does NOT emit a timeline step.
    let (act_plain_l, nav_plain_l, cam_plain_l) =
        dispatch(egui::Key::ArrowLeft, egui::Modifiers::NONE, true, false);
    assert_eq!(act_plain_l, None);
    assert!(nav_plain_l);
    assert_ne!(cam_plain_l, base_cam);

    // 4. Compare PreA focus emits StepEpochAAcquisition(-1 / +1).
    let (act_pre_a, _, _) = dispatch(egui::Key::OpenBracket, egui::Modifiers::NONE, true, true);
    assert_eq!(act_pre_a, Some(TimelineAction::StepEpochAAcquisition(-1)));

    // 5. When Timeline is inactive, `[` / `]` emit nothing.
    let (act_inactive, _, _) =
        dispatch(egui::Key::OpenBracket, egui::Modifiers::NONE, false, false);
    assert_eq!(act_inactive, None);

    // 6. When a TextEdit holds keyboard focus, `[` / `]` must NOT trigger timeline stepping.
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let mut text = String::new();
    let mut out1 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.0),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let r = ui.text_edit_singleline(&mut text);
                r.request_focus();
            });
        },
    );
    out1.textures_delta.clear();
    let mut emitted_while_typing = None;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.016),
            events: vec![egui::Event::Key {
                key: egui::Key::OpenBracket,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = ui.text_edit_singleline(&mut text);
            });
            emitted_while_typing = timeline_step_action_from_input(ui.ctx(), true, false);
        },
    );
    out2.textures_delta.clear();
    assert_eq!(
        emitted_while_typing, None,
        "`[` must not step Timeline while a TextEdit holds keyboard focus"
    );
}

#[test]
fn desktop_file_shortcuts_route_ctrl_o_s_q_and_respect_focus_and_blocking_modals() {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let dispatch = |key: egui::Key, modifiers: egui::Modifiers, blocked: bool| {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::build_font_definitions());
        let mut emitted = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            },
            |ui| {
                emitted = desktop_file_shortcut_from_input(ui.ctx(), blocked);
            },
        );
        out.textures_delta.clear();
        emitted
    };

    // 1. Ctrl+O / Ctrl+S / Ctrl+Q fire cleanly when unblocked.
    assert_eq!(
        dispatch(egui::Key::O, egui::Modifiers::CTRL, false),
        Some(DesktopFileShortcut::OpenFiles)
    );
    assert_eq!(
        dispatch(egui::Key::S, egui::Modifiers::CTRL, false),
        Some(DesktopFileShortcut::Save)
    );
    assert_eq!(
        dispatch(egui::Key::Q, egui::Modifiers::CTRL, false),
        Some(DesktopFileShortcut::Quit)
    );

    // 2. Unmodified keys or Shift-modified keys do not trigger file shortcuts.
    assert_eq!(dispatch(egui::Key::O, egui::Modifiers::NONE, false), None);
    assert_eq!(dispatch(egui::Key::S, egui::Modifiers::NONE, false), None);
    assert_eq!(dispatch(egui::Key::Q, egui::Modifiers::NONE, false), None);
    assert_eq!(
        dispatch(
            egui::Key::S,
            egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
            false
        ),
        None
    );

    // 3. Blocking modal suppresses Ctrl+O / Ctrl+S / Ctrl+Q.
    assert_eq!(dispatch(egui::Key::O, egui::Modifiers::CTRL, true), None);
    assert_eq!(dispatch(egui::Key::S, egui::Modifiers::CTRL, true), None);
    assert_eq!(dispatch(egui::Key::Q, egui::Modifiers::CTRL, true), None);

    // 4. Focused TextEdit suppresses Ctrl+S / Ctrl+O / Ctrl+Q.
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let mut text = String::new();
    let mut out1 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.0),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let r = ui.text_edit_singleline(&mut text);
                r.request_focus();
            });
        },
    );
    out1.textures_delta.clear();
    let mut emitted_while_typing = None;
    let mut out2 = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.016),
            events: vec![egui::Event::Key {
                key: egui::Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::CTRL,
            }],
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = ui.text_edit_singleline(&mut text);
            });
            emitted_while_typing = desktop_file_shortcut_from_input(ui.ctx(), false);
        },
    );
    out2.textures_delta.clear();
    assert_eq!(
        emitted_while_typing, None,
        "Ctrl+S must not fire while a TextEdit holds keyboard focus"
    );

    // 4b. Auto-repeated key events (`repeat: true`) must be ignored so holding
    //     Ctrl+O / Ctrl+S / Ctrl+Q never spams dialogs or quit triggers.
    let mut emitted_repeat = None;
    let mut out_rep = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.032),
            events: vec![
                egui::Event::Key {
                    key: egui::Key::O,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::CTRL,
                },
                egui::Event::Key {
                    key: egui::Key::S,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::CTRL,
                },
                egui::Event::Key {
                    key: egui::Key::Q,
                    physical_key: None,
                    pressed: true,
                    repeat: true,
                    modifiers: egui::Modifiers::CTRL,
                },
            ],
            ..Default::default()
        },
        |ui| {
            emitted_repeat = desktop_file_shortcut_from_input(ui.ctx(), false);
        },
    );
    out_rep.textures_delta.clear();
    assert_eq!(
        emitted_repeat, None,
        "repeated Ctrl+O/S/Q keydown events must be ignored"
    );

    // 5. Ctrl+S routing predicate: active file-backed vector or oversized Drawn AOI
    //    saves vector; inline-persisted Drawn AOI or non-editing saves project.
    let vec_id = VectorLayerId::from_raw_for_test(9);
    assert_eq!(
        resolve_ctrl_s_save_target(false, Some(vec_id), true, true, false),
        CtrlSSaveTarget::Project
    );
    assert_eq!(
        resolve_ctrl_s_save_target(true, Some(vec_id), false, false, true),
        CtrlSSaveTarget::Project,
        "inline-persisted Drawn AOI routes Ctrl+S to Save Project"
    );
    assert_eq!(
        resolve_ctrl_s_save_target(true, Some(vec_id), false, false, false),
        CtrlSSaveTarget::ActiveVectorSaveAs(vec_id),
        "oversized Drawn AOI exceeding inline cap routes Ctrl+S to ActiveVectorSaveAs"
    );
    assert_eq!(
        resolve_ctrl_s_save_target(true, Some(vec_id), true, true, false),
        CtrlSSaveTarget::ActiveVectorInPlace
    );
    assert_eq!(
        resolve_ctrl_s_save_target(true, Some(vec_id), true, false, false),
        CtrlSSaveTarget::ActiveVectorSaveAs(vec_id)
    );
}

#[test]
fn scroll_velocity_clamp_smooth_zoom_easing_double_click_and_alt_click() {
    // 1. Extreme scroll burst clamps cleanly to `MAX_SCROLL_STEPS_PER_FRAME` so
    //    altitude never teleports across orders of magnitude in a single frame.
    let clamped_in = zoom_steps_from_input(2000.0, 1.0);
    let clamped_out = zoom_steps_from_input(-2000.0, 1.0);
    assert!((clamped_in - MAX_SCROLL_STEPS_PER_FRAME).abs() < 1e-12);
    assert!((clamped_out + MAX_SCROLL_STEPS_PER_FRAME).abs() < 1e-12);
    let max_frame_ratio = ZOOM_PER_CLICK.powf(clamped_in);
    assert!(
        max_frame_ratio < 2.0,
        "clamped single-frame scroll ratio must stay < 2.0x, got {max_frame_ratio:.3}x"
    );

    // 2. Smooth exponential zoom eases smoothly to target, preserves heading
    //    off-center, settles cleanly to `is_smooth_zooming() == false` (zero
    //    idle CPU), and cancels immediately when a camera flight starts.
    let mut vp_smooth = ViewportInteraction::default();
    let mut cam = Camera::at(45.0, 15.0, 3_000_000.0);
    let h0 = cam.height_m();
    let heading0 = cam.heading_deg();
    vp_smooth.enqueue_smooth_zoom(
        &mut cam,
        zoom_steps_for_factor(2.0),
        0.25,
        -0.15,
        1.0 / 60.0,
    );
    assert!(vp_smooth.is_smooth_zooming());
    assert!(cam.height_m() < h0);

    let mut ticks = 0_u32;
    while vp_smooth.is_smooth_zooming() && ticks < 120 {
        let moved = vp_smooth.advance_smooth_zoom(&mut cam, 1.0 / 60.0);
        assert!(moved);
        ticks += 1;
    }
    assert!(
        !vp_smooth.is_smooth_zooming(),
        "smooth zoom must settle cleanly to idle (zero idle CPU)"
    );
    let final_ratio = h0 / cam.height_m();
    assert!(
        (final_ratio - 2.0).abs() < 0.05,
        "2x smooth zoom must settle near 2.0x altitude reduction, got {final_ratio:.3}x"
    );
    assert!(
        (cam.heading_deg() - heading0).abs() < 1e-4,
        "off-center smooth zoom must preserve heading, got before={heading0:.6} after={:.6}",
        cam.heading_deg()
    );

    // Camera flight cancels active smooth zoom cleanly.
    vp_smooth.trigger_smooth_zoom_2x(&mut cam, true, 0.0, 0.0);
    assert!(vp_smooth.is_smooth_zooming());
    cam.fly_to(48.0, 2.0, 200_000.0);
    assert!(!vp_smooth.advance_smooth_zoom(&mut cam, 1.0 / 60.0));
    assert!(!vp_smooth.is_smooth_zooming());

    // 3. Headless Navigate interaction:
    //    - Double-click zooms in ~2x; Shift+double-click zooms out ~2x.
    //    - Plain single-click sets `explicit_inspect == false`.
    //    - `Alt+Click` sets `explicit_inspect == true`.
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::fonts::build_font_definitions());
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut vp = ViewportInteraction::default();
    let mut nav_cam = Camera::at(45.0, 10.0, 2_000_000.0);
    let mut time = 1.0_f64;

    let mut run_frame = |dt_step: f64,
                         events: Vec<egui::Event>,
                         vp: &mut ViewportInteraction,
                         cam: &mut Camera|
     -> Option<ViewportEvent> {
        time += dt_step;
        let _ = vp.advance_smooth_zoom(cam, dt_step.min(0.05));
        let mut emitted = None;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let (resp, _) =
                            ui.allocate_painter(ui.available_size(), egui::Sense::click_and_drag());
                        vp.record_viewport(resp.rect, 800, 1.6);
                        emitted = vp.handle_viewport_input(
                            cam,
                            ViewportInputCtx {
                                ctx: ui.ctx(),
                                response: &resp,
                                rect: resp.rect,
                                tool_mode: ViewportToolMode::Navigate,
                                swipe_divider_x: None,
                                edit_handles: &[],
                                edit_draw_crosshair: false,
                            },
                        );
                        vp.clear_hud_rects();
                    });
            },
        );
        out.textures_delta.clear();
        emitted
    };

    let center = egui::pos2(640.0, 400.0);
    let _ = run_frame(
        0.05,
        vec![egui::Event::PointerMoved(center)],
        &mut vp,
        &mut nav_cam,
    );

    // Plain single-click -> explicit_inspect == false.
    let _ = run_frame(
        0.05,
        vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut vp,
        &mut nav_cam,
    );
    let plain_ev = run_frame(
        0.05,
        vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &mut vp,
        &mut nav_cam,
    );
    assert!(
        matches!(
            plain_ev,
            Some(ViewportEvent::MapClick {
                explicit_inspect: false,
                ..
            })
        ),
        "plain single-click must emit MapClick with explicit_inspect=false, got {plain_ev:?}"
    );

    // Wait > double-click timeout, then Alt+Click -> explicit_inspect == true.
    let _ = run_frame(
        1.0,
        vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::ALT,
        }],
        &mut vp,
        &mut nav_cam,
    );
    let alt_ev = run_frame(
        0.05,
        vec![egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::ALT,
        }],
        &mut vp,
        &mut nav_cam,
    );
    assert!(
        matches!(
            alt_ev,
            Some(ViewportEvent::MapClick {
                explicit_inspect: true,
                ..
            })
        ),
        "Alt+Click must emit MapClick with explicit_inspect=true, got {alt_ev:?}"
    );

    // Wait > double-click timeout, then double-click -> zooms in ~2x and emits DoubleClickZoom.
    let h_before_dbl = nav_cam.height_m();
    let mut dbl_events = Vec::new();
    for idx in 0..2 {
        let _ = run_frame(
            if idx == 0 { 1.0 } else { 0.05 },
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut vp,
            &mut nav_cam,
        );
        dbl_events.push(run_frame(
            0.05,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut vp,
            &mut nav_cam,
        ));
    }
    assert!(
        matches!(
            dbl_events.last(),
            Some(Some(ViewportEvent::DoubleClickZoom))
        ),
        "second click of Navigate double-click must emit ViewportEvent::DoubleClickZoom, got {dbl_events:?}"
    );
    while vp.is_smooth_zooming() {
        let _ = vp.advance_smooth_zoom(&mut nav_cam, 1.0 / 60.0);
    }
    let ratio_in = h_before_dbl / nav_cam.height_m();
    assert!(
        (ratio_in - 2.0).abs() < 0.1,
        "double-click in Navigate mode must zoom in ~2x, got {ratio_in:.3}x"
    );

    // Wait > double-click timeout, then Shift+double-click -> zooms out ~2x.
    let h_before_shift_dbl = nav_cam.height_m();
    for idx in 0..2 {
        let _ = run_frame(
            if idx == 0 { 1.0 } else { 0.05 },
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::SHIFT,
            }],
            &mut vp,
            &mut nav_cam,
        );
        let _ = run_frame(
            0.05,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            &mut vp,
            &mut nav_cam,
        );
    }
    while vp.is_smooth_zooming() {
        let _ = vp.advance_smooth_zoom(&mut nav_cam, 1.0 / 60.0);
    }
    let ratio_out = nav_cam.height_m() / h_before_shift_dbl;
    assert!(
        (ratio_out - 2.0).abs() < 0.1,
        "Shift+double-click in Navigate mode must zoom out ~2x, got {ratio_out:.3}x"
    );
}
