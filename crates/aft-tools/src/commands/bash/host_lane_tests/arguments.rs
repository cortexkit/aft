use super::*;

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
fn saved_arguments_cannot_skip_the_outside_project_ask() {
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
    expect_codes(
        &ctx,
        &[
            format!("'{head}' '{file}'"),
            format!("'{head}' -c 100 '{file}'"),
            format!("'{dd}' 'if={file}' count=1"),
            format!("'{sort}' '{file}'"),
        ],
        ERROR_PERMISSION_REQUIRED,
        true,
    );
}

#[test]
fn saved_arguments_check_read_deny_despite_host_granted_patterns() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    let paths = fixture_programs(&base, &project, &ctx, &["cat", "head"]);
    let denied = project.join("blocked.txt");
    fs::write(&denied, "test fixture").unwrap();
    ctx.update_config(|cfg| cfg.sandbox.read_deny = vec![denied]);
    let mut unexpected = Vec::new();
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
        req.params["params"]["permissions_granted"] = json!([always]);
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
