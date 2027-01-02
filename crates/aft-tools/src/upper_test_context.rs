use std::sync::Once;

use crate::{config::Config, context::AppContext, language::LanguageProvider};

/// Construct an application with isolated test storage.
pub fn test_app() -> std::sync::Arc<crate::context::App> {
    aft_engine::test_bridge::test_storage::with_isolated_context(
        crate::context::App::default_shared,
    )
}

/// [`test_app`] for tests of the daemon's module, where a call without a
/// permission route is refused.
pub fn daemon_test_app() -> std::sync::Arc<crate::context::App> {
    aft_engine::test_bridge::test_storage::with_isolated_context(crate::context::App::for_daemon)
}

/// Construct an isolated handler context and install the shell handlers it may use.
pub fn test_context(provider: Box<dyn LanguageProvider>, config: Config) -> AppContext {
    context_of(crate::context::App::default_shared, provider, config)
}

/// [`test_context`] for tests of the daemon's module, see [`daemon_test_app`].
/// Their test program can't be started as AFT's picture reader, so they decode
/// pictures themselves.
pub fn daemon_test_context(provider: Box<dyn LanguageProvider>, config: Config) -> AppContext {
    aft_documents::process::decode_pictures_in_this_process_for_test();
    context_of(crate::context::App::for_daemon, provider, config)
}

fn context_of(
    app: fn() -> std::sync::Arc<crate::context::App>,
    provider: Box<dyn LanguageProvider>,
    config: Config,
) -> AppContext {
    // These handlers belong to the upper layer. Engine fixtures can build a
    // context without installing them.
    static REGISTER_SHELL_HANDLERS: Once = Once::new();
    REGISTER_SHELL_HANDLERS.call_once(crate::commands::register_shell_handlers);
    aft_engine::test_bridge::test_storage::with_isolated_context(|| {
        AppContext::with_app_and_provider(app(), provider, config).with_test_checkpoint_store()
    })
}

#[cfg(test)]
const ISOLATED_TEST: &str = "AFT_TOOLS_ISOLATED_TEST";

#[cfg(test)]
fn isolated_test_command(name: &str) -> std::process::Command {
    let (_, test) = name.split_once("::").expect("module path and test name");
    let mut command =
        std::process::Command::new(std::env::current_exe().expect("test binary path"));
    command
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env(ISOLATED_TEST, name)
        .env_remove("AFT_STORAGE_DIR")
        .env_remove("AFT_CACHE_DIR");
    command
}

/// A test that needs a different environment runs its assertions in a fresh
/// test process, so its environment cannot affect another test's checkout.
#[cfg(test)]
pub(crate) fn isolated_test_fixture(
    name: &str,
    prepare: impl FnOnce(&std::path::Path, &mut std::process::Command),
) -> Option<std::path::PathBuf> {
    const FIXTURE: &str = "AFT_TOOLS_ISOLATED_FIXTURE";
    if std::env::var(ISOLATED_TEST).as_deref() == Ok(name) {
        return Some(
            std::env::var_os(FIXTURE)
                .expect("isolated fixture path")
                .into(),
        );
    }
    let fixture = tempfile::tempdir().expect("isolated fixture directory");
    let mut command = isolated_test_command(name);
    command.env(FIXTURE, fixture.path());
    prepare(fixture.path(), &mut command);
    assert_isolated_test_passed(name, command.output().expect("run isolated test"));
    None
}

#[cfg(test)]
fn assert_isolated_test_passed(name: &str, output: std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed;")),
        "isolated test {name} exited with {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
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
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::Path;
    use std::process::Stdio;

    fn bind(project: &Path, storage: &Path) -> std::path::PathBuf {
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
    }

    const NAME: &str = concat!(
        module_path!(),
        "::checkout_bind_does_not_inherit_another_tests_storage_override"
    );
    const READY: &str = "storage override child bound";
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let storage = base.join("configured-storage");
    let project = base.join("project");
    std::fs::create_dir(&project).unwrap();
    if std::env::var(ISOLATED_TEST).as_deref() == Ok(NAME) {
        let other_storage = std::env::var_os("AFT_STORAGE_DIR").unwrap();
        assert_eq!(bind(&project, &storage), Path::new(&other_storage));
        println!("{READY}");
        std::io::stdout().flush().unwrap();
        // Keep this process and its override alive until the parent binds.
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        return;
    }

    let mut child = isolated_test_command(NAME)
        .env("AFT_STORAGE_DIR", base.join("other-tests-storage"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let child_stdin = child.stdin.take().unwrap();
    let mut child_stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while child_stdout.read_line(&mut line).unwrap() > 0 && !line.contains(READY) {
        line.clear();
    }
    let ready = line.contains(READY);
    let bound_storage = ready.then(|| bind(&project, &storage));
    drop(child_stdin);
    child_stdout.read_to_string(&mut line).unwrap();
    assert!(child.wait().unwrap().success() && ready, "{line}");
    assert_eq!(bound_storage, Some(storage));
}
