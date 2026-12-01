use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aft_store::ids::FamilyId;

use super::AppContext;
use crate::data_layer::checkout::DataError;
use crate::data_layer::runtime::{DataCheckout, SideCopyFamily};
use crate::parent_search::external::ExternalSearch;

pub(super) type SideCallgraphs = HashMap<PathBuf, (FamilyId, Arc<DataCheckout>)>;

impl AppContext {
    /// The search of the repository at `root`, outside this context's root,
    /// on the data layer: the one this context holds, or `bind()`'s, kept
    /// until the context's idle handles are released. A `None` from `bind`
    /// is not kept, so the next query looks again.
    pub(crate) fn external_data_search(
        &self,
        root: &Path,
        bind: impl FnOnce() -> Option<ExternalSearch>,
    ) -> Option<Arc<ExternalSearch>> {
        let mut external = self.data_external.lock();
        if let Some(search) = external.get(root) {
            return Some(Arc::clone(search));
        }
        let search = Arc::new(bind()?);
        external.insert(root.to_path_buf(), Arc::clone(&search));
        Some(search)
    }

    /// Gets the proven side copy's graph and whether it was already open.
    /// Opening compares disk with its saved state; later calls rescan separately.
    #[doc(hidden)]
    pub fn side_copy_callgraph(
        &self,
        family: &SideCopyFamily,
    ) -> Result<(Arc<DataCheckout>, bool), DataError> {
        let mut side = self.side_callgraphs.lock();
        if let Some((id, checkout)) = side.get(family.root()) {
            if *id == family.id() {
                return Ok((Arc::clone(checkout), true));
            }
        }
        let executor = self.callgraph_executor.lock().clone();
        let checkout =
            DataCheckout::open_callgraph_side_copy(&self.storage_dir(), executor, family)?;
        side.insert(
            family.root().to_path_buf(),
            (family.id(), Arc::clone(&checkout)),
        );
        Ok((checkout, false))
    }
}
