use super::*;

fn test_layer(raw_id: u64, visible: bool) -> LayerListEntry {
    LayerListEntry {
        id: LayerId::from_raw_for_test(raw_id),
        name: format!("Layer {raw_id}"),
        visible,
        supports_slope_metric: false,
        is_terrain_drape: false,
    }
}

#[test]
fn activate_picks_top_two_visible_or_falls_back_to_hidden_and_basemap() {
    let layers = vec![
        test_layer(1, true),
        test_layer(2, false),
        test_layer(3, true),
    ];
    let mut swipe = SwipeState::default();
    swipe.activate(&layers);
    assert!(swipe.is_active());
    assert_eq!(swipe.left_layer(), Some(LayerId::from_raw_for_test(3)));
    assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(1)));

    // Re-activating preserves existing valid selection.
    swipe.swap_sides();
    swipe.deactivate();
    swipe.activate(&layers);
    assert_eq!(swipe.left_layer(), Some(LayerId::from_raw_for_test(1)));
    assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(3)));

    // When all layers are hidden, falls back to top two in reverse order.
    let hidden = vec![test_layer(10, false), test_layer(20, false)];
    let mut swipe_hidden = SwipeState::default();
    swipe_hidden.activate(&hidden);
    assert_eq!(
        swipe_hidden.left_layer(),
        Some(LayerId::from_raw_for_test(20))
    );
    assert_eq!(
        swipe_hidden.right_layer(),
        Some(LayerId::from_raw_for_test(10))
    );

    // Single layer compares against Basemap (`None`).
    let single = vec![test_layer(7, true)];
    let mut swipe_single = SwipeState::default();
    swipe_single.activate(&single);
    assert_eq!(
        swipe_single.left_layer(),
        Some(LayerId::from_raw_for_test(7))
    );
    assert_eq!(swipe_single.right_layer(), None);
}

#[test]
fn reconcile_layers_clears_removed_sides_and_exits_when_empty_or_both_removed() {
    let l1 = test_layer(1, true);
    let l2 = test_layer(2, true);
    let l3 = test_layer(3, true);

    let mut swipe = SwipeState::default();
    swipe.restore(
        0.5,
        Some(LayerId::from_raw_for_test(1)),
        Some(LayerId::from_raw_for_test(2)),
    );

    // Unchanged stack reports no mutation.
    assert!(!swipe.reconcile_layers(&[l1.clone(), l2.clone(), l3.clone()]));
    assert!(swipe.is_active());

    // Removing only the left layer clears it while keeping swipe active.
    assert!(swipe.reconcile_layers(&[l2, l3.clone()]));
    assert!(swipe.is_active());
    assert_eq!(swipe.left_layer(), None);
    assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(2)));

    // Removing the remaining selected right layer deactivates swipe even if other layers remain.
    assert!(swipe.reconcile_layers(&[l3]));
    assert!(!swipe.is_active());
    assert_eq!(swipe.left_layer(), None);
    assert_eq!(swipe.right_layer(), None);

    // Removing all layers deactivates an active Basemap-vs-Basemap swipe.
    swipe.restore(0.5, None, None);
    assert!(swipe.reconcile_layers(&[]));
    assert!(!swipe.is_active());
}

#[test]
fn excluded_layer_for_cursor_matches_edges_midpoint_and_same_layer() {
    let id_l = LayerId::from_raw_for_test(1);
    let id_r = LayerId::from_raw_for_test(2);
    let mut swipe = SwipeState::default();

    // Inactive swipe never excludes any layer.
    assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);

    // Midpoint `split_t = 0.4` on `width_px = 200` -> `split_x = 80`.
    swipe.restore(0.4, Some(id_l), Some(id_r));
    assert_eq!(swipe.excluded_layer_for_cursor(79.9, 200), Some(id_r));
    assert_eq!(swipe.excluded_layer_for_cursor(80.0, 200), Some(id_l));
    assert_eq!(swipe.excluded_layer_for_cursor(80.0, 0), None);

    // Far-left edge (`split_t = 0.0`): left layer has 0-width scissor everywhere.
    assert!(swipe.set_split_t(0.0));
    assert_eq!(swipe.excluded_layer_for_cursor(0.0, 200), Some(id_l));
    assert_eq!(swipe.excluded_layer_for_cursor(199.0, 200), Some(id_l));

    // Far-right edge (`split_t = 1.0`): right layer has 0-width scissor everywhere.
    assert!(swipe.set_split_t(1.0));
    assert_eq!(swipe.excluded_layer_for_cursor(0.0, 200), Some(id_r));
    assert_eq!(swipe.excluded_layer_for_cursor(200.0, 200), Some(id_r));

    // NaN split_t resets cleanly to 0.5.
    assert!(swipe.set_split_t(f32::NAN));
    assert_eq!(swipe.split_t(), 0.5);

    // Same layer on both sides collapses to full viewport (neither excluded).
    assert!(swipe.set_right_layer(Some(id_l)));
    assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);
    assert_eq!(swipe.excluded_layer_for_cursor(150.0, 200), None);

    // Layer vs Basemap (`None` on right): left half excludes `None`, right half excludes `Some(id_l)`.
    assert!(swipe.set_right_layer(None));
    assert_eq!(swipe.excluded_layer_for_cursor(50.0, 200), None);
    assert_eq!(swipe.excluded_layer_for_cursor(150.0, 200), Some(id_l));
}

#[test]
fn cursor_filter_selects_intra_layer_epoch_a_and_b_sides_including_swap_and_edges() {
    let tl_id = LayerId::from_raw_for_test(42);
    let mut swipe = SwipeState::default();
    swipe.activate_intra_layer(tl_id);
    assert!(swipe.set_split_t(0.4)); // width 200 -> split_x = 80

    // Normal: Left (< 80) shows Epoch A, Right (>= 80) shows Epoch B.
    assert_eq!(
        swipe.cursor_filter(79.9, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochA,
        })
    );
    assert_eq!(
        swipe.cursor_filter(80.0, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochB,
        })
    );
    assert_eq!(swipe.cursor_filter(80.0, 0), None);

    // Swapped: Left (< 80) shows Epoch B, Right (>= 80) shows Epoch A.
    swipe.swap_sides();
    assert_eq!(
        swipe.cursor_filter(79.9, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochB,
        })
    );
    assert_eq!(
        swipe.cursor_filter(80.0, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochA,
        })
    );

    // Edges (`split_t = 0.0` shows right side everywhere; `split_t = 1.0` shows left side everywhere).
    swipe.swap_sides(); // back to normal (A on left, B on right)
    assert!(swipe.set_split_t(0.0));
    assert_eq!(
        swipe.cursor_filter(0.0, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochB,
        })
    );
    assert!(swipe.set_split_t(1.0));
    assert_eq!(
        swipe.cursor_filter(199.0, 200),
        Some(CursorSwipeFilter::IntraLayerEpoch {
            layer_id: tl_id,
            side: CursorEpochSide::EpochA,
        })
    );
}

#[test]
fn activate_excludes_terrain_drape_and_restore_target_supports_intra_layer_epochs() {
    let mut drape = test_layer(99, true);
    drape.is_terrain_drape = true;
    let layers = vec![test_layer(1, true), test_layer(2, true), drape];

    let mut swipe = SwipeState::default();
    swipe.activate(&layers);
    assert!(swipe.is_active());
    assert_eq!(swipe.left_layer(), Some(LayerId::from_raw_for_test(2)));
    assert_eq!(swipe.right_layer(), Some(LayerId::from_raw_for_test(1)));

    let target_id = LayerId::from_raw_for_test(2);
    swipe.restore_target(
        0.35,
        AppSwipeTarget::IntraLayerEpochs {
            layer_id: target_id,
            swapped: true,
        },
    );
    assert!(swipe.is_active());
    assert!((swipe.split_t() - 0.35).abs() < 1e-6);
    assert_eq!(
        swipe.target(),
        AppSwipeTarget::IntraLayerEpochs {
            layer_id: target_id,
            swapped: true,
        }
    );
}
