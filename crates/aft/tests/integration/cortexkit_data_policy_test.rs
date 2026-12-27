use super::helpers::{user_config, AftProcess};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

struct Fixture {
    aft: AftProcess,
    _root: tempfile::TempDir,
    home: PathBuf,
    xdg_data: PathBuf,
}

impl Fixture {
    fn new(backups: bool) -> Self {
        Self::start(backups, tempfile::tempdir().unwrap(), "project")
    }

    fn start(backups: bool, root: tempfile::TempDir, project: &str) -> Self {
        Self::start_with_floor(backups, root, project, None)
    }

    fn start_with_floor(
        backups: bool,
        root: tempfile::TempDir,
        project: &str,
        close_data: Option<bool>,
    ) -> Self {
        let mut config = json!({"backup":{"enabled":backups}, "indexes":{"trigram":false}});
        if let Some(close_data) = close_data {
            config["sandbox"] = json!({"close_cortexkit_data":close_data});
        }
        Self::start_with_config(root, project, config)
    }

    fn start_with_config(root: tempfile::TempDir, project: &str, config: Value) -> Self {
        let home = root.path().join("home");
        let xdg_data = root.path().join("xdg-data");
        let project = root.path().join(project);
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&xdg_data).unwrap();
        let aft = AftProcess::spawn_with_env(&[
            ("HOME", home.as_os_str()),
            ("XDG_DATA_HOME", xdg_data.as_os_str()),
            (
                "XDG_CONFIG_HOME",
                root.path().join("xdg-config").as_os_str(),
            ),
            ("XDG_STATE_HOME", root.path().join("xdg-state").as_os_str()),
        ]);
        let mut fixture = Self {
            _root: root,
            home,
            xdg_data,
            aft,
        };
        fixture.configure(&project, config);
        fixture
    }

    fn configure(&mut self, project: &Path, config: Value) {
        let response = self.send(json!({
            "command":"configure", "harness":"opencode", "project_root":project,
            "config": user_config(config),
        }));
        assert_eq!(response["success"], true, "{response}");
    }

    fn roots(&self) -> [PathBuf; 2] {
        [
            self.home.join(".local/share/cortexkit"),
            self.xdg_data.join("cortexkit"),
        ]
    }

    fn send(&mut self, mut request: Value) -> Value {
        request["id"] = json!("cortexkit-data");
        self.aft.send(&request.to_string())
    }
}

fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn init_git(path: &Path) {
    let result = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(path)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn cortexkit_data_file_tools_apply_normal_access_and_keep_exceptions() {
    let mut f = Fixture::new(true);
    for root in f.roots() {
        let ordinary = root.join("module/notes.txt");
        put(&ordinary, "original bytes\n");
        let read = f.send(json!({"command":"read", "file":ordinary}));
        assert_eq!(read["success"], true, "{read}");
        assert!(read.to_string().contains("original bytes"), "{read}");
        let write = f.send(json!({"command":"write", "file":ordinary,"content":"updated bytes\n"}));
        assert_eq!(write["success"], true, "{write}");
        assert_eq!(fs::read_to_string(&ordinary).unwrap(), "updated bytes\n");

        let public = root.join("ckbus/public.txt");
        put(&public, "public bytes\n");
        let read = f.send(json!({"command":"read", "file":public}));
        assert_eq!(read["success"], true, "{read}");
        assert!(read.to_string().contains("public bytes"), "{read}");
        let write = f.send(json!({"command":"write", "file":public,"content":"edited\n"}));
        assert_eq!(write["code"], "denied_floor", "{write}");
        assert!(
            write
                .to_string()
                .contains("the module rewrites these files while it runs"),
            "{write}"
        );
        assert_eq!(fs::read_to_string(&public).unwrap(), "public bytes\n");
    }
    let state = f.home.join(".local/state/cortexkit/module/probe.txt");
    put(&state, "private state\n");
    let reply = f.send(json!({"command":"read", "file":state}));
    assert_eq!(reply["code"], "denied_floor", "{reply}");
    assert!(
        reply.to_string().contains("module's state folder"),
        "{reply}"
    );
}

#[test]
fn cortexkit_data_full_floor_closes_home_and_xdg_data_paths() {
    let mut f =
        Fixture::start_with_floor(true, tempfile::tempdir().unwrap(), "project", Some(true));
    for root in f.roots() {
        for relative in ["synapse/note.txt", "root-note.txt"] {
            let path = root.join(relative);
            put(&path, "keep me\n");
            let reply = f.send(json!({"command":"read", "file":path}));
            assert_eq!(reply["code"], "denied_floor", "{reply}");
            let reply = f.send(json!({"command":"write", "file":path, "content":"changed"}));
            assert_eq!(reply["code"], "denied_floor", "{reply}");
            assert_eq!(fs::read_to_string(path).unwrap(), "keep me\n");
        }
        for relative in ["staging/note.txt", "alfonso/worktrees/checkout/src/lib.rs"] {
            let path = root.join(relative);
            put(&path, "carve-out contents\n");
            let reply = f.send(json!({"command":"read", "file":path}));
            assert_eq!(reply["success"], true, "{reply}");
            assert!(reply.to_string().contains("carve-out contents"), "{reply}");
        }
    }
}

#[test]
#[cfg(unix)]
fn cortexkit_data_full_floor_refuses_a_link_to_an_open_path() {
    let mut f =
        Fixture::start_with_floor(true, tempfile::tempdir().unwrap(), "project", Some(true));
    let outside = f._root.path().join("project/target.txt");
    put(&outside, "outside target contents\n");
    let link = f.roots()[0].join("module/link.txt");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let reply = f.send(json!({"command":"read", "file":link}));
    assert_eq!(reply["code"], "denied_floor", "{reply}");
    let reply = f.send(json!({"command":"read", "file":outside}));
    assert_eq!(reply["success"], true, "{reply}");
    assert!(
        reply.to_string().contains("outside target contents"),
        "{reply}"
    );
}

#[test]
fn cortexkit_data_full_floor_prunes_parent_walks() {
    let mut f =
        Fixture::start_with_floor(true, tempfile::tempdir().unwrap(), "xdg-data", Some(true));
    let root = f.xdg_data.clone();
    put(&root.join("visible.rs"), "fn floor_probe_visible() {}\n");
    put(
        &root.join("cortexkit/private.rs"),
        "fn floor_probe_hidden() {}\n",
    );
    init_git(&root);
    for args in [
        json!({"command":"grep", "path":root, "pattern":"floor_probe"}),
        json!({"command":"glob", "path":root, "pattern":"**/*.rs"}),
        json!({"command":"semantic_search", "path":root, "pattern":"floor_probe"}),
        json!({"command":"outline", "directory":root}),
    ] {
        let reply = f.send(args);
        assert_eq!(reply["success"], true, "{reply}");
        let text = reply.to_string();
        assert!(text.contains("visible"), "{reply}");
        assert!(
            !text.contains("private.rs") && !text.contains("floor_probe_hidden"),
            "{reply}"
        );
    }
}

#[test]
fn cortexkit_data_full_floor_keeps_ignore_files_inside_the_carveouts() {
    let root = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        // Exercise an alias on every Unix runner, not only macOS's /var link.
        let target = root.path().join("real-home");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("home")).unwrap();
    }
    let mut f = Fixture::start_with_floor(true, root, "project", Some(true));
    let data = &f.roots()[0];
    put(&data.join(".gitignore"), "*.rs\n");
    put(&data.join(".ignore"), "*.rs\n");
    #[cfg(target_os = "linux")]
    let mut above_checkout = {
        use std::{ffi::CString, os::fd::FromRawFd, os::unix::ffi::OsStrExt};
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let events = unsafe { fs::File::from_raw_fd(fd) };
        for name in [".gitignore", ".ignore"] {
            let path = CString::new(data.join(name).as_os_str().as_bytes()).unwrap();
            let watch = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) };
            assert!(watch >= 0, "{}", std::io::Error::last_os_error());
        }
        events
    };
    let checkout = data.join("alfonso/worktrees/repo/hash/checkout");
    fs::create_dir_all(&checkout).unwrap();
    init_git(&checkout);

    for carveout in [checkout, data.join("staging")] {
        put(
            &carveout.join(".gitignore"),
            "/src/git_ignored.rs\n/src/reincluded.rs\n",
        );
        put(&carveout.join(".ignore"), "/src/plain_ignored.rs\n");
        put(&carveout.join(".aftignore"), "/src/aft_ignored.rs\n");
        let src = carveout.join("src");
        put(&src.join(".gitignore"), "!reincluded.rs\n");
        for name in [
            "visible",
            "reincluded",
            "git_ignored",
            "plain_ignored",
            "aft_ignored",
        ] {
            put(
                &src.join(format!("{name}.rs")),
                &format!("fn ignore_probe_{name}() {{}}\n"),
            );
        }
        for target in [&carveout, &src] {
            for (args, output) in [
                (
                    json!({"command":"grep", "path":target, "pattern":"ignore_probe_"}),
                    "matches",
                ),
                (
                    json!({"command":"glob", "path":target, "pattern":"**/*.rs"}),
                    "files",
                ),
                (json!({"command":"outline", "directory":target}), "text"),
            ] {
                let reply = f.send(args);
                assert_eq!(reply["success"], true, "{reply}");
                let text = reply[output].to_string();
                assert!(
                    text.contains("visible") && text.contains("reincluded"),
                    "{reply}"
                );
                for name in ["git_ignored", "plain_ignored", "aft_ignored"] {
                    assert!(!text.contains(name), "{reply}");
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut events = [0; 1024];
        assert_eq!(
            above_checkout.read(&mut events).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(fs::File::open(data.join(".gitignore")).unwrap());
        assert!(above_checkout.read(&mut events).unwrap() > 0);
    }
}

#[test]
fn cortexkit_data_nested_repositories_stop_parent_gitignore_rules() {
    let root = tempfile::tempdir().unwrap();
    let mut f = Fixture::start_with_floor(true, root, "project", Some(true));
    let parent = f.roots()[0].join("staging/parent");
    fs::create_dir_all(&parent).unwrap();
    init_git(&parent);
    put(&parent.join(".gitignore"), "*.log\n");
    put(&parent.join(".ignore"), "plain.txt\n");
    put(&parent.join(".aftignore"), "aft.txt\n");

    let nested = parent.join("nested");
    init_git(&nested);
    for (name, contents) in [
        ("keep.log", "tracked in the nested repository\n"),
        ("plain.txt", "ignored by the parent's .ignore\n"),
        ("aft.txt", "ignored by the parent's .aftignore\n"),
    ] {
        put(&nested.join(name), contents);
    }
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .arg("-C")
            .arg(&nested)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    git(&["add", "--", "keep.log", "plain.txt", "aft.txt"]);
    git(&[
        "-c",
        "user.name=AFT Tests",
        "-c",
        "user.email=aft-tests@example.com",
        "commit",
        "--quiet",
        "-m",
        "initial",
    ]);
    let linked = parent.join("linked");
    git(&["worktree", "add", "--quiet", linked.to_str().unwrap()]);

    // A repository's own .gitignore applies, but its parent's does not. Cover
    // both a .git directory and the .git file of a real linked worktree. The
    // non-Git ignore families continue to apply across the repository boundary.
    for checkout in [&nested, &linked] {
        for walk_root in [checkout, &parent] {
            let reply = f.send(json!({"command":"glob", "path":walk_root, "pattern":"**/*"}));
            assert_eq!(reply["success"], true, "{reply}");
            let files = reply["files"].as_array().unwrap();
            let paths = files
                .iter()
                .filter_map(|path| path.as_str())
                .collect::<Vec<_>>();
            assert!(
                paths.iter().any(|path| {
                    std::path::Path::new(path).ends_with(
                        std::path::Path::new(checkout.file_name().unwrap()).join("keep.log"),
                    )
                }),
                "walk from {} missed {}: {reply}",
                walk_root.display(),
                checkout.display()
            );
            assert!(
                paths.iter().all(|path| {
                    let path = std::path::Path::new(path);
                    !path.ends_with("plain.txt") && !path.ends_with("aft.txt")
                }),
                "walk from {} lost the other ignore families: {reply}",
                walk_root.display()
            );
        }
    }
}

#[test]
fn cortexkit_data_full_floor_filters_a_ready_text_index() {
    let fixture = tempfile::tempdir().unwrap();
    // The checkout contains the home data folder; AFT's own storage is in the
    // separate XDG data root. Seed the files before the initial index build.
    let root = fixture.path().join("home/.local/share");
    put(
        &root.join("visible.rs"),
        "fn indexed_floor_probe_visible() {}\n",
    );
    put(
        &root.join("cortexkit/private.rs"),
        "fn indexed_floor_probe_hidden() {}\n",
    );
    let indexed_config = |close_data| {
        json!({
            "indexes":{"trigram":true}, "sandbox":{"close_cortexkit_data":close_data}
        })
    };
    let mut f = Fixture::start_with_config(fixture, "home/.local/share", indexed_config(false));
    for (close_data, visible_count) in [(false, 2), (true, 1)] {
        if close_data {
            f.configure(&root, indexed_config(true));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let reply = f.send(json!({"command":"grep", "pattern":"indexed_floor_probe"}));
            assert_eq!(reply["success"], true, "{reply}");
            if reply["index_status"] == "Ready" {
                assert_eq!(reply["total_matches"], visible_count, "{reply}");
                assert_eq!(
                    reply["matches"].as_array().unwrap().len(),
                    visible_count,
                    "{reply}"
                );
                break;
            }
            if std::time::Instant::now() >= deadline {
                let status = f.send(json!({"command":"status"}));
                let (_, diagnostics) = f.aft.stderr_output();
                panic!("index did not become ready (close={close_data}): {reply}; {status}\n{diagnostics}");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let reply = f.send(
            json!({"command":"semantic_search", "path":root, "pattern":"indexed_floor_probe"}),
        );
        assert_eq!(reply["success"], true, "{reply}");
        let results = reply["results"].as_array().unwrap();
        assert_eq!(results.len(), visible_count, "{reply}");
        assert_eq!(
            reply.to_string().contains("indexed_floor_probe_hidden"),
            !close_data,
            "{reply}"
        );
    }
}

#[test]
fn cortexkit_data_full_floor_reports_allowed_files_past_the_semantic_cap() {
    use std::time::{Duration, Instant};

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("home/.local/share");
    // Semantic indexing fills files in path order. Only the first gets
    // vectors; of the two past the cap, only z_allowed.rs should count.
    put(
        &root.join("a_first.rs"),
        "pub fn count_widgets() -> u32 { 1 }\n",
    );
    put(
        &root.join("cortexkit/private.rs"),
        "pub fn internal_limit() -> u32 { 2 }\n",
    );
    put(
        &root.join("z_allowed.rs"),
        "pub fn count_gadgets() -> u32 { 3 }\n",
    );
    let (base_url, gate) = aft_engine::test_bridge::display_data::meaning_query::serve("");
    gate.open();
    let mut f = Fixture::start_with_config(
        fixture,
        "home/.local/share",
        json!({
            "indexes": {"trigram": true, "semantic": true, "callgraph": false},
            "semantic": {"backend": "openai_compatible", "model": "cap-fixture", "base_url": base_url, "max_files": 1},
            "sandbox": {"close_cortexkit_data": true}
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let reply = f.send(json!({"command":"status"}));
        let status = &reply["semantic_index"];
        if status["files_embedded"] == 1 && status["files_past_cap"] == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "semantic fill did not settle: {reply}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let reply =
        f.send(json!({"command":"semantic_search", "query":"where are the widgets counted"}));
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["semantic_status"], "ready", "{reply}");
    assert_eq!(reply["complete"], false, "{reply}");
    assert_eq!(reply["semantic_gap"]["past_cap"], 1, "{reply}");
    assert!(
        reply["text"].as_str().unwrap().contains(
            "Meaning search did not cover 1 files. Use exact search to check those files."
        ),
        "{reply}"
    );
}

#[test]
fn cortexkit_data_recursive_delete_refuses_first_protected_entry_before_mutating() {
    // System-temp trees have an independent SQLite guard, so place the project
    // outside system temp to exercise the data floor with and without backups.
    let parent = crate::test_helpers::manifest_dir().join("../../target/scratch/cortexkit-data");
    fs::create_dir_all(&parent).unwrap();
    for backups in [true, false] {
        let root = tempfile::tempdir_in(&parent).unwrap();
        let mut f = Fixture::start(backups, root, "home/.local/share/cortexkit/module");
        let tree = f.roots()[0].join("module/tree");
        let ordinary = tree.join("notes.txt");
        let protected = tree.join("nested/caps.db");
        put(&ordinary, "keep me\n");
        put(&protected, "keep the database\n");
        let reply = f.send(json!({"command":"delete_file", "file":tree,"recursive":true}));
        assert_eq!(reply["code"], "denied_floor", "{reply}");
        assert!(reply.to_string().contains("caps.db"), "{reply}");
        assert_eq!(fs::read_to_string(ordinary).unwrap(), "keep me\n");
        assert_eq!(
            fs::read_to_string(protected).unwrap(),
            "keep the database\n"
        );
    }
}

#[test]
fn cortexkit_data_file_move_checks_both_locations() {
    let mut f = Fixture::new(true);
    let root = &f.roots()[0];
    let ordinary = root.join("module/notes.txt");
    put(&ordinary, "ordinary bytes\n");
    for relative in [
        "module/caps.db",
        "module/api-token.json",
        "signing/actor.json",
        "ckbus/public.txt",
    ] {
        let protected = root.join(relative);
        fs::create_dir_all(protected.parent().unwrap()).unwrap();
        let reply = f.send(json!({"command":"move_file", "file":ordinary,"destination":protected}));
        assert_eq!(reply["code"], "denied_floor", "{reply}");
        assert!(ordinary.exists());
        assert!(!protected.exists());

        put(&protected, "protected bytes\n");
        let dest = root.join("module/other.txt");
        let reply = f.send(json!({"command":"move_file", "file":protected,"destination":dest}));
        assert_eq!(reply["code"], "denied_floor", "{reply}");
        assert_eq!(fs::read_to_string(protected).unwrap(), "protected bytes\n");
        assert!(!dest.exists());
    }
}

#[test]
fn cortexkit_data_walks_skip_protected_entries() {
    let mut f = Fixture::new(true);
    let module = f.roots()[1].join("ckbus");
    put(&module.join("open.rs"), "fn aft_probe_public() {}\n");
    put(&module.join("caps.db"), "fn aft_probe_database() {}\n");
    put(&module.join("token.rs"), "fn aft_probe_credential() {}\n");
    init_git(&module);
    for (command, args, rows) in [
        (
            "grep",
            json!({"path":module,"pattern":"aft_probe"}),
            "matches",
        ),
        ("glob", json!({"path":module,"pattern":"**/*"}), "files"),
        (
            "semantic_search",
            json!({"path":module,"pattern":"aft_probe"}),
            "results",
        ),
    ] {
        let mut args = args;
        args["command"] = json!(command);
        let reply = f.send(args);
        assert_eq!(reply["success"], true, "{command}: {reply}");
        let hits = reply[rows].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{command}: {reply}");
        assert!(
            hits[0].to_string().contains("open.rs"),
            "{command}: {reply}"
        );
        // Only glob's pattern matches the closed names, so only glob shows them.
        assert_eq!(
            reply["closed_paths_left_out"]["count"], 2,
            "{command}: {reply}"
        );
        for name in ["caps.db", "token.rs"] {
            assert_eq!(
                reply.to_string().contains(name),
                command == "glob",
                "{command}: {reply}"
            );
        }
    }
    let reply = f.send(json!({"command":"outline", "directory":module}));
    assert_eq!(reply["success"], true, "{reply}");
    assert!(
        reply["text"].as_str().unwrap().contains("aft_probe_public"),
        "{reply}"
    );
    assert!(
        !reply.to_string().contains("aft_probe_credential"),
        "{reply}"
    );
    assert!(
        reply["skipped_files"].to_string().contains("token.rs"),
        "{reply}"
    );
}

#[test]
fn cortexkit_data_name_rules_do_not_restrict_indexing_an_ordinary_repository() {
    let mut f = Fixture::new(true);
    let repo = f._root.path().join("other-project");
    for name in ["token.rs", "secret_rules.rs", "credentials.md"] {
        put(&repo.join(name), "aft_probe_ordinary\n");
    }
    init_git(&repo);
    let reply =
        f.send(json!({"command":"semantic_search", "path":repo,"pattern":"aft_probe_ordinary"}));
    assert_eq!(reply["success"], true, "{reply}");
    let results = reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 3, "{reply}");
    for name in ["token.rs", "secret_rules.rs", "credentials.md"] {
        assert!(
            results
                .iter()
                .any(|hit| hit["file"].as_str().unwrap().ends_with(name)),
            "{reply}"
        );
    }
    assert!(reply.get("skipped_files").is_none(), "{reply}");
}
