//! Sensor-profile-keyed registry of [`veldmap_net::CatalogProvider`] instances
//! consumed by live `CatalogTemporalMosaic` discovery/hydration and seasonal
//! analytics (`catalog_series`).

use std::collections::HashMap;
use std::sync::Arc;

use veldmap_net::CatalogProvider;

/// Canonical default sensor profile / catalog provider identifier
/// (`"sentinel-2-l2a"`).
pub(crate) const DEFAULT_CATALOG_PROVIDER_ID: &str = "sentinel-2-l2a";

/// Registry mapping sensor profile identifiers (e.g. `"sentinel-2-l2a"`,
/// `"landsat-c2-l2"`, `"sentinel-1-grd"`) to live [`CatalogProvider`]
/// implementations, with a designated default fallback ID.
#[derive(Clone)]
pub(crate) struct CatalogProviderRegistry {
    providers: HashMap<String, Arc<dyn CatalogProvider>>,
    default_id: String,
}

impl Default for CatalogProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogProviderRegistry {
    /// Create an empty registry whose default provider ID is
    /// [`DEFAULT_CATALOG_PROVIDER_ID`] (`"sentinel-2-l2a"`).
    pub(crate) fn new() -> Self {
        Self {
            providers: HashMap::new(),
            default_id: DEFAULT_CATALOG_PROVIDER_ID.to_owned(),
        }
    }

    /// Register (or replace) a [`CatalogProvider`] under `id`.
    /// Blank/whitespace-only IDs are ignored.
    pub(crate) fn register(&mut self, id: impl Into<String>, provider: Arc<dyn CatalogProvider>) {
        let key = id.into();
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        self.providers.insert(trimmed.to_owned(), provider);
    }

    /// Register (or replace) the default [`CatalogProvider`] under
    /// `self.default_id` (`"sentinel-2-l2a"`).
    #[cfg(test)]
    pub(crate) fn set_default(&mut self, provider: Arc<dyn CatalogProvider>) {
        let id = self.default_id.clone();
        self.register(id, provider);
    }

    /// Look up the [`CatalogProvider`] registered under exact `id`.
    pub(crate) fn get(&self, id: &str) -> Option<Arc<dyn CatalogProvider>> {
        self.providers.get(id.trim()).cloned()
    }

    /// Resolve a [`CatalogProvider`] for `sensor_profile_id`:
    /// - When `Some(id)` (non-empty after trim), resolves `id` explicitly.
    /// - When `None` (or blank), falls back to the registered default provider.
    pub(crate) fn resolve(
        &self,
        sensor_profile_id: Option<&str>,
    ) -> Option<Arc<dyn CatalogProvider>> {
        let key = sensor_profile_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(self.default_id.as_str());
        self.get(key)
    }

    /// Return `true` when no [`CatalogProvider`] has been registered.
    pub(crate) fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Return sorted sensor profile IDs currently registered in this registry.
    pub(crate) fn registered_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.providers.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Drop in-memory singleflight pages across all registered providers
    /// (called after Clear Disk Cache completes).
    pub(crate) fn clear_memory_caches(&self) {
        for provider in self.providers.values() {
            provider.clear_memory_cache();
        }
    }

    /// Drain and return all registered `(sensor_profile_id, provider)` entries
    /// (used during deterministic scene shutdown).
    pub(crate) fn clear(&mut self) -> Vec<(String, Arc<dyn CatalogProvider>)> {
        self.providers.drain().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use veldmap_core::sync::CancelToken;
    use veldmap_net::{
        CatalogBoxFuture, CatalogCell, CatalogTickPage, StacError, StacItem, YearMonth,
    };

    use super::*;

    struct MockCatalogProvider {
        id: &'static str,
        collection: &'static str,
        clears: AtomicUsize,
    }

    impl MockCatalogProvider {
        fn new(id: &'static str, collection: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                collection,
                clears: AtomicUsize::new(0),
            })
        }
    }

    impl CatalogProvider for MockCatalogProvider {
        fn provider_id(&self) -> &str {
            self.id
        }

        fn collection(&self) -> &str {
            self.collection
        }

        fn discover_month_ticks<'a>(
            &'a self,
            _cell: CatalogCell,
            _month: YearMonth,
            _allow_network: bool,
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Arc<CatalogTickPage>, StacError>> {
            Box::pin(async { Err(StacError::Cancelled) })
        }

        fn hydrate_items<'a>(
            &'a self,
            _item_ids: &'a [String],
            _cancel: &'a CancelToken,
        ) -> CatalogBoxFuture<'a, Result<Vec<StacItem>, StacError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn clear_memory_cache(&self) {
            self.clears.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn registry_routes_multi_provider_dispatch_and_default_fallback() {
        let mut reg = CatalogProviderRegistry::new();
        assert!(reg.is_empty());
        assert!(reg.registered_ids().is_empty());
        assert!(reg.resolve(None).is_none());

        let default_prov = MockCatalogProvider::new("earth-search", "sentinel-2-l2a");
        let custom_prov = MockCatalogProvider::new("custom-provider", "custom-collection");

        reg.set_default(Arc::clone(&default_prov) as Arc<dyn CatalogProvider>);
        reg.register(
            "custom-sensor",
            Arc::clone(&custom_prov) as Arc<dyn CatalogProvider>,
        );
        // Blank IDs are ignored cleanly.
        reg.register("   ", Arc::clone(&custom_prov) as Arc<dyn CatalogProvider>);

        assert!(!reg.is_empty());
        assert_eq!(
            reg.registered_ids(),
            vec!["custom-sensor".to_owned(), "sentinel-2-l2a".to_owned()]
        );

        // `resolve(None)` and `resolve(Some("sentinel-2-l2a"))` route to default.
        assert_eq!(
            reg.resolve(None).map(|p| p.provider_id().to_owned()),
            Some("earth-search".to_owned())
        );
        assert_eq!(
            reg.resolve(Some("sentinel-2-l2a"))
                .map(|p| p.provider_id().to_owned()),
            Some("earth-search".to_owned())
        );
        assert_eq!(
            reg.resolve(Some("  ")).map(|p| p.provider_id().to_owned()),
            Some("earth-search".to_owned())
        );

        // `resolve(Some("custom-sensor"))` and `get("custom-sensor")` route to custom provider.
        assert_eq!(
            reg.resolve(Some("custom-sensor"))
                .map(|p| p.provider_id().to_owned()),
            Some("custom-provider".to_owned())
        );
        assert_eq!(
            reg.get("custom-sensor").map(|p| p.collection().to_owned()),
            Some("custom-collection".to_owned())
        );

        // Unregistered explicit sensor profile returns `None` (never misroutes).
        assert!(reg.resolve(Some("unregistered-sensor")).is_none());

        // `clear_memory_caches` notifies every registered provider.
        reg.clear_memory_caches();
        assert_eq!(default_prov.clears.load(Ordering::Relaxed), 1);
        assert_eq!(custom_prov.clears.load(Ordering::Relaxed), 1);

        // `clear` drains all providers.
        let drained = reg.clear();
        assert_eq!(drained.len(), 2);
        assert!(reg.is_empty());
    }

    #[test]
    fn overlay_manager_routes_eval_runtime_catalog_providers_by_sensor_profile_id() {
        use veldmap_core::clock::{SceneClock, UtcDate};

        use crate::layers::test_support::{OverlayTestConfig, OverlayTestHarness};
        use crate::layers::{CatalogMosaicLens, CatalogMosaicOpenRequest};

        let mut h = OverlayTestHarness::new(
            "catalog-registry-multi-dispatch",
            OverlayTestConfig::default(),
        );
        let default_prov = MockCatalogProvider::new("earth-search-default", "sentinel-2-l2a");
        let custom_prov = MockCatalogProvider::new("custom-provider", "custom-collection");
        h.overlays
            .set_catalog_provider(Arc::clone(&default_prov) as Arc<dyn CatalogProvider>);
        h.overlays.register_catalog_provider(
            "custom-sensor",
            Arc::clone(&custom_prov) as Arc<dyn CatalogProvider>,
        );

        let clock = SceneClock::from_utc_date(UtcDate::new(2024, 7, 20).expect("date"));
        let (cm_id, _) = h
            .overlays
            .open_catalog_mosaic(
                CatalogMosaicOpenRequest {
                    title: "Custom Sensor Live".into(),
                    sensor_profile_id: Some("custom-sensor".into()),
                    lens: CatalogMosaicLens::analytical("ndvi"),
                    ..CatalogMosaicOpenRequest::default()
                },
                clock,
            )
            .expect("open catalog mosaic");

        let target = h
            .overlays
            .snapshot_analytics_target(cm_id)
            .expect("snapshot analytics target");
        assert_eq!(
            target
                .ctx
                .catalog_provider(Some("custom-sensor"))
                .map(|p| p.provider_id().to_owned()),
            Some("custom-provider".to_owned())
        );
        assert_eq!(
            target
                .ctx
                .catalog_provider(None)
                .map(|p| p.provider_id().to_owned()),
            Some("earth-search-default".to_owned())
        );
        assert_eq!(
            target
                .ctx
                .catalog_provider(Some("sentinel-2-l2a"))
                .map(|p| p.provider_id().to_owned()),
            Some("earth-search-default".to_owned())
        );
    }
}
