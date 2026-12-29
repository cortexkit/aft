//! Which files of another checkout a search checks one by one, and what the
//! index may answer after that.

use super::*;
use crate::access_policy::{self, AccessGrant, AccessOperation, AskRoute, GrantKind};
use crate::config::OutsideProject;
use aft_engine::test_bridge::display_data::context::policy_load_probe::{Counts, Probe};

const FILES: usize = 24;

struct Fixture {
    _dir: tempfile::TempDir,
    external: PathBuf,
    ctx: AppContext,
    req: RawRequest,
}

/// An indexed checkout of `FILES` files beside the caller's own.
fn fixture(prepare: impl FnOnce(&Path)) -> Fixture {
    // The temporary folder has rules of its own, so the checkouts lie elsewhere.
    let dir = tempfile::tempdir_in(crate::test_support::manifest_dir()).unwrap();
    let base = crate::path_identity::canonicalize_normalized(dir.path());
    let (own, external) = (base.join("own"), base.join("external"));
    for root in [&own, &external] {
        std::fs::create_dir_all(root.join("src")).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }
    for index in 0..FILES {
        std::fs::write(
            external.join(format!("src/file_{index}.rs")),
            format!("pub fn outside_witness_{index}() {{}}\n"),
        )
        .unwrap();
    }
    prepare(&external);
    let context = |root: &Path| {
        let mut config = crate::config::Config {
            project_root: Some(root.to_path_buf()),
            storage_dir: Some(base.join("storage")),
            ..Default::default()
        };
        config.indexes.semantic = false;
        config.indexes.callgraph = false;
        crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config)
    };
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&context(&external));
    let req = RawRequest {
        id: format!("outside-folder-{}", base.display()),
        command: "semantic_search".to_owned(),
        session_id: None,
        lsp_hints: None,
        params: serde_json::json!({"pattern": "outside_witness_7", "path": external}),
    };
    Fixture {
        ctx: context(&own),
        _dir: dir,
        external,
        req,
    }
}

impl Fixture {
    fn search(&self, setting: OutsideProject, once: Vec<AccessGrant>) -> (Response, Counts) {
        let (reply, counts) = self.search_on(setting, AskRoute::Consent { once, launch: None });
        assert!(reply.success, "{reply:?}");
        (reply, counts)
    }

    fn search_on(&self, setting: OutsideProject, route: AskRoute) -> (Response, Counts) {
        self.ctx
            .update_config(|config| config.file_access.outside_project = setting);
        let _temp = access_policy::temp::override_roots_for_test(Vec::new());
        let _route = access_policy::ask_route_guard(Some(route));
        let probe = Probe::new(&self.req.id);
        let reply = crate::tools_test_support::with_generous_scan_budgets(|| {
            handle_semantic_search(&self.req, &self.ctx)
        });
        (reply, probe.counts())
    }

    fn approved_once(&self) -> Vec<AccessGrant> {
        vec![AccessGrant {
            path: self.external.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }]
    }
}

fn from_index(reply: &Response) -> bool {
    reply.data.get("unindexed_scan").is_none()
}

#[test]
fn allow_decides_the_files_of_another_checkout_by_name() {
    let f = fixture(|_| {});
    let (allowed, by_name) = f.search(OutsideProject::Allow, Vec::new());
    assert!(from_index(&allowed), "{allowed:?}");
    assert!(allowed.data.to_string().contains("file_7.rs"));
    assert!(by_name.read_paths < FILES, "{by_name:?}");

    // A one-time approval is checked file by file, against one policy.
    let (approved, live) = f.search(OutsideProject::Ask, f.approved_once());
    assert_eq!(approved.data, allowed.data);
    assert!(live.read_paths >= FILES, "{live:?}");
    assert!(live.policies < FILES, "{live:?}");
}

#[test]
fn grep_repairs_the_same_pattern_as_search_over_an_external_folder() {
    let mut f = fixture(|_| {});
    f.req.params["pattern"] = serde_json::json!("outside_witness_7(");
    let (search, _) = f.search(OutsideProject::Allow, Vec::new());
    assert_eq!(search.data["result_count"], 1, "{search:?}");
    assert!(search.data["results"][0]["file"]
        .as_str()
        .unwrap()
        .ends_with("file_7.rs"));

    let mut req = f.req;
    req.command = "grep".into();
    req.params["path"] = serde_json::json!([
        f.external.join("src/file_7.rs"),
        f.external.join("src/file_8.rs"),
    ]);
    let grep = crate::tools_test_support::with_generous_scan_budgets(|| {
        crate::commands::grep::handle_grep(&req, &f.ctx)
    });
    assert!(grep.success, "{grep:?}");
    assert_eq!(grep.data["total_matches"], 1, "{grep:?}");
    for data in [&grep.data, &search.data] {
        assert_eq!(data["pattern_used"], r"outside_witness_7\(");
        assert!(data["text"]
            .as_str()
            .unwrap()
            .contains("Read `(` as a plain character"));
    }
}

/// A session of OpenCode or Pi, whose host asks about outside folders itself.
#[test]
fn a_plugin_session_searches_another_checkout_under_allow_or_after_approval() {
    let f = fixture(|_| {});
    let owner = std::sync::Arc::new(());
    let plugin = |once| AskRoute::Plugin {
        scope: access_policy::plugin::Scope::new(&owner, "session"),
        once,
    };
    let approval = |path: PathBuf| AccessGrant {
        path,
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    // The host approved one other file, or nothing: it has to ask first.
    for once in [vec![], vec![approval(f.external.join("src/file_1.rs"))]] {
        let (refused, _) = f.search_on(OutsideProject::Ask, plugin(once));
        assert_eq!(refused.data["code"], "permission_required", "{refused:?}");
        assert!(!refused.data.to_string().contains("file_7.rs"));
    }
    let (approved, _) = f.search_on(OutsideProject::Ask, plugin(f.approved_once()));
    let (allowed, by_name) = f.search_on(OutsideProject::Allow, plugin(Vec::new()));
    assert!(from_index(&allowed), "{allowed:?}");
    assert!(allowed.data.to_string().contains("file_7.rs"));
    assert_eq!(allowed.data, approved.data);
    assert!(by_name.read_paths < FILES, "{by_name:?}");
}

/// Under `allow` too, one file that must stay closed keeps the index from
/// answering, and nothing of that file is shown.
#[cfg(unix)]
#[test]
fn allow_still_checks_files_that_a_name_cannot_settle() {
    const SECRET: &str = "pub fn outside_witness_77() {}\n";
    let protected = |external: &Path| external.with_file_name("protected.rs");
    let f = fixture(|external| {
        std::fs::write(protected(external), SECRET).unwrap();
        std::fs::hard_link(protected(external), external.join("src/second_name.rs")).unwrap();
        std::fs::write(external.join("src/denied.rs"), SECRET).unwrap();
    });
    let (open, _) = f.search(OutsideProject::Allow, Vec::new());
    assert!(from_index(&open), "{open:?}");
    for name in ["second_name.rs", "denied.rs"] {
        assert!(open.data.to_string().contains(name), "{open:?}");
    }
    for (denied, hidden) in [
        (protected(&f.external), "second_name.rs"),
        (f.external.join("src/denied.rs"), "denied.rs"),
    ] {
        f.ctx
            .update_config(|config| config.sandbox.read_deny = vec![denied]);
        let (reply, _) = f.search(OutsideProject::Allow, Vec::new());
        assert!(!from_index(&reply), "{hidden}: {reply:?}");
        let text = reply.data.to_string();
        assert!(text.contains("file_7.rs"), "{hidden}: {text}");
        assert!(!text.contains(hidden), "{text}");
    }
}
