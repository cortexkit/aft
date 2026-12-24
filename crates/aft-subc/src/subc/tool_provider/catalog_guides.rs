use std::collections::BTreeMap;

use cortexkit_role_tool_provider::catalog::{CapabilityGuide, CatalogTool, GuideSection};

use super::{render_tool_reference_names, ToolReference};
use crate::tool_gate::canonical_tool_name;

pub(super) const MAX_GUIDE_BYTES: usize = 4096;

// Every listed tool must be served, even when a follow-up sentence refers to
// it only implicitly. Backticked tool names are rendered as in descriptions.
type Sentence = (&'static [&'static str], &'static str);

const EDIT_CAPABILITY: &str = "code.edit/v1";
const DIAGNOSTICS_CAPABILITY: &str = "code.diagnostics/v1";
const AFTER_EDITS: Sentence = (
    &["inspect"],
    "After a batch of edits, check for errors with `inspect`.",
);

// `runon` is an argument of `bash`, not a capability tag, so the section that
// explains it carries no `requires` tag of its own. `for_tools` attaches it only
// to a catalog whose served `bash` offers `runon`, keeping the base guide and the
// `bash` description unchanged for everyone else.
const RUNON_SECTION: &str = "With `runon`, a command runs on a build server, on a copy of your checkout: your commits, your uncommitted changes, and new files that Git doesn't ignore. The files of the checkout are read-only there; new files, `target/` and `$TMPDIR` can be written. Nothing comes back by itself: name each file in `return_paths`, which also makes it writable in the job. Folders and wildcards don't work there, so pack them into one file. To change code only for a test, or to test another commit, work in a copy under `$TMPDIR` with a build folder of its own. A job waits for a free server by itself, so don't stop it and start it again. If the connection breaks, the job goes on and its result comes later; never start it again without checking.";

const DEFINED: &[(&str, &[Sentence])] = &[
    (
        "code.search/v1",
        &[
            (&["search"], "`search` is the main code search."),
            (&["search"], "One call routes concepts, identifiers, regex, error strings and literals, and ranks the results."),
            (&["search"], "Put a name or string that must appear in `pattern`, and the question in `query`."),
            (&["grep"], "Use `grep` when you need every matching line."),
            (&["search", "grep"], "Don't search code through the shell (grep, rg, find): that path is unindexed and unranked."),
        ],
    ),
    (
        "code.read/v1",
        &[
            (&["read"], "`read` returns a file's lines with line numbers."),
            (&["read"], "Pass `startLine`/`endLine` or `offset`/`limit` to read a section."),
            (&["read"], "It also lists folders and returns images and PDFs as attachments."),
            (&["read"], "Read a file before you change it."),
            (&["read"], "Read it again only when it may have changed."),
        ],
    ),
    (
        "code.outline/v1",
        &[
            (&["outline"], "`outline` lists the symbols of a file or folder with their line ranges, or the headings of a web page."),
            (&["zoom"], "`zoom` returns named symbols or sections in one batch: `batch: [{target, symbols}]`."),
            (&["outline", "zoom"], "Outline for structure, then zoom into the symbols you need, instead of reading whole files."),
        ],
    ),
    (
        EDIT_CAPABILITY,
        &[
            (&["edit"], "`edit` replaces text with `edits[]` (`oldString`, `newString`, 1-based `occurrence`) or replaces a whole named symbol."),
            (&["write"], "`write` creates or replaces a whole file."),
            (&["patch"], "`patch` applies a patch to several files."),
            (&["ast_replace"], "`ast_replace` rewrites code that matches a syntax-tree pattern; preview with `dryRun` first."),
            (&["delete", "move"], "`delete` and `move` delete or move files and folders."),
            (&[], "Every change is backed up."),
            (&["safety"], "`safety` undoes the last edit or tool call, lists a file's edit history, and saves or restores named checkpoints; make a checkpoint before a risky change to many files."),
        ],
    ),
    (
        DIAGNOSTICS_CAPABILITY,
        &[
            (&["inspect"], "`inspect` reports errors, warnings and TODOs, and cross-file findings such as dead code and duplicates."),
            (&["inspect"], "It waits for current analysis."),
            (&["inspect"], "FRESH means the report is current."),
            (&["inspect"], "PARTIAL names what is missing."),
            (&["inspect"], "Treat dead code as a hint, not proof."),
        ],
    ),
    (
        "code.callgraph/v1",
        &[
            (&["callgraph"], "`callgraph` answers how code connects: callers, what a change would break, call trees, how execution reaches a function, and how a value flows."),
            (&["callgraph"], "Use it instead of chains of searches and reads."),
        ],
    ),
    (
        "code.files/v1",
        &[
            (&["glob"], "`glob` finds files by path pattern, such as `**/*.rs`."),
            (&["glob"], "Use `!` entries to exclude paths."),
            (&["glob"], "Results are sorted by modification time."),
        ],
    ),
    (
        "shell.exec/v1",
        &[
            (&["bash"], "`bash` runs a command."),
            (&["bash"], "A long command moves to the background, and a notice brings its result."),
            (&["bash_watch", "bash_status", "bash_kill", "bash_write"], "Use `bash_watch` only for a short remaining wait, `bash_status` to read output, `bash_kill` to stop a command, and `bash_write` to type into an interactive one."),
            (&["bash"], "Don't pipe test or build output through head, tail or grep: AFT already shortens it."),
            (&["bash"], "Don't use the shell to search or read code."),
        ],
    ),
];

const NAMESPACED: &[(&str, &str, &str, &[Sentence])] = &[
    (
        "aft:code.ast_grep/v1",
        "Code pattern search",
        "Find code by its syntax tree shape, across many languages.",
        &[
            (&["ast_search"], "`ast_search` finds code by syntax-tree pattern."),
            (&["ast_search"], "`$VAR` matches one node and `$$$` matches many."),
            (&["ast_search"], "Patterns must be complete code fragments."),
        ],
    ),
    (
        "aft:git.conflicts/v1",
        "Merge conflicts",
        "Show every Git merge conflict in a repository with its surrounding lines.",
        &[
            (&["conflicts"], "`conflicts` shows every merge conflict in the repository, with line numbers and context, in one call."),
        ],
    ),
];

pub(super) fn known_id(id: &str) -> bool {
    DEFINED.iter().any(|(tag, _)| *tag == id) || NAMESPACED.iter().any(|(tag, ..)| *tag == id)
}

pub(super) fn for_tools(
    tools: &[CatalogTool],
    hashline_enabled: bool,
) -> BTreeMap<String, CapabilityGuide> {
    let has_capability = |tag: &str| {
        tools
            .iter()
            .any(|tool| tool.capabilities.iter().any(|capability| capability == tag))
    };
    let render = |tag: &str, sentences: &[Sentence]| {
        if !has_capability(tag) {
            return None;
        }
        let text = sentences
            .iter()
            .filter_map(|sentence| render_sentence(sentence, tools, hashline_enabled))
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return None;
        }
        let mut guide = CapabilityGuide::new(text);
        if tag == EDIT_CAPABILITY {
            if let Some(text) = render_sentence(&AFTER_EDITS, tools, hashline_enabled) {
                guide = guide
                    .with_section(GuideSection::new(vec![DIAGNOSTICS_CAPABILITY.into()], text));
            }
        }
        Some(guide)
    };
    let mut guides: BTreeMap<String, CapabilityGuide> = DEFINED
        .iter()
        .filter_map(|&(tag, sentences)| Some((tag.into(), render(tag, sentences)?)))
        .chain(
            NAMESPACED
                .iter()
                .filter_map(|&(tag, title, summary, sentences)| {
                    let mut guide = render(tag, sentences)?;
                    guide.title = Some(title.into());
                    guide.summary = Some(summary.into());
                    Some((tag.into(), guide))
                }),
        )
        .collect();
    if offers_runon(tools) {
        if let Some(guide) = guides.get_mut("shell.exec/v1") {
            guide
                .sections
                .push(GuideSection::new(Vec::new(), RUNON_SECTION));
        }
    }
    guides
}

fn offers_runon(tools: &[CatalogTool]) -> bool {
    tools.iter().any(|tool| {
        canonical_tool_name(&tool.name) == Some("bash")
            && tool
                .input_schema
                .get("properties")
                .and_then(|properties| properties.get("runon"))
                .is_some()
    })
}

fn render_sentence(
    &(required, text): &Sentence,
    tools: &[CatalogTool],
    hashline_enabled: bool,
) -> Option<String> {
    let find_tool = |spelling| {
        let canonical = canonical_tool_name(spelling)?;
        tools
            .iter()
            .find(|tool| canonical_tool_name(&tool.name) == Some(canonical))
    };
    let text = if hashline_enabled && required == ["edit"] {
        find_tool("edit")?
            .description
            .as_deref()?
            .split_inclusive(". ")
            .next()?
            .trim_end()
    } else {
        text
    };
    let mut references = Vec::new();
    for spelling in required {
        let tool = find_tool(spelling)?;
        for (at, _) in text.match_indices(&format!("`{spelling}`")) {
            references.push(ToolReference {
                start: at + 1,
                end: at + 1 + spelling.len(),
                served: Some(tool.name.clone()),
            });
        }
    }
    references.sort_by_key(|reference| reference.start);
    Some(render_tool_reference_names(text, references))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use cortexkit_role_tool_provider::{capability::groups, catalog::check_capability_guides};
    use serde_json::{json, Value};

    use super::{canonical_tool_name, for_tools, CapabilityGuide, CatalogTool, MAX_GUIDE_BYTES};
    use crate::subc::tool_provider::{
        catalog, catalog_for_session, catalog_for_session_with, HeadSettings,
    };

    const SEARCH: &str = "`search` is the main code search. One call routes concepts, identifiers, regex, error strings and literals, and ranks the results. Put a name or string that must appear in `pattern`, and the question in `query`.";
    const READ: &str = "`read` returns a file's lines with line numbers. Pass `startLine`/`endLine` or `offset`/`limit` to read a section. It also lists folders and returns images and PDFs as attachments. Read a file before you change it. Read it again only when it may have changed.";

    #[test]
    fn full_selection_preserves_approved_guide_bytes_and_size_limit() {
        let reply = catalog(json!({"preset": "worker"}), &[], false).unwrap();
        let tools: Vec<CatalogTool> = serde_json::from_value(reply["tools"].clone()).unwrap();
        let guides = for_tools(&tools, false);
        let expected = [
            ("code.search/v1", "`search` is the main code search. One call routes concepts, identifiers, regex, error strings and literals, and ranks the results. Put a name or string that must appear in `pattern`, and the question in `query`. Use `grep` when you need every matching line. Don't search code through the shell (grep, rg, find): that path is unindexed and unranked."),
            ("code.read/v1", READ),
            ("code.outline/v1", "`outline` lists the symbols of a file or folder with their line ranges, or the headings of a web page. `zoom` returns named symbols or sections in one batch: `batch: [{target, symbols}]`. Outline for structure, then zoom into the symbols you need, instead of reading whole files."),
            ("code.edit/v1", "`edit` replaces text with `edits[]` (`oldString`, `newString`, 1-based `occurrence`) or replaces a whole named symbol. `write` creates or replaces a whole file. `patch` applies a patch to several files. `ast_replace` rewrites code that matches a syntax-tree pattern; preview with `dryRun` first. `delete` and `move` delete or move files and folders. Every change is backed up. `safety` undoes the last edit or tool call, lists a file's edit history, and saves or restores named checkpoints; make a checkpoint before a risky change to many files.\n\nAfter a batch of edits, check for errors with `inspect`."),
            ("code.diagnostics/v1", "`inspect` reports errors, warnings and TODOs, and cross-file findings such as dead code and duplicates. It waits for current analysis. FRESH means the report is current. PARTIAL names what is missing. Treat dead code as a hint, not proof."),
            ("code.callgraph/v1", "`callgraph` answers how code connects: callers, what a change would break, call trees, how execution reaches a function, and how a value flows. Use it instead of chains of searches and reads."),
            ("code.files/v1", "`glob` finds files by path pattern, such as `**/*.rs`. Use `!` entries to exclude paths. Results are sorted by modification time."),
            ("shell.exec/v1", "`bash` runs a command. A long command moves to the background, and a notice brings its result. Use `bash_watch` only for a short remaining wait, `bash_status` to read output, `bash_kill` to stop a command, and `bash_write` to type into an interactive one. Don't pipe test or build output through head, tail or grep: AFT already shortens it. Don't use the shell to search or read code."),
            ("aft:code.ast_grep/v1", "`ast_search` finds code by syntax-tree pattern. `$VAR` matches one node and `$$$` matches many. Patterns must be complete code fragments."),
            ("aft:git.conflicts/v1", "`conflicts` shows every merge conflict in the repository, with line numbers and context, in one call."),
        ];
        assert_eq!(guides.len(), expected.len());
        for (tag, approved) in expected {
            let guide = guides[tag].compose(|_| true);
            assert_eq!(guide, approved, "{tag}");
            assert!(
                (1..=MAX_GUIDE_BYTES).contains(&guide.len()),
                "{tag}: {} bytes",
                guide.len()
            );
        }
    }

    #[test]
    fn bash_guide_has_runon_help_only_where_bash_offers_runon() {
        const BASE: &str = "`bash` runs a command. A long command moves to the background, and a notice brings its result. Use `bash_watch` only for a short remaining wait, `bash_status` to read output, `bash_kill` to stop a command, and `bash_write` to type into an interactive one. Don't pipe test or build output through head, tail or grep: AFT already shortens it. Don't use the shell to search or read code.";
        const RUNON: &str = "With `runon`, a command runs on a build server, on a copy of your checkout: your commits, your uncommitted changes, and new files that Git doesn't ignore. The files of the checkout are read-only there; new files, `target/` and `$TMPDIR` can be written. Nothing comes back by itself: name each file in `return_paths`, which also makes it writable in the job. Folders and wildcards don't work there, so pack them into one file. To change code only for a test, or to test another commit, work in a copy under `$TMPDIR` with a build folder of its own. A job waits for a free server by itself, so don't stop it and start it again. If the connection breaks, the job goes on and its result comes later; never start it again without checking.";
        const SHELL: [&str; 5] = [
            "bash",
            "bash_watch",
            "bash_status",
            "bash_kill",
            "bash_write",
        ];
        let render = |runon: bool, tools: &[&str]| {
            let reply = catalog_for_session(
                json!({"preset": "worker", "params": {"tools": tools}}),
                &[],
                true,
                runon,
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            )
            .unwrap();
            check_capability_guides(&serde_json::from_value(reply.clone()).unwrap()).unwrap();
            reply
        };

        let local = render(false, &SHELL);
        assert_only_served_references(&local);
        assert_eq!(
            local["capability_guides"],
            json!({"shell.exec/v1": {"guide": BASE}})
        );

        let remote = render(true, &SHELL);
        assert_only_served_references(&remote);
        let guide: CapabilityGuide =
            serde_json::from_value(remote["capability_guides"]["shell.exec/v1"].clone()).unwrap();
        assert_eq!(guide.guide, BASE);
        assert_eq!(guide.compose(|_| false), format!("{BASE}\n\n{RUNON}"));
        assert!(
            guide.guide.len() + guide.sections.iter().map(|s| s.text.len()).sum::<usize>()
                <= MAX_GUIDE_BYTES
        );

        // The guide path leaves every `bash` tool entry (description included)
        // byte-identical to the same catalog without guide selection. A catalog
        // that does not select guides by tool names carries no guide bytes.
        let bash_of = |reply: &Value| {
            reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "bash")
                .unwrap()
                .clone()
        };
        assert_eq!(
            local["capability_guides"]["shell.exec/v1"]["guide"],
            remote["capability_guides"]["shell.exec/v1"]["guide"]
        );
        for runon in [false, true] {
            let ordinary = catalog_for_session(
                json!({"preset": "worker"}),
                &[],
                true,
                runon,
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
            )
            .unwrap();
            assert!(ordinary.get("capability_guides").is_none());
            let selected = if runon { &remote } else { &local };
            assert_eq!(bash_of(&ordinary), bash_of(selected));
        }

        // `runon` offered to the session, but `bash` itself not in this catalog.
        let powershell_only = render(true, &["powershell"]);
        assert!(powershell_only.get("capability_guides").is_none());
        let bash_unselected = render(true, &["bash_status"]);
        assert!(bash_unselected.get("capability_guides").is_none());

        // Narrowed to a non-direct tool: `bash` is in `tools` but not in `direct`.
        let narrowed = catalog_for_session(
            json!({"preset": "worker", "params": {"tools": ["bash", "bash_status"], "direct": ["bash_status"]}}),
            &[],
            false,
            true,
            crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
        )
        .unwrap();
        assert!(narrowed.get("capability_guides").is_none());
    }

    #[test]
    fn patch_guide_can_use_the_apply_patch_spelling() {
        let reply = catalog(json!({"params": {"tools": ["patch"]}}), &[], false).unwrap();
        let mut tools: Vec<CatalogTool> = serde_json::from_value(reply["tools"].clone()).unwrap();
        tools[0].name = "apply_patch".into();
        let guides = serde_json::to_value(for_tools(&tools, false)).unwrap();
        assert_eq!(
            guides["code.edit/v1"]["guide"],
            "`apply_patch` applies a patch to several files. Every change is backed up."
        );
    }

    fn assert_only_served_references(reply: &Value) {
        let names: BTreeSet<_> = reply["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        for guide in reply["capability_guides"].as_object().unwrap().values() {
            let guide: CapabilityGuide = serde_json::from_value(guide.clone()).unwrap();
            let text = guide.compose(|_| true);
            for name in text.split('`').skip(1).step_by(2) {
                if canonical_tool_name(name).is_some() {
                    assert!(names.contains(name), "unserved {name} in {text}");
                }
            }
        }
    }

    #[test]
    fn narrow_search_selections_keep_only_applicable_sentences() {
        let search = catalog(json!({"params": {"tools": ["search"]}}), &[], false).unwrap();
        assert_eq!(
            search["capability_guides"],
            json!({"code.search/v1": {"guide": SEARCH}})
        );
        let read_grep =
            catalog(json!({"params": {"tools": ["read", "grep"]}}), &[], false).unwrap();
        assert_eq!(
            read_grep["capability_guides"],
            json!({
                "code.read/v1": {"guide": READ},
                "code.search/v1": {"guide": "Use `grep` when you need every matching line."},
            })
        );
        let bash_status =
            catalog(json!({"params": {"tools": ["bash_status"]}}), &[], false).unwrap();
        assert!(bash_status.get("capability_guides").is_none());
    }

    #[test]
    fn editing_guide_includes_inspect_only_with_diagnostics_selected() {
        let render = |tools: &[&str]| -> CapabilityGuide {
            let reply = catalog(
                json!({"params": {
                    "model": {"provider": "example", "model": "gpt-5.5"},
                    "tools": tools,
                }}),
                &[],
                false,
            )
            .unwrap();
            assert_only_served_references(&reply);
            serde_json::from_value(reply["capability_guides"]["code.edit/v1"].clone()).unwrap()
        };
        let base = "`patch` applies a patch to several files. Every change is backed up.";
        let with_inspect = render(&["patch", "inspect"]);
        assert_eq!(with_inspect.sections.len(), 1);
        assert_eq!(with_inspect.sections[0].requires, ["code.diagnostics/v1"]);
        assert_eq!(
            with_inspect.compose(|id| id == "code.diagnostics/v1"),
            format!("{base}\n\nAfter a batch of edits, check for errors with `inspect`.")
        );
        assert_eq!(with_inspect.compose(|_| false), base);

        let without_inspect = render(&["patch"]);
        assert!(without_inspect.sections.is_empty());
        assert_eq!(without_inspect.compose(|_| true), base);
    }

    #[test]
    fn model_aware_guides_use_runner_names_and_only_direct_tools() {
        let mut request = json!({"params": {
            "model": {"provider": "example", "model": "gpt-5.5"},
            "tools": ["search", "grep", "patch", "delete", "move", "inspect"],
            "direct": ["search", "patch", "delete"],
        }});
        let direct = catalog(request.clone(), &[], false).unwrap();
        assert_eq!(
            direct["capability_guides"],
            json!({
                "code.search/v1": {"guide": SEARCH},
                "code.edit/v1": {"guide": "`patch` applies a patch to several files. Every change is backed up."},
            })
        );
        assert_only_served_references(&direct);
        request["params"]["tools"] = request["params"]["direct"].clone();
        assert_eq!(catalog(request, &[], false).unwrap(), direct);
    }

    #[test]
    fn hashline_guide_uses_the_served_edit_description() {
        let render = |hashline| {
            catalog_for_session_with(
                json!({"params": {
                    "model": {"provider": "example", "model": "claude-opus-5-5"},
                    "tools": ["edit", "read", "write"],
                }}),
                &[],
                false,
                false,
                crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                HeadSettings {
                    hashline,
                    ..HeadSettings::UNCONFIGURED
                },
            )
            .unwrap()
        };
        let ordinary = render(false);
        let hashline = render(true);
        let edit = hashline["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "edit")
            .unwrap();
        assert!(edit["input_schema"]["properties"].get("patch").is_some());
        assert!(edit["description"]
            .as_str()
            .unwrap()
            .starts_with("Apply a hashline patch. "));
        let guide = |reply: &Value| reply["capability_guides"]["code.edit/v1"]["guide"].clone();
        assert_eq!(guide(&ordinary), "`edit` replaces text with `edits[]` (`oldString`, `newString`, 1-based `occurrence`) or replaces a whole named symbol. `write` creates or replaces a whole file. Every change is backed up.");
        assert_eq!(guide(&hashline), "Apply a hashline patch. `write` creates or replaces a whole file. Every change is backed up.");
        assert_only_served_references(&hashline);
        check_capability_guides(&serde_json::from_value(hashline).unwrap()).unwrap();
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
        assert_only_served_references(&selected);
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
