//! Asynchronous local/remote raster open, multi-asset STAC Band Math recipe
//! open, local Band Math builder construction, cache-bypassing reload, and
//! background completion reconciliation for [`OverlayManager`].

use std::sync::Arc;

use veldmap_core::domain::find_product_recipe;
use veldmap_core::geo::FootprintBounds;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat, TileStreamSpec};
use veldmap_raster::{SampleType, preferred_scientific_stream_spec, qa_stream_spec_for_band};

use crate::clamp_opacity;

use super::super::asset::{GeoBinding, LayerOrigin, RasterAsset, has_affine_scaling};
use super::super::band_math::{BandMathBand, BandMathStyle};
use super::super::dem_mosaic::{DemMosaicLayerData, DemMosaicOpenRequest};
use super::super::io_worker::{
    OpenedPayload, OverlayIoCmd, OverlayIoResult, ReloadRequest, ReloadedPayload,
};
use super::super::layer::{LayerKind, RemoteLayerSpec};
use super::super::opener::bind_frame_with_override;
use super::super::remote_opener::{
    OpenedBandAsset, OpenedBandAssetOrigin, OpenedBandOperand, RemoteBandMathOpenPayload,
    RemoteOpenResult, RemoteSingleOpenPayload,
};
use super::super::stack::{LayerStack, OverlayLayer};
use super::super::{
    LayerId, LayerInitOptions, LocalBandMathInput, LocalBandMathSpec, OpenOverlayRequest,
    OverlayIoEvent, RemoteBandMathRequest, RemoteCogRequest,
};
use super::{OverlayManager, OverlayMutation, alloc_seq};

fn qa_pixel_format_for_source(
    source: &dyn veldmap_raster::RasterSource,
    band: BandKey,
) -> PixelFormat {
    source
        .description()
        .band_info(band)
        .and_then(|b| b.sample_type.categorical_pixel_format())
        .unwrap_or(PixelFormat::R8Uint)
}

fn clone_loaded_input_band(
    stack: &LayerStack,
    input: &LocalBandMathInput,
    normalize_vertical_metres: bool,
) -> Result<BandMathBand, String> {
    let layer = stack
        .get(input.layer_id)
        .ok_or_else(|| "selected source layer no longer exists".to_owned())?;
    match layer.kind() {
        LayerKind::SingleRaster { asset, .. } => {
            let stream_spec = preferred_scientific_stream_spec(
                asset.description(),
                input.band,
                NodataOverride::Source,
            );
            let cloned = asset.clone_for_stream(input.label.clone(), stream_spec)?;
            Ok(BandMathBand::from_asset(cloned, normalize_vertical_metres))
        }
        LayerKind::DemMosaic(dm) => {
            let custom_base_url =
                (dm.base_url() != dm.preset().default_base_url()).then(|| dm.base_url().to_owned());
            let req = DemMosaicOpenRequest {
                title: None,
                preset: dm.preset(),
                custom_base_url,
                visible: true,
                opacity: 1.0,
                relief: None,
                terrain_drape: false,
            };
            Ok(BandMathBand::from_dem_mosaic(
                DemMosaicLayerData::from_request(req),
            ))
        }
        _ => Err("band-math inputs must be single-raster or DEM mosaic layers".to_owned()),
    }
}

fn clone_loaded_qa_asset(
    stack: &LayerStack,
    input: &LocalBandMathInput,
) -> Result<RasterAsset, String> {
    let layer = stack
        .get(input.layer_id)
        .ok_or_else(|| "selected QA mask layer no longer exists".to_owned())?;
    let src_asset = layer
        .single_asset()
        .ok_or_else(|| "QA mask input must be a single-raster layer".to_owned())?;
    let format = qa_pixel_format_for_source(src_asset.source().as_ref(), input.band);
    let stream_spec = qa_stream_spec_for_band(input.band, format);
    src_asset.clone_for_stream(input.label.clone(), stream_spec)
}

fn build_band_asset_with_spec(
    opened: OpenedBandAsset,
    spec: TileStreamSpec,
    relaid: u64,
) -> Result<RasterAsset, String> {
    let meta = opened
        .source
        .pyramid_meta(spec)
        .map_err(|e| format!("band '{}': {e}", opened.label))?;
    let desc = opened.source.description();
    let (origin, crs_override) = match opened.origin {
        OpenedBandAssetOrigin::Local { path, crs_override } => {
            (LayerOrigin::Local { path }, crs_override)
        }
        OpenedBandAssetOrigin::Remote { meta, prefetcher } => (
            LayerOrigin::remote(meta, prefetcher, Arc::clone(&opened.source)),
            None,
        ),
    };
    let geo = GeoBinding::new(
        opened.frame,
        desc.width,
        desc.height,
        meta.max_level(),
        crs_override,
        relaid,
    );
    Ok(RasterAsset::new(
        opened.label,
        origin,
        opened.source,
        geo,
        meta,
    ))
}

fn build_scientific_band_asset(
    opened: OpenedBandAsset,
    relaid: u64,
) -> Result<RasterAsset, String> {
    let spec = preferred_scientific_stream_spec(
        opened.source.description(),
        opened.band,
        NodataOverride::Source,
    );
    build_band_asset_with_spec(opened, spec, relaid)
}

fn build_qa_band_asset(opened: OpenedBandAsset, relaid: u64) -> Result<RasterAsset, String> {
    let format = qa_pixel_format_for_source(opened.source.as_ref(), opened.band);
    let spec = qa_stream_spec_for_band(opened.band, format);
    build_band_asset_with_spec(opened, spec, relaid)
}

fn suggest_rgb_max_hint(asset: &RasterAsset) -> Option<f64> {
    let band_info = asset.description().band_info(asset.meta().spec.band)?;
    if has_affine_scaling(band_info) {
        // Scaled reflectance (e.g. Sentinel-2 L2A scale=0.0001, offset=-0.1).
        return Some(0.35);
    }
    match band_info.sample_type {
        SampleType::U8 => Some(255.0),
        SampleType::U16 => Some(3500.0),
        SampleType::F32 | SampleType::F64 => Some(1.0),
        _ => None,
    }
}

impl OverlayManager {
    /// Queue a non-blocking remote Cloud-Optimized GeoTIFF open onto
    /// [`veldmap_net::NetContext`] + `remote_pool`, completely isolated from
    /// local file open/reload I/O and `fast_pool`.
    pub(crate) fn begin_open_remote_cog(&self, request: RemoteCogRequest) -> Result<(), String> {
        self.remote_opener.begin_open(
            &self.runtime,
            self.runtime.workspace_epoch(),
            &self.workspace_cancel,
            request,
        )
    }

    /// Queue a non-blocking concurrent multi-asset remote STAC Band Math / RGB
    /// recipe open, spawning one `LayerKind::BandMath` layer without duplicate
    /// raw layers or redundant camera flights.
    pub(crate) fn begin_open_remote_band_math(
        &self,
        request: RemoteBandMathRequest,
    ) -> Result<(), String> {
        self.remote_opener.begin_open_band_math(
            &self.runtime,
            self.runtime.workspace_epoch(),
            &self.workspace_cancel,
            request,
        )
    }

    /// Build and insert a `LayerKind::BandMath` layer from already-loaded local
    /// or remote `SingleRaster` / `DemMosaic` layers (supporting bands from a
    /// single multi-band GeoTIFF, across distinct rasters, or a `DemMosaic`
    /// elevation operand such as `CHM = Local DSM - Global COP-DEM`, plus an
    /// optional `R8Uint`/`R16Uint` QA mask layer).
    pub(crate) fn create_band_math_from_loaded(
        &mut self,
        spec: LocalBandMathSpec,
    ) -> Result<(LayerId, Option<FootprintBounds>, OverlayMutation), String> {
        let required = spec.mode.required_bands();
        if spec.inputs.len() != required {
            return Err(format!(
                "band math requires {required} input bands, got {}",
                spec.inputs.len()
            ));
        }

        let qa_asset = match &spec.qa {
            Some(qa_in) => Some(clone_loaded_qa_asset(&self.stack, qa_in)?),
            None => None,
        };

        let mut style = if let Some(rid) = spec.recipe_id.as_deref()
            && let Some(recipe) = find_product_recipe(rid)
        {
            BandMathStyle::from_recipe(&recipe, spec.qa_schema.clone(), qa_asset.is_some())
        } else {
            let label = if spec.title.trim().is_empty() {
                spec.mode.formula_display()
            } else {
                spec.title.trim().to_owned()
            };
            BandMathStyle::for_custom(
                spec.mode.clone(),
                label,
                spec.qa_schema.clone(),
                qa_asset.is_some(),
                None,
            )
        };

        style.set_unit_overrides(spec.requires_vertical_metres, spec.output_unit);

        let normalize_vertical = style.requires_vertical_metres();
        let mut band_operands = Vec::with_capacity(spec.inputs.len());
        for input in &spec.inputs {
            band_operands.push(clone_loaded_input_band(
                &self.stack,
                input,
                normalize_vertical,
            )?);
        }

        // Apply U8/U16 RGB default range hint for custom RGB composites.
        if spec.recipe_id.is_none()
            && !style.is_scalar()
            && let Some(hint) = band_operands
                .first()
                .and_then(|b| b.as_asset())
                .and_then(suggest_rgb_max_hint)
        {
            style = BandMathStyle::for_custom(
                spec.mode.clone(),
                style.recipe_label().to_owned(),
                spec.qa_schema.clone(),
                qa_asset.is_some(),
                Some(hint),
            );
        }

        let id = LayerId(alloc_seq(&mut self.next_layer_id));
        let title = if spec.title.trim().is_empty() {
            format!("{} Composite", style.recipe_label())
        } else {
            spec.title.trim().to_owned()
        };
        let layer = OverlayLayer::from_band_math_operands(
            id,
            title,
            band_operands,
            qa_asset,
            style,
            true,
            1.0,
        );
        let mut mutation = OverlayMutation::default();
        let bounds = self.insert_opened_layer(layer, &mut mutation);
        Ok((id, bounds, mutation))
    }

    /// Queue a non-blocking local raster open with explicit initial visibility,
    /// opacity, optional CRS override, and optional saved analytical style.
    pub(crate) fn begin_open_file(&self, request: OpenOverlayRequest<'_>) -> Result<(), String> {
        if self.io_worker.send(OverlayIoCmd::Open {
            epoch: self.runtime.workspace_epoch(),
            cancel: self.workspace_cancel.child_token(),
            path: request.path.to_path_buf(),
            fly_to: request.fly_to,
            options: LayerInitOptions {
                visible: request.visible,
                opacity: clamp_opacity(request.opacity),
                crs_override: request.crs_override,
                style: request.style,
                local_lens: request.local_lens.map(Box::new),
            },
            restore_id: request.restore_id,
        }) {
            Ok(())
        } else {
            Err("overlay I/O worker is unavailable".to_owned())
        }
    }

    /// Queue a non-blocking reload of `id` onto the overlay I/O worker,
    /// cancelling active tile jobs for `old_src` immediately so stale tiles
    /// cannot race the reload, while preserving the layer (and any sibling
    /// layers sharing the same `SourceId`) if reopen fails.
    pub(crate) fn begin_reload_bypass_cache(
        &mut self,
        id: LayerId,
    ) -> Result<OverlayMutation, String> {
        let cancel = self.workspace_cancel.child_token();
        let (mut request, prep, old_stream, old_spec) = {
            let Some(layer) = self.stack.get_mut(id) else {
                return Err("layer no longer exists".to_owned());
            };
            let Some((local_path, asset)) = layer.reload_target() else {
                return Err("only local single-raster layers support disk reload".to_owned());
            };
            let local_path = local_path.to_path_buf();
            let old_stream = asset.meta().stream_key();
            let old_spec = asset.meta().spec;
            let crs_override_epoch = asset.geo().crs_override_epoch();
            let old_fingerprint_hex = asset.fingerprint_hex().to_owned();
            let crs_override = asset.geo().crs_override().cloned();
            layer.cancel_stats_job();
            let Some(prep) = layer.begin_reload(cancel.clone()) else {
                return Err("only local single-raster layers support disk reload".to_owned());
            };
            let request = ReloadRequest {
                id,
                reload_seq: prep.reload_seq,
                crs_override_epoch,
                path: local_path,
                old_fingerprint_hex,
                clear_old_disk_cache: false,
                crs_override,
                cancel,
            };
            (request, prep, old_stream, old_spec)
        };
        if let Some(prev) = prep.old_cancel {
            prev.cancel();
        }
        self.click_inspect.clear();

        let unshared = self.stack.count_sharing_source(prep.old_source) <= 1;
        request.clear_old_disk_cache = unshared;

        // Cancel in-flight jobs, rotate source write tokens, purge queued disk
        // writes, and clear runtime caches BEFORE `io_worker` runs
        // `clear_source` so no pre-reload tile can poison SQLite, while
        // preserving sibling layers that share `old_source`.
        let mut purge_sources = Vec::new();
        let mut prune_streams = Vec::new();
        self.release_sources_and_streams(
            &[prep.old_source],
            &[old_stream],
            &[(prep.old_source, old_spec)],
            Some(1),
            &mut purge_sources,
            &mut prune_streams,
        );

        if !self.io_worker.send(OverlayIoCmd::Reload(request)) {
            if let Some(layer) = self.stack.get_mut(id) {
                layer.abort_reload();
            }
            self.runtime.request_reschedule();
            return Err("overlay I/O worker is unavailable".to_owned());
        }

        self.bump_overlay_rev();
        Ok(OverlayMutation {
            changed: true,
            topology_changed: true,
            purge_sources,
            prune_streams,
        })
    }

    /// Drain completed background local open/reload results, remote COG &
    /// Band Math recipe open results, and sampled band-statistics completions.
    pub(crate) fn poll_io_events(&mut self) -> (Vec<OverlayIoEvent>, OverlayMutation) {
        let mut events = Vec::new();
        let mut mutation = OverlayMutation::default();
        let workspace_epoch = self.runtime.workspace_epoch();

        while let Some(res) = self.io_worker.try_recv() {
            match res {
                OverlayIoResult::Opened(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_opened_result(*payload, &mut events, &mut mutation);
                }
                OverlayIoResult::Reloaded(payload) => {
                    self.handle_reloaded_result(*payload, &mut events, &mut mutation);
                }
            }
        }

        for remote in self.remote_opener.drain() {
            match remote {
                RemoteOpenResult::Single(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_remote_single_result(payload, &mut events, &mut mutation);
                }
                RemoteOpenResult::BandMath(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_remote_band_math_result(*payload, &mut events, &mut mutation);
                }
                RemoteOpenResult::TimelineEpoch(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_timeline_epoch_result(payload, &mut events, &mut mutation);
                }
                RemoteOpenResult::DemMosaicGeocell(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_dem_mosaic_geocell_result(payload, &mut mutation);
                }
                RemoteOpenResult::CatalogDiscover(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_catalog_discover_result(payload, &mut mutation);
                }
                RemoteOpenResult::CatalogHydrate(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_catalog_hydrate_result(payload, &mut mutation);
                }
                RemoteOpenResult::CatalogSceneOpen(payload) => {
                    if payload.epoch != workspace_epoch {
                        continue;
                    }
                    self.handle_catalog_scene_open_result(payload, &mut mutation);
                }
            }
        }

        let (stats_scene_changed, stats_summary_changed) =
            self.band_stats.drain_into(&mut self.stack);
        if stats_scene_changed {
            mutation.changed = true;
        }
        if stats_summary_changed {
            self.bump_overlay_rev();
        }
        let _ = self.click_inspect.poll();

        (events, mutation)
    }

    fn handle_opened_result(
        &mut self,
        payload: OpenedPayload,
        events: &mut Vec<OverlayIoEvent>,
        mutation: &mut OverlayMutation,
    ) {
        let OpenedPayload {
            path,
            fly_to,
            options,
            restore_id,
            outcome,
            ..
        } = payload;
        match outcome {
            Ok((source, frame)) => {
                let id = LayerId(alloc_seq(&mut self.next_layer_id));
                let relaid = alloc_seq(&mut self.next_relaid);
                let event_path = path.clone();
                let layer = OverlayLayer::from_source(id, path, source, frame, options, relaid);
                let bounds = self.insert_opened_layer(layer, mutation);
                events.push(OverlayIoEvent::Opened {
                    id,
                    path: event_path,
                    bounds,
                    fly_to,
                    restore_id,
                });
            }
            Err(err) => {
                events.push(OverlayIoEvent::Failed {
                    path,
                    error: err.message,
                    can_assign_crs: err.can_assign_crs,
                    restore_id,
                });
            }
        }
    }

    fn handle_remote_single_result(
        &mut self,
        payload: RemoteSingleOpenPayload,
        events: &mut Vec<OverlayIoEvent>,
        mutation: &mut OverlayMutation,
    ) {
        let RemoteSingleOpenPayload {
            title,
            meta,
            options,
            fly_to,
            restore_id,
            outcome,
            ..
        } = payload;
        match outcome {
            Ok((prefetcher, source, frame)) => {
                let id = LayerId(alloc_seq(&mut self.next_layer_id));
                let relaid = alloc_seq(&mut self.next_relaid);
                let display_url = meta.display_url.clone();
                let layer = OverlayLayer::from_remote_source(RemoteLayerSpec {
                    id,
                    title: title.clone(),
                    meta,
                    prefetcher,
                    source,
                    frame,
                    options,
                    relaid,
                });
                let bounds = self.insert_opened_layer(layer, mutation);
                events.push(OverlayIoEvent::RemoteOpened {
                    id,
                    title,
                    display_url,
                    kind: super::super::RemoteLayerKind::SingleCog,
                    bounds,
                    fly_to,
                    restore_id,
                });
            }
            Err(error) => {
                events.push(OverlayIoEvent::RemoteFailed {
                    title,
                    display_url: meta.display_url,
                    kind: super::super::RemoteLayerKind::SingleCog,
                    error,
                    restore_id,
                });
            }
        }
    }

    pub(super) fn build_band_math_assets(
        &mut self,
        opened_bands: Vec<OpenedBandAsset>,
        opened_qa: Option<OpenedBandAsset>,
        context_label: &str,
    ) -> Result<(Vec<RasterAsset>, Option<RasterAsset>), String> {
        let band_assets: Vec<RasterAsset> = opened_bands
            .into_iter()
            .map(|b| {
                let relaid = alloc_seq(&mut self.next_relaid);
                build_scientific_band_asset(b, relaid)
            })
            .collect::<Result<_, _>>()?;
        let qa_asset = opened_qa.and_then(|s| {
            let relaid = alloc_seq(&mut self.next_relaid);
            match build_qa_band_asset(s, relaid) {
                Ok(asset) => Some(asset),
                Err(err) => {
                    tracing::warn!(
                        context = %context_label,
                        error = %err,
                        "Optional QA asset stream incompatible; continuing without cloud mask"
                    );
                    None
                }
            }
        });
        Ok((band_assets, qa_asset))
    }

    fn build_band_math_operands(
        &mut self,
        opened_operands: Vec<OpenedBandOperand>,
        opened_qa: Option<OpenedBandAsset>,
        normalize_vertical_metres: bool,
        context_label: &str,
    ) -> Result<(Vec<BandMathBand>, Option<RasterAsset>), String> {
        let mut bands = Vec::with_capacity(opened_operands.len());
        for op in opened_operands {
            match op {
                OpenedBandOperand::Asset(asset) => {
                    let relaid = alloc_seq(&mut self.next_relaid);
                    let built = build_scientific_band_asset(*asset, relaid)?;
                    bands.push(BandMathBand::from_asset(built, normalize_vertical_metres));
                }
                OpenedBandOperand::DemMosaic { preset, base_url } => {
                    let custom_base_url = super::super::dem_mosaic::sanitize_dem_mosaic_base_url(
                        Some(&base_url),
                        preset,
                    );
                    let req = DemMosaicOpenRequest {
                        title: None,
                        preset,
                        custom_base_url,
                        visible: true,
                        opacity: 1.0,
                        relief: None,
                        terrain_drape: false,
                    };
                    bands.push(BandMathBand::from_dem_mosaic(
                        DemMosaicLayerData::from_request(req),
                    ));
                }
            }
        }
        let qa_asset = opened_qa.and_then(|s| {
            let relaid = alloc_seq(&mut self.next_relaid);
            match build_qa_band_asset(s, relaid) {
                Ok(asset) => Some(asset),
                Err(err) => {
                    tracing::warn!(
                        context = %context_label,
                        error = %err,
                        "Optional QA asset stream incompatible; continuing without cloud mask"
                    );
                    None
                }
            }
        });
        Ok((bands, qa_asset))
    }

    fn handle_remote_band_math_result(
        &mut self,
        payload: RemoteBandMathOpenPayload,
        events: &mut Vec<OverlayIoEvent>,
        mutation: &mut OverlayMutation,
    ) {
        let RemoteBandMathOpenPayload {
            title,
            display_url,
            recipe_id,
            qa_schema,
            visible,
            opacity,
            style: saved_style,
            fly_to,
            restore_id,
            outcome,
            ..
        } = payload;
        let requires_vertical = saved_style
            .as_ref()
            .map(crate::layers::BandMathStyleSpec::resolved_requires_vertical_metres)
            .or_else(|| {
                recipe_id
                    .as_deref()
                    .and_then(find_product_recipe)
                    .map(|r| r.requires_vertical_metres())
            })
            .unwrap_or(false);
        let built = outcome
            .map_err(super::super::remote_opener::OpenSlotError::into_message)
            .and_then(|(opened_bands, opened_qa)| {
                self.build_band_math_operands(opened_bands, opened_qa, requires_vertical, &title)
            });

        match built {
            Ok((band_operands, qa_asset)) => {
                let id = LayerId(alloc_seq(&mut self.next_layer_id));
                let style = match saved_style {
                    Some(spec) => BandMathStyle::from_spec(&spec, qa_asset.is_some()),
                    None => BandMathStyle::from_recipe_id(
                        recipe_id.as_deref().unwrap_or("ndvi"),
                        qa_schema,
                        qa_asset.is_some(),
                    ),
                };
                let layer = OverlayLayer::from_band_math_operands(
                    id,
                    title.clone(),
                    band_operands,
                    qa_asset,
                    style,
                    visible,
                    opacity,
                );
                let bounds = self.insert_opened_layer(layer, mutation);
                events.push(OverlayIoEvent::RemoteOpened {
                    id,
                    title,
                    display_url,
                    kind: super::super::RemoteLayerKind::BandMath,
                    bounds,
                    fly_to,
                    restore_id,
                });
            }
            Err(error) => {
                events.push(OverlayIoEvent::RemoteFailed {
                    title,
                    display_url,
                    kind: super::super::RemoteLayerKind::BandMath,
                    error,
                    restore_id,
                });
            }
        }
    }

    fn handle_reloaded_result(
        &mut self,
        reloaded: ReloadedPayload,
        events: &mut Vec<OverlayIoEvent>,
        mutation: &mut OverlayMutation,
    ) {
        let ReloadedPayload {
            id,
            reload_seq,
            crs_override_epoch,
            path,
            outcome,
        } = reloaded;
        let (old_src, new_src, old_stream, old_spec) = {
            let Some(slot) = self.stack.get_mut(id) else {
                return;
            };
            if !slot.matches_reload_seq(reload_seq) {
                // Layer was superseded by a newer reload trigger.
                return;
            }
            match outcome {
                Ok((source, mut frame)) => {
                    // If `override_layer_crs` ran while this reload was in flight,
                    // re-bind the reloaded source against the live `crs_override`
                    // so it never silently reverts.
                    let (live_epoch, live_override, old_stream, old_spec) = {
                        let Some(asset) = slot.single_asset() else {
                            return;
                        };
                        (
                            asset.geo().crs_override_epoch(),
                            asset.geo().crs_override().cloned(),
                            asset.meta().stream_key(),
                            asset.meta().spec,
                        )
                    };
                    if live_epoch != crs_override_epoch {
                        match bind_frame_with_override(source.description(), live_override.as_ref())
                        {
                            Ok(rebound) => frame = rebound,
                            Err(error) => {
                                slot.fail_reload(error.clone());
                                mutation.changed = true;
                                mutation.topology_changed = true;
                                events.push(OverlayIoEvent::ReloadFailed {
                                    path,
                                    error,
                                    can_assign_crs: true,
                                });
                                self.bump_overlay_rev();
                                return;
                            }
                        }
                    }
                    let new_src = source.source_id();
                    let relaid = alloc_seq(&mut self.next_relaid);
                    let Some(old_src) = slot.replace_reloaded(path, source, frame, relaid) else {
                        return;
                    };
                    (old_src, new_src, old_stream, old_spec)
                }
                Err(err) => {
                    slot.fail_reload(err.message.clone());
                    // Reload failed: leave the existing layer intact and
                    // resume normal rendering on the next frame.
                    mutation.changed = true;
                    mutation.topology_changed = true;
                    events.push(OverlayIoEvent::ReloadFailed {
                        path,
                        error: err.message,
                        can_assign_crs: err.can_assign_crs,
                    });
                    self.bump_overlay_rev();
                    return;
                }
            }
        };

        // Purge runtime/GPU state for `new_src`, and only purge `old_src` when
        // identical (`new_src == old_src`, explicit cache bypass) or when no
        // sibling layer still references `old_src`.
        if new_src != old_src {
            self.release_sources_and_streams(
                &[old_src],
                &[old_stream],
                &[(old_src, old_spec)],
                Some(0),
                &mut mutation.purge_sources,
                &mut mutation.prune_streams,
            );
        }
        self.bump_overlay_rev();
        self.click_inspect.clear();
        self.purge_source(new_src);
        mutation.purge_sources.push(new_src);
        mutation.changed = true;
        mutation.topology_changed = true;
        self.request_band_stats_if_needed(id);
        events.push(OverlayIoEvent::Reloaded { id });
    }
}
