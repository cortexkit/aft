use std::sync::Arc;

use aft_inspect::inspect::diagnostics_host::DiagnosticsHost;

use crate::context::{default_language_provider_factory, AppContext};
use crate::lsp::manager::instance_regression_tests as checks;

fn context() -> Arc<AppContext> {
    Arc::new(AppContext::new(
        default_language_provider_factory(),
        Default::default(),
    ))
}

#[test]
fn drain_dispatch_rechecks_instance_after_restart() {
    let ctx = context();
    checks::drain_dispatch_rechecks_instance_after_restart(&ctx.lsp_manager(), move |limit| {
        let result = crate::runtime_drain::drain_lsp_events_bounded(&ctx, limit);
        (result.processed, result.has_more)
    });
}

#[test]
fn drain_dispatch_does_not_wait_for_a_contended_manager() {
    let ctx = context();
    checks::drain_dispatch_does_not_wait_for_a_contended_manager(
        &ctx.lsp_manager(),
        move |limit| {
            let result = crate::runtime_drain::drain_lsp_events_bounded(&ctx, limit);
            (result.processed, result.has_more)
        },
    );
}

#[test]
fn unversioned_closed_push_masks_status_until_a_certified_pull() {
    crate::lsp::test_support::idle_fixture::unversioned_closed_push_masks_status_until_a_certified_pull(
        |root| {
            let ctx = crate::context::AppContext::new(
                crate::context::default_language_provider_factory(),
                crate::config::Config::default(),
            );
            ctx.set_canonical_cache_root(root);
            ctx
        },
        crate::context::AppContext::lsp,
        |ctx| {
            let values = ctx.status_bar_count_values();
            (values.errors, values.warnings, values.diagnostics_reason)
        },
    );
}
