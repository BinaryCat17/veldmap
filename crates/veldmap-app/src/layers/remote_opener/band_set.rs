//! Multi-asset Band Math validation and N-way concurrent open synchronization
//! barrier (`BandSetCollector`) shared by Band Math layer opens and
//! Band Math `Timeline` epoch opens.

use std::path::PathBuf;
use std::sync::Arc;

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::BandKey;
use veldmap_net::NetContext;
use veldmap_raster::ExternalBandMeta;

use super::super::asset::RemoteAssetMeta;
use super::super::dem_mosaic::DemMosaicPreset;
use super::super::runtime::OverlayRuntime;
use super::super::{BandMathAssetOpenSpec, CrsOverride, RemoteCogSourceSpec};
use super::single::{OpenSlotError, RemoteAssetMetaInput, build_remote_asset_meta};
use super::{OpenedBandAsset, OpenedBandOperand};

pub(super) type BandSetOutcome =
    Result<(Vec<OpenedBandOperand>, Option<OpenedBandAsset>), OpenSlotError>;

/// Shared synchronization barrier joining N concurrent required band opens +
/// optional QA mask open and invoking `on_finish` exactly once.
pub(super) struct BandSetCollector<F>
where
    F: FnOnce(BandSetOutcome) + Send + 'static,
{
    context_label: String,
    remaining_required: usize,
    waiting_qa: bool,
    bands: Vec<Option<OpenedBandOperand>>,
    qa: Option<OpenedBandAsset>,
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
        has_qa: bool,
        cancel: CancelToken,
        on_finish: F,
    ) -> Self {
        Self {
            context_label,
            remaining_required: required_count,
            waiting_qa: has_qa,
            bands: (0..required_count).map(|_| None).collect(),
            qa: None,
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

    pub(super) fn on_band_done(
        &mut self,
        slot: usize,
        res: Result<OpenedBandOperand, OpenSlotError>,
    ) {
        if self.settled {
            return;
        }
        match res {
            Ok(operand) => {
                if let Some(entry) = self.bands.get_mut(slot) {
                    *entry = Some(operand);
                }
                self.remaining_required = self.remaining_required.saturating_sub(1);
                self.maybe_finish();
            }
            Err(err) => {
                self.cancel.cancel();
                self.emit(Err(err));
            }
        }
    }

    pub(super) fn on_qa_done(&mut self, res: Result<OpenedBandAsset, OpenSlotError>) {
        if self.settled {
            return;
        }
        self.waiting_qa = false;
        match res {
            Ok(asset) => self.qa = Some(asset),
            Err(err @ (OpenSlotError::Busy | OpenSlotError::Offline)) => {
                // Never silently strip cloud masking on transient queue
                // saturation or Offline abort: defer the whole band set.
                self.cancel.cancel();
                self.emit(Err(err));
                return;
            }
            Err(OpenSlotError::NotFound(err) | OpenSlotError::Failed(err)) => {
                tracing::warn!(
                    context = %self.context_label,
                    error = %err,
                    "Optional QA mask asset failed to open; continuing without cloud mask"
                );
            }
        }
        self.maybe_finish();
    }

    fn maybe_finish(&mut self) {
        if self.settled || self.remaining_required > 0 || self.waiting_qa {
            return;
        }
        let bands: Vec<OpenedBandOperand> =
            self.bands.iter_mut().filter_map(Option::take).collect();
        let qa = self.qa.take();
        self.emit(Ok((bands, qa)));
    }
}

pub(super) enum ValidatedBandAsset {
    Local {
        label: String,
        path: PathBuf,
        crs_override: Option<CrsOverride>,
        band: BandKey,
    },
    Remote {
        net: Option<Arc<NetContext>>,
        label: String,
        url: String,
        meta: Box<RemoteAssetMeta>,
        extra_headers: Vec<(String, String)>,
        external_bands: Vec<ExternalBandMeta>,
        allow_network: bool,
        band: BandKey,
    },
    DemMosaic {
        label: String,
        preset: DemMosaicPreset,
        base_url: String,
    },
}

impl ValidatedBandAsset {
    pub(super) fn display_label(&self) -> String {
        match self {
            Self::Local { path, .. } => path.display().to_string(),
            Self::Remote { meta, .. } => meta.display_url.clone(),
            Self::DemMosaic { label, .. } => label.clone(),
        }
    }
}

fn validate_band_math_asset(
    runtime: &OverlayRuntime,
    spec: BandMathAssetOpenSpec,
    is_qa: bool,
    require_online: bool,
    allow_network: bool,
) -> Result<ValidatedBandAsset, String> {
    match spec {
        BandMathAssetOpenSpec::Local {
            label,
            path,
            crs_override,
            band,
        } => {
            if path.as_os_str().is_empty() {
                return Err(format!("band '{label}' local path cannot be empty"));
            }
            Ok(ValidatedBandAsset::Local {
                label,
                path,
                crs_override,
                band,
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
            band,
        } => {
            let net = if require_online {
                Some(runtime.online_net()?)
            } else {
                runtime.net()
            };
            let prefix = format!("band '{label}'");
            let (trimmed, meta) = build_remote_asset_meta(
                RemoteAssetMetaInput {
                    url,
                    auth_mode,
                    external_bands: external_bands.clone(),
                    stac_item_href,
                    asset_key,
                    refresh_policy,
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
                allow_network,
                band,
            })
        }
        BandMathAssetOpenSpec::DemMosaic {
            label,
            preset,
            base_url,
        } => {
            if is_qa {
                return Err("DEM mosaic cannot be used as a QA mask".to_owned());
            }
            Ok(ValidatedBandAsset::DemMosaic {
                label,
                preset,
                base_url,
            })
        }
    }
}

pub(super) struct ValidatedBandSet {
    pub(super) bands: Vec<ValidatedBandAsset>,
    pub(super) qa: Option<ValidatedBandAsset>,
}

pub(super) fn validate_band_set_inputs(
    runtime: &OverlayRuntime,
    bands: Vec<BandMathAssetOpenSpec>,
    qa: Option<BandMathAssetOpenSpec>,
) -> Result<ValidatedBandSet, String> {
    validate_band_set_inputs_with_policy(runtime, bands, qa, true, true)
}

pub(super) fn validate_band_set_inputs_with_policy(
    runtime: &OverlayRuntime,
    bands: Vec<BandMathAssetOpenSpec>,
    qa: Option<BandMathAssetOpenSpec>,
    require_online: bool,
    allow_network: bool,
) -> Result<ValidatedBandSet, String> {
    let validated_bands: Vec<ValidatedBandAsset> = bands
        .into_iter()
        .map(|spec| validate_band_math_asset(runtime, spec, false, require_online, allow_network))
        .collect::<Result<_, _>>()?;
    let validated_qa = qa
        .map(|spec| validate_band_math_asset(runtime, spec, true, require_online, allow_network))
        .transpose()?;
    Ok(ValidatedBandSet {
        bands: validated_bands,
        qa: validated_qa,
    })
}

pub(super) struct BandSetOpenSpec {
    pub(super) workspace_epoch: u64,
    pub(super) context_label: String,
    pub(super) validated: ValidatedBandSet,
    pub(super) cancel: CancelToken,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use veldmap_core::sync::{CancelToken, lock_unpoisoned};

    use super::{BandSetCollector, BandSetOutcome, OpenSlotError};

    #[test]
    fn optional_qa_busy_or_offline_cancels_band_set_and_defers_instead_of_dropping_mask() {
        for err in [OpenSlotError::Busy, OpenSlotError::Offline] {
            let cancel = CancelToken::new();
            let result: Arc<Mutex<Option<BandSetOutcome>>> = Arc::new(Mutex::new(None));
            let res_slot = Arc::clone(&result);
            let mut collector = BandSetCollector::new(
                "test-band-set".to_owned(),
                2,
                true,
                cancel.clone(),
                move |outcome| {
                    *lock_unpoisoned(&res_slot) = Some(outcome);
                },
            );

            // Optional QA returns Busy/Offline -> must cancel sibling required
            // bands and emit the retryable error rather than silently stripping QA.
            collector.on_qa_done(Err(err.clone()));
            assert!(cancel.is_cancelled());
            let settled = lock_unpoisoned(&result).take().expect("settled");
            assert!(matches!(settled, Err(e) if e == err));
        }
    }

    #[test]
    fn optional_qa_terminal_failure_does_not_cancel_required_bands() {
        for err in [
            OpenSlotError::Failed("500 upstream error".to_owned()),
            OpenSlotError::NotFound("404 missing".to_owned()),
        ] {
            let cancel = CancelToken::new();
            let result: Arc<Mutex<Option<BandSetOutcome>>> = Arc::new(Mutex::new(None));
            let res_slot = Arc::clone(&result);
            let mut collector = BandSetCollector::new(
                "test-band-set".to_owned(),
                2,
                true,
                cancel.clone(),
                move |outcome| {
                    *lock_unpoisoned(&res_slot) = Some(outcome);
                },
            );

            collector.on_qa_done(Err(err));
            assert!(!cancel.is_cancelled());
            assert!(lock_unpoisoned(&result).is_none());
        }
    }
}
