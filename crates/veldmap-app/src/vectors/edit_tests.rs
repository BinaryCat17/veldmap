use std::path::Path;
use std::sync::Arc;

use veldmap_core::geo::{
    AttributeType, AttributeValue, Camera, ColumnSchema, CrsSpec, FeatureTable, GeoJsonGeometry,
    GeoPoint, PlanarAreaWarning, Polygon, Ring, parse_geojson,
};
use veldmap_core::sync::CancelToken;
use veldmap_storage::test_support::TestTempDir;
use veldmap_storage::{GpkgReadOptions, read_gpkg};

use super::*;

fn test_vector_manager() -> VectorManager {
    VectorManager::new(Arc::new(|| {}), CancelToken::new())
}

#[test]
fn vector_edit_session_authoring_drag_overlay_midpoint_delete_undo_redo_and_attributes() {
    let mut vm = test_vector_manager();
    let utm32 = CrsSpec::from_epsg(32632).expect("EPSG:32632");
    let layer_id = vm.create_editable_layer(Some("Survey Plots".to_owned()), utm32);

    let mut session = VectorEditSession::default();
    session.start_editing(layer_id, &vm, VectorEditTool::DrawPolygon);
    assert!(session.is_active());
    assert!(!vm.is_layer_dirty(layer_id));

    // Place 4 vertices to form a polygon around Munich (UTM 32N).
    let pts = [
        GeoPoint::new(48.10, 11.50),
        GeoPoint::new(48.10, 11.52),
        GeoPoint::new(48.12, 11.52),
        GeoPoint::new(48.12, 11.50),
    ];
    for pt in pts {
        assert!(session.handle_map_click(pt, [100.0, 100.0], 10.0, &[], &mut vm));
    }
    // Transient EditOverlay exists while drafting, before committing to FeatureTable!
    assert_eq!(
        session.draw_overlay().expect("draft overlay").id,
        DrawVectorId::EditOverlay
    );
    assert_eq!(vm.table(layer_id).expect("table").len(), 0);

    // Live metrics compute both Karney geodesic and UTM planar area/perimeter.
    let draft_summary = session.summary(&vm);
    let m = draft_summary.live_metrics.expect("draft metrics");
    assert!(m.geodesic_area_m2.expect("geo area") > 3_000_000.0);
    assert!(m.planar_area_m2.expect("planar area") > 3_000_000.0);
    assert!(m.planar_warning.is_none());

    // Finish polygon draft -> commits to FeatureTable and marks layer dirty.
    let row = session
        .finish_draft(&mut vm)
        .expect("finish draft")
        .expect("inserted row");
    assert_eq!(row, 0);
    assert_eq!(vm.table(layer_id).expect("table").len(), 1);
    assert!(vm.is_layer_dirty(layer_id));
    assert_eq!(session.tool(), VectorEditTool::SelectAndEdit);

    // Handle-scoped vertex drag: updates ONLY transient DrawVectorId::EditOverlay
    // during drag without bumping VectorManager::content_rev or mutating FeatureTable!
    let rev_before_drag = vm.content_rev();
    assert!(session.begin_vertex_drag(1, &vm));
    let moved_pt = GeoPoint::new(48.10, 11.54);
    assert!(session.update_vertex_drag(moved_pt, &vm));
    assert_eq!(
        vm.content_rev(),
        rev_before_drag,
        "mid-drag updates must NOT rebuild FeatureTable/VectorMesh/rstar"
    );
    assert_eq!(
        session.draw_overlay().expect("drag overlay").id,
        DrawVectorId::EditOverlay
    );
    // Original FeatureTable vertex 1 is still unmoved before release!
    let Some(GeoJsonGeometry::Polygon(before_poly)) =
        vm.table(layer_id).expect("t").geometry(0).cloned()
    else {
        panic!("expected polygon");
    };
    assert!((before_poly.exterior.points[1].lon - 11.52).abs() < 1e-9);

    // Release drag -> commits ONCE to FeatureTable / VectorMesh / rstar / labels!
    assert!(session.finish_vertex_drag(&mut vm));
    assert!(vm.content_rev() != rev_before_drag);
    let Some(GeoJsonGeometry::Polygon(after_poly)) =
        vm.table(layer_id).expect("t").geometry(0).cloned()
    else {
        panic!("expected polygon");
    };
    assert!((after_poly.exterior.points[1].lon - 11.54).abs() < 1e-9);

    // Midpoint insertion increases vertex count 4 -> 5.
    assert!(session.insert_midpoint(0, &mut vm));
    let Some(GeoJsonGeometry::Polygon(mid_poly)) =
        vm.table(layer_id).expect("t").geometry(0).cloned()
    else {
        panic!("expected polygon");
    };
    assert_eq!(mid_poly.exterior.points.len(), 5);
    assert!((mid_poly.exterior.points[1].lon - 11.52).abs() < 1e-9);

    // Vertex deletion removes selected vertex (5 -> 4).
    assert!(session.delete_selected_vertex(&mut vm).expect("del vtx"));
    let Some(GeoJsonGeometry::Polygon(del_poly)) =
        vm.table(layer_id).expect("t").geometry(0).cloned()
    else {
        panic!("expected polygon");
    };
    assert_eq!(del_poly.exterior.points.len(), 4);

    // Deleting vertices down to 3 succeeds, but attempting to delete below 3 errors cleanly.
    session.selected_vertex_index = Some(0);
    assert!(session.delete_selected_vertex(&mut vm).expect("4 -> 3"));
    session.selected_vertex_index = Some(0);
    assert!(session.delete_selected_vertex(&mut vm).is_err());

    // Attribute editing & adding a custom typed column.
    assert!(session.set_selected_feature_name("Parcel Alpha".to_owned(), &mut vm));
    session
        .add_column("owner_id".to_owned(), AttributeType::Int, &mut vm)
        .expect("add_column");
    assert!(
        session
            .set_selected_attribute("owner_id", AttributeValue::Int(77), &mut vm)
            .expect("set_attr")
    );
    let tbl = vm.table(layer_id).expect("table");
    assert_eq!(tbl.feature_name(0), Some("Parcel Alpha"));
    assert_eq!(tbl.attribute(0, "owner_id"), Some(AttributeValue::Int(77)));

    // Undo and Redo restore attribute/geometry states cleanly.
    assert!(session.undo(&mut vm));
    assert_eq!(
        vm.table(layer_id).expect("table").attribute(0, "owner_id"),
        Some(AttributeValue::Null)
    );
    assert!(session.redo(&mut vm));
    assert_eq!(
        vm.table(layer_id).expect("table").attribute(0, "owner_id"),
        Some(AttributeValue::Int(77))
    );

    // LineString and Point authoring.
    session.set_tool(VectorEditTool::DrawLine, &vm);
    assert!(session.handle_map_click(GeoPoint::new(48.10, 11.50), [0.0, 0.0], 10.0, &[], &mut vm));
    assert!(session.handle_map_click(GeoPoint::new(48.11, 11.50), [0.0, 0.0], 10.0, &[], &mut vm));
    let line_row = session
        .finish_draft(&mut vm)
        .expect("finish line")
        .expect("line row");
    assert_eq!(line_row, 1);
    let line_metrics = session.summary(&vm).live_metrics.expect("line metrics");
    assert!(line_metrics.geodesic_length_m.expect("geo len") > 1_000.0);
    assert!(line_metrics.planar_length_m.expect("planar len") > 1_000.0);

    session.set_tool(VectorEditTool::DrawPoint, &vm);
    assert!(session.handle_map_click(
        GeoPoint::new(48.115, 11.515),
        [0.0, 0.0],
        10.0,
        &[],
        &mut vm
    ));
    assert_eq!(vm.table(layer_id).expect("table").len(), 3);

    // Project handles at a camera centered over the polygon and verify vertex priority.
    session.set_tool(VectorEditTool::SelectAndEdit, &vm);
    session.select_feature(Some(0), &mut vm);
    let cam = Camera::at(48.11, 11.52, 8_000.0);
    let handles = session.project_handles(&cam, [0.0, 0.0, 1200.0, 800.0], 1.5, &vm);
    assert!(
        handles
            .iter()
            .any(|h| matches!(h.kind, EditHandleKind::Vertex { .. }))
    );
    assert!(
        handles
            .iter()
            .any(|h| matches!(h.kind, EditHandleKind::Midpoint { .. }))
    );
    let first_vtx = handles
        .iter()
        .find(|h| matches!(h.kind, EditHandleKind::Vertex { .. }))
        .expect("vertex handle");
    assert_eq!(
        VectorEditSession::hit_test_handle(
            &handles,
            first_vtx.screen_pos,
            EDIT_HANDLE_HIT_RADIUS_PT
        ),
        Some(first_vtx.kind)
    );

    vm.begin_shutdown();
    vm.finish_shutdown();
}

#[test]
fn vector_edit_session_gpkg_geojson_roundtrip_and_save_safety_policies() {
    let dir = TestTempDir::new("vector_edit_roundtrip");
    let mut vm = test_vector_manager();
    let utm32 = CrsSpec::from_epsg(32632).expect("EPSG:32632");
    let layer_id = vm.create_editable_layer(Some("field_boundaries".to_owned()), utm32);

    let mut session = VectorEditSession::default();
    session.start_editing(layer_id, &vm, VectorEditTool::DrawPolygon);
    // Unsaved new layer must require Save As.
    assert!(matches!(
        session.summary(&vm).save_policy,
        EditSavePolicy::RequireSaveAs { .. }
    ));

    for pt in [
        GeoPoint::new(48.10, 11.50),
        GeoPoint::new(48.10, 11.51),
        GeoPoint::new(48.11, 11.51),
        GeoPoint::new(48.11, 11.50),
    ] {
        let _ = session.handle_map_click(pt, [0.0, 0.0], 10.0, &[], &mut vm);
    }
    let _ = session.finish_draft(&mut vm).expect("finish polygon");
    assert!(session.set_selected_feature_name("Field A".to_owned(), &mut vm));

    // Save As .gpkg and verify valid WKT1 + round-trip via read_gpkg.
    let gpkg_path = dir.path().join("field_boundaries.gpkg");
    let table = vm.table(layer_id).expect("table");
    write_table_to_path(&gpkg_path, VectorFormatKind::GeoPackage, &table).expect("write gpkg");
    session.mark_saved_to_path(
        layer_id,
        gpkg_path.clone(),
        VectorFormatKind::GeoPackage,
        true,
        &mut vm,
    );
    assert!(!vm.is_layer_dirty(layer_id));
    assert!(matches!(
        session.summary(&vm).save_policy,
        EditSavePolicy::InPlaceAllowed {
            format: VectorFormatKind::GeoPackage,
            ..
        }
    ));

    let reloaded = read_gpkg(&gpkg_path, &GpkgReadOptions::default()).expect("read gpkg");
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded.source_crs().standard_epsg(), Some(32632));
    assert_eq!(
        reloaded.attribute(0, "name"),
        Some(AttributeValue::Text("Field A".to_owned()))
    );

    // Edit again -> dirty; undo back to saved state -> clean!
    assert!(session.set_selected_feature_name("Field B".to_owned(), &mut vm));
    assert!(vm.is_layer_dirty(layer_id));
    assert!(session.undo(&mut vm));
    assert!(
        !vm.is_layer_dirty(layer_id),
        "undoing back to saved_state_rev must clear dirty flag"
    );

    // Redo and save in-place on single-table .gpkg -> succeeds.
    assert!(session.redo(&mut vm));
    assert!(vm.is_layer_dirty(layer_id));
    let saved_path = session.save_in_place(&mut vm).expect("in-place save");
    assert_eq!(saved_path, gpkg_path);
    assert!(!vm.is_layer_dirty(layer_id));

    // Save As .geojson round-trip.
    let geojson_path = dir.path().join("field_boundaries.geojson");
    let table2 = vm.table(layer_id).expect("table2");
    write_table_to_path(&geojson_path, VectorFormatKind::GeoJson, &table2).expect("write geojson");
    let text = std::fs::read_to_string(&geojson_path).expect("read geojson");
    let parsed = parse_geojson(&text).expect("parse geojson");
    assert_eq!(parsed.features.len(), 1);

    // Policy check: read-only .shp MUST route to RequireSaveAs.
    let shp_policy = evaluate_save_policy(
        Path::new("parcels.shp"),
        VectorFormatKind::Shapefile,
        None,
        "parcels",
    );
    assert!(matches!(shp_policy, EditSavePolicy::RequireSaveAs { .. }));

    // Web Mercator planar metrics flag distortion warning.
    let wm = CrsSpec::from_epsg(3857).expect("3857");
    let poly = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(48.0, 11.0),
            GeoPoint::new(48.0, 11.1),
            GeoPoint::new(48.1, 11.1),
            GeoPoint::new(48.1, 11.0),
        ],
    }));
    let wm_metrics = compute_geometry_metrics(&poly, &wm);
    assert_eq!(
        wm_metrics.planar_warning,
        Some(PlanarAreaWarning::WebMercatorDistortion)
    );

    vm.begin_shutdown();
    vm.finish_shutdown();
}

#[test]
fn vector_edit_session_undo_branch_closing_dup_overlay_rev_and_name_sync_regressions() {
    let dir = TestTempDir::new("vector_edit_regressions");
    let mut vm = test_vector_manager();
    let layer_id = vm.create_editable_layer(Some("plots".to_owned()), CrsSpec::wgs84());

    // 1. Save -> Undo -> New Edit must NOT collide with saved_state_rev and clear dirty!
    let mut session = VectorEditSession::default();
    session.start_editing(layer_id, &vm, VectorEditTool::DrawPoint);
    assert!(session.handle_map_click(GeoPoint::new(48.10, 11.50), [0.0, 0.0], 10.0, &[], &mut vm));
    let gpkg_path = dir.path().join("plots.gpkg");
    let snap_v1 = vm.table(layer_id).expect("v1");
    write_table_to_path(&gpkg_path, VectorFormatKind::GeoPackage, &snap_v1).expect("write v1");
    session.mark_saved_to_path(
        layer_id,
        gpkg_path.clone(),
        VectorFormatKind::GeoPackage,
        true,
        &mut vm,
    );
    assert!(!vm.is_layer_dirty(layer_id));

    assert!(session.undo(&mut vm));
    assert!(vm.is_layer_dirty(layer_id));
    // Branch with a different edit after Undo.
    assert!(session.handle_map_click(GeoPoint::new(48.20, 11.60), [0.0, 0.0], 10.0, &[], &mut vm));
    assert!(
        vm.is_layer_dirty(layer_id),
        "branching after Undo must keep layer dirty instead of colliding with saved_state_rev"
    );

    // 2. Async save completion with `clear_dirty = false` updates path but preserves dirty state.
    let gpkg_path2 = dir.path().join("plots_v2.gpkg");
    session.mark_saved_to_path(
        layer_id,
        gpkg_path2,
        VectorFormatKind::GeoPackage,
        false,
        &mut vm,
    );
    assert!(
        vm.is_layer_dirty(layer_id),
        "stale async save must preserve dirty flag when newer edits exist"
    );

    // 3. Monotonic overlay_rev across reset_all() prevents GPU buffer cache collisions.
    let rev_before_reset = session.overlay_rev();
    session.reset_all();
    assert!(
        session.overlay_rev() > rev_before_reset,
        "reset_all must keep overlay_rev strictly monotonic"
    );

    // 4. Duplicate closing vertex (RFC 7946 GeoJSON / Starter Sites): exact handles & 3-gon guard.
    let closed_tri = GeoJsonGeometry::Polygon(Polygon::new(Ring {
        points: vec![
            GeoPoint::new(48.10, 11.50),
            GeoPoint::new(48.10, 11.52),
            GeoPoint::new(48.12, 11.51),
            GeoPoint::new(48.10, 11.50),
        ],
    }));
    let mut tri_table = FeatureTable::new_with_schema(
        CrsSpec::wgs84(),
        Some("parcels".to_owned()),
        vec![ColumnSchema::new("NAME", AttributeType::Text)],
    )
    .expect("schema");
    tri_table
        .push_feature(
            Some("P1".to_owned()),
            Some("Old Name".to_owned()),
            Some(closed_tri),
            &[(
                "NAME".to_owned(),
                AttributeValue::Text("Old Name".to_owned()),
            )],
        )
        .expect("push tri");
    let tri_layer = vm.create_editable_layer(Some("tri".to_owned()), CrsSpec::wgs84());
    assert!(vm.replace_layer_table(tri_layer, tri_table, false));

    session.start_editing(tri_layer, &vm, VectorEditTool::SelectAndEdit);
    session.selected_vertex_index = Some(0);
    let summary = session.summary(&vm);
    assert_eq!(summary.selected_vertex_count, 3);
    assert!(
        !summary.can_delete_selected_vertex,
        "3-vertex GeoJSON triangle with closing duplicate must disable vertex deletion"
    );
    assert_eq!(summary.live_metrics.expect("metrics").vertex_count, 3);

    let cam = Camera::at(48.11, 11.51, 8_000.0);
    let handles = session.project_handles(&cam, [0.0, 0.0, 1200.0, 800.0], 1.5, &vm);
    let vtx_count = handles
        .iter()
        .filter(|h| matches!(h.kind, EditHandleKind::Vertex { .. }))
        .count();
    let mid_count = handles
        .iter()
        .filter(|h| matches!(h.kind, EditHandleKind::Midpoint { .. }))
        .count();
    assert_eq!(
        vtx_count, 3,
        "must not emit duplicate closing vertex handle"
    );
    assert_eq!(mid_count, 3, "must not emit zero-length closing midpoint");

    // 5. Case-insensitive Text "NAME" column stays in sync on feature rename.
    assert!(session.set_selected_feature_name("Renamed Parcel".to_owned(), &mut vm));
    assert_eq!(
        vm.table(tri_layer).expect("tbl").attribute(0, "NAME"),
        Some(AttributeValue::Text("Renamed Parcel".to_owned()))
    );

    vm.begin_shutdown();
    vm.finish_shutdown();
}
