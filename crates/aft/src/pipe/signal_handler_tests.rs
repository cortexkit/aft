use super::{signal_bg_registries, App, AppContext, Config, RuntimeRegistry};
use std::sync::Arc;

#[test]
fn signal_bg_registry_collection_includes_standalone_actor() {
    let app = App::default_shared();
    let ctx = Arc::new(
        AppContext::from_app(
            Arc::clone(&app),
            crate::context_storage::isolate(Config::default()),
        )
        .with_test_checkpoint_store(),
    );
    let storage = ctx
        .config()
        .storage_dir
        .clone()
        .expect("binary fixture storage is explicit");
    assert!(storage.is_dir(), "binary fixture storage remains alive");
    let registry = RuntimeRegistry::standalone(app, ctx);

    assert_eq!(signal_bg_registries(&registry).len(), 1);
}
