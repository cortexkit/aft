use super::*;
use std::os::unix::fs::symlink;

#[test]
fn project_control_links_cover_nested_directories_and_link_chains() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let project = base.join("project");
    let shared = base.join("shared");
    fs::create_dir_all(project.join(".vscode")).unwrap();
    fs::create_dir_all(shared.join("config")).unwrap();
    fs::write(shared.join("mcp.json"), "{}").unwrap();
    fs::write(shared.join("settings.json"), "{}").unwrap();
    symlink(shared.join("config"), project.join(".vscode/profiles")).unwrap();
    symlink("../settings.json", shared.join("config/settings.json")).unwrap();
    symlink("../shared/current.json", project.join(".mcp.json")).unwrap();
    symlink("mcp.json", shared.join("current.json")).unwrap();

    let denies =
        ProjectControlWalk::scan(&project, &[project.clone(), shared.clone()], &[]).unwrap();
    for path in [
        project.join(".vscode/profiles"),
        shared.join("config"),
        shared.join("config/settings.json"),
        shared.join("settings.json"),
        project.join(".mcp.json"),
        shared.join("current.json"),
        shared.join("mcp.json"),
    ] {
        assert!(denies.contains(&path), "missing deny for {path:?}");
    }
    assert!(
        !denies.contains(&shared),
        "the entire shared grant is not a control"
    );
}

#[test]
fn project_control_links_refuse_paths_through_ungranted_directories() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let project = base.join("project");
    let external = base.join("external");
    fs::create_dir(&project).unwrap();
    fs::create_dir(&external).unwrap();
    fs::write(project.join("editable.json"), "{}").unwrap();
    symlink("../project/editable.json", external.join("return.json")).unwrap();
    let alias = project.join(".mcp.json");
    symlink("../external/return.json", &alias).unwrap();
    assert_eq!(
        ProjectControlWalk::scan(&project, std::slice::from_ref(&project), &[]).unwrap_err(),
        link_refusal(&alias)
    );
}

#[test]
fn project_control_links_refuse_unmountable_dangling_targets() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap();
    let alias = project.join(".mcp.json");
    symlink("missing.json", &alias).unwrap();
    assert_eq!(
        ProjectControlWalk::scan(&project, std::slice::from_ref(&project), &[]).unwrap_err(),
        link_refusal(&alias)
    );
}

#[test]
fn project_control_links_refuse_a_tree_past_the_depth_limit() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap();
    let mut dir = project.join(".vscode");
    for _ in 0..=MAX_CONTROL_DEPTH + 1 {
        fs::create_dir(&dir).unwrap();
        dir.push("d");
    }
    assert!(ProjectControlWalk::scan(&project, std::slice::from_ref(&project), &[]).is_err());
}

#[test]
fn project_control_links_refuse_a_tree_past_the_entry_limit() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap();
    let editor = project.join(".vscode");
    fs::create_dir(&editor).unwrap();
    for index in 0..=MAX_CONTROL_ENTRIES {
        fs::write(editor.join(index.to_string()), []).unwrap();
    }
    assert!(ProjectControlWalk::scan(&project, std::slice::from_ref(&project), &[]).is_err());
}
