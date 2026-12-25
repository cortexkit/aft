//! A file that is replaced by a second name of a protected file after a tool
//! checked its path, and a folder that is replaced while a confined call runs.
use super::replaced_folder::{Fixture, SECRET};
use super::*;
use aft_base::call_places::test_hook::{before, is_waiting, Step};

/// A file that no file tool may open.
fn protected(f: &Fixture) -> PathBuf {
    let closed = policy_path(f.dir.path()).join("closed");
    std::fs::create_dir(&closed).unwrap();
    let secret = closed.join("secret.py");
    std::fs::write(&secret, SECRET).unwrap();
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(closed.clone()));
    secret
}

/// Give `secret` the name `file` too, right before a call does `step` with it
/// for the `turn`th time.
fn replace_file(step: Step, turn: usize, file: PathBuf, secret: PathBuf) {
    let path = file.clone();
    before(step, &path, move || {
        if turn > 1 {
            return replace_file(step, turn - 1, file, secret);
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::hard_link(&secret, &file).unwrap();
    });
}

fn shows_secret(reply: &Response) -> bool {
    let text = reply.data.to_string();
    text.contains("return 'SECRET") || text.contains("def SECRET_NAME")
}

#[test]
fn a_file_replaced_by_a_protected_one_is_not_written() {
    for (tool, params) in [
        ("write", json!({"content": "PLANTED\n"})),
        (
            "edit_match",
            json!({"match": "before", "replacement": "PLANTED"}),
        ),
        (
            "edit_match",
            json!({"op": "append", "append_content": "PLANTED\n"}),
        ),
    ] {
        let mut reached = 0;
        for turn in 1..=3 {
            let f = Fixture::new();
            let secret = protected(&f);
            let mut params = params.clone();
            params["file"] = json!(f.file());
            replace_file(Step::Write, turn, f.file(), secret.clone());
            let reply = f.call(tool, params);
            reached += usize::from(!is_waiting(Step::Write, &f.file()));
            assert!(!shows_secret(&reply), "{tool} {turn} {reply:?}");
            assert_eq!(
                std::fs::read_to_string(&secret).unwrap(),
                SECRET,
                "{tool} {turn} {reply:?}"
            );
        }
        assert!(reached > 0, "{tool}");
    }
}

#[test]
fn a_file_replaced_by_a_protected_one_is_not_read() {
    for (tool, params, key) in [
        ("read", json!({}), "file"),
        ("zoom", json!({"symbol": "SECRET_NAME"}), "file"),
        ("outline", json!({}), "file"),
        ("grep", json!({"pattern": "SECRET"}), "path"),
        (
            "ast_search",
            json!({"pattern": "def $F(): $$$B", "lang": "python"}),
            "paths",
        ),
        (
            "edit_match",
            json!({"match": "SECRET", "replacement": "x"}),
            "file",
        ),
        (
            "edit_match",
            json!({"op": "append", "append_content": "x\n"}),
            "file",
        ),
    ] {
        let mut reached = 0;
        for turn in 1..=4 {
            let f = Fixture::new();
            let secret = protected(&f);
            let mut params = params.clone();
            params[key] = match key {
                "paths" => json!([f.folder()]),
                _ => json!(f.file()),
            };
            replace_file(Step::Open, turn, f.file(), secret.clone());
            let reply = f.call(tool, params);
            reached += usize::from(!is_waiting(Step::Open, &f.file()));
            assert!(!shows_secret(&reply), "{tool} {turn} {reply:?}");
            assert_eq!(std::fs::read_to_string(&secret).unwrap(), SECRET, "{tool}");
        }
        assert!(reached > 0, "{tool}");
    }
}

/// A confined session stays in its project, also when the person lets other
/// sessions use files everywhere.
#[test]
fn a_confined_call_reads_nothing_outside_whatever_the_setting_is() {
    for setting in [
        OutsideProject::Allow,
        OutsideProject::Ask,
        OutsideProject::Refuse,
    ] {
        for is_replaced in [false, true] {
            let f = Fixture::new();
            set_outside(&f.ctx, setting);
            let _io = crate::fixture_io::enter();
            let path = if is_replaced {
                let (folder, kept, outside) = (f.folder(), f.kept(), f.outside());
                before(Step::Open, &f.file(), move || {
                    std::fs::rename(&folder, &kept).unwrap();
                    std::os::unix::fs::symlink(&outside, &folder).unwrap();
                });
                f.file()
            } else {
                f.outside().join("file.py")
            };
            let request: RawRequest = serde_json::from_value(json!({
                "id": "confined", "command": "read", "session_id": f.worker.session, "file": path
            }))
            .unwrap();
            let reply = call_policy::with_tool_call_policy(
                &f.ctx,
                &f.worker,
                "confined",
                ask_route(&f.worker),
                f.worker.trust,
                "read",
                json!({}),
                |_| {
                    aft_engine::context::confinement::with_root(&f.ctx, "confined", || {
                        Ok(aft_tools::commands::read::handle_read(&request, &f.ctx))
                    })
                    .unwrap_or_else(|refusal| refusal)
                },
                |reply| reply.unwrap_or_else(|refusal| refusal),
            );
            assert!(!is_waiting(Step::Open, &f.file()));
            assert!(!reply.success, "{setting:?} {reply:?}");
            assert!(!shows_secret(&reply), "{setting:?} {reply:?}");
        }
    }
}
