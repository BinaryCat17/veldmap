//! Pure domain-localized Lens resolver and cross-layer role filter for the
//! Lenses & Sources Sidebar.
//!
//! Ensures cross-layer elevation recipes such as `"chm"` (`DSM − DEM`) and
//! sensor-unsupported recipes (e.g., SAR `VV/VH dB` on optical Sentinel-2) are
//! surfaced with clear disabled explanations rather than dispatched onto an
//! incompatible source.

use veldmap_core::domain::{DomainPack, ProductRecipe, find_product_recipe, find_sensor_profile};

use crate::layers::{CatalogMosaicLens, LayerId, LayerSummary, LayerSummaryKind};

/// Active target layer (or lazy live-mosaic open) controlled by the 1-click
/// Lens radio list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LensTarget {
    /// Switch the lens on an existing live `CatalogMosaic` layer.
    CatalogMosaic(LayerId),
    /// Lazily open a new live Sentinel-2 L2A `CatalogMosaic` with the chosen lens.
    OpenCatalogMosaic,
    /// Toggle or switch a reversible `LocalLens` on a multispectral `SingleRaster`.
    LocalRaster(LayerId),
}

/// One domain-localized Lens entry in the 1-click radio list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LensOption {
    pub(crate) recipe_id: String,
    pub(crate) label: String,
    pub(crate) short_label: String,
    pub(crate) description: String,
    pub(crate) active: bool,
    pub(crate) enabled: bool,
    pub(crate) disabled_reason: Option<String>,
    pub(crate) target: LensTarget,
}

/// Resolved group of 1-click Lenses for the current [`DomainPack`] and loaded
/// layer stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LensGroup {
    pub(crate) target_label: String,
    pub(crate) target: LensTarget,
    /// True when targeting a local multispectral `SingleRaster` that can
    /// revert cleanly to raw/native display bands.
    pub(crate) show_raw_reset: bool,
    /// True when the targeted local raster is currently displaying raw bands
    /// (`local_lens.active_recipe_id.is_none()`).
    pub(crate) raw_reset_active: bool,
    pub(crate) options: Vec<LensOption>,
}

/// Return `true` when `recipe` combines two separate elevation rasters (e.g.
/// `CHM = Local DSM - Global COP-DEM`) and must never be dispatched as a
/// single-sensor optical Lens on Sentinel-2 or a single local file.
pub(crate) fn is_cross_layer_recipe(recipe: &ProductRecipe) -> bool {
    recipe.id.eq_ignore_ascii_case("chm") || recipe.requires_vertical_metres()
}

/// Convert a built-in optical `recipe_id` into a [`CatalogMosaicLens`].
pub(crate) fn catalog_lens_for_recipe_id(recipe_id: &str) -> CatalogMosaicLens {
    if recipe_id.eq_ignore_ascii_case("true_color") {
        CatalogMosaicLens::TrueColor
    } else {
        CatalogMosaicLens::analytical(recipe_id)
    }
}

fn catalog_lens_matches_recipe(lens: &CatalogMosaicLens, recipe_id: &str) -> bool {
    match lens {
        CatalogMosaicLens::TrueColor => recipe_id.eq_ignore_ascii_case("true_color"),
        CatalogMosaicLens::Analytical(active_id) => active_id.eq_ignore_ascii_case(recipe_id),
    }
}

fn is_lens_capable_single_raster(layer: &LayerSummary) -> bool {
    matches!(
        &layer.kind,
        LayerSummaryKind::SingleRaster(single)
            if single.local_lens.active_recipe_id.is_some()
                || !single.local_lens.available_recipe_ids.is_empty()
    )
}

fn is_lens_target_layer(layer: &LayerSummary) -> bool {
    matches!(layer.kind, LayerSummaryKind::CatalogMosaic(_)) || is_lens_capable_single_raster(layer)
}

/// Resolve the active Lens target and role-filtered 1-click [`LensOption`]
/// list for `domain_pack` against `layers`.
pub(crate) fn resolve_domain_lenses(
    domain_pack: &DomainPack,
    layers: &[LayerSummary],
) -> LensGroup {
    // Prefer the topmost visible lens-capable layer (live CatalogMosaic or
    // multispectral local SingleRaster); fall back to the topmost hidden one
    // before offering lazy Sentinel-2 streaming.
    let target_layer = layers
        .iter()
        .rev()
        .find(|l| l.visible && is_lens_target_layer(l))
        .or_else(|| layers.iter().rev().find(|l| is_lens_target_layer(l)));

    enum ResolvedTarget<'a> {
        Catalog {
            id: LayerId,
            label: String,
            active_lens: &'a CatalogMosaicLens,
        },
        Local {
            id: LayerId,
            label: String,
            active_recipe_id: Option<&'a str>,
            available_recipe_ids: &'a [String],
        },
        LazyCatalog {
            label: String,
        },
    }

    let resolved = match target_layer {
        Some(layer) => match &layer.kind {
            LayerSummaryKind::CatalogMosaic(cm) => ResolvedTarget::Catalog {
                id: layer.id,
                label: format!("Live Sentinel-2 ({})", layer.name),
                active_lens: &cm.lens,
            },
            LayerSummaryKind::SingleRaster(single) => ResolvedTarget::Local {
                id: layer.id,
                label: format!("Local · {}", layer.name),
                active_recipe_id: single.local_lens.active_recipe_id.as_deref(),
                available_recipe_ids: &single.local_lens.available_recipe_ids,
            },
            _ => ResolvedTarget::LazyCatalog {
                label: "Live Sentinel-2 L2A (click to stream)".to_owned(),
            },
        },
        None => ResolvedTarget::LazyCatalog {
            label: "Live Sentinel-2 L2A (click to stream)".to_owned(),
        },
    };

    let sensor_profile = find_sensor_profile(&domain_pack.default_sensor_id)
        .or_else(|| find_sensor_profile("sentinel-2-l2a"));

    let (target, target_label, show_raw_reset, raw_reset_active) = match &resolved {
        ResolvedTarget::Catalog { id, label, .. } => {
            (LensTarget::CatalogMosaic(*id), label.clone(), false, false)
        }
        ResolvedTarget::Local {
            id,
            label,
            active_recipe_id,
            ..
        } => (
            LensTarget::LocalRaster(*id),
            label.clone(),
            true,
            active_recipe_id.is_none(),
        ),
        ResolvedTarget::LazyCatalog { label } => {
            (LensTarget::OpenCatalogMosaic, label.clone(), false, false)
        }
    };

    let mut options = Vec::with_capacity(domain_pack.recipe_ids.len());
    for rid in &domain_pack.recipe_ids {
        let Some(recipe) = find_product_recipe(rid) else {
            continue;
        };

        if is_cross_layer_recipe(&recipe) {
            options.push(LensOption {
                recipe_id: recipe.id,
                label: recipe.label,
                short_label: recipe.short_label,
                description: recipe.description,
                active: false,
                enabled: false,
                disabled_reason: Some(
                    "Requires separate DSM + DEM elevation layers — build via Advanced / EO Tools → Band Math Builder"
                        .to_owned(),
                ),
                target: target.clone(),
            });
            continue;
        }

        let (active, enabled, disabled_reason) = match &resolved {
            ResolvedTarget::Catalog { active_lens, .. } => {
                let supported = sensor_profile
                    .as_ref()
                    .is_none_or(|profile| profile.supports_recipe(&recipe));
                let reason = (!supported).then(|| {
                    let sensor = sensor_profile
                        .as_ref()
                        .map_or("active sensor", |p| p.short_name.as_str());
                    format!(
                        "{} requires bands ({}) not provided by {sensor}",
                        recipe.short_label,
                        recipe.required_roles.join(", ")
                    )
                });
                (
                    supported && catalog_lens_matches_recipe(active_lens, &recipe.id),
                    supported,
                    reason,
                )
            }
            ResolvedTarget::LazyCatalog { .. } => {
                let supported = sensor_profile
                    .as_ref()
                    .is_none_or(|profile| profile.supports_recipe(&recipe));
                let reason = (!supported).then(|| {
                    let sensor = sensor_profile
                        .as_ref()
                        .map_or("active sensor", |p| p.short_name.as_str());
                    format!(
                        "{} requires bands ({}) not provided by {sensor}",
                        recipe.short_label,
                        recipe.required_roles.join(", ")
                    )
                });
                (false, supported, reason)
            }
            ResolvedTarget::Local {
                active_recipe_id,
                available_recipe_ids,
                label,
                ..
            } => {
                let supported = available_recipe_ids
                    .iter()
                    .any(|avail| avail.eq_ignore_ascii_case(&recipe.id));
                let reason = (!supported).then(|| {
                    format!(
                        "{} requires bands ({}) missing from {label} — override roles in ▸ Raw Bands / QA / CRS",
                        recipe.short_label,
                        recipe.required_roles.join(", ")
                    )
                });
                let is_active = supported
                    && active_recipe_id.is_some_and(|cur| cur.eq_ignore_ascii_case(&recipe.id));
                (is_active, supported, reason)
            }
        };

        options.push(LensOption {
            recipe_id: recipe.id,
            label: recipe.label,
            short_label: recipe.short_label,
            description: recipe.description,
            active,
            enabled,
            disabled_reason,
            target: target.clone(),
        });
    }

    LensGroup {
        target_label,
        target,
        show_raw_reset,
        raw_reset_active,
        options,
    }
}
