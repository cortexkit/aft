use std::sync::Once;

use crate::{config::Config, context::AppContext, language::LanguageProvider};

/// Construct an application with isolated test storage.
pub fn test_app() -> std::sync::Arc<crate::context::App> {
    aft_engine::test_bridge::test_storage::with_isolated_context(
        crate::context::App::default_shared,
    )
}

/// Construct an isolated handler context and install the shell handlers it may use.
pub fn test_context(provider: Box<dyn LanguageProvider>, config: Config) -> AppContext {
    // These handlers belong to the upper layer. Engine fixtures can build a
    // context without installing them.
    static REGISTER_SHELL_HANDLERS: Once = Once::new();
    REGISTER_SHELL_HANDLERS.call_once(crate::commands::register_shell_handlers);
    aft_engine::test_bridge::test_storage::with_isolated_context(|| {
        AppContext::new(provider, config).with_test_checkpoint_store()
    })
}

#[test]
fn registering_helper_uses_private_temporary_storage() {
    let ctx = test_context(
        crate::context::default_language_provider_factory(),
        Config::default(),
    );
    let config = ctx.config();
    let storage = config.storage_dir.as_ref().expect("test storage default");
    assert!(storage.is_dir());
    assert!(storage
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("aft-test-context-"));
    crate::test_storage::assert_context(&config);
}

#[test]
fn checkout_bind_does_not_inherit_another_tests_storage_override() {
    use std::{ffi::OsString, sync::Barrier};

    struct RestoreStorage(Option<OsString>);
    impl Drop for RestoreStorage {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                std::env::set_var("AFT_STORAGE_DIR", previous);
            } else {
                std::env::remove_var("AFT_STORAGE_DIR");
            }
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let storage = base.join("configured-storage");
    let other_storage = base.join("other-tests-storage");
    let project = base.join("project");
    std::fs::create_dir(&project).unwrap();
    let bound_storage = {
        let _env = crate::test_env::process_env_lock();
        let _restore = RestoreStorage(std::env::var_os("AFT_STORAGE_DIR"));
        std::env::set_var("AFT_STORAGE_DIR", &other_storage);
        let barrier = Barrier::new(2);
        std::thread::scope(|binder| {
            let worker = binder.spawn(|| {
                barrier.wait();
                let ctx = test_context(
                    crate::context::default_language_provider_factory(),
                    Config::default(),
                );
                let request = crate::protocol::RawRequest {
                    id: "storage-bind".into(),
                    command: "configure".into(),
                    session_id: None,
                    lsp_hints: None,
                    params: serde_json::json!({
                        "project_root": project,
                        "harness": "opencode",
                        "storage_dir": storage,
                        "config": [{"tier": "user", "source": "fixture", "doc":
                            r#"{"indexes":{"trigram":false,"semantic":false,"callgraph":false},"git":{"co_author":"off"}}"#}]
                    }),
                };
                let response = crate::commands::configure::handle_configure(&request, &ctx);
                assert!(response.success, "{}", response.data);
                ctx.config().storage_dir.clone().unwrap()
            });
            barrier.wait();
            worker.join().unwrap()
        })
    };
    assert_eq!(bound_storage, storage);
}
