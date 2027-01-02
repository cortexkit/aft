use std::fs;
use std::path::{Path, PathBuf};

use aft_index::list_surfaces::LIST_SURFACES;

use crate::list_cut_item::{cut_primitive_count, extract_item_name};

#[path = "scanned_exemptions.rs"]
mod scanned_exemptions;
use scanned_exemptions::EXEMPTIONS;

struct Exemption {
    crate_name: &'static str,
    file: &'static str,
    item: &'static str,
    primitive: &'static str,
    count: usize,
    label: &'static str,
    reason: &'static str,
}

/// Recursively collect all `.rs` files under a directory.
fn collect_rs_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(&path, files);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, &mut files);
    assert!(!files.is_empty(), "no Rust sources under {}", dir.display());
    files.sort();
    files
}

/// Registry file keys are written with `/` (`commands/grep.rs`); a Windows
/// walk yields `\`, so the key is rebuilt from path components rather than
/// taken from `display()`, which would never match an entry on that host.
fn registry_file_key(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCut {
    pub crate_name: &'static str,
    pub file: String,
    pub line: usize,
    pub enclosing_item: String,
    pub primitive: &'static str,
    pub snippet: String,
}

pub(crate) fn find_enclosing_item(lines: &[&str], target_idx: usize) -> String {
    for i in (0..=target_idx).rev() {
        if let Some(name) = extract_item_name(lines[i]) {
            return name;
        }
    }
    "<file_root>".to_string()
}

/// Scans governed response surfaces and explicitly registered internal bounds.
pub fn discover_list_cutting_sites() -> Vec<DiscoveredCut> {
    let manifest = crate::test_helpers::manifest_dir();
    let tools_dir = manifest.join("../aft-tools/src");
    let engine_dir = manifest.join("../aft-engine/src");
    let subc_dir = manifest.join("../aft-subc/src");
    let compress_dir = manifest.join("../aft-compress/src");
    let net_dir = manifest.join("../aft-net/src");
    let parse_dir = manifest.join("../aft-parse/src");
    let shell_dir = manifest.join("../aft-shell/src");
    let index_dir = manifest.join("../aft-index/src");
    let edit_dir = manifest.join("../aft-edit/src");
    let inspect_dir = manifest.join("../aft-inspect/src");
    let mut files_to_scan = collect_rs_files(&tools_dir.join("commands"));
    files_to_scan.extend(collect_rs_files(&index_dir.join("search_state")));
    files_to_scan.extend(collect_rs_files(&index_dir.join("search_index")));
    files_to_scan.push(index_dir.join("data_layer/callgraph_store_adapter.rs"));
    files_to_scan.push(index_dir.join("document_plane/disk.rs"));
    files_to_scan.push(index_dir.join("data_layer/runtime/document_vectors.rs"));
    files_to_scan.push(index_dir.join("data_layer/runtime/documents.rs"));
    files_to_scan.push(index_dir.join("grep_executor/documents/visit.rs"));
    files_to_scan.push(index_dir.join("grep_executor/documents/scope.rs"));
    files_to_scan.push(shell_dir.join("bash_background/scoped_tasks.rs"));
    files_to_scan.push(shell_dir.join("bash_changed_files.rs"));
    files_to_scan.push(shell_dir.join("bash_background/registry/wake_sessions.rs"));
    files_to_scan.push(tools_dir.join("run_tool_call.rs"));
    files_to_scan.push(tools_dir.join("subc_format.rs"));
    files_to_scan.push(tools_dir.join("subc_format/zoom.rs"));
    files_to_scan.push(subc_dir.join("subc/bind_log.rs"));
    files_to_scan.push(subc_dir.join("subc/diagnostics_findings.rs"));
    // Remote downloads and the emergency rendered-reply ceiling also cut
    // bytes and must remain registered even though they are not list payloads.
    files_to_scan.push(net_dir.join("url_fetch.rs"));
    files_to_scan.push(tools_dir.join("response_finalize.rs"));
    files_to_scan.push(tools_dir.join("tool_output.rs"));
    files_to_scan.push(shell_dir.join("output_store.rs"));
    files_to_scan.push(edit_dir.join("file_read_exact.rs"));
    files_to_scan.push(edit_dir.join("backup/history_reads.rs"));
    files_to_scan.push(engine_dir.join("runtime_drain.rs"));
    files_to_scan.push(engine_dir.join("page_collect/scan.rs"));
    files_to_scan.push(engine_dir.join("parent_search/mod.rs"));
    files_to_scan.push(parse_dir.join("parser/todo_markers.rs"));
    files_to_scan.push(parse_dir.join("parser/dead_code_facts.rs"));
    files_to_scan.push(edit_dir.join("edit.rs"));
    files_to_scan.push(inspect_dir.join("inspect/scoped_diagnostics_sweep.rs"));
    files_to_scan.push(shell_dir.join("bash_permissions/scan.rs"));
    files_to_scan.extend(collect_rs_files(&compress_dir.join("compress")));

    let primitives: &[&'static str] = &[
        "budget.exhausted()",
        "references.len() < MAX_REFERENCES_PER_FILE",
        "copy_value(value, self.text_left, budget)",
        "capabilities.len().min(8)",
        ".take(",
        "truncate(",
        "size >= BODY_LIMIT",
        "DEFAULT_MAX_RESULTS",
        "HUB_SUMMARY_LIMIT",
        "TRACE_TO_EXPANSION_BUDGET",
        "TRACE_TO_RETAINED_PATH_LIMIT",
        "IMPACT_EXPANSION_BUDGET",
        "walk_truncated",
        "skipped_foreign_mounts",
        "collection_truncated",
        "MAX_DISPLAY_",
        "MAX_CWD_PATHS",
        "REFORMATTED_EXCERPT_MAX_",
        "*count >= MAX_HEAD_PASSAGES_PER_FILE",
        "position < request.interval_end()",
        "by_word.len() == HEAD",
        "by_meaning.len() == HEAD",
        "remaining = PICTURES_PER_CALL",
        "documents <= MAX_DOCUMENTS",
    ];

    let mut discovered = Vec::new();

    for file in files_to_scan {
        let content =
            fs::read_to_string(&file).unwrap_or_else(|err| panic!("{}: {err}", file.display()));
        let (crate_name, relative) = [
            ("aft-tools", &tools_dir),
            ("aft-engine", &engine_dir),
            ("aft-subc", &subc_dir),
            ("aft-index", &index_dir),
            ("aft-edit", &edit_dir),
            ("aft-inspect", &inspect_dir),
            ("aft-compress", &compress_dir),
            ("aft-net", &net_dir),
            ("aft-parse", &parse_dir),
            ("aft-shell", &shell_dir),
        ]
        .into_iter()
        .find_map(|(name, dir)| file.strip_prefix(dir).ok().map(|relative| (name, relative)))
        .expect("a scanned path must have a crate owner");
        let rel_path = registry_file_key(relative);

        let raw_lines: Vec<&str> = content.lines().collect();

        for (idx, line) in raw_lines.iter().enumerate() {
            let trimmed = line.trim();
            // These limits defer index maintenance rather than shorten a reply.
            // Scan their explicit budget checks; this file's other maintenance
            // limits do not govern lists returned to callers.
            if rel_path == "runtime_drain.rs" && !trimmed.contains("budget.exhausted()") {
                continue;
            }
            if rel_path == "data_layer/runtime/document_vectors.rs"
                && !(trimmed.starts_with("documents.truncate(")
                    || trimmed.starts_with(".take(places)"))
            {
                continue;
            }
            if rel_path == "data_layer/runtime/documents.rs"
                && !(trimmed.starts_with("files.truncate(")
                    || trimmed.starts_with("pictures.truncate("))
            {
                continue;
            }
            // URL normalization may trim whitespace, but only these bounds
            // can leave a whole reference out of the bundle.
            if rel_path == "page_collect/scan.rs"
                && !trimmed.contains("references.len() < MAX_REFERENCES_PER_FILE")
                && !trimmed.contains("copy_value(value, self.text_left, budget)")
            {
                continue;
            }
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
            for &prim in primitives {
                for _ in 0..cut_primitive_count(trimmed, prim) {
                    discovered.push(DiscoveredCut {
                        crate_name,
                        file: rel_path.clone(),
                        line: idx + 1,
                        enclosing_item: find_enclosing_item(&raw_lines, idx),
                        primitive: prim,
                        snippet: trimmed.to_string(),
                    });
                }
            }
        }
    }

    discovered
}

/// Checks if a surface's command matches the file containing the discovered cut.
fn surface_matches_file(command: &str, file: &str) -> bool {
    match command {
        "grep" => matches!(
            file,
            "commands/grep.rs" | "commands/grep/documents.rs" | "subc_format.rs"
        ),
        "glob" => file == "commands/glob.rs" || file == "subc_format.rs",
        "conflicts" => file == "commands/conflicts/render.rs",
        "callgraph" => file == "data_layer/callgraph_store_adapter.rs" || file == "subc_format.rs",
        "search" => {
            file == "commands/semantic_search/mod.rs"
                || file == "commands/semantic_search/document_lane.rs"
                || file == "commands/semantic_search/response.rs"
                || file == "commands/semantic_search/exact_lane.rs"
                || file == "commands/semantic_search/exact_lane/fallback_files.rs"
                || file == "search_state/request_files.rs"
                || file == "commands/semantic_search/external_exact.rs"
                || file == "commands/semantic_search/paging.rs"
                || file == "commands/semantic_search/regex_route.rs"
                || file == "commands/parent_query/engine.rs"
                || file == "subc_format.rs"
        }
        "read" => matches!(
            file,
            "commands/read.rs" | "commands/document/scans.rs" | "subc_format.rs"
        ),
        "zoom" => file == "commands/document/scans.rs",
        "outline" => file == "commands/outline.rs" || file == "subc_format.rs",
        "inspect" => {
            file == "commands/inspect.rs"
                || file.starts_with("commands/inspect/")
                || file == "subc_format.rs"
        }
        "bash" => {
            file.starts_with("compress/")
                || file == "commands/bash.rs"
                || file == "subc_format.rs"
                || file == "bash_changed_files.rs"
        }
        _ => false,
    }
}

impl Exemption {
    fn matches(&self, cut: &DiscoveredCut) -> bool {
        self.crate_name == cut.crate_name
            && self.file == cut.file
            && self.item == cut.enclosing_item
            && self.primitive == cut.primitive
    }
}

fn surface_for_cut(cut: &DiscoveredCut) -> Option<&'static str> {
    LIST_SURFACES
        .iter()
        .find(|surface| {
            surface_matches_file(surface.command, &cut.file)
                && surface.reasons.iter().any(|reason| {
                    reason
                        .predicate_name
                        .split(',')
                        .map(str::trim)
                        .any(|item| item == cut.enclosing_item)
                })
        })
        .map(|surface| surface.list_id)
}

pub fn resolve_cut(cut: &DiscoveredCut) -> Result<&'static str, String> {
    resolve_cut_using(cut, EXEMPTIONS)
}

fn resolve_cut_using(
    cut: &DiscoveredCut,
    exemptions: &[Exemption],
) -> Result<&'static str, String> {
    surface_for_cut(cut)
        .or_else(|| {
            exemptions
                .iter()
                .find(|entry| entry.matches(cut))
                .map(|entry| entry.label)
        })
        .ok_or_else(|| {
            format!(
                "unregistered list-cutting site at {}:{}: primitive '{}' in item '{}'",
                cut.file, cut.line, cut.primitive, cut.enclosing_item,
            )
        })
}

/// Validate counts over a whole scan so a second use of the same primitive
/// cannot inherit an exemption, even if it is written on the same line.
pub fn validate_discovered_cuts(cuts: &[DiscoveredCut]) -> Vec<String> {
    validate_scan(cuts, EXEMPTIONS)
}

fn validate_scan(cuts: &[DiscoveredCut], exemptions: &[Exemption]) -> Vec<String> {
    let mut errors = cuts
        .iter()
        .filter_map(|cut| resolve_cut_using(cut, exemptions).err())
        .collect::<Vec<_>>();
    for (index, entry) in exemptions.iter().enumerate() {
        let locations = cuts
            .iter()
            .filter(|cut| entry.matches(cut))
            .map(|cut| cut.line)
            .collect::<Vec<_>>();
        let location = format!(
            "{}/src/{}:{} ({})",
            entry.crate_name, entry.file, entry.item, entry.primitive
        );
        if entry.reason.trim().is_empty() {
            errors.push(format!("exemption for {location} has an empty reason"));
        }
        if exemptions[..index].iter().any(|earlier| {
            (
                earlier.crate_name,
                earlier.file,
                earlier.item,
                earlier.primitive,
            ) == (entry.crate_name, entry.file, entry.item, entry.primitive)
        }) {
            errors.push(format!("duplicate exemption for {location}"));
        }
        if locations.len() != entry.count || entry.count == 0 {
            errors.push(format!(
                "exemption for {location} expects {} site(s), found {} at lines {locations:?}",
                entry.count,
                locations.len()
            ));
        }
    }
    errors
}

#[test]
fn ambiguous_edit_preview_exemption_covers_one_cut() {
    let exemption = EXEMPTIONS
        .iter()
        .find(|exemption| {
            exemption.file == "commands/edit_match.rs"
                && exemption.item == "handle_single_file_edit_match"
                && exemption.primitive == ".take("
        })
        .expect("ambiguous occurrence preview exemption");
    let exemptions = std::slice::from_ref(exemption);
    let preview = discover_list_cutting_sites()
        .into_iter()
        .find(|cut| {
            exemption.matches(cut) && cut.snippet.contains("AMBIGUOUS_OCCURRENCE_LIST_LIMIT")
        })
        .expect("discover the actual ambiguous occurrence preview");
    assert!(validate_scan(std::slice::from_ref(&preview), exemptions).is_empty());

    let mut unrelated = preview.clone();
    unrelated.line += 1;
    unrelated.primitive = "truncate(";
    unrelated.snippet = "results.truncate(3);".to_string();
    let errors = validate_scan(&[preview.clone(), unrelated], exemptions);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("unregistered list-cutting site"),
        "{errors:?}"
    );

    assert!(validate_scan(&[], exemptions)[0].contains("found 0"));
    let errors = validate_scan(&[preview.clone(), preview], exemptions);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("expects 1 site(s), found 2"),
        "{errors:?}"
    );
}
