//! Multi-asset Band Math validation and N-way concurrent open synchronization
//! barrier (`BandSetCollector`) shared by Band Math layer opens and
//! Band Math `Timeline` epoch opens.

use std::path::PathBuf;
use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_net::NetContext;
use veldmap_raster::ExternalBandMeta;

use super::super::asset::RemoteAssetMeta;
use super::super::runtime::OverlayRuntime;
use super::super::{
    BandMathAssetOpenSpec, CrsOverride, RemoteCogSourceSpec, StacItemRefreshPolicy,
};
use super::OpenedBandAsset;
use super::single::{RemoteAssetMetaInput, build_remote_asset_meta};

pub(super) type BandSetOutcome = Result<(Vec<OpenedBandAsset>, Option<OpenedBandAsset>), String>;

/// Shared synchronization barrier joining N concurrent required band opens +
/// optional `SCL` open and invoking `on_finish` exactly once.
pub(super) struct BandSetCollector<F>
where
    F: FnOnce(BandSetOutcome) + Send + 'static,
{
    context_label: String,
    remaining_required: usize,
    waiting_scl: bool,
    bands: Vec<Option<OpenedBandAsset>>,
    scl: Option<OpenedBandAsset>,
    settled: bool,
    cancel: CancelToken,
    on_finish: Option<F>,
}

impl<F> BandSetCollector<F>
where
    F: FnOnce(BandSetOutcome) + Send + 'static,
{
    pub(super) fn new(
        context_label: String,
        required_count: usize,
        has_scl: bool,
        cancel: CancelToken,
        on_finish: F,
    ) -> Self {
        Self {
            context_label,
            remaining_required: required_count,
            waiting_scl: has_scl,
            bands: (0..required_count).map(|_| None).collect(),
            scl: None,
            settled: false,
            cancel,
            on_finish: Some(on_finish),
        }
    }

    fn emit(&mut self, outcome: BandSetOutcome) {
        self.settled = true;
        if let Some(on_finish) = self.on_finish.take() {
            on_finish(outcome);
        }
    }

    pub(super) fn on_slot_done(
        &mut self,
        slot: Option<usize>,
        res: Result<OpenedBandAsset, String>,
    ) {
        if self.settled {
            return;
        }
        match slot {
            Some(idx) => match res {
                Ok(asset) => {
                    if let Some(entry) = self.bands.get_mut(idx) {
                        *entry = Some(asset);
                    }
                    self.remaining_required = self.remaining_required.saturating_sub(1);
                    self.maybe_finish();
                }
                Err(err) => {
                    self.cancel.cancel();
                    self.emit(Err(err));
                }
            },
            None => {
                self.waiting_scl = false;
                match res {
                    Ok(asset) => self.scl = Some(asset),
                    Err(err) => {
                        tracing::warn!(
                            context = %self.context_label,
                            error = %err,
                            "Optional SCL mask asset failed to open; continuing without cloud mask"
                        );
                    }
                }
                self.maybe_finish();
            }
        }
    }

    fn maybe_finish(&mut self) {
        if self.settled || self.remaining_required > 0 || self.waiting_scl {
            return;
        }
        let bands: Vec<OpenedBandAsset> = self.bands.iter_mut().filter_map(Option::take).collect();
        let scl = self.scl.take();
        self.emit(Ok((bands, scl)));
    }
}

pub(super) enum ValidatedBandAsset {
    Local {
        label: String,
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        band_index: u16,
    },
    Remote {
        net: Arc<NetContext>,
        label: String,
        url: String,
        meta: Box<RemoteAssetMeta>,
        extra_headers: Vec<(String, String)>,
        external_bands: Vec<ExternalBandMeta>,
        refresh_policy: Option<StacItemRefreshPolicy>,
        band_index: u16,
    },
}

impl ValidatedBandAsset {
    pub(super) fn display_label(&self) -> String {
        match self {
            Self::Local { path, .. } => path.display().to_string(),
            Self::Remote { meta, .. } => meta.display_url.clone(),
        }
    }
}

fn validate_band_math_asset(
    runtime: &OverlayRuntime,
    spec: BandMathAssetOpenSpec,
    is_scl: bool,
) -> Result<ValidatedBandAsset, String> {
    match spec {
        BandMathAssetOpenSpec::Local {
            label,
            path,
            crs_override,
            band_index,
        } => {
            if path.as_os_str().is_empty() {
                return Err(format!("band '{label}' local path cannot be empty"));
            }
            Ok(ValidatedBandAsset::Local {
                label,
                path,
                crs_override,
                band_index,
            })
        }
        BandMathAssetOpenSpec::Remote {
            label,
            remote:
                RemoteCogSourceSpec {
                    url,
                    auth_mode,
                    extra_headers,
                    external_bands,
                    stac_item_href,
                    asset_key,
                    refresh_policy,
                },
            band_index,
        } => {
            let net = runtime
                .net
                .clone()
                .ok_or_else(|| "network subsystem is unavailable".to_owned())?;
            let prefix = format!("band '{label}'");
            let (trimmed, meta) = build_remote_asset_meta(
                RemoteAssetMetaInput {
                    url,
                    auth_mode,
                    external_bands: external_bands.clone(),
                    is_scl,
                    stac_item_href,
                    asset_key,
                    refresh_policy: refresh_policy.clone(),
                },
                Some(&prefix),
            )?;
            Ok(ValidatedBandAsset::Remote {
                net,
                label,
                url: trimmed,
                meta: Box::new(meta),
                extra_headers,
                external_bands,
                refresh_policy,
                band_index,
            })
        }
    }
}

pub(super) struct ValidatedBandSet {
    pub(super) bands: Vec<ValidatedBandAsset>,
    pub(super) scl: Option<ValidatedBandAsset>,
}

pub(super) fn validate_band_set_inputs(
    runtime: &OverlayRuntime,
    bands: Vec<BandMathAssetOpenSpec>,
    scl: Option<BandMathAssetOpenSpec>,
) -> Result<ValidatedBandSet, String> {
    let validated_bands: Vec<ValidatedBandAsset> = bands
        .into_iter()
        .map(|spec| validate_band_math_asset(runtime, spec, false))
        .collect::<Result<_, _>>()?;
    let validated_scl = scl
        .map(|spec| validate_band_math_asset(runtime, spec, true))
        .transpose()?;
    Ok(ValidatedBandSet {
        bands: validated_bands,
        scl: validated_scl,
    })
}

pub(super) struct BandSetOpenSpec {
    pub(super) workspace_epoch: u64,
    pub(super) context_label: String,
    pub(super) validated: ValidatedBandSet,
    pub(super) cancel: CancelToken,
}
