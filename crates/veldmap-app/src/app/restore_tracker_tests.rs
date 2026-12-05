use std::path::PathBuf;

use veldmap_core::expr::{BandExpr, DiffSign};
use veldmap_core::tile::BandKey;

use super::*;
use crate::band_math::BandMathMode;
use crate::colormap::ColormapId;
use crate::layers::{
    BandKeyWire, BandMathDisplaySpec, BandMathStyleSpec, CrsOverride, LayerStyleSpec,
    SavedBandAssetSource, SavedBandMathEntry, SavedRemoteAssetRef, SavedRemoteCogEntry,
    StacCogAuthMode, StretchPreset, TrackStyleSpec,
};

#[test]
fn session_restore_tracker_preserves_local_remote_and_band_math_across_offline_failures() {
    let mut tracker = SessionRestoreTracker::default();
    let raster_a = PathBuf::from("/mnt/nas/a.tif");
    let vector_a = PathBuf::from("/mnt/nas/a.geojson");

    let custom_style = LayerStyleSpec {
        track: Some(TrackStyleSpec::Scientific {
            stretch_preset: Some(StretchPreset::Custom),
            stretch_min: Some(0.1),
            stretch_max: Some(0.9),
            custom_stretch_range: true,
            colormap: Some(ColormapId::Viridis),
            invert_colormap: true,
        }),
        ..LayerStyleSpec::default()
    };
    let saved_local = SavedLayerEntry::with_style(
        raster_a.clone(),
        false,
        0.5,
        Some(&CrsOverride::Epsg(32637)),
        Some(&custom_style),
    );
    let saved_remote = SavedLayerEntry::RemoteCog(SavedRemoteCogEntry {
        id: None,
        remote: SavedRemoteAssetRef {
            url: "https://example.org/s2/B08.tif".to_owned(),
            auth_mode: Some(StacCogAuthMode::DirectCustom),
            external_bands: Vec::new(),
            stac_item_href: Some("https://stac.example.org/items/1".to_owned()),
            asset_key: Some("nir".to_owned()),
        },
        title: "S2 NIR".to_owned(),
        visible: true,
        opacity: 0.9,
        style: Some(custom_style.clone()),
        local_lens: None,
    });
    let saved_bm = SavedLayerEntry::BandMath(Box::new(SavedBandMathEntry {
        id: None,
        title: "NDVI + SCL".to_owned(),
        visible: true,
        opacity: 0.85,
        bands: vec![
            SavedBandAssetSource::Remote {
                label: "NIR".to_owned(),
                remote: SavedRemoteAssetRef {
                    url: "https://example.org/b08.tif".to_owned(),
                    auth_mode: Some(StacCogAuthMode::None),
                    external_bands: Vec::new(),
                    stac_item_href: None,
                    asset_key: Some("B08".to_owned()),
                },
                band: BandKeyWire::from_band(BandKey::Index(0), None),
            },
            SavedBandAssetSource::Remote {
                label: "Red".to_owned(),
                remote: SavedRemoteAssetRef {
                    url: "https://example.org/b04.tif".to_owned(),
                    auth_mode: Some(StacCogAuthMode::None),
                    external_bands: Vec::new(),
                    stac_item_href: None,
                    asset_key: Some("B04".to_owned()),
                },
                band: BandKeyWire::from_band(BandKey::Index(0), None),
            },
        ],
        qa: None,
        style: BandMathStyleSpec {
            recipe_id: Some("ndvi".to_owned()),
            mode: Some(BandMathMode::scalar(
                BandExpr::normalized_diff(0, 1),
                DiffSign::PostMinusPre,
            )),
            display: Some(BandMathDisplaySpec::Scalar {
                colormap: Some(ColormapId::RdYlGn),
                invert_colormap: false,
                stretch_min: Some(-0.2),
                stretch_max: Some(0.85),
            }),
            qa_mask_enabled: Some(false),
            ..BandMathStyleSpec::default()
        },
    }));

    let id_local = tracker.alloc_restore_id();
    let id_remote = tracker.alloc_restore_id();
    let id_bm = tracker.alloc_restore_id();
    let id_vec = tracker.alloc_restore_id();

    tracker.push_layer(id_local, Some(0), saved_local);
    tracker.push_layer(id_remote, Some(1), saved_remote.clone());
    tracker.push_layer(id_bm, Some(2), saved_bm.clone());
    tracker.push_vector(
        id_vec,
        SavedVectorEntry::File {
            path: vector_a.clone(),
            layer_name: None,
            visible: true,
            opacity: 0.7,
            outline_only: true,
            style: Default::default(),
        },
    );

    // Non-restore failure (`None`) is ignored.
    assert!(!tracker.on_failed(None, "manual open error"));

    // Offline / 401 / 403 remote COG and BandMath restore failures preserve full entries!
    assert!(tracker.on_failed(Some(id_remote), "HTTP 401 Unauthorized"));
    assert!(tracker.on_failed(Some(id_bm), "network unreachable"));
    assert!(tracker.on_failed(Some(id_local), "drive offline"));
    assert_eq!(tracker.unavailable_count(), 3);
    assert_eq!(tracker.preserved_layers().count(), 3);
    assert!(tracker.preserved_layers().any(|e| e == &saved_remote));
    assert!(tracker.preserved_layers().any(|e| e == &saved_bm));

    // Manual reopen of `raster_a` deduplicates only the unavailable local entry.
    tracker.on_opened(None, None, RestoredEntryKind::LocalRaster, Some(&raster_a));
    assert_eq!(tracker.unavailable_count(), 2);
    assert_eq!(tracker.preserved_layers().count(), 2);

    // Hide / unhide / retry / forget preserve invariants.
    tracker.hide_notices();
    assert!(tracker.visible_notices().is_empty());
    tracker.unhide_notices();
    assert_eq!(tracker.visible_notices().len(), 2);

    let (retry_l, retry_v) = tracker.take_unavailable_for_retry();
    assert_eq!(retry_l.len(), 2);
    assert_eq!(retry_l[0].0, Some(1));
    assert_eq!(retry_l[1].0, Some(2));
    assert!(retry_v.is_empty());
    assert_eq!(tracker.unavailable_count(), 0);
    // Still-pending vector remains preserved!
    assert_eq!(tracker.preserved_vectors().count(), 1);
    assert!(tracker.on_failed(Some(id_vec), "missing"));
    assert!(tracker.forget_unavailable());
    assert_eq!(tracker.preserved_vectors().count(), 0);
}

#[test]
fn session_restore_tracker_preserves_order_and_id_swipe_across_out_of_order_and_offline_restores() {
    let mut tracker = SessionRestoreTracker::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/data/l0.tif"), true, 1.0, None);
    e0.set_id(Some("layer-1".to_owned()));
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/data/l1.tif"), true, 1.0, None);
    e1.set_id(Some("layer-2".to_owned()));
    let mut e2 = SavedLayerEntry::new(PathBuf::from("/data/l2.tif"), true, 1.0, None);
    e2.set_id(Some("layer-3".to_owned()));

    tracker.begin_session_restore(
        Some(SavedSwipeState::between_layers(
            0.4,
            Some("layer-1".to_owned()),
            Some("layer-3".to_owned()),
        )),
        AuthTrust::LocalSession,
    );
    let r0 = tracker.alloc_restore_id();
    let r1 = tracker.alloc_restore_id();
    let r2 = tracker.alloc_restore_id();
    tracker.push_layer(r0, Some(0), e0.clone());
    tracker.push_layer(r1, Some(1), e1.clone());
    tracker.push_layer(r2, Some(2), e2.clone());

    // Simulate out-of-order async open: slot 2 opens first, then slot 1.
    let lid2 = LayerId::from_raw_for_test(20);
    let lid1 = LayerId::from_raw_for_test(10);
    let mut live_ids = vec![lid2];
    let slot2 = tracker.on_opened(Some(r2), Some(lid2), RestoredEntryKind::LocalRaster, None);
    assert_eq!(slot2, Some(2));
    assert!(tracker.try_resolve_pending_swipe().is_none());

    live_ids.push(lid1);
    let slot1 = tracker.on_opened(Some(r1), Some(lid1), RestoredEntryKind::LocalRaster, None);
    assert_eq!(slot1, Some(1));
    let insert_idx = tracker.insertion_index_for_slot(&live_ids, lid1, 1);
    assert_eq!(insert_idx, 0, "slot 1 must be placed ahead of slot 2");
    live_ids.remove(1);
    live_ids.insert(insert_idx, lid1);
    assert_eq!(live_ids, vec![lid1, lid2]);

    // Slot 0 fails offline: pending_swipe must remain preserved (not wiped!).
    assert!(tracker.on_failed(Some(r0), "offline"));
    assert!(tracker.try_resolve_pending_swipe().is_none());

    // Mid-restore / offline snapshot assembly preserves [layer-1, layer-2, layer-3]
    // order AND keeps ID-only swipe pointing at (layer-1, layer-3).
    let (assembled, swipe) =
        tracker.assemble_layers_and_swipe(vec![(lid1, e1.clone()), (lid2, e2.clone())], None);
    assert_eq!(assembled, vec![e0.clone(), e1.clone(), e2.clone()]);
    assert_eq!(
        swipe,
        Some(SavedSwipeState::between_layers(
            0.4,
            Some("layer-1".to_owned()),
            Some("layer-3".to_owned()),
        ))
    );

    // If the user actively swipes live layers (lid1 vs lid2) while slot 0 is
    // still unavailable, assembled swipe references ("layer-2", "layer-3").
    let (_, live_swipe) = tracker.assemble_layers_and_swipe(
        vec![(lid1, e1.clone()), (lid2, e2.clone())],
        Some((
            0.6,
            AppSwipeTarget::BetweenLayers {
                left_layer: Some(lid1),
                right_layer: Some(lid2),
            },
        )),
    );
    assert_eq!(
        live_swipe,
        Some(SavedSwipeState::between_layers(
            0.6,
            Some("layer-2".to_owned()),
            Some("layer-3".to_owned()),
        ))
    );

    // Retrying slot 0 preserves its original slot index 0 and resolves pending_swipe.
    let (retry_l, _) = tracker.take_unavailable_for_retry();
    assert_eq!(retry_l, vec![(Some(0), e0.clone())]);
    let r0_retry = tracker.alloc_restore_id();
    tracker.push_layer(r0_retry, retry_l[0].0, retry_l[0].1.clone());
    let lid0 = LayerId::from_raw_for_test(30);
    let slot0 = tracker.on_opened(
        Some(r0_retry),
        Some(lid0),
        RestoredEntryKind::LocalRaster,
        None,
    );
    assert_eq!(slot0, Some(0));
    assert_eq!(
        tracker.try_resolve_pending_swipe(),
        Some((
            0.4,
            AppSwipeTarget::BetweenLayers {
                left_layer: Some(lid0),
                right_layer: Some(lid2),
            }
        ))
    );
}

#[test]
fn restore_tracker_preserves_and_resolves_intra_layer_epochs_swipe_by_id() {
    let mut tracker = SessionRestoreTracker::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/data/base.tif"), true, 1.0, None);
    e0.set_id(Some("base-layer".to_owned()));
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/data/mosaic.tif"), true, 1.0, None);
    e1.set_id(Some("mosaic-layer".to_owned()));

    tracker.begin_session_restore(
        Some(SavedSwipeState::intra_layer_epochs(
            0.35,
            "mosaic-layer".to_owned(),
            true,
        )),
        AuthTrust::LocalSession,
    );
    let r0 = tracker.alloc_restore_id();
    let r1 = tracker.alloc_restore_id();
    tracker.push_layer(r0, Some(0), e0.clone());
    tracker.push_layer(r1, Some(1), e1.clone());

    // Slot 0 opens first, slot 1 fails offline -> IntraLayerEpochs swipe stays preserved!
    let lid0 = LayerId::from_raw_for_test(10);
    let _ = tracker.on_opened(Some(r0), Some(lid0), RestoredEntryKind::LocalRaster, None);
    assert!(tracker.on_failed(Some(r1), "offline"));
    assert!(tracker.try_resolve_pending_swipe().is_none());

    let (assembled, swipe) = tracker.assemble_layers_and_swipe(vec![(lid0, e0.clone())], None);
    assert_eq!(assembled.len(), 2);
    assert_eq!(
        swipe,
        Some(SavedSwipeState::intra_layer_epochs(
            0.35,
            "mosaic-layer".to_owned(),
            true,
        ))
    );

    // Retry slot 1 -> resolves directly to AppSwipeTarget::IntraLayerEpochs!
    let (retry_l, _) = tracker.take_unavailable_for_retry();
    let r1_retry = tracker.alloc_restore_id();
    tracker.push_layer(r1_retry, retry_l[0].0, retry_l[0].1.clone());
    let lid1 = LayerId::from_raw_for_test(20);
    let _ = tracker.on_opened(
        Some(r1_retry),
        Some(lid1),
        RestoredEntryKind::LocalRaster,
        None,
    );
    assert_eq!(
        tracker.try_resolve_pending_swipe(),
        Some((
            0.35,
            AppSwipeTarget::IntraLayerEpochs {
                layer_id: lid1,
                swapped: true,
            }
        ))
    );

    // Live IntraLayerEpochs swipe serializes by stable ID.
    let (_, live_remapped) = tracker.assemble_layers_and_swipe(
        vec![(lid0, e0), (lid1, e1)],
        Some((
            0.7,
            AppSwipeTarget::IntraLayerEpochs {
                layer_id: lid1,
                swapped: false,
            },
        )),
    );
    assert_eq!(
        live_remapped,
        Some(SavedSwipeState::intra_layer_epochs(
            0.7,
            "mosaic-layer".to_owned(),
            false,
        ))
    );
}

#[test]
fn restore_tracker_normalizes_whitespace_padded_stable_ids() {
    let mut tracker = SessionRestoreTracker::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/data/left.tif"), true, 1.0, None);
    e0.set_id(Some("  layer-left  ".to_owned()));
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/data/right.tif"), true, 1.0, None);
    e1.set_id(Some("  layer-right  ".to_owned()));

    tracker.begin_session_restore(
        Some(SavedSwipeState::between_layers(
            0.5,
            Some("layer-left".to_owned()),
            Some(" layer-right ".to_owned()),
        )),
        AuthTrust::LocalSession,
    );
    let r0 = tracker.alloc_restore_id();
    let r1 = tracker.alloc_restore_id();
    tracker.push_layer(r0, Some(0), e0);
    tracker.push_layer(r1, Some(1), e1);

    let lid_right = LayerId::from_raw_for_test(201);
    let _ = tracker.on_opened(
        Some(r1),
        Some(lid_right),
        RestoredEntryKind::LocalRaster,
        None,
    );
    assert!(tracker.try_resolve_pending_swipe().is_none());

    assert!(tracker.on_failed(Some(r0), "offline"));
    assert!(tracker.try_resolve_pending_swipe().is_none());

    let mut live_right = SavedLayerEntry::new(PathBuf::from("/data/right.tif"), true, 1.0, None);
    live_right.set_id(Some("   ".to_owned()));
    let (assembled, swipe) = tracker.assemble_layers_and_swipe(vec![(lid_right, live_right)], None);
    assert_eq!(assembled.len(), 2);
    assert_eq!(assembled[1].id(), Some("layer-right"));
    assert_eq!(
        swipe,
        Some(SavedSwipeState::between_layers(
            0.5,
            Some("layer-left".to_owned()),
            Some("layer-right".to_owned()),
        ))
    );
}

#[test]
fn forget_unavailable_prunes_pending_swipe_referencing_forgotten_layer() {
    // 1. BetweenLayers pending swipe referencing an unavailable layer is pruned on forget.
    let mut tracker = SessionRestoreTracker::default();
    let mut e0 = SavedLayerEntry::new(PathBuf::from("/missing/left.tif"), true, 1.0, None);
    e0.set_id(Some("layer-left".to_owned()));
    let mut e1 = SavedLayerEntry::new(PathBuf::from("/data/right.tif"), true, 1.0, None);
    e1.set_id(Some("layer-right".to_owned()));

    tracker.begin_session_restore(
        Some(SavedSwipeState::between_layers(
            0.4,
            Some("layer-left".to_owned()),
            Some("layer-right".to_owned()),
        )),
        AuthTrust::LocalSession,
    );
    let r0 = tracker.alloc_restore_id();
    let r1 = tracker.alloc_restore_id();
    tracker.push_layer(r0, Some(0), e0);
    tracker.push_layer(r1, Some(1), e1.clone());

    let lid_right = LayerId::from_raw_for_test(301);
    let _ = tracker.on_opened(
        Some(r1),
        Some(lid_right),
        RestoredEntryKind::LocalRaster,
        None,
    );
    assert!(tracker.on_failed(Some(r0), "missing drive"));
    assert!(tracker.forget_unavailable());

    let (assembled, swipe) = tracker.assemble_layers_and_swipe(vec![(lid_right, e1)], None);
    assert_eq!(assembled.len(), 1);
    assert_eq!(
        swipe, None,
        "forgetting an unavailable layer must prune dangling BetweenLayers pending_swipe"
    );

    // 2. IntraLayerEpochs pending swipe referencing an unavailable layer is pruned,
    //    while a pending swipe referencing a still-pending healthy layer is preserved.
    let mut tracker2 = SessionRestoreTracker::default();
    let mut missing = SavedLayerEntry::new(PathBuf::from("/missing/s2.tif"), true, 1.0, None);
    missing.set_id(Some("missing-s2".to_owned()));
    let mut healthy = SavedLayerEntry::new(PathBuf::from("/ok/s2.tif"), true, 1.0, None);
    healthy.set_id(Some("healthy-s2".to_owned()));

    tracker2.begin_session_restore(
        Some(SavedSwipeState::intra_layer_epochs(
            0.5,
            "missing-s2".to_owned(),
            false,
        )),
        AuthTrust::LocalSession,
    );
    let rm = tracker2.alloc_restore_id();
    let rh = tracker2.alloc_restore_id();
    tracker2.push_layer(rm, Some(0), missing);
    tracker2.push_layer(rh, Some(1), healthy);
    assert!(tracker2.on_failed(Some(rm), "offline"));
    assert!(tracker2.forget_unavailable());
    let (_, swipe2) = tracker2.assemble_layers_and_swipe(Vec::new(), None);
    assert_eq!(
        swipe2, None,
        "forgetting an unavailable IntraLayerEpochs target must prune pending_swipe"
    );
}
