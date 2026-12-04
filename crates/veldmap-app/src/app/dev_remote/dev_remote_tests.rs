//! Unit and loopback TCP integration tests for the Dev Remote Control bridge.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use veldmap_storage::read_json_limited;
use veldmap_storage::test_support::TestTempDir;

use super::client::{CtlCliOutcome, parse_ctl_args, send_command_via_discovery};
use super::executor::{build_input_steps, resolve_and_validate_screenshot_path};
use super::protocol::{
    AppStateSnapshot, CameraSnapshot, DiscoveryRecord, LayerStateEntry, LogicalRectSnapshot,
    MAX_DISCOVERY_FILE_BYTES, MAX_REQUEST_LINE_BYTES, PROTOCOL_VERSION, PanelsSnapshot,
    RemoteCommand, RemoteModifiers, RemoteMouseButton, RemoteRequest, RemoteResponse, RemoteResult,
    RemoteScrollUnit, VectorStateEntry, ct_eq_bytes, parse_egui_key,
};
use super::server::DevRemoteServer;

#[test]
fn protocol_roundtrips_every_command_and_redacts_token_in_debug() {
    let record = DiscoveryRecord {
        protocol_version: PROTOCOL_VERSION,
        pid: 1234,
        port: 49152,
        token: "super-secret-token-value".to_owned(),
    };
    let record_dbg = format!("{record:?}");
    assert!(record_dbg.contains("[REDACTED]"));
    assert!(!record_dbg.contains("super-secret-token-value"));

    let commands = vec![
        RemoteCommand::Ping,
        RemoteCommand::State,
        RemoteCommand::Screenshot {
            path: Some(PathBuf::from("/tmp/out.png")),
            grid: Some(true),
            grid_step: Some(120),
        },
        RemoteCommand::Move { x: 10.5, y: 20.5 },
        RemoteCommand::Click {
            x: 100.0,
            y: 200.0,
            button: Some(RemoteMouseButton::Right),
            double: Some(true),
            modifiers: Some(RemoteModifiers {
                ctrl: true,
                shift: true,
                ..Default::default()
            }),
        },
        RemoteCommand::Drag {
            from_x: 10.0,
            from_y: 20.0,
            to_x: 300.0,
            to_y: 400.0,
            button: Some(RemoteMouseButton::Left),
            steps: Some(8),
            modifiers: None,
        },
        RemoteCommand::Scroll {
            x: 500.0,
            y: 400.0,
            dx: 0.0,
            dy: 120.0,
            unit: Some(RemoteScrollUnit::Line),
            modifiers: None,
        },
        RemoteCommand::Key {
            key: "Enter".to_owned(),
            modifiers: Some(RemoteModifiers {
                alt: true,
                ..Default::default()
            }),
        },
        RemoteCommand::Type {
            text: "Alps 45.8".to_owned(),
        },
        RemoteCommand::SetCamera {
            lat: 45.8,
            lon: 6.8,
            height_m: Some(15_000.0),
            radius_deg: None,
            heading_deg: Some(12.5),
        },
        RemoteCommand::OpenPath {
            path: PathBuf::from("/data/scene.tif"),
        },
        RemoteCommand::Resize {
            width: 1440.0,
            height: 900.0,
        },
        RemoteCommand::WaitFrames { count: 5 },
    ];

    for cmd in commands {
        let req = RemoteRequest {
            token: "secret-bearer-123".to_owned(),
            command: cmd.clone(),
        };
        let req_dbg = format!("{req:?}");
        assert!(req_dbg.contains("[REDACTED]"));
        assert!(!req_dbg.contains("secret-bearer-123"));

        let wire = serde_json::to_string(&req).expect("serialize request");
        assert!(!wire.contains('\n'));
        let decoded: RemoteRequest = serde_json::from_str(&wire).expect("deserialize request");
        assert_eq!(decoded, req);
    }

    let state_resp = RemoteResponse::ok(RemoteResult::State(Box::new(AppStateSnapshot {
        logical_width: 1280.0,
        logical_height: 800.0,
        pixels_per_point: 1.5,
        globe_rect: Some(LogicalRectSnapshot {
            min_x: 0.0,
            min_y: 0.0,
            width: 1280.0,
            height: 776.0,
        }),
        safe_globe_rect: Some(LogicalRectSnapshot {
            min_x: 294.0,
            min_y: 54.0,
            width: 928.0,
            height: 722.0,
        }),
        camera: CameraSnapshot {
            lat: 42.0,
            lon: -93.6,
            height_m: 10_000.0,
            heading_deg: 0.0,
            is_flying: false,
        },
        active_basemap: "BundledBlueMarble".to_owned(),
        offline_mode: true,
        offline_locked: false,
        panels: PanelsSnapshot {
            layers_panel_open: true,
            inspector_open: false,
            inspector_tab: "Analytics".to_owned(),
            stac_dialog_open: false,
            band_math_dialog_open: false,
            settings_open: false,
            quick_help_open: false,
            crs_picker_open: false,
            export_png_open: false,
            export_geotiff_open: false,
            measure_active: false,
            vector_edit_active: false,
            swipe_active: false,
            click_inspect_open: false,
            close_guard_prompt_open: false,
        },
        raster_layers: vec![LayerStateEntry {
            name: "dem.tif".to_owned(),
            visible: true,
            kind: "single_raster".to_owned(),
        }],
        vector_layers: vec![VectorStateEntry {
            name: "fields.geojson".to_owned(),
            visible: true,
            feature_count: 12,
            dirty: false,
        }],
        status_notice: Some("Loaded".to_owned()),
        gpu_fault: None,
        persistence_fault: None,
        network_active_requests: 3,
        session_received_bytes: 1_048_576,
        active_date: Some("2026-07-15".to_owned()),
        mosaic_state: Some("ready".to_owned()),
        winning_date: Some("2026-07-14".to_owned()),
    })));
    let resp_wire = serde_json::to_string(&state_resp).expect("serialize state response");
    let resp_back: RemoteResponse =
        serde_json::from_str(&resp_wire).expect("deserialize state response");
    assert_eq!(resp_back, state_resp);
}

#[test]
fn constant_time_token_check_and_case_insensitive_key_parser() {
    assert!(ct_eq_bytes(b"abcdef0123", b"abcdef0123"));
    assert!(!ct_eq_bytes(b"abcdef0123", b"abcdef0124"));
    assert!(!ct_eq_bytes(b"short", b"longer"));

    assert_eq!(parse_egui_key("enter"), Some(egui::Key::Enter));
    assert_eq!(parse_egui_key("Return"), Some(egui::Key::Enter));
    assert_eq!(parse_egui_key("esc"), Some(egui::Key::Escape));
    assert_eq!(parse_egui_key("a"), Some(egui::Key::A));
    assert_eq!(parse_egui_key("A"), Some(egui::Key::A));
    assert_eq!(parse_egui_key("f12"), Some(egui::Key::F12));
    assert_eq!(parse_egui_key("up"), Some(egui::Key::ArrowUp));
    assert_eq!(parse_egui_key("space"), Some(egui::Key::Space));
    assert_eq!(parse_egui_key("not-a-real-key"), None);
}

#[test]
fn input_script_builder_handles_drag_prehover_scroll_trackpad_and_modifiers() {
    // Drag starts with a pre-hover frame (PointerMoved only) so pointer.delta() == ZERO on press.
    let drag_steps = build_input_steps(&RemoteCommand::Drag {
        from_x: 100.0,
        from_y: 200.0,
        to_x: 200.0,
        to_y: 200.0,
        button: Some(RemoteMouseButton::Left),
        steps: Some(4),
        modifiers: Some(RemoteModifiers {
            shift: true,
            ..Default::default()
        }),
    })
    .expect("drag steps")
    .expect("is input cmd");
    assert_eq!(
        drag_steps[0].events,
        vec![egui::Event::PointerMoved(egui::pos2(100.0, 200.0))]
    );
    assert!(matches!(
        drag_steps[1].events.first(),
        Some(egui::Event::ModifiersChanged(m)) if m.shift
    ));
    let release_step = &drag_steps[drag_steps.len() - 2];
    let settle_step = drag_steps.last().expect("drag settle step");
    assert!(
        !release_step
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::ModifiersChanged(_))),
        "modifiers must remain active through release frame"
    );
    assert!(matches!(
        settle_step.events.as_slice(),
        [egui::Event::ModifiersChanged(m)] if *m == egui::Modifiers::NONE
    ));

    // Click starts with a pre-hover frame and resets modifiers on the trailing settle frame.
    let click_steps = build_input_steps(&RemoteCommand::Click {
        x: 50.0,
        y: 60.0,
        button: Some(RemoteMouseButton::Left),
        double: None,
        modifiers: Some(RemoteModifiers {
            shift: true,
            ..Default::default()
        }),
    })
    .expect("click steps")
    .expect("is input cmd");
    assert_eq!(click_steps.len(), 4);
    assert_eq!(
        click_steps[0].events,
        vec![egui::Event::PointerMoved(egui::pos2(50.0, 60.0))]
    );
    assert!(
        !click_steps[2]
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::ModifiersChanged(_))),
        "click release frame must keep modifiers active"
    );
    assert!(matches!(
        click_steps[3].events.as_slice(),
        [egui::Event::ModifiersChanged(m)] if *m == egui::Modifiers::NONE
    ));

    // Scroll uses Trackpad Start -> Move -> End so smooth_scroll_delta applies in 1 frame.
    let scroll_steps = build_input_steps(&RemoteCommand::Scroll {
        x: 320.0,
        y: 240.0,
        dx: 0.0,
        dy: -60.0,
        unit: Some(RemoteScrollUnit::Point),
        modifiers: None,
    })
    .expect("scroll steps")
    .expect("is input cmd");
    assert_eq!(scroll_steps.len(), 3);
    assert!(scroll_steps[1].events.iter().any(|ev| matches!(
        ev,
        egui::Event::MouseWheel {
            phase: egui::TouchPhase::Start,
            source: egui::MouseWheelSource::Trackpad,
            ..
        }
    )));
    assert!(scroll_steps[1].events.iter().any(|ev| matches!(
        ev,
        egui::Event::MouseWheel {
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Trackpad,
            delta,
            ..
        } if *delta == egui::vec2(0.0, -60.0)
    )));
    assert!(scroll_steps[2].events.iter().any(|ev| matches!(
        ev,
        egui::Event::MouseWheel {
            phase: egui::TouchPhase::End,
            source: egui::MouseWheelSource::Trackpad,
            ..
        }
    )));

    // Key sets force_focus, keeps modifiers active on release, and clears them on settle.
    let key_steps = build_input_steps(&RemoteCommand::Key {
        key: "k".to_owned(),
        modifiers: Some(RemoteModifiers {
            ctrl: true,
            ..Default::default()
        }),
    })
    .expect("key steps")
    .expect("is input cmd");
    assert!(key_steps[0].force_focus);
    assert!(matches!(
        key_steps[0].events.first(),
        Some(egui::Event::ModifiersChanged(m)) if m.ctrl
    ));
    assert!(
        !key_steps[1]
            .events
            .iter()
            .any(|ev| matches!(ev, egui::Event::ModifiersChanged(_)))
    );
    assert!(matches!(
        key_steps[2].events.as_slice(),
        [egui::Event::ModifiersChanged(m)] if *m == egui::Modifiers::NONE
    ));
}

#[test]
fn screenshot_path_validation_enforces_absolute_png_and_rejects_directories() {
    let dir = TestTempDir::new("dev-remote-shot-path");

    // Default resolves inside cache_dir/dev-remote-screenshots/*.png.
    let default_path =
        resolve_and_validate_screenshot_path(None, Some(dir.path())).expect("default path");
    assert!(default_path.is_absolute());
    assert_eq!(
        default_path.extension().and_then(|e| e.to_str()),
        Some("png")
    );

    // Rejects relative paths, non-png extensions, and existing directories.
    assert!(resolve_and_validate_screenshot_path(Some(Path::new("rel.png")), None).is_err());
    let bad_ext = dir.path().join("output.txt");
    assert!(resolve_and_validate_screenshot_path(Some(&bad_ext), None).is_err());
    let dir_as_png = dir.path().join("folder.png");
    std::fs::create_dir(&dir_as_png).expect("create dir");
    assert!(resolve_and_validate_screenshot_path(Some(&dir_as_png), None).is_err());

    let valid = dir.path().join("capture.PNG");
    assert_eq!(
        resolve_and_validate_screenshot_path(Some(&valid), None).expect("valid uppercase png"),
        valid
    );
}

#[test]
fn ctl_cli_parser_resolves_relative_paths_and_flags() {
    let cwd = TestTempDir::new("dev-remote-ctl-cwd");
    let args = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };

    let CtlCliOutcome::Run {
        discovery_path,
        command,
    } = parse_ctl_args(
        args(&[
            "--discovery",
            "custom.json",
            "screenshot",
            "shots/frame.png",
            "--grid-step",
            "150",
        ]),
        Some(cwd.path()),
    )
    .expect("parse screenshot")
    else {
        panic!("expected Run");
    };
    assert_eq!(discovery_path, Some(cwd.path().join("custom.json")));
    assert_eq!(
        command,
        RemoteCommand::Screenshot {
            path: Some(cwd.path().join("shots/frame.png")),
            grid: Some(true),
            grid_step: Some(150),
        }
    );

    let CtlCliOutcome::Run { command, .. } = parse_ctl_args(
        args(&[
            "click", "120", "45.5", "--button", "right", "--double", "--ctrl", "--shift",
        ]),
        Some(cwd.path()),
    )
    .expect("parse click") else {
        panic!("expected Run");
    };
    assert_eq!(
        command,
        RemoteCommand::Click {
            x: 120.0,
            y: 45.5,
            button: Some(RemoteMouseButton::Right),
            double: Some(true),
            modifiers: Some(RemoteModifiers {
                ctrl: true,
                shift: true,
                ..Default::default()
            }),
        }
    );

    let CtlCliOutcome::Run { command, .. } =
        parse_ctl_args(args(&["open", "scene.tif"]), Some(cwd.path())).expect("parse open")
    else {
        panic!("expected Run");
    };
    assert_eq!(
        command,
        RemoteCommand::OpenPath {
            path: cwd.path().join("scene.tif"),
        }
    );

    assert!(matches!(
        parse_ctl_args(args(&["--help"]), None).expect("help"),
        CtlCliOutcome::Help(_)
    ));

    // Rejects empty `--discovery`, non-finite floats, and unknown trailing camera flags.
    assert!(parse_ctl_args(args(&["--discovery", "", "ping"]), Some(cwd.path())).is_err());
    assert!(parse_ctl_args(args(&["move", "NaN", "10"]), None).is_err());
    assert!(parse_ctl_args(args(&["camera", "--lat", "inf", "--lon", "0"]), None).is_err());
    let bad_cam = parse_ctl_args(args(&["camera", "--unknown"]), None).expect_err("unknown flag");
    assert!(bad_cam.contains("unknown camera flag"));

    // Screenshot supports `--` end-of-flags and `--help`.
    let CtlCliOutcome::Run { command, .. } =
        parse_ctl_args(args(&["screenshot", "--", "--weird.png"]), Some(cwd.path()))
            .expect("parse screenshot after --")
    else {
        panic!("expected Run");
    };
    assert_eq!(
        command,
        RemoteCommand::Screenshot {
            path: Some(cwd.path().join("--weird.png")),
            grid: None,
            grid_step: None,
        }
    );
    assert!(matches!(
        parse_ctl_args(args(&["screenshot", "--help"]), None).expect("screenshot help"),
        CtlCliOutcome::Help(_)
    ));
}

#[test]
fn loopback_server_enforces_auth_limits_http_rejection_and_clean_shutdown() {
    let dir = TestTempDir::new("dev-remote-server");
    let discovery_path = dir.path().join("dev-remote.json");
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_clone = Arc::clone(&wake_count);
    let wakeup = Arc::new(move || {
        wake_clone.fetch_add(1, Ordering::SeqCst);
    });

    let (mut server, cmd_rx) =
        DevRemoteServer::start(discovery_path.clone(), wakeup).expect("start server");
    assert!(discovery_path.is_file());
    let record: DiscoveryRecord =
        read_json_limited(&discovery_path, MAX_DISCOVERY_FILE_BYTES).expect("read discovery");
    assert_eq!(record.port, server.port());
    assert_eq!(record.protocol_version, PROTOCOL_VERSION);
    let addr = SocketAddr::from(([127, 0, 0, 1], record.port));

    // 1. Raw HTTP request (CSRF / browser fetch simulation) is rejected.
    {
        let mut s = TcpStream::connect(addr).expect("connect http");
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write http");
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).expect("read reply");
        let resp: RemoteResponse = serde_json::from_str(line.trim()).expect("parse reply");
        assert!(!resp.ok);
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("invalid JSON"))
        );
    }

    // 2. Wrong bearer token is rejected.
    {
        let bad_req = RemoteRequest {
            token: "0".repeat(64),
            command: RemoteCommand::Ping,
        };
        let mut s = TcpStream::connect(addr).expect("connect bad token");
        let wire = format!("{}\n", serde_json::to_string(&bad_req).expect("json"));
        s.write_all(wire.as_bytes()).expect("write bad token");
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).expect("read reply");
        let resp: RemoteResponse = serde_json::from_str(line.trim()).expect("parse reply");
        assert!(!resp.ok);
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("unauthorized"))
        );
    }

    // 3. Exact `MAX_REQUEST_LINE_BYTES` payload + `\r\n` passes line cap (reaches JSON parse),
    // while `MAX_REQUEST_LINE_BYTES + 1` bytes is rejected with `"limit"`.
    {
        let mut s = TcpStream::connect(addr).expect("connect exact boundary");
        let mut exact = vec![b' '; MAX_REQUEST_LINE_BYTES];
        exact.extend_from_slice(b"\r\n");
        s.write_all(&exact).expect("write exact boundary");
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).expect("read reply");
        let resp: RemoteResponse = serde_json::from_str(line.trim()).expect("parse reply");
        assert!(!resp.ok);
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("invalid JSON")),
            "expected exact MAX_REQUEST_LINE_BYTES payload + CRLF to pass cap: {resp:?}"
        );
    }
    {
        let mut s = TcpStream::connect(addr).expect("connect oversized");
        let huge = vec![b'a'; MAX_REQUEST_LINE_BYTES + 1];
        let _ = s.write_all(&huge);
        let _ = s.write_all(b"\n");
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).expect("read reply");
        let resp: RemoteResponse = serde_json::from_str(line.trim()).expect("parse reply");
        assert!(!resp.ok);
        assert!(resp.error.as_deref().is_some_and(|e| e.contains("limit")));
    }

    // 4. Valid authenticated Ping wakes UI and roundtrips via `send_command_via_discovery`.
    let ui_sim = thread::spawn(move || {
        let queued = cmd_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("receive ping");
        assert_eq!(queued.command, RemoteCommand::Ping);
        let _ = queued.reply_tx.send(RemoteResponse::ok(RemoteResult::Pong {
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
        }));
    });

    let pong = send_command_via_discovery(&discovery_path, RemoteCommand::Ping)
        .expect("send ping via discovery");
    ui_sim.join().expect("join ui sim");
    assert!(pong.ok);
    assert_eq!(
        pong.result,
        Some(RemoteResult::Pong {
            protocol_version: PROTOCOL_VERSION,
            pid: std::process::id(),
        })
    );
    assert!(wake_count.load(Ordering::SeqCst) >= 1);

    // 5. Clean shutdown completes quickly and removes owned discovery file.
    let started = Instant::now();
    server.signal_shutdown();
    server.join_and_cleanup();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown took too long: {:?}",
        started.elapsed()
    );
    assert!(
        !discovery_path.exists(),
        "discovery file should be removed on shutdown"
    );
}

#[test]
fn classify_catalog_mosaic_state_reports_error_offline_and_paused_before_loading_fallback() {
    use veldmap_core::clock::SceneTemporalMode;
    use veldmap_core::domain::QaMaskSchema;
    use veldmap_core::expr::DiffSign;

    use crate::colormap::ColormapId;
    use crate::layers::{
        BandMathSummary, CatalogMosaicCompareMode, CatalogMosaicLens, CatalogMosaicSummary,
    };

    let mut cm = CatalogMosaicSummary {
        sensor_profile_id: Some("sentinel-2-l2a".to_owned()),
        lens: CatalogMosaicLens::TrueColor,
        active_stream_kind: None,
        too_coarse: false,
        viewport_mpp: 20.0,
        required_mpp: 150.0,
        visible_mgrs_count: 1,
        max_tiles: 6,
        visible_open_scenes: 0,
        loading_scenes: 0,
        primary_loading_scenes: 0,
        discovering_pages: 0,
        background_discovering_pages: 0,
        hydrating_items: 0,
        primary_hydrating_items: 0,
        failed_scenes: 0,
        max_cloud_cover: 35.0,
        compare: CatalogMosaicCompareMode::Single,
        has_clock_comparison: false,
        epoch_a_date: None,
        epoch_b_date: "2026-07-15".to_owned(),
        temporal_mode: SceneTemporalMode::SinglePass,
        discovered_ticks: Vec::new(),
        winning_center_date: None,
        no_clear_imagery: false,
        band_math: BandMathSummary {
            width: 0,
            height: 0,
            is_scalar: false,
            formula_display: String::new(),
            diff_sign: DiffSign::PostMinusPre,
            recipe_label: "True Color".to_owned(),
            colormap: ColormapId::RdYlGn,
            invert_colormap: false,
            stretch_min: 0.0,
            stretch_max: 1.0,
            rgb_min: [0.0; 3],
            rgb_max: [0.3; 3],
            rgb_gamma: 1.0,
            has_qa: false,
            qa_schema: QaMaskSchema::sentinel2_scl(),
            qa_mask_enabled: false,
            qa_mask_bits: 0,
            qa_default_mask_bits: 0,
            qa_snow_user_overridden: false,
            qa_dilation_px: 1,
            inputs: Vec::new(),
            qa_label: None,
            unit_warning: None,
        },
        diff_colormap: ColormapId::RdBu,
        diff_invert_colormap: false,
        diff_stretch_min: -0.5,
        diff_stretch_max: 0.5,
        last_error: None,
        is_offline: false,
        auto_stream_paused: false,
    };

    // Online fallback when no scene is open or failed yet.
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, false),
        "loading"
    );
    // Error takes precedence over offline/paused/loading fallback when visible_open_scenes == 0.
    cm.last_error = Some("STAC HTTP 503".to_owned());
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, false),
        "error"
    );
    cm.last_error = None;
    cm.failed_scenes = 1;
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, true),
        "error"
    );
    cm.failed_scenes = 0;

    // Offline and Pause / Metered states.
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, true, false),
        "offline"
    );
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, true),
        "paused"
    );

    // Open scene reports ready even while paused/offline.
    cm.visible_open_scenes = 1;
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, true, true),
        "ready"
    );
    // Primary loading / tiles in flight reports loading.
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, true, false, false),
        "loading"
    );
    // No clear imagery / too_coarse.
    cm.visible_open_scenes = 0;
    cm.no_clear_imagery = true;
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, false),
        "no_clear"
    );
    cm.too_coarse = true;
    assert_eq!(
        super::executor::classify_catalog_mosaic_state(&cm, false, false, false),
        "too_coarse"
    );
}
