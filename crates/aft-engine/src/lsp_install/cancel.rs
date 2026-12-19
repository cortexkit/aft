use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::context::{App, AppContext};

/// Cancellation is cooperative: dropping an installer future can skip the
/// cleanup that must finish before the package or repo lock is released.
#[derive(Clone, Default)]
pub(super) struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) fn unbind_context(app: &App, ctx: &AppContext) {
    if let Some(root) = ctx.canonical_cache_root_opt() {
        app.unbind_lsp_install(root);
    }
    crate::provisional_identity_retry::cancel(ctx);
}
