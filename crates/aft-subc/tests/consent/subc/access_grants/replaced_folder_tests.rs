//! A folder that is replaced by a link after a tool checked its path. The tool
//! must neither read nor change what the link leads to.
use super::spelled_paths::call;
use super::*;
use aft_base::call_places::test_hook::{before, is_waiting, Step};
use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

pub(super) const SECRET: &str = "def SECRET_NAME():\n    return 'SECRET'\n";
const HARMLESS: &str = "def harmless():\n    return 'before'\n";

pub(super) struct Fixture {
    pub(super) dir: tempfile::TempDir,
    pub(super) ctx: AppContext,
    pub(super) worker: RouteIdentity,
    _temp: Box<dyn std::any::Any>,
}

impl Fixture {
    /// A worker that may use its checkout only. Outside it lies a folder with
    /// a file of the same name as the one in the checkout.
    pub(super) fn new() -> Self {
        let (dir, ctx, _, worker) = default_fixture();
        let temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
        ctx.update_config(|config| config.project_root = Some(worker.project_root.clone()));
        set_outside(&ctx, OutsideProject::Refuse);
        ctx.backup().lock().permit_temp_path_snapshots_for_test();
        let f = Self {
            dir,
            ctx,
            worker,
            _temp: Box::new(temp),
        };
        std::fs::create_dir(f.outside()).unwrap();
        std::fs::write(f.outside().join("file.py"), SECRET).unwrap();
        std::fs::create_dir(f.folder()).unwrap();
        std::fs::write(f.file(), HARMLESS).unwrap();
        f
    }

    pub(super) fn outside(&self) -> PathBuf {
        policy_path(self.dir.path()).join("outside")
    }

    pub(super) fn folder(&self) -> PathBuf {
        self.worker.project_root.join("folder")
    }

    pub(super) fn file(&self) -> PathBuf {
        self.folder().join("file.py")
    }

    /// Where the checkout's own folder is while a link stands in its place.
    pub(super) fn kept(&self) -> PathBuf {
        self.worker.project_root.join("kept")
    }

    pub(super) fn call(&self, command: &str, params: Value) -> Response {
        call(&self.ctx, &self.worker, command, params)
    }

    /// Call a tool and replace the folder right before the tool does `step`
    /// with `path`.
    fn call_while_replacing(&self, step: Step, path: &Path, tool: &str, params: Value) -> Response {
        let (folder, kept, outside) = (self.folder(), self.kept(), self.outside());
        before(step, path, move || {
            std::fs::rename(&folder, &kept).unwrap();
            std::os::unix::fs::symlink(&outside, &folder).unwrap();
        });
        let reply = self.call(tool, params);
        assert!(!is_waiting(step, path), "{tool} never got there: {reply:?}");
        self.assert_outside_unchanged(tool);
        reply
    }

    fn assert_outside_unchanged(&self, tool: &str) {
        let names = std::fs::read_dir(self.outside())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, ["file.py"], "{tool}");
        assert_eq!(
            std::fs::read_to_string(self.outside().join("file.py")).unwrap(),
            SECRET,
            "{tool}"
        );
    }
}

/// A file in the project is a hard link to a file in a closed folder. The first
/// call after a start, or after the person closed the folder, has to know that
/// folder, although no path was checked yet.
#[test]
fn the_first_search_leaves_out_a_second_name_of_a_closed_file() {
    for (tool, params) in [
        ("grep", json!({"pattern": "SECRET"})),
        (
            "semantic_search",
            json!({"query": "what is returned", "pattern": "return|SECRET"}),
        ),
        (
            "ast_search",
            json!({"pattern": "def $F(): $$$B", "lang": "python"}),
        ),
    ] {
        let f = Fixture::new();
        if tool == "semantic_search" {
            aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&f.ctx);
        }
        let closed = policy_path(f.dir.path()).join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("secret.py"), SECRET).unwrap();
        f.ctx
            .update_config(|config| config.sandbox.read_deny.push(closed.clone()));
        std::fs::remove_file(f.file()).unwrap();
        std::fs::hard_link(closed.join("secret.py"), f.file()).unwrap();
        for turn in 1..=2 {
            let reply = f.call(tool, params.clone());
            let text = reply.data.to_string();
            assert!(!text.contains("return 'SECRET"), "{tool} {turn}: {text}");
            assert!(!text.contains("def SECRET_NAME"), "{tool} {turn}: {text}");
        }
    }
}

#[test]
fn a_replaced_folder_never_leads_a_reading_tool_out() {
    let file = |f: &Fixture| f.file();
    let folder = |f: &Fixture| f.folder();
    type Target = fn(&Fixture) -> PathBuf;
    let tools: [(&str, Value, &str, Target); 10] = [
        // Searched twice, so that the second search checks what the first one
        // remembers.
        ("semantic_search", json!({"query": "return"}), "", folder),
        ("read", json!({}), "file", file),
        ("zoom", json!({"symbol": "SECRET_NAME"}), "file", file),
        ("outline", json!({}), "file", file),
        ("outline", json!({}), "directory", folder),
        ("grep", json!({"pattern": "SECRET"}), "path", file),
        ("grep", json!({"pattern": "SECRET"}), "path", folder),
        // Without a path it searches the project, and no path is checked.
        ("grep", json!({"pattern": "SECRET"}), "", folder),
        (
            "ast_search",
            json!({"pattern": "def $F(): $$$B", "lang": "python"}),
            "paths",
            folder,
        ),
        (
            "ast_replace",
            json!({"pattern": "return $X", "rewrite": "return 1", "lang": "python", "dry_run": true}),
            "paths",
            folder,
        ),
    ];
    for (tool, params, key, target) in tools {
        let f = Fixture::new();
        let named = |mut params: Value| {
            let target = target(&f);
            match key {
                "" => {}
                "paths" => params[key] = json!([target]),
                _ => params[key] = json!(target),
            }
            params
        };
        if tool == "semantic_search" {
            aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&f.ctx);
            let first = f.call(tool, named(params.clone()));
            assert!(first.data.to_string().contains("before"), "{first:?}");
        }
        let reply = f.call_while_replacing(Step::Open, &f.file(), tool, named(params.clone()));
        let text = reply.data.to_string();
        assert!(!text.contains("return 'SECRET"), "{tool} {text}");
        assert!(!text.contains("def SECRET_NAME"), "{tool} {text}");

        // Nothing is refused once the folder is back.
        std::fs::remove_file(f.folder()).unwrap();
        std::fs::rename(f.kept(), f.folder()).unwrap();
        let mut params = named(params);
        if tool == "zoom" {
            params["symbol"] = json!("harmless");
        } else if tool == "grep" {
            params["pattern"] = json!("before");
        }
        let reply = f.call(tool, params);
        assert!(reply.success, "{tool} {reply:?}");
        assert!(
            reply.data.to_string().contains("harmless")
                || reply.data.to_string().contains("before"),
            "{tool} {reply:?}"
        );
    }
}

#[test]
fn a_replaced_folder_never_leads_a_writing_tool_out() {
    let patch =
        |body: String| json!({"patch_text": format!("*** Begin Patch\n{body}\n*** End Patch")});
    type Request = Box<dyn Fn(&Fixture) -> (PathBuf, Value)>;
    let tools: Vec<(&str, Request)> = vec![
        (
            "write",
            Box::new(|f| (f.file(), json!({"file": f.file(), "content": "PLANTED\n"}))),
        ),
        (
            "write",
            Box::new(|f| {
                let file = f.folder().join("planted.txt");
                (file.clone(), json!({"file": file, "content": "PLANTED\n"}))
            }),
        ),
        (
            "write",
            Box::new(|f| {
                let file = f.folder().join("new/deeper/planted.txt");
                (file.clone(), json!({"file": file, "content": "PLANTED\n"}))
            }),
        ),
        (
            "edit_match",
            Box::new(|f| {
                (
                    f.file(),
                    json!({"file": f.file(), "match": "before", "replacement": "PLANTED"}),
                )
            }),
        ),
        (
            "edit_match",
            Box::new(|f| {
                (
                    f.file(),
                    json!({"file": f.file(), "op": "append", "append_content": "PLANTED\n"}),
                )
            }),
        ),
        (
            "edit_match",
            Box::new(|f| {
                let file = f.folder().join("planted.txt");
                (
                    file.clone(),
                    json!({"file": file, "op": "append", "append_content": "PLANTED\n"}),
                )
            }),
        ),
        (
            "ast_replace",
            Box::new(|f| {
                (
                    f.file(),
                    json!({"pattern": "return $X", "rewrite": "return 'PLANTED'", "lang": "python", "paths": [f.folder()], "dry_run": false}),
                )
            }),
        ),
        (
            "apply_patch",
            Box::new(move |f| {
                let file = f.folder().join("planted.txt");
                (
                    file.clone(),
                    patch(format!("*** Add File: {}\n+PLANTED", file.display())),
                )
            }),
        ),
        (
            "apply_patch",
            Box::new(move |f| {
                (
                    f.file(),
                    patch(format!(
                        "*** Update File: {}\n@@\n-    return 'before'\n+    return 'PLANTED'",
                        f.file().display()
                    )),
                )
            }),
        ),
        (
            "apply_patch",
            Box::new(move |f| {
                (
                    f.file(),
                    patch(format!("*** Delete File: {}", f.file().display())),
                )
            }),
        ),
        (
            "move_file",
            Box::new(|f| {
                let destination = f.worker.project_root.join("taken.py");
                (
                    f.file(),
                    json!({"file": f.file(), "destination": destination}),
                )
            }),
        ),
        (
            "move_file",
            Box::new(|f| {
                let source = f.worker.project_root.join("source.txt");
                std::fs::write(&source, "PLANTED").unwrap();
                let destination = f.folder().join("planted.txt");
                (
                    destination.clone(),
                    json!({"file": source, "destination": destination}),
                )
            }),
        ),
        (
            "undo",
            Box::new(|f| {
                let written = f.call("write", json!({"file": f.file(), "content": "after\n"}));
                assert!(written.success, "{written:?}");
                (f.file(), json!({}))
            }),
        ),
        (
            "undo",
            Box::new(|f| {
                // Undoing the creation of a file removes it.
                let file = f.folder().join("file.py");
                std::fs::remove_file(&file).unwrap();
                let written = f.call("write", json!({"file": file, "content": "after\n"}));
                assert!(written.success, "{written:?}");
                (file.clone(), json!({"file": file}))
            }),
        ),
        (
            "restore_checkpoint",
            Box::new(|f| {
                let saved = f.call("checkpoint", json!({"name": "kept", "files": [f.file()]}));
                assert!(saved.success, "{saved:?}");
                std::fs::write(f.file(), "changed\n").unwrap();
                (f.file(), json!({"name": "kept"}))
            }),
        ),
    ];
    for (tool, request) in tools {
        let f = Fixture::new();
        let (path, params) = request(&f);
        let reply = f.call_while_replacing(Step::Write, &path, tool, params);
        assert!(
            !reply.success,
            "{tool} {params_shown:?} {reply:?}",
            params_shown = path
        );
        assert!(!f.worker.project_root.join("taken.py").exists());
    }
}

#[test]
fn a_replaced_folder_never_leads_the_tagged_edit_out() {
    use aft_engine::hashline::integration::RegistrationRequest;
    let f = Fixture::new();
    let registration = f.ctx.hashline_bindings().register(
        &f.worker.project_root,
        f.worker.session.clone(),
        RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(registration.effective);
    let read = f.call(
        "read",
        json!({"file": f.file(), "_hashline_requested_path": "folder/file.py"}),
    );
    let tag = read.data["hashline_tag"].as_str().expect("tagged read");
    let patch = json!({"patch": format!(
        "*** Begin Patch\n[folder/file.py#{tag}]\nPUT 1:\n+PLANTED\n*** End Patch"
    )});
    let reply = f.call_while_replacing(Step::Write, &f.file(), "hashline_edit", patch.clone());
    assert!(!reply.success, "{reply:?}");

    std::fs::remove_file(f.folder()).unwrap();
    std::fs::rename(f.kept(), f.folder()).unwrap();
    let reply = f.call("hashline_edit", patch);
    assert!(reply.success, "{reply:?}");
    assert!(std::fs::read_to_string(f.file())
        .unwrap()
        .starts_with("PLANTED\n"));
}

/// An edit with a glob reads its files before it is known which ones it needs
/// permission for.
#[test]
fn a_replaced_folder_never_leads_a_glob_edit_out() {
    let f = Fixture::new();
    let edit = |find: &str| json!({"file": f.folder().join("*.py"), "match": find, "replacement": "PLANTED"});
    let reply = f.call_while_replacing(Step::Open, &f.file(), "edit_match", edit("SECRET"));
    assert!(!reply.success, "{reply:?}");
    assert!(!reply.data.to_string().contains("return 'SECRET"));

    std::fs::remove_file(f.folder()).unwrap();
    std::fs::rename(f.kept(), f.folder()).unwrap();
    let reply = f.call("edit_match", edit("before"));
    assert!(reply.success, "{reply:?}");
}

/// Where a tool writes through a link on purpose, it writes to the target that
/// was checked, not to where the link leads when the write happens.
#[test]
fn a_write_through_a_link_goes_to_the_checked_target() {
    let f = Fixture::new();
    let link = f.worker.project_root.join("link.py");
    std::os::unix::fs::symlink(f.file(), &link).unwrap();
    let write = |content: &str| f.call("write", json!({"file": link, "content": content}));
    assert!(write("through\n").success);
    assert_eq!(std::fs::read_to_string(f.file()).unwrap(), "through\n");
    assert!(link.is_symlink());

    // The path that gets written is the resolved one, so that is where the
    // hook waits. Meanwhile the link is pointed at the file outside.
    let (moved, outside) = (link.clone(), f.outside().join("file.py"));
    before(Step::Write, &f.file(), move || {
        std::fs::remove_file(&moved).unwrap();
        std::os::unix::fs::symlink(&outside, &moved).unwrap();
    });
    let reply = write("again\n");
    assert!(reply.success, "{reply:?}");
    assert!(!is_waiting(Step::Write, &f.file()));
    assert_eq!(std::fs::read_to_string(f.file()).unwrap(), "again\n");
    f.assert_outside_unchanged("write");
}

/// Rename `from` to `folder`. A write that finds no folder there creates it
/// again, which it may, so remove that one first.
fn put(from: &Path, folder: &Path) {
    for _ in 0..1000 {
        if std::fs::rename(from, folder).is_ok() {
            return;
        }
        let _ = std::fs::remove_dir_all(folder);
    }
    panic!("{} stays in the way", folder.display());
}

/// Run `attempt` a number of times while another thread keeps replacing
/// `folder` with a link to `target` and back.
fn race(folder: &Path, target: &Path, attempts: usize, mut attempt: impl FnMut()) {
    let stop = Arc::new(AtomicBool::new(false));
    let replacing = {
        let (folder, target, stop) = (folder.to_owned(), target.to_owned(), stop.clone());
        std::thread::spawn(move || {
            let (kept, link) = (
                folder.with_file_name("kept"),
                folder.with_file_name("next-link"),
            );
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::os::unix::fs::symlink(&target, &link).unwrap();
                std::fs::rename(&folder, &kept).unwrap();
                put(&link, &folder);
                std::thread::sleep(Duration::from_micros(100));
                std::fs::remove_file(&folder).unwrap();
                put(&kept, &folder);
                std::thread::sleep(Duration::from_micros(300));
            }
        })
    };
    for _ in 0..attempts {
        attempt();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    replacing.join().unwrap();
}

#[test]
fn a_folder_replaced_all_the_time_leads_no_tool_out() {
    let f = Fixture::new();
    for (tool, params) in [
        ("read", json!({"file": f.file()})),
        ("zoom", json!({"file": f.file(), "symbol": "SECRET_NAME"})),
        ("grep", json!({"pattern": "SECRET_NAME", "path": f.file()})),
        ("outline", json!({"file": f.file()})),
    ] {
        race(&f.folder(), &f.outside(), 40, || {
            let reply = f.call(tool, params.clone());
            let text = reply.data.to_string();
            assert!(
                !reply.success || !text.contains("def SECRET_NAME"),
                "{tool} {text}"
            );
        });
    }
    race(&f.folder(), &f.outside(), 80, || {
        let file = f.folder().join("planted.txt");
        f.call("write", json!({"file": file, "content": "PLANTED"}));
        f.assert_outside_unchanged("write");
    });
}

#[test]
fn a_folder_replaced_all_the_time_leads_no_write_into_a_closed_folder() {
    let f = Fixture::new();
    f.ctx.update_config(|config| {
        config.file_access.outside_project = OutsideProject::Ask;
        config.sandbox.read_deny = vec![f.outside()];
    });
    let direct = f.call(
        "write",
        json!({"file": f.outside().join("planted.txt"), "content": "PLANTED"}),
    );
    assert_eq!(direct.data["code"], "denied_floor");
    race(&f.folder(), &f.outside(), 80, || {
        let file = f.folder().join("planted.txt");
        f.call("write", json!({"file": file, "content": "PLANTED"}));
        f.assert_outside_unchanged("write");
    });
}
