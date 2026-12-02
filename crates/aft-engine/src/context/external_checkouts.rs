use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data_layer::surfaces;
use crate::memory::MemoryEstimate;
use crate::parent_search::external::ExternalSearch;

use super::AppContext;

const EXTERNAL_CHECKOUT_CAP: usize = 8;

/// Recently used published external checkouts, from least to most recent.
/// The cached handles also go away when the owning context releases idle artifacts.
#[derive(Default)]
pub(super) struct ExternalCheckouts(VecDeque<(PathBuf, Arc<ExternalSearch>)>);

impl ExternalCheckouts {
    fn touch(&mut self, root: &Path) -> Option<Arc<ExternalSearch>> {
        let index = self.0.iter().position(|(key, _)| key == root)?;
        let entry = self.0.remove(index).expect("located external checkout");
        let search = Arc::clone(&entry.1);
        self.0.push_back(entry);
        Some(search)
    }

    fn insert(
        &mut self,
        root: PathBuf,
        search: Arc<ExternalSearch>,
    ) -> Option<(PathBuf, Arc<ExternalSearch>)> {
        let evicted = if self.0.len() == EXTERNAL_CHECKOUT_CAP {
            self.0.pop_front()
        } else {
            None
        };
        self.0.push_back((root, search));
        evicted
    }
}

impl AppContext {
    /// Reuse or bind the published checkout for an external search. A failed
    /// bind does not displace a live entry, and each caller owns its checkout
    /// for the whole search even if the cache evicts it in the meantime.
    pub(crate) fn external_data_search(
        &self,
        root: &Path,
        bind: impl FnOnce() -> Option<ExternalSearch>,
    ) -> Option<Arc<ExternalSearch>> {
        let mut external = self.data_external.lock();
        if let Some(search) = external.touch(root) {
            return Some(search);
        }
        let search = Arc::new(bind()?);
        let evicted = external.insert(root.to_path_buf(), Arc::clone(&search));
        drop(external);
        drop(evicted);
        Some(search)
    }

    pub(super) fn with_external_checkout_memory(
        &self,
        data_layer: Option<MemoryEstimate>,
        reuse_dirty: bool,
    ) -> Option<MemoryEstimate> {
        let Some(cache) = self.data_external.try_lock() else {
            let mut estimate = data_layer
                .unwrap_or_else(MemoryEstimate::busy)
                .gap("external_checkout_cache_busy");
            if estimate.estimated_bytes.is_some() {
                estimate.bytes_status = "partial";
            }
            return Some(estimate);
        };
        if cache.0.is_empty() {
            return data_layer;
        }
        let handles: Vec<_> = cache
            .0
            .iter()
            .map(|(root, search)| (root.as_os_str().len(), Arc::clone(search)))
            .collect();
        drop(cache);

        // Attribute these bytes to the origin's data layer instead of inserting
        // project rows for external roots. The process counts shared caches once.
        let mut estimate = data_layer.unwrap_or_else(|| MemoryEstimate::estimated(0));
        let mut external_bytes = 0u64;
        let mut incomplete = false;
        for (root_bytes, search) in &handles {
            let size = std::mem::size_of::<ExternalSearch>().saturating_add(*root_bytes);
            external_bytes = external_bytes.saturating_add(size as u64);
            let figure = if reuse_dirty {
                surfaces::memory_estimate_for_rollup(&search.engine)
            } else {
                surfaces::memory_estimate(&search.engine)
            };
            let Some(figure) = figure else {
                incomplete = true;
                continue;
            };
            external_bytes = external_bytes.saturating_add(figure.retained_bytes());
            incomplete |= figure.shared.bytes_status != "estimated";
            if let Some(&age) = figure.shared.counts.get("memory_measured_age_ms") {
                let oldest = estimate
                    .counts
                    .entry("memory_measured_age_ms".into())
                    .or_default();
                *oldest = (*oldest).max(age);
            }
        }
        if incomplete {
            estimate = estimate.gap("external_checkout_memory_partial");
        }
        if incomplete || estimate.estimated_bytes.is_none() {
            estimate.bytes_status = "partial";
        }
        estimate.estimated_bytes = Some(
            estimate
                .estimated_bytes
                .unwrap_or(0)
                .saturating_add(external_bytes),
        );
        Some(
            estimate
                .count("external_checkouts", handles.len())
                .count_u64("external_checkout_bytes", external_bytes),
        )
    }
}
