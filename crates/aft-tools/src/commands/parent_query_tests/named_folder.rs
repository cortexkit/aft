//! A folder that the call names and that lies outside every repository.

use super::*;

const LOOSE: &str = "PARENT_NAMED_FOLDER_TOKEN";

fn ask(ctx: &AppContext, mut call: Value) -> Value {
    call["id"] = json!("named-folder");
    let req = request(call);
    // The host's permission route, which a path outside the project needs.
    let owner = Arc::new(());
    let _route =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Plugin {
            scope: crate::access_policy::plugin::Scope::new(&owner, "named-folder"),
            once: Vec::new(),
        }));
    crate::tools_test_support::with_generous_scan_budgets(|| match req.command.as_str() {
        "grep" => crate::commands::grep::handle_grep(&req, ctx).data,
        _ => crate::commands::glob::handle_glob(&req, ctx).data,
    })
}

fn listed_files(reply: &Value) -> Vec<String> {
    let files = reply["files"].as_array();
    files
        .unwrap_or_else(|| panic!("glob failed: {reply:#}"))
        .iter()
        .map(|file| file.as_str().unwrap().replace('\\', "/"))
        .collect()
}

fn grep_loose(ctx: &AppContext, path: &Path) -> Value {
    ask(
        ctx,
        json!({"command": "grep", "pattern": LOOSE, "path": path}),
    )
}

fn glob_markdown(ctx: &AppContext, path: &Path) -> Value {
    ask(
        ctx,
        json!({"command": "glob", "pattern": "**/*.md", "path": path}),
    )
}

#[test]
fn a_named_folder_outside_every_repository_is_read() {
    with_prepared_loading_child(
        |root| {
            write(root, "kit/reports/one.md", &format!("{LOOSE}\n"));
            write(
                root.parent().unwrap(),
                "aside/one.md",
                &format!("{LOOSE}\n"),
            );
            bare_repo(&root.join("group/gamma"), 1);
            write(root, "group/loose.md", &format!("{LOOSE}\n"));
        },
        |ctx, root, _| {
            ctx.update_config(|config| {
                config.file_access.outside_project = crate::config::OutsideProject::Allow;
            });
            let aside = root.parent().unwrap().join("aside");
            for (named, file) in [
                (root.join("kit"), "reports/one.md"),
                (root.join("kit/reports"), "one.md"),
                (aside, "one.md"),
            ] {
                let found = grep_loose(ctx, &named);
                assert_eq!(
                    relative_files(&named, matched_files(&found)),
                    [file],
                    "{found:#}"
                );
                assert!(gaps(&found).is_empty(), "{found:#}");
                assert_eq!(found["complete"], true, "{found:#}");
                let listed = glob_markdown(ctx, &named);
                assert_eq!(
                    relative_files(&named, listed_files(&listed)),
                    [file],
                    "{listed:#}"
                );
                assert_eq!(listed["complete"], true, "{listed:#}");
                assert!(gaps(&listed).is_empty(), "{listed:#}");
            }
            let one = grep_loose(ctx, &root.join("kit/reports/one.md"));
            assert_eq!(matched_files(&one).len(), 1, "{one:#}");

            // The parent folder, and a folder that also holds a repository,
            // are still answered by the repositories, with the gap named.
            for named in [root.to_path_buf(), root.join("group")] {
                let found = grep_loose(ctx, &named);
                assert!(matched_files(&found).is_empty(), "{found:#}");
                let listed = glob_markdown(ctx, &named);
                assert!(
                    listed_files(&listed)
                        .iter()
                        .all(|file| !file.ends_with("loose.md") && !file.contains("/kit/")),
                    "{listed:#}"
                );
                for answer in [found, listed] {
                    assert_eq!(answer["complete"], false, "{answer:#}");
                    assert!(
                        gaps(&answer)
                            .iter()
                            .any(|gap| gap["kind"] == "outside_child_repositories"),
                        "{answer:#}"
                    );
                }
            }

            // One named place in a repository, or one that is not there, keeps
            // the whole call with the repositories.
            for other in ["alpha/src/lib.rs", "alpha/not-there.rs"] {
                let named = json!([root.join("kit"), root.join(other)]);
                let answer = ask(
                    ctx,
                    json!({"command": "grep", "pattern": LOOSE, "path": named}),
                );
                assert!(matched_files(&answer).is_empty(), "{answer:#}");
                assert_eq!(answer["complete"], false, "{answer:#}");
                assert_eq!(
                    answer["text"].as_str().unwrap().contains("not-there.rs"),
                    other.ends_with("not-there.rs"),
                    "{answer:#}"
                );
            }
        },
    );
}
