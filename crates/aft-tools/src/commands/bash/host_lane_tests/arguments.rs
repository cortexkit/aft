use super::*;

mod build_sample {
    include!("arguments/build_sample.rs");
}

mod option_routes {
    include!("arguments/option_routes.rs");
}

mod url_words {
    include!("arguments/url_words.rs");
}

fn fixture_programs(base: &Path, project: &Path, ctx: &AppContext, names: &[&str]) -> Vec<PathBuf> {
    // The test observes the launch decision, not a program reading a file.
    let paths = names
        .iter()
        .map(|name| tool_copy(base, "/usr/bin/true", name))
        .collect::<Vec<_>>();
    grant_paths(ctx, project, &paths);
    paths
}

fn expect_codes(ctx: &AppContext, cases: &[String], expected: &str, model_only: bool) {
    let mut unexpected = Vec::new();
    for command in cases {
        let req = request(command);
        let response =
            crate::bash_permissions::with_no_shell_permission_responder(model_only, || {
                launch_and_settle(ctx, &req)
            });
        if response.data["code"] != expected {
            unexpected.push((command, response.data["code"].clone()));
        }
    }
    assert!(unexpected.is_empty(), "expected {expected}: {unexpected:?}");
}

#[test]
fn saved_arguments_check_read_deny_and_recursive_paths() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let [dd, head, tail, sort, tool]: [PathBuf; 5] = fixture_programs(
        &base,
        &project,
        &ctx,
        &["dd", "head", "tail", "sort", "xcodebuild"],
    )
    .try_into()
    .unwrap();
    fs::create_dir(project.join("fixtures")).unwrap();
    let file = project.join("fixtures/blocked.txt");
    fs::write(&file, "test fixture").unwrap();
    ctx.update_config(|cfg| cfg.sandbox.read_deny = vec![file.clone()]);
    std::os::unix::fs::symlink("fixtures/blocked.txt", project.join("alias.txt")).unwrap();
    let [dd, head, tail, sort, tool] =
        [dd, head, tail, sort, tool].map(|p| p.display().to_string());

    let cases = [
        format!("'{dd}' if='fixtures/blocked.txt'"),
        format!("'{dd}' 'if=fixtures/blocked.txt' status=none"),
        format!("'{head}' -c 100 fixtures/blocked.txt"),
        format!("'{tail}' -c100 fixtures/blocked.txt"),
        format!("'{sort}' fixtures/blocked.txt"),
        format!("'{tool}' --input=fixtures/blocked.txt"),
        format!("'{tool}' @fixtures/blocked.txt"),
        format!("'{tool}' -- fixtures/blocked.txt"),
        format!("'{tool}' -Ifixtures/blocked.txt"),
        format!("'{tool}' -project fixtures"),
        format!("'{tool}' alias.txt"),
        format!("cd fixtures && '{tool}' blocked.txt"),
    ];
    expect_codes(&ctx, &cases, "path_access_denied", true);
}

#[test]
fn saved_arguments_check_storage_floor() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let [dd, head, tail, sort]: [PathBuf; 4] =
        fixture_programs(&base, &project, &ctx, &["dd", "head", "tail", "sort"])
            .try_into()
            .unwrap();
    let file = base.join("storage/fixture.txt");
    fs::write(&file, "test fixture").unwrap();
    let file = file.display();
    let [dd, head, tail, sort] = [dd, head, tail, sort].map(|p| p.display().to_string());
    expect_codes(
        &ctx,
        &[
            format!("'{head}' -c 100 '{file}'"),
            format!("'{head}' '{file}'"),
            format!("'{dd}' 'if={file}' count=1"),
            format!("'{sort}' '{file}'"),
            format!("'{tail}' -n1 '{file}'"),
        ],
        "path_access_denied",
        true,
    );
}

#[test]
fn sandbox_escape_refuses_a_named_closed_login_before_offering_a_card() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let tool = &fixture_programs(&base, &project, &ctx, &["head"])[0];
    let login = aft_base::read_deny::home_folder().join(".ssh/aft-escape-regression-probe");
    let command = format!("'{}' '{}'", tool.display(), login.display());
    let reply = crate::bash_permissions::with_no_shell_permission_responder(true, || {
        launch_and_settle(&ctx, &request(&command))
    });
    assert_eq!(reply.data["code"], "path_access_denied", "{reply:?}");
    assert_eq!(
        reply.data["message"],
        format!("'{}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.", login.display())
    );
}

#[test]
fn saved_arguments_send_outside_project_asks_to_the_run_once_card() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let [dd, head, sort]: [PathBuf; 3] =
        fixture_programs(&base, &project, &ctx, &["dd", "head", "sort"])
            .try_into()
            .unwrap();
    let outside = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let file = outside.path().canonicalize().unwrap().join("fixture.txt");
    assert!(!aft_base::system_temp::is_system_temp_path(&file));
    fs::write(&file, "test fixture").unwrap();
    ctx.update_config(|cfg| cfg.file_access.outside_project = crate::config::OutsideProject::Ask);
    let file = file.display();
    let [dd, head, sort] = [dd, head, sort].map(|p| p.display().to_string());
    for model_only in [true, false] {
        expect_codes(
            &ctx,
            &[
                format!("'{head}' '{file}'"),
                format!("'{head}' -c 100 '{file}'"),
                format!("'{dd}' 'if={file}' count=1"),
                format!("'{sort}' '{file}'"),
            ],
            "sandbox_escape_required",
            model_only,
        );
    }
    // The ordinary scan asks about these outputs before checking saved programs.
    expect_codes(
        &ctx,
        &[
            format!("'{sort}' -o '{file}' input.txt"),
            format!("'{sort}' --output='{file}' input.txt"),
        ],
        ERROR_PERMISSION_REQUIRED,
        true,
    );
}

/// Allowing a program for the project never approved another folder: the
/// command gets its card, and nothing that card approves is kept.
#[test]
fn saved_program_that_writes_an_outside_folder_always_gets_the_card() {
    use crate::access_policy::{ask_route_guard, AskRoute};
    use crate::sandbox_spawn::sandbox_escape::CARD_COVERS_OUTSIDE;

    let (_dir, _base, project, ctx, _reader) = drained_project();
    grant(&ctx, &project, &[], &["cp"]);
    fs::write(project.join("input.txt"), "fixture").unwrap();
    let outside = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let copy = outside.path().canonicalize().unwrap().join("copy.txt");
    assert!(!aft_base::system_temp::is_system_temp_path(&copy));
    ctx.update_config(|cfg| cfg.file_access.outside_project = crate::config::OutsideProject::Ask);
    let _route = ask_route_guard(Some(AskRoute::Consent {
        once: Vec::new(),
        launch: None,
    }));
    let run = |req: &RawRequest| {
        crate::bash_permissions::with_no_shell_permission_responder(true, || {
            launch_and_settle(&ctx, req)
        })
    };

    let inside = run(&request("cp input.txt copy.txt"));
    assert!(inside.success, "the saved program needs no card: {:?}", inside.data);
    assert!(project.join("copy.txt").exists());

    let mut req = request(&format!("cp input.txt '{}'", copy.display()));
    let first = run(&req);
    let id = card(&first);
    assert_eq!(first.data[CARD_COVERS_OUTSIDE], true, "{:?}", first.data);
    assert!(!copy.exists());

    let mut approved = req.clone();
    approved.params["params"]["permissions_granted"] = json!([id]);
    let ran = run(&approved);
    assert!(ran.success, "{:?}", ran.data);
    assert_eq!(fs::read_to_string(&copy).unwrap(), "fixture");

    fs::remove_file(&copy).unwrap();
    req.session_id = Some("after-the-approval".into());
    card(&run(&req));
    assert!(!copy.exists());
}

#[test]
fn saved_argument_build_commands_keep_project_paths_and_card_system_paths() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    ctx.update_config(|cfg| cfg.file_access.outside_project = crate::config::OutsideProject::Ask);
    let programs = [
        "xcodebuild", "ibtoold", "make", "cargo", "swift", "cmake", "git", "xcrun-like", "clang",
        "npm",
    ];
    let paths = fixture_programs(&base, &project, &ctx, &programs);
    fs::create_dir(project.join("App.xcodeproj")).unwrap();
    fs::create_dir(project.join("src")).unwrap();
    let command = |program: &str, args: &str| {
        let i = programs.iter().position(|name| *name == program).unwrap();
        format!("'{}' {args}", paths[i].display())
    };
    let ask = |cmd: &str, model_only| {
        crate::bash_permissions::with_no_shell_permission_responder(model_only, || {
            launch_and_settle(&ctx, &request(cmd))
        })
    };
    for (program, args) in [
        ("xcodebuild", "-project App.xcodeproj -scheme App -configuration Debug build"),
        ("xcodebuild", "-scheme App -derivedDataPath build/DerivedData test"),
        ("xcodebuild", "-scheme App -sdk iphonesimulator -destination 'platform=iOS Simulator,name=iPhone 15' build"),
        ("xcodebuild", "-showBuildSettings -xcconfig Config.xcconfig"),
        ("ibtoold", "--compile build/Main.storyboardc src/Main.storyboard --output-format human-readable-text"),
        ("make", "-j8 -C src all"),
        ("cargo", "build --release --target-dir target"),
        ("cargo", "test -p agent-file-tools --lib -- host_lane"),
        ("swift", "build -c release --scratch-path .build"),
        ("cmake", "-S . -B build -DCMAKE_BUILD_TYPE=Release"),
        ("git", "log --oneline -n 5 origin/main"),
        ("xcrun-like", "--sdk iphoneos --show-sdk-path"),
        ("make", "-j8"),
        ("npm", "run build"),
        ("git", "diff HEAD -- src"),
        ("git", "diff HEAD^ -- src"),
        ("git", "show HEAD:src/main.c"),
        ("xcodebuild", "-scheme App -destination 'generic/platform=iOS' build"),
        ("xcodebuild", "-scheme App CODE_SIGN_IDENTITY=- build"),
    ] {
        let cmd = command(program, args);
        let response = ask(&cmd, true);
        assert!(response.success, "{cmd}: {:?}", response.data);
    }

    let system_paths = [
        ("xcodebuild", "-scheme App -derivedDataPath /Users/fixture/Library/Developer/Xcode/DerivedData build"),
        ("xcodebuild", "-scheme App -resultBundlePath /usr/local/share/r.xcresult test"),
        ("clang", "-I /usr/include -o build/app src/main.c"),
        ("clang", "-isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -c src/main.c"),
    ];
    let unresolved = [
        ("clang", "-I/usr/include -L/usr/lib -o build/app src/main.c"),
        ("git", "diff HEAD~1 -- src"),
    ];
    let mut unexpected = Vec::new();
    for model_only in [true, false] {
        for (program, args) in system_paths.into_iter().chain(unresolved) {
            let cmd = command(program, args);
            let response = ask(&cmd, model_only);
            if response.data["code"] != "sandbox_escape_required" {
                unexpected.push((cmd, model_only, response.data["code"].clone()));
            }
        }
    }
    assert!(unexpected.is_empty(), "expected Run once: {unexpected:?}");

    expect_codes(
        &ctx,
        &[
            command("make", "CC=clang -j8"),
            command("make", "CC=/usr/bin/clang -j8"),
            command("npm", "run build --prefix ."),
        ],
        ERROR_PERMISSION_REQUIRED,
        true,
    );

    ctx.update_config(|cfg| cfg.file_access.outside_project = crate::config::OutsideProject::Allow);
    for (program, args) in system_paths {
        let cmd = command(program, args);
        let response = ask(&cmd, true);
        assert!(response.success, "{cmd}: {:?}", response.data);
    }
    expect_codes(
        &ctx,
        &unresolved.map(|(program, args)| command(program, args)),
        "sandbox_escape_required",
        true,
    );
}

#[test]
fn saved_arguments_reading_indirect_names_reach_run_once() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths: [PathBuf; 5] = fixture_programs(
        &base, &project, &ctx, &["sort", "gcc", "grep", "find", "wc"],
    )
    .try_into()
    .unwrap();
    fs::write(project.join("names"), "").unwrap();
    let [sort, gcc, grep, find, wc] = paths.map(|p| format!("'{}'", p.display()));
    let cases = [
        format!("{sort} --files0-from=names"),
        format!("{sort} --files0-from names"),
        format!("{wc} -c --files0-from=names"),
        format!("{gcc} @names"),
        format!("{grep} -Ral 'fixture pattern'"),
        format!("{grep} -Ral 'fixture pattern' ."),
        format!("{grep} -R --include=fixture.txt 'fixture pattern'"),
        format!("{grep} -R --include=fixture.txt 'fixture pattern' ."),
        format!("{find} -L . -name fixture.txt -print0 | {wc} -c --files0-from=-"),
    ];
    for model_only in [true, false] {
        expect_codes(&ctx, &cases, "sandbox_escape_required", model_only);
    }
}

#[test]
fn saved_argument_modes_requiring_run_once_are_held_on_both_head_routes() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let names = ["sort", "zip", "bsdcpio", "clang", "gcc", "bsdtar", "uu-cp", "uu-du"];
    let programs = fixture_programs(&base, &project, &ctx, &names);
    fs::create_dir(project.join("fixtures")).unwrap();
    fs::write(project.join("names"), "").unwrap();
    let cases: Vec<_> = programs
        .iter()
        .zip([
            "--files0=names",
            "-R archive.zip '*.txt'",
            "-o",
            "--config names fixture.c",
            "-Wl,@missing fixture.c",
            "-chf archive.tar fixtures",
            "-rL fixtures dest",
            "-L fixtures",
        ])
        .map(|(program, args)| format!("'{}' {args}", program.display()))
        .collect();
    for model_only in [true, false] {
        expect_codes(&ctx, &cases, "sandbox_escape_required", model_only);
    }
}

#[test]
fn saved_arguments_with_attached_outside_paths_reach_run_once() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths: [PathBuf; 3] = fixture_programs(&base, &project, &ctx, &["sort", "tar", "gcc"])
        .try_into()
        .unwrap();
    let [sort, tar, gcc] = paths.map(|p| format!("'{}'", p.display()));
    let outside = base.join("fixture.txt");
    fs::write(&outside, "test fixture").unwrap();
    let outside = outside.display();
    let cases = [
        format!("{sort} -o'{outside}' fixture.txt"),
        format!("{tar} -xOf'{outside}' fixture.txt"),
        format!("{gcc} -include'{outside}' fixture.c"),
    ];
    for model_only in [true, false] {
        expect_codes(&ctx, &cases, "sandbox_escape_required", model_only);
    }
}

#[test]
fn saved_arguments_check_read_deny_despite_host_granted_patterns() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths = fixture_programs(&base, &project, &ctx, &["cat", "head"]);
    let denied = project.join("blocked.txt");
    fs::write(&denied, "test fixture").unwrap();
    let mut requests = Vec::new();
    for (program, args) in paths.iter().zip(["blocked.txt", "-c 100 blocked.txt"]) {
        let mut req = request(&format!("'{}' {args}", program.display()));
        req.params["params"]["permissions_requested"] = json!(true);
        let first = launch(&req, &ctx);
        assert_eq!(first.data["code"], ERROR_PERMISSION_REQUIRED);
        let always = first.data["asks"][0]["always"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| {
                value
                    .as_str()
                    .is_some_and(|pattern| pattern.ends_with(" *"))
            })
            .unwrap_or_else(|| panic!("{:?}", first.data));
        requests.push((program, req, json!([always])));
    }
    ctx.update_config(|cfg| cfg.sandbox.read_deny = vec![denied]);
    let mut unexpected = Vec::new();
    for (program, mut req, granted) in requests {
        // A protected path is refused before any permission ask. A host
        // pattern approved before the file became protected cannot override it.
        let first = launch(&req, &ctx);
        assert_eq!(first.data["code"], "path_access_denied", "{program:?}");
        req.params["params"]["permissions_granted"] = granted;
        let response = launch_and_settle(&ctx, &req);
        if response.data["code"] != "path_access_denied" {
            unexpected.push((program, response.data["code"].clone()));
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected policy refusal: {unexpected:?}"
    );
}

#[test]
fn saved_arguments_with_unknown_values_require_the_card() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths = fixture_programs(&base, &project, &ctx, &["xcodebuild"]);
    let tool = paths[0].display();
    for arg in ["$DEST", "$(true)", "fixture*.txt"] {
        card(&launch_and_settle(
            &ctx,
            &request(&format!("'{tool}' {arg}")),
        ));
    }
}

#[test]
fn saved_arguments_allow_xcode_and_interface_builder_project_paths() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths = fixture_programs(&base, &project, &ctx, &["xcodebuild", "ibtoold"]);
    fs::create_dir(project.join("App.xcodeproj")).unwrap();
    fs::write(project.join("Main.storyboard"), "test fixture").unwrap();
    for (tool, args) in paths.iter().zip([
        "-project App.xcodeproj -scheme App -destination 'platform=iOS Simulator,name=iPhone' build",
        "--compile Main.storyboardc Main.storyboard",
    ]) {
        let req = request(&format!("'{}' {args}", tool.display()));
        assert_header(&output(&ctx, &req, &launch(&req, &ctx)));
    }
}
