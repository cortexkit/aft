//! Settle exact-name misses against text that has no trigram postings for size.

use super::*;
use crate::commands::data_search::TextIndex;
use crate::search_index::{scan_files_with_skips, GrepFileCollection};
use std::sync::Mutex;

const GAP_FILE_PREVIEW: usize = 3;

type Absence = (
    Option<nearest_names::NotFoundAnswer>,
    Option<String>,
    Option<regex_route::RankedFiles>,
);

pub(super) fn settle_absence(
    ctx: &AppContext,
    index: TextIndex<'_>,
    root: &Path,
    generation: &GenerationToken,
    shape: SearchShape,
    input: &str,
    exact: &[CandidateResult],
    lexical: &[CandidateResult],
    show: &dyn Fn(&Path) -> bool,
    exact_gaps: &mut Vec<String>,
    index_gaps: &mut Vec<String>,
) -> Absence {
    if shape == SearchShape::Identifier {
        let Some(names) = nearest_names::looked_up_identifiers(input) else {
            return (None, None, None);
        };
        if exact
            .iter()
            .any(|candidate| candidate.evidence.kind == EvidenceKind::Definition)
        {
            return (None, None, None);
        }
        let indexed_hit =
            !exact.is_empty() || !indexed_names_absent(index, root, &names, index_gaps);
        // An indexed mention does not answer where a name is defined. Report
        // possible missing definitions without opening any other files.
        let checked = check(index, root, input, &names, indexed_hit, show, exact_gaps);
        let absent =
            !indexed_hit && !checked.found && exact_gaps.is_empty() && index_gaps.is_empty();
        let not_found = absent.then(|| nearest_names::NotFoundAnswer {
            query: exact_lane::exact_phrase(input).to_string(),
            names: nearest_names::nearest_names(
                names.last().expect("at least one identifier"),
                lexical.iter().map(|candidate| candidate.path.as_path()),
            ),
        });
        return (not_found, None, checked.ranked);
    }

    // Unlike the identifier pass, literal_presence already reads candidates
    // whose contents are not indexed, streaming large files and withholding
    // an absence claim if a candidate could not be checked.
    let phrase = exact_lane::exact_phrase(input);
    if shape != SearchShape::CodeLiteral || phrase.len() < 3 {
        return (None, None, None);
    }
    let absent = match literal_presence(ctx, index, root, generation, phrase, exact) {
        Ok(presence) => presence == memo::LiteralPresence::Absent,
        Err(error) => {
            index_gaps.push(error.to_string());
            false
        }
    };
    (None, absent.then(|| phrase.to_owned()), None)
}

fn indexed_names_absent(
    index: TextIndex<'_>,
    root: &Path,
    names: &[String],
    gaps: &mut Vec<String>,
) -> bool {
    // Tests excluded from ranking can still contain the requested name.
    let in_folder = folder_scope::predicate();
    names.iter().all(|name| {
        index
            .whole_corpus_exact_pass(name, root, Some(&in_folder))
            .map(|hits| hits.is_empty())
            .unwrap_or_else(|error| {
                gaps.push(error.to_string());
                false
            })
    })
}

/// Direct hits use the pattern route's existing file and matching-line rows.
/// `found` also accounts for test matches excluded from those rows, so such a
/// match cannot turn into a claim of absence.
#[derive(Default)]
struct Check {
    found: bool,
    ranked: Option<regex_route::RankedFiles>,
}

fn check(
    index: TextIndex<'_>,
    root: &Path,
    query: &str,
    names: &[String],
    indexed_hit: bool,
    show: &dyn Fn(&Path) -> bool,
    gaps: &mut Vec<String>,
) -> Check {
    let in_folder = folder_scope::predicate();
    let mut files = match index.size_skipped_files(|path| {
        in_folder(path)
            && !crate::project_content::is_excluded_file_by_path(path)
            && (!indexed_hit || (show(path) && could_hold_source_or_text(path)))
    }) {
        Ok(files) => files,
        Err(error) => {
            gaps.push(format!(
                "Could not list files too large for the text index: {error}"
            ));
            return Check::default();
        }
    };
    if files.is_empty() {
        return Check::default();
    }
    if indexed_hit {
        gaps.push(disclosure(root, None, files.iter().map(|(path, _)| path)));
        return Check::default();
    }

    let Some(pattern) = compile(names) else {
        gaps.push(disclosure(
            root,
            Some(0),
            files.iter().map(|(path, _)| path),
        ));
        return Check::default();
    };
    files.sort_unstable_by(|(left, _), (right, _)| {
        regex_route::examine_priority(left)
            .cmp(&regex_route::examine_priority(right))
            .then_with(|| left.cmp(right))
    });
    let limits = regex_route::limits();
    let (within_limit, past_limit) = files.split_at(files.len().min(limits.max_files));
    let skipped = Mutex::new(Vec::new());
    let mut scan = waits::timed(waits::SearchWait::Rayon, || {
        scan_files_with_skips(
            &pattern,
            &within_limit
                .iter()
                .map(|(path, modified)| (path.as_path(), *modified))
                .collect::<Vec<_>>(),
            limits,
            &regex_route::keep_past_line_limit,
            &|path| skipped.lock().unwrap().push(path.to_path_buf()),
        )
    });
    let skipped = skipped.into_inner().unwrap();
    let incomplete = !skipped.is_empty() || !past_limit.is_empty();
    if incomplete {
        gaps.push(disclosure(
            root,
            Some(scan.files_searched),
            skipped
                .iter()
                .chain(past_limit.iter().map(|(path, _)| path)),
        ));
    }
    let found = !scan.files.is_empty();
    scan.files.retain(|file| show(&file.path));
    for line in scan.files.iter_mut().flat_map(|file| &mut file.matches) {
        // The regex consumes the delimiters to enforce identifier
        // boundaries (including `$`). The displayed match is just the name.
        if line
            .match_text
            .starts_with(|ch| !exact_lane::is_identifier_char(ch))
        {
            line.column += 1;
        }
        line.match_text = line
            .match_text
            .trim_matches(|ch| !exact_lane::is_identifier_char(ch))
            .to_owned();
    }
    let ranked = (!scan.files.is_empty()).then(|| {
        regex_route::rank_collection(
            GrepFileCollection {
                files: scan.files,
                candidate_files: files.len(),
                files_examined: scan.files_examined,
                files_verified: scan.files_searched,
                examination_capped: incomplete,
                fully_degraded: false,
                index_status: IndexStatus::Ready,
                missing_on_disk: scan.missing_on_disk,
            },
            root,
            query,
            regex_route::RecencyTiebreak::NewestFirst,
        )
    });
    Check { found, ranked }
}

fn compile(names: &[String]) -> Option<pattern_compile::CompiledPattern> {
    let names = names
        .iter()
        .map(|name| regex::escape(name))
        .collect::<Vec<_>>();
    let pattern = format!(
        r"(?:^|[^\p{{XID_Continue}}$\r\n])(?i-u:{})(?:$|[^\p{{XID_Continue}}$\r\n])",
        names.join("|")
    );
    match pattern_compile::compile(&pattern, CompileOpts::default()) {
        CompileResult::Ok(pattern) => Some(pattern),
        _ => None,
    }
}

/// A metadata-only disclosure is about places a definition could be missing.
/// In the actual scan, the grep opener uses bytes, not suffixes, to decide
/// whether a file can match (including text disguised by its extension).
fn could_hold_source_or_text(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if name.contains(".min.") || name.ends_with("-lock.yaml") || name.ends_with("-lock.yml") {
        return false;
    }
    !matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some(
            "json"
                | "jsonl"
                | "ndjson"
                | "geojson"
                | "csv"
                | "tsv"
                | "lock"
                | "lockb"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "tif"
                | "tiff"
                | "bmp"
                | "ico"
                | "heic"
                | "zip"
                | "gz"
                | "tgz"
                | "zst"
                | "rar"
                | "7z"
                | "tar"
                | "xz"
                | "bz2"
                | "pdf"
                | "docx"
                | "pptx"
                | "xlsx"
                | "epub"
                | "jar"
                | "wasm"
                | "bin"
                | "exe"
                | "dll"
                | "dylib"
                | "so"
        )
    )
}

fn disclosure<'a>(
    root: &Path,
    directly_searched: Option<usize>,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> String {
    let mut paths: Vec<_> = paths.into_iter().collect();
    paths.sort_unstable();
    let count = paths.len();
    let remaining = count.saturating_sub(GAP_FILE_PREVIEW);
    let mut names = paths
        .iter()
        .take(GAP_FILE_PREVIEW)
        .map(|path| aft_base::windows_path::display_path_text(project_relative_path(path, root)))
        .collect::<Vec<_>>()
        .join(", ");
    if remaining != 0 {
        names.push_str(&format!(", and {remaining} more"));
    }
    let searched = directly_searched.map_or_else(
        || "indexed files".to_owned(),
        |count| format!("indexed files and {count} large text file(s) read directly"),
    );
    format!("(Search checked {searched}; results may miss matches in {count} large file(s) not searched: {names}.)")
}

pub(super) fn reply(
    req: &RawRequest,
    ranking: &EngineRanking,
    page: paging::ValidatedPageRequest,
    query: &str,
    shape: &QueryShape,
    root: &Path,
    semantic_status: &'static str,
) -> Option<Response> {
    let direct = ranking.direct_exact.as_ref()?;
    let files = &direct.files;
    let start = page.offset().min(files.len());
    let end = start.saturating_add(page.top_k()).min(files.len());
    let rows = &files[start..end];
    let mut text = regex_route::format_search_page(
        Some(rows),
        &direct.summary,
        result_display_root(root),
        "literal",
        None,
        false,
    );
    text.push('\n');
    text.push_str(regex_route::DIRECT_EXACT_NOTE);
    let mut extras = serde_json::Map::new();
    disclose_exact_gaps(&ranking.exact_disclosures, &mut text, &mut extras);
    disclose_index_gaps(&ranking.index_disclosures, &mut text, &mut extras);
    let complete = ranking.exact_disclosures.is_empty() && ranking.index_disclosures.is_empty();
    let more = end < files.len();
    if let Some(envelope) = if more && complete {
        crate::list_surfaces::search::build_exact_total_search_envelope(rows.len(), files.len())
    } else {
        fallback_search_envelope(rows.len(), more, !complete, false)
    } {
        crate::list_surfaces::search::attach_projected_search_envelope(&mut extras, &envelope);
    }
    Some(search_response(
        req,
        SearchResponseParts {
            query,
            interpreted_as: "literal",
            query_kind: query_kind_label(shape.kind),
            semantic_status,
            status: if complete { "ready" } else { "partial" },
            complete,
            text,
            results: rows
                .iter()
                .map(|file| ranked_file_to_json(file, "exact"))
                .collect(),
            more_available: more,
            engine_capped: direct.summary.engine_capped,
            fully_degraded: false,
            warnings: Vec::new(),
            extras,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const LIMIT: usize = 1 << 20;
    const NAME: &str = "RosettaPuzzleX";
    const DEFINITION: &str = "def RosettaPuzzleX(): pass\n";

    fn fixture(files: &[(&str, &str, usize)], git: bool) -> (tempfile::TempDir, AppContext) {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        if git {
            let mut command = std::process::Command::new("git");
            crate::test_env::apply_hermetic_git_env(command.current_dir(&root));
            assert!(command.args(["init", "-q"]).status().unwrap().success());
        }
        for &(name, source, len) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut bytes = source.as_bytes().to_vec();
            bytes.resize(len.max(bytes.len()), b' ');
            std::fs::write(path, bytes).unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                indexes: crate::config::IndexesConfig {
                    trigram: true,
                    semantic: false,
                    callgraph: false,
                },
                ..crate::config::Config::default()
            },
        );
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        assert!(super::super::search_index_ready(&ctx));
        (project, ctx)
    }

    fn ask(ctx: &AppContext, params: Value) -> Value {
        let mut req: RawRequest = serde_json::from_value(json!({
            "id": "name-coverage", "command": "semantic_search",
        }))
        .unwrap();
        req.params = params;
        let reply = super::super::handle_semantic_search(&req, ctx);
        assert!(reply.success, "{reply:?}");
        reply.data
    }

    fn text(reply: &Value) -> &str {
        reply["text"].as_str().unwrap()
    }

    #[test]
    fn large_file_name_size_boundary_and_matching_lines() {
        for size in [LIMIT - 1, LIMIT, LIMIT + 1] {
            let source = format!("RosettaPuzzleX()\n{DEFINITION}");
            let (_project, ctx) = fixture(&[("code.py", &source, size)], true);
            let reply = ask(&ctx, json!({"query": NAME}));
            let row = &reply["results"][0];
            assert!(
                row["file"].as_str().unwrap().ends_with("code.py"),
                "{reply:#}"
            );
            assert_eq!(
                row["exact"],
                if size <= LIMIT {
                    json!(true)
                } else {
                    Value::Null
                },
                "{reply:#}"
            );
            assert!(!text(&reply).contains("not found"), "{reply:#}");
            if size > LIMIT {
                let pattern = ask(&ctx, json!({"pattern": NAME}));
                assert_eq!(row["lines"], pattern["results"][0]["lines"], "{reply:#}");
                assert_eq!(row["lines"][0]["line"], 2, "{reply:#}");
                assert_eq!(row["lines"][1]["line"], 1, "{reply:#}");
                assert_eq!(reply["complete"], true, "{reply:#}");
            }
        }
    }

    #[test]
    fn large_file_name_indexed_definition_keeps_the_existing_rows_without_a_gap() {
        let (_project, ctx) = fixture(
            &[
                ("indexed.py", DEFINITION, 0),
                ("large.py", DEFINITION, LIMIT + 1),
            ],
            true,
        );
        let reply = regex_route::with_examination_budget_for_test(Duration::ZERO, || {
            ask(&ctx, json!({"query": NAME}))
        });
        assert_eq!(reply["results"][0]["exact"], true, "{reply:#}");
        assert!(
            reply["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["file"].as_str().unwrap().ends_with("indexed.py")),
            "{reply:#}"
        );
        assert!(reply.get("exact_fallback_gap").is_none(), "{reply:#}");
    }

    #[test]
    fn large_file_name_mentions_disclose_only_possible_missing_definitions() {
        let (_project, ctx) = fixture(
            &[
                ("indexed.py", "RosettaPuzzleX()\n", 0),
                ("large.py", DEFINITION, LIMIT + 1),
                ("data.json", "{}", LIMIT + 1),
                ("Cargo.lock", "", LIMIT + 1),
                ("program.min.js", "", LIMIT + 1),
                ("picture.png", "\0", LIMIT + 1),
            ],
            true,
        );
        let reply = regex_route::with_examination_budget_for_test(Duration::ZERO, || {
            ask(&ctx, json!({"query": NAME}))
        });
        assert_eq!(reply["exact_fallback_gap"], json!([
            "(Search checked indexed files; results may miss matches in 1 large file(s) not searched: large.py.)"
        ]), "{reply:#}");
        assert_eq!(reply["complete"], false, "{reply:#}");
        assert_eq!(reply["result_count"], 1, "{reply:#}");
    }

    #[test]
    fn large_file_name_absence_and_nearest_names_are_scoped() {
        let (_project, ctx) = fixture(
            &[
                ("large.py", DEFINITION, LIMIT + 1),
                ("inside/near.py", "def RosettaPuzzleY(): pass\n", 0),
            ],
            false,
        );
        let found = ask(&ctx, json!({"query": NAME}));
        assert!(text(&found).contains("def RosettaPuzzleX"), "{found:#}");
        let scoped = ask(&ctx, json!({"query": NAME, "path": "inside"}));
        assert!(
            text(&scoped)
                .contains("not found in the requested folder. Nearest names: `RosettaPuzzleY`"),
            "{scoped:#}"
        );
        assert!(!text(&scoped).contains("large.py"), "{scoped:#}");
        let absent = ask(&ctx, json!({"query": "NoSuchFunctionX"}));
        assert!(
            text(&absent).contains("not found in this project"),
            "{absent:#}"
        );
        assert!(absent.get("exact_fallback_gap").is_none(), "{absent:#}");
    }

    #[test]
    fn large_file_name_interrupted_scan_discloses_three_paths_and_the_total() {
        let (_project, ctx) = fixture(
            &[
                ("a.py", DEFINITION, LIMIT + 1),
                ("b.py", "", LIMIT + 1),
                ("c.py", "", LIMIT + 1),
                ("d.py", "", LIMIT + 1),
            ],
            true,
        );
        let reply = regex_route::with_examination_budget_for_test(Duration::ZERO, || {
            ask(&ctx, json!({"query": NAME}))
        });
        assert_eq!(reply["exact_fallback_gap"], json!([
            "(Search checked indexed files and 0 large text file(s) read directly; results may miss matches in 4 large file(s) not searched: a.py, b.py, c.py, and 1 more.)"
        ]), "{reply:#}");
        assert!(
            !text(&reply).contains("not found in this project"),
            "{reply:#}"
        );
        assert_eq!(reply["complete"], false, "{reply:#}");
    }

    #[test]
    fn large_file_name_closed_and_ignored_files_are_not_examined_or_named() {
        let (project, ctx) = fixture(
            &[
                ("closed.py", DEFINITION, LIMIT + 1),
                ("ignored.py", DEFINITION, LIMIT + 1),
                (".gitignore", "ignored.py\n", 0),
            ],
            true,
        );
        let root = std::fs::canonicalize(project.path()).unwrap();
        let deny = aft_base::read_deny::ReadDeny::new(&[root.join("closed.py")], &root);
        assert!(deny.is_some());
        let _deny = crate::context::confinement::carry_read_deny(deny);
        let reply = ask(&ctx, json!({"query": NAME}));
        assert!(!text(&reply).contains("closed.py"), "{reply:#}");
        assert!(!text(&reply).contains("ignored.py"), "{reply:#}");
        assert_eq!(reply["result_count"], 0, "{reply:#}");
    }

    #[test]
    fn large_file_name_unreadable_snapshot_member_is_not_treated_as_absent() {
        let project = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        let path = root.join("removed.py");
        let mut bytes = DEFINITION.as_bytes().to_vec();
        bytes.resize(LIMIT + 1, b' ');
        std::fs::write(&path, bytes).unwrap();
        let mut corpus = SearchIndex::empty_ready_for_root(&root);
        corpus.update_file(&path);
        let index = corpus.snapshot();
        std::fs::remove_file(path).unwrap();

        let mut gaps = Vec::new();
        let outcome = check(
            TextIndex::Snapshot(&index),
            &root,
            NAME,
            &[NAME.to_owned()],
            false,
            &|_| true,
            &mut gaps,
        );
        assert!(!outcome.found);
        assert_eq!(gaps, ["(Search checked indexed files and 0 large text file(s) read directly; results may miss matches in 1 large file(s) not searched: removed.py.)"]);
    }
}
