use std::sync::Arc;

use super::extensions::{SymbolIndexStatus, SymbolReadiness};
use super::{try_read_with_budget, INTERACTIVE_ARTIFACT_READ_BUDGET};
use crate::context::AppContext;

pub(super) fn sample(ctx: &AppContext) -> SymbolReadiness {
    if let Some(published) = crate::data_layer::outline::symbols_published(ctx) {
        // Search can decide whether outlines are available without reading
        // any of their rows.
        return SymbolReadiness {
            status: if published {
                SymbolIndexStatus::Ready
            } else {
                SymbolIndexStatus::Building
            },
            published,
            snapshot: None,
            evicted: !published,
            lock_contended: false,
        };
    }
    let cache = ctx.symbol_cache();
    let guard = try_read_with_budget(&cache, INTERACTIVE_ARTIFACT_READ_BUDGET);
    match guard {
        Some(cache) if cache.len() > 0 => SymbolReadiness {
            status: SymbolIndexStatus::Ready,
            published: false,
            snapshot: Some(Arc::new(cache.clone())),
            evicted: false,
            lock_contended: false,
        },
        cache => SymbolReadiness {
            status: SymbolIndexStatus::Building,
            published: false,
            snapshot: None,
            evicted: cache.is_some(),
            lock_contended: cache.is_none(),
        },
    }
}
