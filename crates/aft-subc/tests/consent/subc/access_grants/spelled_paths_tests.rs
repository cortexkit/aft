//! Paths that lead to a file of the project without being written as the file
//! is on disk. The file tools compare where an opened file is with what they
//! checked, and such a spelling must not look like another file to them.
use super::*;
use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

pub(super) fn call(
    ctx: &AppContext,
    route: &RouteIdentity,
    command: &str,
    mut params: Value,
) -> Response {
    use aft_tools::commands as c;
    let _io = crate::fixture_io::enter();
    params["id"] = json!("replaced");
    params["command"] = json!(command);
    params["session_id"] = json!(route.session);
    let req: RawRequest = serde_json::from_value(params).unwrap();
    call_policy::with_tool_call_policy(
        ctx,
        route,
        "replaced",
        ask_route(route),
        route.trust,
        command,
        json!({}),
        |_| match command {
            "read" => c::read::handle_read(&req, ctx),
            "grep" => c::grep::handle_grep(&req, ctx),
            "outline" => c::outline::handle_outline(&req, ctx),
            "zoom" => c::zoom::handle_zoom(&req, ctx),
            "semantic_search" => c::semantic_search::handle_semantic_search(&req, ctx),
            "ast_search" => c::ast_search::handle_ast_search(&req, ctx),
            "ast_replace" => c::ast_replace::handle_ast_replace(&req, ctx),
            "write" => c::write::handle_write(&req, ctx),
            "edit_match" => c::edit_match::handle_edit_match(&req, ctx),
            "hashline_edit" => c::hashline::handle_edit(&req, ctx),
            "apply_patch" => c::apply_patch::handle_apply_patch(&req, ctx),
            "move_file" => c::move_file::handle_move_file(&req, ctx),
            "delete_file" => c::delete_file::handle_delete_file(&req, ctx),
            "undo" => c::undo::handle_undo(&req, ctx),
            "checkpoint" => c::checkpoint::handle_checkpoint(&req, ctx),
            "restore_checkpoint" => c::restore_checkpoint::handle_restore_checkpoint(&req, ctx),
            other => panic!("{other}"),
        },
        |outer| outer.unwrap_or_else(|response| response),
    )
}

/// A project with `Folder/File.txt` and a folder `outside` beside it.
struct Project {
    dir: tempfile::TempDir,
    ctx: AppContext,
    worker: RouteIdentity,
}

impl Project {
    fn new(dir: tempfile::TempDir, setting: OutsideProject) -> Self {
        let base = policy_path(dir.path());
        let (head, work) = (base.join("head"), base.join("worker"));
        for folder in [&head, &work.join("Folder"), &base.join("outside")] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let ctx = context(&work, &base.join("store"));
        set_outside(&ctx, setting);
        ctx.backup().lock().permit_temp_path_snapshots_for_test();
        let head = identity(&head, "head", "head", None);
        let worker = identity(&work, "worker", "worker", Some("head"));
        register(&head, &ctx).unwrap();
        register(&worker, &ctx).unwrap();
        let project = Self { dir, ctx, worker };
        std::fs::write(project.file(), "one\n").unwrap();
        project
    }

    fn root(&self) -> &Path {
        &self.worker.project_root
    }

    fn file(&self) -> PathBuf {
        self.root().join("Folder").join("File.txt")
    }

    fn outside(&self) -> PathBuf {
        policy_path(self.dir.path()).join("outside")
    }

    /// Use `real` by the path `spelled` with each of the tools.
    fn reach(&self, spelled: &Path, real: &Path) {
        let call = |tool: &str, mut params: Value| {
            params["file"] = json!(spelled);
            let reply = call(&self.ctx, &self.worker, tool, params);
            assert!(reply.success, "{tool} {}: {reply:?}", spelled.display());
            reply
        };
        let content = || std::fs::read_to_string(real).unwrap();
        std::fs::write(real, "one\n").unwrap();
        let read = call("read", json!({}));
        assert!(read.data.to_string().contains("one"), "{read:?}");
        call("edit_match", json!({"match": "one", "replacement": "two"}));
        assert_eq!(content(), "two\n");
        call(
            "edit_match",
            json!({"op": "append", "append_content": "more\n"}),
        );
        assert_eq!(content(), "two\nmore\n");
        call("write", json!({"content": "three\n"}));
        assert_eq!(content(), "three\n");
        for before in ["two\nmore\n", "two\n", "one\n"] {
            call("undo", json!({}));
            assert_eq!(content(), before);
        }
        // No tool gave the file the name that it was called by.
        let names = std::fs::read_dir(real.parent().unwrap()).unwrap();
        let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
        assert!(
            names.contains(&real.file_name().unwrap().into()),
            "{names:?}"
        );
    }
}

/// Run `test` in a project whose agents may not leave it, and in one where
/// they could ask to.
fn in_projects(test: impl Fn(&Project)) {
    in_projects_below(&std::env::temp_dir(), test);
}

fn in_projects_below(folder: &Path, test: impl Fn(&Project)) {
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(Vec::new());
    for setting in [OutsideProject::Refuse, OutsideProject::Ask] {
        test(&Project::new(
            tempfile::tempdir_in(folder).unwrap(),
            setting,
        ));
    }
}

#[test]
fn a_path_as_on_disk_reaches_the_file() {
    in_projects(|project| project.reach(&project.file(), &project.file()));
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn a_path_in_another_case_reaches_the_file() {
    in_projects(|project| {
        let spelled = project.root().join("fOLDER").join("FILE.TXT");
        if spelled.exists() {
            project.reach(&spelled, &project.file());
        }
    });
}

/// The second name lies in a folder that the agent can't use.
#[test]
fn a_file_with_a_second_name_outside_the_project_can_be_used() {
    in_projects(|project| {
        let second = project.outside().join("second.txt");
        std::fs::hard_link(project.file(), &second).unwrap();
        project.reach(&project.file(), &project.file());
        #[cfg(target_os = "macos")]
        {
            // The system may answer with the name that was used last.
            std::fs::read(&second).unwrap();
            project.reach(&through_data_volume(&project.file()), &project.file());
        }
    });
}

/// Package stores and build folders are full of such files. A file with more
/// than one name could be a protected one, so it is compared with those.
#[test]
fn a_file_with_two_names_in_the_project_can_be_used() {
    in_projects(|project| {
        let closed = project.outside().join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("login"), "secret").unwrap();
        project
            .ctx
            .update_config(|config| config.sandbox.read_deny.push(closed.clone()));
        let second = project.root().join("Folder").join("Second.txt");
        std::fs::hard_link(project.file(), &second).unwrap();
        for name in [project.file(), second] {
            project.reach(&name, &name);
        }
    });
}

#[cfg(target_os = "macos")]
fn through_data_volume(path: &Path) -> PathBuf {
    Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap())
}

#[cfg(target_os = "macos")]
#[test]
fn a_mac_path_through_the_data_volume_reaches_the_file() {
    in_projects(|project| {
        project.reach(&through_data_volume(&project.file()), &project.file());
    });
}

/// `/tmp` and `/var` are links to folders in `/private`.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_path_through_tmp_or_var_reaches_the_file() {
    for folder in ["/tmp", "/var/tmp"] {
        in_projects_below(Path::new(folder), |project| {
            let real = project.file();
            let below = real.strip_prefix("/private").expect("the real folder");
            project.reach(&Path::new("/").join(below), &real);
        });
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_mac_name_with_a_separate_accent_reaches_the_file() {
    in_projects(|project| {
        let real = project.root().join("Folder/caf\u{e9}.txt");
        std::fs::write(&real, "one\n").unwrap();
        project.reach(&project.root().join("Folder/cafe\u{301}.txt"), &real);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_ends_like_the_name_of_a_removed_file_reaches_the_file() {
    in_projects(|project| {
        let file = project.root().join("Folder/notes (deleted)");
        project.reach(&file, &file);
    });
}

/// Files below a bind mount and below an overlay. Mounting needs a namespace
/// of its own, so the test starts itself again in one.
#[cfg(target_os = "linux")]
#[test]
fn a_file_on_a_mount_inside_the_project_can_be_used() {
    const IN_NAMESPACE: &str = "AFT_TEST_OWN_MOUNT_NAMESPACE";
    if std::env::var_os(IN_NAMESPACE).is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        // GitHub's runners give a namespace only to the administrator.
        let mut inside = if std::env::var_os("GITHUB_ACTIONS").is_some() {
            let mut sudo = std::process::Command::new("sudo");
            sudo.args(["-n", "env", &format!("{IN_NAMESPACE}=1")]);
            sudo.args(["unshare", "--mount"]);
            sudo
        } else {
            let mut unshare = std::process::Command::new("unshare");
            unshare.args(["--user", "--map-root-user", "--mount"]);
            unshare
        };
        let output = inside
            .arg(std::env::current_exe().unwrap())
            .args([&name, "--exact", "--nocapture"])
            .env(IN_NAMESPACE, "1")
            .output();
        let Ok(output) = output else {
            eprintln!("skipped: no unshare here");
            return;
        };
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        if !text.contains("running 1 test") {
            eprintln!("skipped: no namespace here: {text}");
            return;
        }
        assert!(output.status.success(), "{text}");
        eprintln!("{text}");
        return;
    }
    let mount = |args: &[&std::ffi::OsStr]| {
        let status = std::process::Command::new("mount").args(args).status();
        let mounted = status.is_ok_and(|status| status.success());
        eprintln!("mounted: {mounted} {args:?}");
        mounted
    };
    in_projects(|project| {
        let folder = project.root().join("Folder");
        let bound = project.root().join("bound");
        std::fs::create_dir(&bound).unwrap();
        if mount(&["--bind".as_ref(), folder.as_ref(), bound.as_ref()]) {
            project.reach(&bound.join("File.txt"), &project.file());
        }
        // The project's own folder becomes the lower layer of an overlay.
        let layers = project.dir.path().join("layers");
        for layer in ["upper", "work"] {
            std::fs::create_dir_all(layers.join(layer)).unwrap();
        }
        let options = format!(
            "lowerdir={},upperdir={},workdir={}",
            folder.display(),
            layers.join("upper").display(),
            layers.join("work").display()
        );
        if mount(&[
            "-t".as_ref(),
            "overlay".as_ref(),
            "overlay".as_ref(),
            "-o".as_ref(),
            options.as_ref(),
            folder.as_ref(),
        ]) {
            let read = call(
                &project.ctx,
                &project.worker,
                "read",
                json!({"file": project.file()}),
            );
            assert!(read.success, "{read:?}");
            project.reach(&project.file(), &project.file());
        }
    });
}

/// Run a command of the Windows command prompt and return what it printed.
#[cfg(windows)]
fn cmd(arguments: &str) -> Option<String> {
    use std::os::windows::process::CommandExt as _;
    let output = std::process::Command::new("cmd")
        .raw_arg("/D /C ")
        .raw_arg(arguments)
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(windows)]
#[test]
fn a_windows_drive_made_for_a_folder_reaches_the_file() {
    struct Drive(String);
    impl Drop for Drive {
        fn drop(&mut self) {
            cmd(&format!("subst {} /D", self.0));
        }
    }
    in_projects(|project| {
        let drive = ('H'..='Y')
            .rev()
            .map(|letter| format!("{letter}:"))
            .filter(|drive| !Path::new(&format!("{drive}\\")).exists())
            .find(|drive| cmd(&format!("subst {drive} \"{}\"", project.root().display())).is_some())
            .map(Drive)
            .expect("a free drive letter");
        let spelled = PathBuf::from(format!("{}\\Folder\\File.txt", drive.0));
        assert!(spelled.exists());
        project.reach(&spelled, &project.file());
    });
}

#[cfg(windows)]
#[test]
fn a_windows_short_name_reaches_the_file() {
    in_projects(|project| {
        let real = project.root().join("Folder\\A long file name.txt");
        std::fs::write(&real, "one\n").unwrap();
        let short = cmd(&format!("for %I in (\"{}\") do @echo %~sI", real.display())).unwrap();
        let short = PathBuf::from(short);
        if short.file_name() == real.file_name() {
            eprintln!("skipped: this drive keeps no short names");
            return;
        }
        project.reach(&short, &real);
    });
}

#[cfg(windows)]
#[test]
fn a_windows_junction_to_another_folder_of_the_project_reaches_the_file() {
    in_projects(|project| {
        let junction = project.root().join("junction");
        let folder = project.root().join("Folder");
        cmd(&format!(
            "mklink /J \"{}\" \"{}\"",
            junction.display(),
            folder.display()
        ))
        .expect("a junction");
        project.reach(&junction.join("File.txt"), &project.file());
    });
}
