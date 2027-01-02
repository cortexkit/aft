//! On-demand access to the outlines of the currently bound checkout.

use std::path::Path;
use std::sync::{Arc, Weak};

use crate::data_layer::host::IndexHost;
use crate::data_layer::runtime::DataCheckout;
use crate::data_layer::surfaces::DataCheckoutProbe;
use crate::parser::{ParsedFile, SharedSymbolCache, StoredSymbolSource};
use crate::symbols::Symbol;

struct Source(Weak<DataCheckout>);

impl StoredSymbolSource for Source {
    fn symbols(&self, path: &Path) -> Option<Arc<Vec<Symbol>>> {
        super::stored_symbols(&self.0.upgrade()?.view()?, path)
    }

    fn snapshot_symbols(&self, path: &Path, snapshot: &ParsedFile) -> Option<Arc<Vec<Symbol>>> {
        super::snapshot_symbols(&self.0.upgrade()?.view()?, path, snapshot)
    }

    fn symbol_count(&self, path: &Path) -> Option<usize> {
        super::stored_symbol_count(&self.0.upgrade()?.view()?, path)
    }
}

/// Lets parsers read a published outline on a cache miss. The parser cache
/// does not own the checkout or the tables it reads from it.
pub fn bind_symbol_source(cache: &SharedSymbolCache, checkout: &Arc<DataCheckout>) {
    let source = checkout
        .checkout()
        .planes()
        .callgraph
        .then(|| Arc::new(Source(Arc::downgrade(checkout))) as Arc<dyn StoredSymbolSource>);
    if let Ok(mut cache) = cache.write() {
        cache.set_stored_source(source);
    }
}

/// Whether the call-graph plane has published the records that supply
/// outlines. A checkout without that plane uses local parser readiness.
pub fn symbols_published(ctx: &dyn IndexHost) -> Option<bool> {
    match ctx.probe_data_checkout()? {
        DataCheckoutProbe::Bound(checkout) if checkout.checkout().planes().callgraph => {
            let status = checkout.checkout().status();
            Some(status.records_published || status.callgraph_published)
        }
        _ => None,
    }
}
