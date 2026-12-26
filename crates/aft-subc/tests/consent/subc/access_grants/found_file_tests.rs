//! What a main agent under `ask` gets of the files that a tool finds by
//! itself in the temporary folder. The person let the agent use the folder,
//! but not the files in it that belong to other programs, sessions or
//! accounts.
use super::*;
use aft_engine::access_policy::ACCESS_ASK_REQUIRED;
use aft_engine::protocol::{RawRequest, Response};
use std::os::unix::fs::DirBuilderExt;

struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn call(ctx: &AppContext, route: &RouteIdentity, command: &str, mut params: Value) -> Response {
    use aft_tools::commands;
    let _io = crate::fixture_io::enter();
    params["id"] = json!("found-file");
    params["command"] = json!(command);
    params["session_id"] = json!(route.session);
    let req: RawRequest = serde_json::from_value(params).unwrap();
    call_policy::with_tool_call_policy(
        ctx,
        route,
        "found-file",
        ask_route(route),
        route.trust,
        command,
        json!({}),
        |_| match command {
            "read" => commands::read::handle_read(&req, ctx),
            "grep" => commands::grep::handle_grep(&req, ctx),
            "glob" => commands::glob::handle_glob(&req, ctx),
            "outline" => commands::outline::handle_outline(&req, ctx),
            "ast_search" => commands::ast_search::handle_ast_search(&req, ctx),
            "ast_replace" => commands::ast_replace::handle_ast_replace(&req, ctx),
            "inspect" => commands::inspect::handle_inspect_warm_for_test(&req, ctx),
            other => panic!("{other}"),
        },
        |outer| outer.unwrap_or_else(|response| response),
    )
}

fn code(response: &Response) -> &str {
    response.data["code"].as_str().unwrap_or("")
}

struct TempFiles {
    _cleanup: Cleanup,
    /// The agent's temporary folder is `/tmp` here, also on macOS, where the
    /// account has one of its own and the shared one asks.
    _temp: aft_engine::access_policy::temp::RootsOverride,
    /// In the scratch folder of another session's command.
    scratch: PathBuf,
    /// Has a second hard link beside it.
    linked: PathBuf,
    /// Holds `linked`, its second link and one ordinary file.
    folder: PathBuf,
}

fn temp_files(name: &str) -> TempFiles {
    let session = aft_base::task_temp_reads::managed_temp_root().join(name);
    let folder = PathBuf::from("/tmp").join(format!("aft-found-file-{name}"));
    let files = TempFiles {
        _cleanup: Cleanup(vec![session.clone(), folder.clone()]),
        _temp: aft_engine::access_policy::temp::override_roots_for_test(vec!["/tmp".into()]),
        scratch: session.join("found_scratch.py"),
        linked: folder.join("found_linked.py"),
        folder,
    };
    // Commands refuse a scratch folder that others may read, so the folder
    // that all sessions share must not stay behind with ordinary rights.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&session)
        .unwrap();
    std::fs::create_dir_all(&files.folder).unwrap();
    std::fs::write(&files.scratch, "FOUND_FILE_VALUE = 'SCRATCHFILE'\n").unwrap();
    std::fs::write(&files.linked, "FOUND_FILE_VALUE = 'LINKEDFILE'\n").unwrap();
    std::fs::hard_link(&files.linked, files.folder.join("second.txt")).unwrap();
    let plain = files.folder.join("found_plain.py");
    std::fs::write(plain, "FOUND_FILE_VALUE = 'PLAINFILE'\n").unwrap();
    files
}

#[test]
fn ast_tools_leave_out_files_that_the_temp_guards_close() {
    let (_dir, ctx, head, _) = default_fixture();
    set_outside(&ctx, OutsideProject::Ask);
    let files = temp_files("aaaaaaaaaaaa");
    for file in [&files.scratch, &files.linked] {
        let named = call(&ctx, &head, "read", json!({"file": file}));
        assert_eq!(code(&named), "unsafe_temp_path");
    }
    let pattern = "FOUND_FILE_VALUE = $X";
    let paths = json!(["/tmp"]);
    for (tool, params) in [
        ("grep", json!({"pattern":"FOUND_FILE_VALUE","path":"/tmp"})),
        (
            "ast_search",
            json!({"pattern":pattern,"lang":"python","paths":paths}),
        ),
        (
            "ast_replace",
            json!({"pattern":pattern,"rewrite":"OTHER = $X","lang":"python","paths":paths,"dry_run":true}),
        ),
    ] {
        let mut reply = call(&ctx, &head, tool, params.clone());
        // Everybody writes to `/tmp`: a file of another test that goes away
        // between the listing and the read refuses the whole replacement.
        for _ in 0..50 {
            if reply.data["code"] != "io_error" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            reply = call(&ctx, &head, tool, params.clone());
        }
        assert!(reply.success, "{tool} {reply:?}");
        let shown = reply.data.to_string();
        assert!(shown.contains("PLAINFILE"), "{tool} {reply:?}");
        for closed in ["SCRATCHFILE", "LINKEDFILE"] {
            assert!(!shown.contains(closed), "{tool} {reply:?}");
        }
    }
}

/// `/usr/include/linux` stands for the shared temporary folder: another
/// account owns both, and everybody can read them.
#[test]
fn ast_search_leaves_out_files_of_another_account() {
    let (_dir, ctx, head, _) = default_fixture();
    let folder = PathBuf::from("/usr/include/linux");
    let file = folder.join("can.h");
    // SAFETY: geteuid has no arguments and cannot fail.
    if !file.exists() || unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: no file of another account here");
        return;
    }
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(vec![folder.clone()]);
    let search = || {
        call(
            &ctx,
            &head,
            "ast_search",
            json!({"pattern":"typedef __u32 $X;","lang":"c","paths":[folder]}),
        )
    };
    set_outside(&ctx, OutsideProject::Allow);
    assert!(search().data["matches"].to_string().contains("canid_t"));
    set_outside(&ctx, OutsideProject::Ask);
    let named = call(&ctx, &head, "read", json!({"file": file}));
    assert_eq!(code(&named), ACCESS_ASK_REQUIRED);
    let reply = search();
    assert!(reply.success, "{reply:?}");
    assert_eq!(reply.data["matches"], json!([]), "{reply:?}");
}

#[test]
fn inspect_leaves_out_files_that_the_temp_guards_close() {
    let (_dir, ctx, head, _) = default_fixture();
    ctx.set_harness(aft_engine::harness::Harness::Runner);
    let files = temp_files("bbbbbbbbbbbb");
    for (setting, count) in [(OutsideProject::Allow, 2), (OutsideProject::Ask, 1)] {
        set_outside(&ctx, setting);
        let scope = json!({"scope":files.folder,"sections":["todos"]});
        let reply = call(&ctx, &head, "inspect", scope);
        assert_eq!(reply.data["scope_files"], count, "{setting:?} {reply:?}");
    }
}

/// Every way to list a folder.
fn listings(ctx: &AppContext, route: &RouteIdentity, folder: &Path, glob: &str) -> [Response; 4] {
    [
        ("glob", json!({"pattern":glob,"path":folder})),
        ("outline", json!({"directory":folder})),
        ("outline", json!({"files":[folder]})),
        ("outline", json!({"files":true,"target":folder})),
    ]
    .map(|(tool, params)| call(ctx, route, tool, params))
}

/// The files that the reply names as left out, by their file names.
fn left_out(reply: &Response) -> Vec<&str> {
    let mut names: Vec<_> = reply.data["skipped_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|file| file["reason"] == "denied_floor")
        .map(|file| file["file"].as_str().unwrap().rsplit('/').next().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn listings_count_a_guarded_file_instead_of_failing() {
    let (_dir, ctx, head, _) = default_fixture();
    let files = temp_files("cccccccccccc");
    set_outside(&ctx, OutsideProject::Allow);
    for reply in listings(&ctx, &head, &files.folder, "*.py") {
        assert!(reply.success, "{reply:?}");
        assert!(left_out(&reply).is_empty(), "{reply:?}");
    }
    set_outside(&ctx, OutsideProject::Ask);
    for reply in listings(&ctx, &head, &files.folder, "*.py") {
        assert!(reply.success, "{reply:?}");
        assert!(left_out(&reply).contains(&"found_linked.py"), "{reply:?}");
        assert_eq!(reply.data["complete"], false, "{reply:?}");
        let text = reply.data["text"].as_str().unwrap();
        assert!(text.contains("found_plain.py"), "{reply:?}");
    }
    // A file that the request names still gets its own answer.
    let named = call(&ctx, &head, "outline", json!({"files":[files.linked]}));
    assert_eq!(code(&named), "unsafe_temp_path");
}

#[test]
fn listings_do_not_ask_about_files_of_another_account() {
    let (_dir, ctx, head, _) = default_fixture();
    set_outside(&ctx, OutsideProject::Ask);
    let folder = PathBuf::from("/usr/include/linux/can");
    // SAFETY: geteuid has no arguments and cannot fail.
    if !folder.is_dir() || unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: no files of another account here");
        return;
    }
    let mut headers: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".h"))
        .collect();
    headers.sort();
    let _temp = aft_engine::access_policy::temp::override_roots_for_test(vec![folder.clone()]);
    for reply in listings(&ctx, &head, &folder, "*.h") {
        assert!(reply.success, "{reply:?}");
        assert_eq!(left_out(&reply), headers, "{reply:?}");
    }
    let named = call(
        &ctx,
        &head,
        "outline",
        json!({"files":[folder.join(&headers[0])]}),
    );
    assert_eq!(code(&named), ACCESS_ASK_REQUIRED);
}
