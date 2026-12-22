//! How often a route bind compares a bound checkout with the disk.

use super::*;
use crate::data_layer::checkout::source_work_for_test;
#[allow(unused_imports)]
use aft_engine::test_bridge::display_data::{AppContextTestExt as _, IndexHost as _};

struct Project {
    ctx: Arc<AppContext>,
    root: PathBuf,
    storage: PathBuf,
    _temp: tempfile::TempDir,
}

impl Project {
    /// A bound root whose first build has finished.
    fn bound() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let (root, storage) = (base.join("repo"), base.join("storage"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&storage).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn original() {}\n").unwrap();
        let git = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            crate::test_env::apply_hermetic_git_env(command.current_dir(&root));
            assert!(command.args(args).status().unwrap().success());
        };
        git(&["init", "--quiet"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=AFT Test",
            "-c",
            "user.email=aft@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ]);
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                storage_dir: Some(storage.clone()),
                ..Config::default()
            },
        ));
        let project = Self {
            ctx,
            root,
            storage,
            _temp: temp,
        };
        project.configure("first");
        project.tail();
        project.settle();
        assert!(project.ctx.data_checkout().unwrap().view().is_some());
        project
    }

    /// The part of a route bind that runs before its reply.
    fn configure(&self, session: &str) {
        let response = handle_configure(
            &RawRequest {
                id: "bind".to_string(),
                command: "configure".to_string(),
                lsp_hints: None,
                session_id: Some(session.to_string()),
                params: json!({
                    "project_root": self.root,
                    "harness": "opencode",
                    "storage_dir": self.storage,
                    "config": [{
                        "tier": "user",
                        "source": "/u/aft.jsonc",
                        "doc": json!({
                            "indexes": { "trigram": true, "semantic": false, "callgraph": true },
                        }).to_string(),
                    }],
                }),
            },
            &self.ctx,
        );
        assert!(response.success, "{response:?}");
        // The command dispatch does this for the daemon's binds too.
        crate::runtime_drain::standalone_root_configured(&self.ctx);
    }

    /// The configure tail, as the daemon's maintenance runs it after a bind.
    fn tail(&self) {
        drain_deferred_configure_maintenance(&self.ctx);
        crate::data_layer::runtime::root_bound(self.ctx.as_ref());
    }

    fn settle(&self) {
        self.ctx
            .data_checkout()
            .unwrap()
            .wait_for_memory_profile_idle_for_test();
    }

    fn scans(&self) -> usize {
        source_work_for_test(&self.root).scans
    }
}

#[test]
fn a_route_bind_compares_the_files_once() {
    const BINDS: usize = 5;
    let _git_env = crate::test_env::hermetic_git_env_guard();
    let project = Project::bound();
    for tail_waits_for_the_comparison in [true, false] {
        let before = project.scans();
        for bind in 0..BINDS {
            project.configure(&format!("{tail_waits_for_the_comparison}-{bind}"));
            if tail_waits_for_the_comparison {
                project.settle();
            }
            project.tail();
            project.settle();
        }
        assert_eq!(
            project.scans() - before,
            BINDS,
            "tail waits: {tail_waits_for_the_comparison}"
        );
    }
}
