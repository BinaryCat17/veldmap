//! Blocking off-UI-thread local/remote COG, `Timeline` epoch, and `DemMosaic`
//! geocell openers shared across analytics, Float32 GeoTIFF export, and
//! Click-to-Inspect.

use std::borrow::Cow;
use std::sync::Arc;

use veldmap_core::domain::{
    find_sensor_profile, find_sensor_profile_by_collection, find_sensor_profile_by_platform,
};
use veldmap_core::geo::Frame;
use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{BandKey, NodataOverride, PixelFormat};
use veldmap_net::{RangeOpenError, StacItem, StacItemFlightCache};
use veldmap_raster::{ExternalBandMeta, RasterSource};

use super::super::band_math::BandMathStyleSpec;
use super::super::dem_mosaic::{DemMosaicPreset, GeocellCoord};
use super::super::mosaic::{CatalogSceneOpenSpec, CatalogStreamKind, resolve_stac_item_open_plan};
use super::super::opener::{open_local_raster, open_remote_cog_source};
use super::super::prefetch::RemotePrefetcher;
use super::super::remote_opener::{
    RemoteAssetMetaInput, RemoteOpenError, RemoteRefreshContext, build_remote_asset_meta,
    fetch_refreshed_prefetcher, open_prefetcher_with_optional_refresh,
};
use super::super::runtime::OverlayRuntime;
use super::super::timeline::TimelineEpochSourceSpec;
use super::super::{BandMathAssetOpenSpec, RemoteCogSourceSpec};
use super::{
    AnalyticsEpochPlan, BandInputSpec, EvalBandInput, EvalRuntimeCtx, QaMaskConfig, ScalarEvalSpec,
    finest_gsd_eval_band_index,
};

/// Synchronously open a remote COG off the Tokio runtime (reusing the shared
/// `StacItemFlightCache` with the workspace `scope_epoch` for 1-retry `401`/`403`
/// asset refresh).
fn open_remote_cog_blocking(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    remote: &RemoteCogSourceSpec,
    cancel: &CancelToken,
) -> Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let net = rt.online_net()?;
    let (trimmed_url, meta) = build_remote_asset_meta(
        RemoteAssetMetaInput {
            url: remote.url.clone(),
            auth_mode: remote.auth_mode,
            external_bands: remote.external_bands.clone(),
            stac_item_href: remote.stac_item_href.clone(),
            asset_key: remote.asset_key.clone(),
            refresh_policy: remote.refresh_policy.clone(),
        },
        None,
    )?;
    let refresh = RemoteRefreshContext::from_meta(workspace_epoch, &meta, flight_cache);
    let extra_headers = remote.extra_headers.clone();
    let prefetcher = net
        .handle()
        .block_on(open_prefetcher_with_optional_refresh(
            &net,
            &trimmed_url,
            extra_headers,
            refresh,
            cancel,
        ))
        .map_err(|err| map_remote_open_err(err, cancel))?;
    let (source, frame) =
        open_remote_cog_source(&prefetcher, &remote.external_bands, &rt.budget, cancel).map_err(
            |e| {
                if cancel.is_cancelled() {
                    "cancelled".to_owned()
                } else {
                    e.message
                }
            },
        )?;
    Ok((prefetcher, source, frame))
}

fn map_remote_open_err(err: RemoteOpenError, cancel: &CancelToken) -> String {
    if cancel.is_cancelled() || err.is_cancelled() {
        "cancelled".to_owned()
    } else {
        err.to_string()
    }
}

/// Perform a single-attempt STAC `stac_item_href` refresh and reopen for one
/// remote COG descriptor off the Tokio runtime, returning the fresh
/// `(RemotePrefetcher, Arc<dyn RasterSource>, Frame)`.
pub(in crate::layers) fn refresh_remote_cog_blocking(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    remote: &RemoteCogSourceSpec,
    cancel: &CancelToken,
) -> Result<(RemotePrefetcher, Arc<dyn RasterSource>, Frame), String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let ref_ctx = RemoteRefreshContext::from_source_spec(workspace_epoch, remote, flight_cache)?;
    let net = rt.online_net()?;
    let prefetcher = net
        .handle()
        .block_on(fetch_refreshed_prefetcher(&net, &ref_ctx, cancel))
        .map_err(|err| map_remote_open_err(err, cancel))?;
    let (source, frame) =
        open_remote_cog_source(&prefetcher, &remote.external_bands, &rt.budget, cancel).map_err(
            |e| {
                if cancel.is_cancelled() {
                    "cancelled".to_owned()
                } else {
                    e.message
                }
            },
        )?;
    Ok((prefetcher, source, frame))
}

/// Perform a single-attempt STAC `stac_item_href` refresh and reopen for an
/// already-open remote [`BandInputSpec`] using [`EvalRuntimeCtx`].
pub(crate) fn refresh_and_reopen_remote_band_ctx(
    eval_ctx: &EvalRuntimeCtx,
    input: &BandInputSpec,
    cancel: &CancelToken,
) -> Result<BandInputSpec, String> {
    let Some(remote) = input.refresh_remote.as_ref() else {
        return Err("remote asset has no STAC refresh metadata".to_owned());
    };
    let (prefetcher, source, frame) = refresh_remote_cog_blocking(
        &eval_ctx.runtime,
        eval_ctx.workspace_epoch,
        &eval_ctx.flight_cache,
        remote,
        cancel,
    )?;

    let mut refreshed = input.clone();
    refreshed.source = source;
    refreshed.frame = Arc::new(frame);
    refreshed.prefetcher = Some(prefetcher);
    Ok(refreshed)
}

/// Stream/open an unopened `Timeline` epoch off the UI thread directly into an
/// owned [`ScalarEvalSpec`] without mutating `LayerStack` or touching the
/// interactive 6-epoch GPU LRU.
///
/// When `open_optional_qa` is `false` and `QA` cloud masking is disabled,
/// remote/local `QA` assets are skipped to avoid unnecessary HTTP Range opens
/// during zonal statistics scans.
///
/// Callers should drop the returned [`ScalarEvalSpec`] immediately after
/// scanning the epoch so per-epoch [`RemotePrefetcher`] handles are
/// released promptly.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit timeline epoch parameters keep off-UI-thread opening stateless and decoupled from TimelineLayerData"
)]
pub(crate) fn open_timeline_epoch_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    epoch: &AnalyticsEpochPlan,
    band_math_style: Option<&BandMathStyleSpec>,
    band_math_formula_label: Option<&str>,
    preferred_band: Option<BandKey>,
    single_nodata_override: NodataOverride,
    open_optional_qa: bool,
    cancel: &CancelToken,
) -> Result<ScalarEvalSpec, String> {
    if let Some(ready) = &epoch.ready {
        return Ok(ready.clone());
    }
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let rt = &eval_ctx.runtime;
    match &epoch.source {
        TimelineEpochSourceSpec::LocalSingle { path, crs_override } => {
            let (source, frame) = open_local_raster(
                path,
                &rt.fingerprint_cache,
                &rt.budget,
                false,
                crs_override.as_ref(),
                cancel,
            )
            .map_err(|e| e.message)?;
            build_single_epoch_eval_spec(
                &epoch.label,
                source,
                frame,
                None,
                None,
                preferred_band,
                single_nodata_override,
            )
        }
        TimelineEpochSourceSpec::RemoteSingle { remote } => {
            let (range, source, frame) = open_remote_cog_blocking(
                rt,
                eval_ctx.workspace_epoch,
                &eval_ctx.flight_cache,
                remote,
                cancel,
            )?;
            build_single_epoch_eval_spec(
                &epoch.label,
                source,
                frame,
                Some(range),
                Some(remote.clone()),
                preferred_band,
                single_nodata_override,
            )
        }
        TimelineEpochSourceSpec::BandMath { bands, qa } => {
            let style = band_math_style.ok_or_else(|| {
                "Timeline Band Math epoch is missing BandMathStyleSpec".to_owned()
            })?;
            open_band_math_assets_for_eval(
                eval_ctx,
                &epoch.date_label,
                bands,
                qa.as_ref(),
                style,
                band_math_formula_label,
                open_optional_qa,
                cancel,
            )
        }
    }
}

/// Open a hydrated catalog [`StacItem`] for analytical scalar evaluation off
/// the UI thread, sharing [`resolve_stac_item_open_plan`] and per-band COG
/// opening with `Timeline` without mutating `LayerStack` or GPU LRU caches.
///
/// Callers must drop the returned [`ScalarEvalSpec`] immediately after
/// scanning the epoch so per-epoch remote prefetcher handles are released.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit catalog item opener forwards sensor profile, recipe, style, QA toggle, and cancel token"
)]
pub(crate) fn open_catalog_item_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    sensor_profile_id: Option<&str>,
    item: &StacItem,
    recipe_id: &str,
    style: &BandMathStyleSpec,
    formula_label: &str,
    open_optional_qa: bool,
    cancel: &CancelToken,
) -> Result<ScalarEvalSpec, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let profile = sensor_profile_id
        .and_then(find_sensor_profile)
        .or_else(|| {
            item.collection
                .as_deref()
                .and_then(find_sensor_profile_by_collection)
        })
        .or_else(|| {
            item.platform
                .as_deref()
                .and_then(find_sensor_profile_by_platform)
        })
        .or_else(|| find_sensor_profile("sentinel-2-l2a"))
        .ok_or_else(|| "No sensor profile available for catalog scene".to_owned())?;
    let Some(CatalogSceneOpenSpec::BandMath { bands, qa }) = resolve_stac_item_open_plan(
        &profile,
        item,
        &CatalogStreamKind::BandMath(recipe_id.to_owned()),
    ) else {
        return Err(format!(
            "Scene '{}' is missing required bands for recipe '{recipe_id}'",
            item.id
        ));
    };
    let effective_style: Cow<'_, BandMathStyleSpec> = match &profile.qa_schema {
        Some(schema) if schema.id() != style.qa_schema.id() => {
            let mut aligned = style.clone();
            aligned.qa_mask_bits = schema.default_masked_bits();
            aligned.qa_schema = schema.clone();
            Cow::Owned(aligned)
        }
        None if style.qa_mask_enabled => {
            let mut aligned = style.clone();
            aligned.qa_mask_enabled = false;
            Cow::Owned(aligned)
        }
        _ => Cow::Borrowed(style),
    };
    let date_label = item.datetime.as_deref().unwrap_or(&item.id);
    open_band_math_assets_for_eval(
        eval_ctx,
        date_label,
        &bands,
        qa.as_ref(),
        &effective_style,
        Some(formula_label),
        open_optional_qa,
        cancel,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared BandMath asset opener serves both Timeline epochs and CatalogMosaic seasonal series"
)]
fn open_band_math_assets_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    date_label: &str,
    bands: &[BandMathAssetOpenSpec],
    qa: Option<&BandMathAssetOpenSpec>,
    style: &BandMathStyleSpec,
    formula_label: Option<&str>,
    open_optional_qa: bool,
    cancel: &CancelToken,
) -> Result<ScalarEvalSpec, String> {
    let rt = &eval_ctx.runtime;
    let Some(compiled_expr) = style.mode.compile_scalar() else {
        return Err("RGB composite does not produce scalar values".to_owned());
    };
    let mut opened_bands = Vec::with_capacity(bands.len());
    for spec in bands {
        opened_bands.push(EvalBandInput::Single(Box::new(open_band_asset_for_eval(
            rt,
            eval_ctx.workspace_epoch,
            &eval_ctx.flight_cache,
            spec,
            None,
            cancel,
        )?)));
    }
    if opened_bands.len() < compiled_expr.required_bands() {
        return Err(format!(
            "Band Math epoch requires at least {} bands",
            compiled_expr.required_bands()
        ));
    }
    let qa_mask = QaMaskConfig {
        schema: style.qa_schema.clone(),
        enabled: style.qa_mask_enabled,
        mask_bits: style.qa_mask_bits,
    };
    let opened_qa = match qa {
        Some(spec) if style.qa_mask_enabled => Some(
            open_band_asset_for_eval(
                rt,
                eval_ctx.workspace_epoch,
                &eval_ctx.flight_cache,
                spec,
                Some((&qa_mask.schema, qa_mask.mask_bits)),
                cancel,
            )
            .map_err(|err| {
                if cancel.is_cancelled() {
                    "cancelled".to_owned()
                } else {
                    format!("QA cloud mask failed to open: {err}")
                }
            })?,
        ),
        Some(spec) if open_optional_qa => match open_band_asset_for_eval(
            rt,
            eval_ctx.workspace_epoch,
            &eval_ctx.flight_cache,
            spec,
            Some((&qa_mask.schema, qa_mask.mask_bits)),
            cancel,
        ) {
            Ok(input) => Some(input),
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                tracing::warn!(
                    epoch = %date_label,
                    error = %err,
                    "Analytics continuing without disabled optional QA asset for epoch"
                );
                None
            }
        },
        Some(_) | None => None,
    };
    let canonical_band_idx = finest_gsd_eval_band_index(&opened_bands);
    let formula_label = formula_label
        .map(str::to_owned)
        .unwrap_or_else(|| style.recipe_label.clone());
    let ref_units = opened_bands
        .get(canonical_band_idx)
        .and_then(EvalBandInput::as_single)
        .and_then(|b| b.units.as_deref());
    let output_unit = style.resolve_output_units_str(ref_units);
    let canonical_ref = opened_bands
        .get(canonical_band_idx)
        .and_then(EvalBandInput::as_single)
        .or_else(|| opened_bands.iter().find_map(EvalBandInput::as_single))
        .cloned()
        .ok_or_else(|| {
            "Band Math layer must include at least one concrete raster band".to_owned()
        })?;
    Ok(ScalarEvalSpec::BandMath {
        expr: Box::new(compiled_expr),
        diff_sign: style.mode.diff_sign(),
        formula_label,
        output_unit,
        bands: opened_bands,
        canonical_band_idx,
        canonical_ref: Box::new(canonical_ref),
        qa: opened_qa.map(Box::new),
        qa_mask,
    })
}

fn build_single_epoch_eval_spec(
    label: &str,
    source: Arc<dyn RasterSource>,
    frame: Frame,
    prefetcher: Option<RemotePrefetcher>,
    refresh_remote: Option<RemoteCogSourceSpec>,
    preferred_band: Option<BandKey>,
    nodata_override: NodataOverride,
) -> Result<ScalarEvalSpec, String> {
    let desc = source.description();
    let target_band = preferred_band
        .filter(|&k| desc.band_info(k).is_some())
        .or_else(|| desc.data_bands().next().map(|b| b.band_key))
        .ok_or_else(|| {
            format!("'{label}' has no quantitative GeoTIFF/COG bands for analytical evaluation")
        })?;
    let band_label = desc
        .band_info(target_band)
        .and_then(|info| info.name.clone())
        .unwrap_or_else(|| "Band 1".to_owned());
    let input = BandInputSpec::from_source(
        source,
        Arc::new(frame),
        target_band,
        PixelFormat::R32Float,
        None,
        nodata_override,
        prefetcher,
        refresh_remote,
    );
    Ok(ScalarEvalSpec::Single { input, band_label })
}

fn open_band_asset_for_eval(
    rt: &OverlayRuntime,
    workspace_epoch: u64,
    flight_cache: &StacItemFlightCache,
    spec: &BandMathAssetOpenSpec,
    qa_mask: Option<(&veldmap_core::domain::QaMaskSchema, u32)>,
    cancel: &CancelToken,
) -> Result<BandInputSpec, String> {
    let is_qa = qa_mask.is_some();
    let (source, frame, prefetcher, band, refresh_remote) = match spec {
        BandMathAssetOpenSpec::Local {
            label,
            path,
            crs_override,
            band,
        } => {
            let (source, frame) = open_local_raster(
                path,
                &rt.fingerprint_cache,
                &rt.budget,
                false,
                crs_override.as_ref(),
                cancel,
            )
            .map_err(|e| format!("{label}: {}", e.message))?;
            (source, frame, None, *band, None)
        }
        BandMathAssetOpenSpec::Remote {
            label,
            remote,
            band,
        } => {
            let (prefetcher, source, frame) =
                open_remote_cog_blocking(rt, workspace_epoch, flight_cache, remote, cancel)
                    .map_err(|e| format!("{label}: {e}"))?;
            (source, frame, Some(prefetcher), *band, Some(remote.clone()))
        }
        BandMathAssetOpenSpec::DemMosaic { label, .. } => {
            return Err(format!(
                "{label}: DEM mosaic operands are not supported in timeline epoch eval"
            ));
        }
    };

    let format = if is_qa {
        source
            .description()
            .band_info(band)
            .and_then(|b| b.sample_type.categorical_pixel_format())
            .unwrap_or(PixelFormat::R8Uint)
    } else {
        PixelFormat::R32Float
    };
    Ok(BandInputSpec::from_source(
        source,
        Arc::new(frame),
        band,
        format,
        qa_mask,
        NodataOverride::Source,
        prefetcher,
        refresh_remote,
    ))
}

/// Open a single unopened `1°×1°` `DemMosaic` geocell URL off the UI thread
/// (shared by analytics, GeoTIFF export, and on-click Click-to-Inspect),
/// releasing its initial HTTP head pin immediately and returning `Ok(None)`
/// when the server responds with HTTP `404 Not Found` (absent / ocean geocell).
pub(in crate::layers) fn open_dem_mosaic_geocell_url(
    rt: &OverlayRuntime,
    url: &str,
    cancel: &CancelToken,
) -> Result<Option<BandInputSpec>, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let net = rt.online_net()?;
    let prefetcher = match RemotePrefetcher::open_http_range_blocking(&net, url, Vec::new(), cancel)
    {
        Ok(src) => src,
        Err(err) if err.is_cancelled() || cancel.is_cancelled() => {
            return Err("cancelled".to_owned());
        }
        Err(RangeOpenError::HttpStatus { code: 404, .. }) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned());
    }
    let external_bands = [ExternalBandMeta {
        scale: None,
        offset: None,
        nodata: None,
        unit: Some("m".to_owned()),
    }];
    let (source, frame) = open_remote_cog_source(&prefetcher, &external_bands, &rt.budget, cancel)
        .map_err(|e| {
            if cancel.is_cancelled() {
                "cancelled".to_owned()
            } else {
                e.message
            }
        })?;

    let mut input = BandInputSpec::from_source(
        source,
        Arc::new(frame),
        BandKey::Index(0),
        PixelFormat::R32Float,
        None,
        NodataOverride::Source,
        Some(prefetcher),
        None,
    );
    input.units = input.units.or_else(|| Some("m".to_owned()));
    Ok(Some(input))
}

/// Open a single unopened `1°×1°` `DemMosaic` geocell off the UI thread for
/// analytics or single-geocell Float32 GeoTIFF export, releasing its initial
/// HTTP head pin immediately and returning `Ok(None)` when the server responds
/// with HTTP `404 Not Found` (absent / ocean geocell).
pub(crate) fn open_dem_mosaic_geocell_for_eval(
    eval_ctx: &EvalRuntimeCtx,
    preset: DemMosaicPreset,
    base_url: &str,
    coord: GeocellCoord,
    cancel: &CancelToken,
) -> Result<Option<BandInputSpec>, String> {
    let url = preset.geocell_url(base_url, coord);
    open_dem_mosaic_geocell_url(&eval_ctx.runtime, &url, cancel)
}
