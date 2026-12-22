//! Comparing a bound checkout with the disk when a route binds its root.
//!
//! One bind reaches here several times: [`rebind_configured`] as its
//! configure succeeds, then [`root_bound`] from the command's dispatch and
//! again from each run of its configure tail. The first one asks for a
//! comparison, and `gap_retry` keeps that request until a comparison that
//! started after it succeeds, so the later calls ask for none of their own.

use super::*;

/// Called as a configure of `ctx`'s root succeeds, before its reply: when the
/// root's checkout was bound before, asks for its comparison with the disk
/// now, so the call graph reports building before the reply and a query sent
/// right after it waits for what the comparison finds. Binds nothing.
#[doc(hidden)]
pub fn rebind_configured(ctx: &dyn crate::data_layer::host::IndexHost) {
    use crate::data_layer::surfaces::DataCheckoutProbe;
    let configure = ctx.note_configured();
    if let Some(DataCheckoutProbe::Bound(checkout)) = ctx.probe_data_checkout() {
        if checkout.bound_once.load(Ordering::Acquire) {
            checkout.work.compare_for_configure(configure);
        }
    }
}

/// Has a root's checkout catch up as a configure binds the root: binds it on
/// the root's first bind, then builds it or refreshes its call graph, and
/// fills meaning search's vectors, as its root's maintenance. A configure
/// tail calls it, so the work starts when the root is bound rather than at
/// the first query.
///
/// Opening the checkout compared its files with what was published. A later
/// bind of the same checkout compares them again, once: files can change
/// while the root is unbound and nothing watches it, or just before a
/// configure whose watcher event has not arrived yet.
#[doc(hidden)]
pub fn root_bound(ctx: &dyn crate::data_layer::host::IndexHost) {
    #[cfg(feature = "wasm-grammars")]
    crate::grammar::configure(&ctx.config());
    use crate::data_layer::bound_checkouts::{note_root, RootKind};
    if let Some(root) = ctx.canonical_cache_root_opt() {
        // A folder of repositories is checked first: configure switches its
        // own indexes off, which alone would withhold it.
        let kind = if ctx
            .config()
            .project_root
            .as_deref()
            .and_then(crate::data_layer::parent_session::session_for_root)
            .is_some()
        {
            RootKind::Repositories
        } else if ctx.data_layer_withheld().is_some() {
            RootKind::Withheld
        } else {
            RootKind::Own
        };
        note_root(&root, kind);
    }
    if let Some(checkout) = ctx.data_checkout() {
        let configures = ctx.configures();
        // A configure cannot ask for its comparison while the checkout is
        // only being bound, or while another thread holds it.
        if checkout.bound_once.swap(true, Ordering::AcqRel)
            && !checkout.work.configures_have_asked(configures)
        {
            checkout.work.compare_for_configure(configures);
        } else {
            checkout.request_refresh();
        }
        checkout
            .work
            .meaning
            .configure_for_root(true, || ctx.data_meaning_config());
        checkout.meaning_and_request_fill();
    }
}
