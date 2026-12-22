//! A completed Rust check saved by one rust-analyzer start must answer for the
//! next start when the project did not change in between.

use super::*;
use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};

const BUILD_DIR: &str = "/cargo/extraEnv/CARGO_BUILD_BUILD_DIR";
/// Upper bound for the tool-version probes; only a stuck probe waits this long.
const WAIT: Duration = Duration::from_secs(60);

/// Unsets an inherited `CARGO_BUILD_BUILD_DIR`, which would make AFT set a
/// build directory even when it cannot ask Cargo for the target directory.
struct WithoutInheritedBuildDir {
    previous: Option<std::ffi::OsString>,
    _lock: crate::test_env::ProcessEnvLockGuard,
}

impl WithoutInheritedBuildDir {
    fn new() -> Self {
        let lock = crate::test_env::process_env_lock();
        let previous = std::env::var_os("CARGO_BUILD_BUILD_DIR");
        std::env::remove_var("CARGO_BUILD_BUILD_DIR");
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for WithoutInheritedBuildDir {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous {
            std::env::set_var("CARGO_BUILD_BUILD_DIR", previous);
        }
    }
}

/// Each start asks `cargo metadata` where to put rust-analyzer's build
/// directory. That call has a time limit, so on a busy machine it can fail for
/// one start and succeed for the next. A Cargo config that is broken only
/// during the first call forces that order here.
#[test]
fn saved_check_survives_a_restart_after_a_failed_cargo_directory_lookup() {
    let _env = WithoutInheritedBuildDir::new();
    let temp = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(temp.path()).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"saved-restart\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"saved-restart\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = root.join("src/lib.rs");
    std::fs::write(&source, "pub fn answer() -> u8 { 42 }\n").unwrap();
    let config = Config::default();
    let def = crate::lsp::registry::servers_for_file(&source, &config)
        .into_iter()
        .find(|def| def.kind == ServerKind::Rust)
        .unwrap();
    let start_options = || {
        initialization_options_for_spawn(&def, &source, &root, &config)
            .unwrap()
            .unwrap()
    };
    let runtime = |options: &serde_json::Value| Runtime {
        // Any installed program that answers `--version` will do.
        binary: "rustc".into(),
        args: Vec::new(),
        env: HashMap::new(),
        options: Some(options.clone()),
        launch_env: None,
        validation_gate: None,
    };

    let cargo_config = root.join(".cargo/config.toml");
    std::fs::write(&cargo_config, "not a valid config").unwrap();
    let first = start_options();
    std::fs::remove_file(&cargo_config).unwrap();
    assert_eq!(first.pointer(BUILD_DIR), None, "control: the lookup failed");
    // A cold `cargo metadata` can outlast its time limit, so let a warm one answer.
    let second = (0..5)
        .map(|_| start_options())
        .find(|options| options.pointer(BUILD_DIR).is_some())
        .expect("control: a later lookup succeeds");

    for (saved_by, restarted_with) in [(&first, &second), (&second, &first)] {
        CompletedRustCheck::restored_fixture(&root, storage.path(), runtime(saved_by));
        let restarted =
            CompletedRustCheck::new(&root, &root, storage.path(), runtime(restarted_with)).unwrap();
        assert!(
            restarted.validated(Instant::now() + WAIT).is_some(),
            "no Rust input changed between {saved_by} and {restarted_with}"
        );

        let mut other_features = restarted_with.clone();
        other_features["cargo"]["features"] = serde_json::json!(["extra"]);
        let changed =
            CompletedRustCheck::new(&root, &root, storage.path(), runtime(&other_features))
                .unwrap();
        assert!(
            changed.validated(Instant::now() + WAIT).is_none(),
            "a setting that changes the build must still need a new check"
        );
    }
}
