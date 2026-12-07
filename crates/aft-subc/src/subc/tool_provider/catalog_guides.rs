use std::collections::BTreeMap;

use cortexkit_role_tool_provider::catalog::{CapabilityGuide, CatalogTool};

const DEFINED: &[(&str, &str)] = &[
    (
        "code.search/v1",
        "`aft_search` is the main code search. One call routes concepts, identifiers, regex, error strings and literals, and ranks the results. Put a name or string that must appear in `pattern`, and the question in `query`. Use `grep` when you need every matching line. Don't search code through the shell (grep, rg, find): that path is unindexed and unranked.",
    ),
    (
        "code.read/v1",
        "`read` returns a file's lines with line numbers. Pass `startLine`/`endLine` or `offset`/`limit` to read a section. It also lists folders and returns images and PDFs as attachments. Read a file before you change it. Read it again only when it may have changed.",
    ),
    (
        "code.outline/v1",
        "`aft_outline` lists the symbols of a file or folder with their line ranges, or the headings of a web page. `aft_zoom` returns named symbols or sections in one batch: `batch: [{target, symbols}]`. Outline for structure, then zoom into the symbols you need, instead of reading whole files.",
    ),
    (
        "code.edit/v1",
        "`edit` replaces text with `edits[]` (`oldString`, `newString`, 1-based `occurrence`) or replaces a whole named symbol. `write` creates or replaces a whole file. `patch` (`apply_patch` on GPT models) applies a patch to several files. `ast_grep_replace` rewrites code that matches a syntax-tree pattern; preview with `dryRun` first. `aft_delete` and `aft_move` delete or move files and folders. Every change is backed up. `aft_safety` undoes the last edit or tool call, lists a file's edit history, and saves or restores named checkpoints; make a checkpoint before a risky change to many files. After a batch of edits, check for errors with `aft_inspect`.",
    ),
    (
        "code.diagnostics/v1",
        "`aft_inspect` reports errors, warnings and TODOs, and cross-file findings such as dead code and duplicates. It waits for current analysis. FRESH means the report is current. PARTIAL names what is missing. Treat dead code as a hint, not proof.",
    ),
    (
        "code.callgraph/v1",
        "`aft_callgraph` answers how code connects: callers, what a change would break, call trees, how execution reaches a function, and how a value flows. Use it instead of chains of searches and reads.",
    ),
    (
        "code.files/v1",
        "`glob` finds files by path pattern, such as `**/*.rs`. Use `!` entries to exclude paths. Results are sorted by modification time.",
    ),
    (
        "shell.exec/v1",
        "`bash` runs a command. A long command moves to the background, and a notice brings its result. Use `bash_watch` only for a short remaining wait, `bash_status` to read output, `bash_kill` to stop a command, and `bash_write` to type into an interactive one. Don't pipe test or build output through head, tail or grep: AFT already shortens it. Don't use the shell to search or read code.",
    ),
];

const NAMESPACED: &[(&str, &str, &str, &str)] = &[
    (
        "aft:code.ast_grep/v1",
        "Code pattern search",
        "Find code by its syntax tree shape, across many languages.",
        "`ast_grep_search` finds code by syntax-tree pattern. `$VAR` matches one node and `$$$` matches many. Patterns must be complete code fragments.",
    ),
    (
        "aft:git.conflicts/v1",
        "Merge conflicts",
        "Show every Git merge conflict in a repository with its surrounding lines.",
        "`aft_conflicts` shows every merge conflict in the repository, with line numbers and context, in one call.",
    ),
];

pub(super) fn for_tools(tools: &[CatalogTool]) -> BTreeMap<String, CapabilityGuide> {
    let served = |tag: &str| {
        tools
            .iter()
            .any(|tool| tool.capabilities.iter().any(|capability| capability == tag))
    };
    DEFINED
        .iter()
        .filter(|(tag, _)| served(tag))
        .map(|&(tag, text)| (tag.into(), CapabilityGuide::new(text)))
        .chain(NAMESPACED.iter().filter(|(tag, ..)| served(tag)).map(
            |&(tag, title, summary, text)| {
                let mut guide = CapabilityGuide::new(text);
                guide.title = Some(title.into());
                guide.summary = Some(summary.into());
                (tag.into(), guide)
            },
        ))
        .collect()
}

#[cfg(test)]
mod tests {
    use cortexkit_role_tool_provider::{capability::groups, catalog::check_capability_guides};
    use serde_json::json;

    use super::{DEFINED, NAMESPACED};
    use crate::subc::tool_provider::catalog;

    #[test]
    fn every_guide_fits_in_four_kibibytes() {
        for (tag, guide) in DEFINED
            .iter()
            .copied()
            .chain(NAMESPACED.iter().map(|&(tag, _, _, guide)| (tag, guide)))
        {
            assert!(
                (1..=4096).contains(&guide.len()),
                "{tag}: {} bytes",
                guide.len()
            );
        }
    }

    #[test]
    fn regrouped_tools_advertise_their_activity() {
        let reply = catalog(json!({"preset": "head"}), &[], false).unwrap();
        let tools = reply["tools"].as_array().unwrap();
        for (name, activity) in [
            ("ast_replace", "code.edit/v1"),
            ("delete", "code.edit/v1"),
            ("move", "code.edit/v1"),
            ("safety", "code.edit/v1"),
            ("glob", "code.files/v1"),
            ("ast_search", "aft:code.ast_grep/v1"),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            let tags = tool["capabilities"].as_array().unwrap();
            let tags: Vec<_> = tags.iter().map(|tag| tag.as_str().unwrap()).collect();
            assert_eq!(tags, [activity], "{name}");
            assert_eq!(groups(&tags), [activity], "{name}");
        }
    }

    #[test]
    fn guides_are_opt_in_and_change_the_digest_not_the_tool_entries() {
        let preset_only = catalog(json!({"preset": "head"}), &[], false).unwrap();
        assert!(preset_only.get("capability_guides").is_none());
        let names: Vec<_> = preset_only["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| &tool["name"])
            .collect();
        let mut request = json!({"preset": "head", "params": {"tools": names}});
        let mut selected = catalog(request.clone(), &[], false).unwrap();
        check_capability_guides(&serde_json::from_value(selected.clone()).unwrap()).unwrap();
        assert_eq!(selected["capability_guides"].as_object().unwrap().len(), 10);
        assert_ne!(selected["catalog_digest"], preset_only["catalog_digest"]);
        request["digest_only"] = json!(true);
        assert_eq!(
            catalog(request, &[], false).unwrap(),
            json!({
                "catalog_digest": selected["catalog_digest"],
                "generation": selected["generation"],
            })
        );

        selected
            .as_object_mut()
            .unwrap()
            .remove("capability_guides");
        selected["catalog_digest"] = preset_only["catalog_digest"].clone();
        selected["generation"] = preset_only["generation"].clone();
        assert_eq!(selected, preset_only);
    }

    #[test]
    fn guides_cover_only_the_final_direct_selection() {
        let mut request = json!({"params": {"tools": ["ast_search", "glob", "read", "conflicts"]}});
        let selected = catalog(request.clone(), &[], false).unwrap();
        request["params"]["direct"] = json!(["glob", "conflicts"]);
        let direct = catalog(request.clone(), &[], false).unwrap();
        check_capability_guides(&serde_json::from_value(direct.clone()).unwrap()).unwrap();
        let guides = &selected["capability_guides"];
        assert_eq!(guides.as_object().unwrap().len(), 4);
        assert_eq!(
            direct["capability_guides"],
            json!({
                "code.files/v1": {"guide": guides["code.files/v1"]["guide"]},
                "aft:git.conflicts/v1": guides["aft:git.conflicts/v1"],
            })
        );
        assert_eq!(guides["aft:git.conflicts/v1"]["title"], "Merge conflicts");
        assert!(guides["aft:code.ast_grep/v1"]["summary"].is_string());
        request["params"]["direct"] = json!([]);
        let empty = catalog(request, &[], false).unwrap();
        assert!(empty.get("capability_guides").is_none());
        assert_eq!(empty["tools"], json!([]));
    }
}
