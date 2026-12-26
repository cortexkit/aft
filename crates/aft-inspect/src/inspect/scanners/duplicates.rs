use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use globset::{Glob, GlobSet, GlobSetBuilder};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tree_sitter::{Node, Parser, Tree};

use super::duplicates_classifier::{is_anonymizable, node_cost, AnonymizeAs};
use super::source_text::{read_source_text, write_skipped_files, SourceText, NOT_VALID_UTF8};
use crate::cache_freshness::{zero_hash, SourceStamp};
use crate::inspect::entry_points::TOP_PREVIEW_ITEMS;
use crate::inspect::job::{is_test_tree_file, ExcludedTestTally};
use crate::inspect::{
    FileContribution, InspectCategory, InspectJob, InspectResult, InspectScanSuccess,
};
use crate::parser::{detect_language, grammar_for, LangId};

const LOWER_BOUND: u32 = 20;
const MAX_COST: u32 = 7_000;
/// Minimum source-line span for a REPORTED duplicate group: every occurrence
/// must cover at least this many lines. The cost bound alone admits 3-4 line
/// fragments (a dense call with member chains clears cost 20 easily), and
/// field evidence shows those are idiomatic guards/setup blocks nobody would
/// extract — report noise, not debt. SonarQube's duplicate-block convention
/// (10 lines / ~100 tokens) is the calibration. Applied at the verdict layer
/// so cached per-file fragment facts stay span-agnostic.
const MIN_SPAN_LINES: u32 = 10;
// Defensive recursion bound for `collect_fragments`. Hand-written code nests
// only tens of levels deep, but minified bundles, generated code, and very long
// operator/promise chains can produce trees thousands of nodes deep. The inspect
// rayon pool uses bounded worker stacks, so unbounded AST recursion here can
// overflow the stack and SIGABRT the entire bridge. Past this depth we stop
// descending and treat the node as an opaque leaf — duplicate detection inside
// such pathological nesting is noise anyway. Kept well under the pool's stack
// budget (see dispatch.rs stack_size).
const MAX_FRAGMENT_DEPTH: u32 = 1_500;
const MAX_GROUP_ITEMS: usize = 100;
const VARIABLE_SENTINEL: &str = "_var";
const FIELD_SENTINEL: &str = "_field";
const EXPECTED_DUPLICATE_MARKER: &str = "aft:expected-duplicate";

thread_local! {
    static DUPLICATES_PARSERS: RefCell<HashMap<LangId, Parser>> = RefCell::new(HashMap::new());
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct DuplicateFragment {
    hash: String,
    start_line: u32,
    end_line: u32,
    cost: u32,
}

#[derive(Debug)]
struct FileScan {
    path: PathBuf,
    display_path: String,
    language_skipped: Option<&'static str>,
    /// Set when the file could not be analyzed at all (its bytes are not
    /// valid UTF-8). The aggregate names it in `skipped_files`.
    skipped_reason: Option<&'static str>,
    freshness: SourceStamp,
    line_count: u32,
    expected_duplicate: bool,
    generated: bool,
    fragments: Vec<DuplicateFragment>,
}

#[derive(Debug, Clone)]
struct FragmentOccurrence {
    file: Rc<str>,
    start_line: u32,
    end_line: u32,
    cost: u32,
    generated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
struct DuplicateGroup {
    files: Vec<String>,
    cost: u32,
    duplicated_lines: u32,
    sample_file: String,
    sample_start_line: u32,
    sample_end_line: u32,
    #[serde(skip_serializing_if = "is_false")]
    generated: bool,
}

#[cfg(test)]
thread_local! {
    /// How many times this thread grouped fragments into duplicates.
    pub(crate) static GROUPINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ROLLUP_CLONED_STRING_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Clone for DuplicateGroup {
    fn clone(&self) -> Self {
        #[cfg(test)]
        ROLLUP_CLONED_STRING_BYTES.with(|bytes| {
            bytes.set(
                bytes.get()
                    + self.sample_file.len()
                    + self.files.iter().map(String::len).sum::<usize>(),
            )
        });
        Self {
            files: self.files.clone(),
            cost: self.cost,
            duplicated_lines: self.duplicated_lines,
            sample_file: self.sample_file.clone(),
            sample_start_line: self.sample_start_line,
            sample_end_line: self.sample_end_line,
            generated: self.generated,
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Deserialize)]
struct DuplicateContribution {
    file: String,
    #[serde(default)]
    line_count: u32,
    #[serde(default)]
    expected_duplicate: bool,
    #[serde(default)]
    generated: bool,
    fragments: Vec<DuplicateFragment>,
}

#[derive(Debug, Clone, Copy)]
struct DuplicateContributionRef<'a> {
    file: &'a str,
    line_count: u32,
    expected_duplicate: bool,
    generated: bool,
    skipped_reason: Option<&'a str>,
    fragments: &'a [Value],
}

#[derive(Debug, Clone, Copy)]
struct DuplicateFragmentRef<'a> {
    hash: &'a str,
    start_line: u32,
    end_line: u32,
    cost: u32,
}

#[derive(Debug)]
struct ExpectedMirrorPair {
    left: GlobSet,
    right: GlobSet,
}

#[derive(Debug, Default)]
struct SuppressionStats {
    mirror_groups: usize,
    marker_groups: usize,
}

#[derive(Debug, Clone, Copy)]
struct NodeDigest {
    hash: blake3::Hash,
    cost: u32,
}

pub fn run_duplicates_scan(job: &InspectJob) -> InspectResult {
    run_scan(job, true)
}

/// [`run_duplicates_scan`] for a caller that keeps only each file's record and
/// compares them later with every other file's: the aggregate it returns is
/// empty rather than grouped over these files alone.
pub(crate) fn run_facts_scan(job: &InspectJob) -> InspectResult {
    run_scan(job, false)
}

fn run_scan(job: &InspectJob, roll_up: bool) -> InspectResult {
    let started = Instant::now();
    let progress = crate::tool_progress::FileProgress::current();
    let work = aft_base::call_places::project_work(&job.project_root);
    let file_scans = job
        .scope_files
        .par_iter()
        .map(|path| {
            let _work = work.enter();
            scan_file(job, path)
        })
        .inspect(|_| {
            if let Some(progress) = &progress {
                progress.finished();
            }
        })
        .collect::<Result<Vec<_>, _>>();

    let file_scans = match file_scans {
        // A file that vanished mid-scan yields no scan, as if it was deleted.
        Ok(file_scans) => file_scans.into_iter().flatten().collect::<Vec<_>>(),
        Err(message) => return InspectResult::failed(job, message, started.elapsed()),
    };

    let mut aggregate = json!({});
    if roll_up {
        aggregate = aggregate_file_scans(
            &file_scans,
            skipped_languages_from_file_scans(&file_scans),
            &job.config.inspect.duplicates.expected_mirrors,
        );
        write_skipped_files(
            &mut aggregate,
            file_scans
                .iter()
                .filter_map(|scan| {
                    scan.skipped_reason
                        .map(|reason| (scan.display_path.clone(), reason.to_string()))
                })
                .collect(),
            Some(MAX_GROUP_ITEMS),
        );
    }
    let contributions = file_scans
        .iter()
        .map(file_scan_to_contribution)
        .collect::<Vec<_>>();
    let scanned_files = file_scans
        .iter()
        .filter(|scan| scan.skipped_reason.is_none())
        .map(|scan| scan.path.clone())
        .collect::<Vec<_>>();

    let success = InspectScanSuccess {
        scanned_files,
        contributions,
        aggregate,
    };
    InspectResult::success(job, success, started.elapsed())
}

/// Scan one scope file. `Ok(None)` means the file vanished between the walk
/// and this scan and is treated as deleted. A file that is not valid UTF-8 is
/// a per-file skip; other read failures keep failing the scan as before.
fn scan_file(job: &InspectJob, path: &Path) -> Result<Option<FileScan>, String> {
    let display_path = display_path(&job.project_root, path);
    let (freshness, _permit) = match super::source_text::source_freshness(path) {
        Ok(freshness) => freshness,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("freshness failed for {}: {error}", path.display())),
    };
    if freshness.size > super::source_text::MAX_SOURCE_BYTES {
        return Ok(Some(FileScan {
            path: path.to_path_buf(),
            display_path,
            language_skipped: None,
            skipped_reason: Some(super::source_text::TOO_LARGE),
            freshness,
            line_count: 0,
            expected_duplicate: false,
            generated: false,
            fragments: Vec::new(),
        }));
    }
    let Some(lang) = detect_language(path) else {
        return Ok(Some(FileScan {
            path: path.to_path_buf(),
            display_path,
            language_skipped: Some("unknown"),
            skipped_reason: None,
            freshness,
            line_count: 0,
            expected_duplicate: false,
            generated: crate::inspect::generated::is_generated_file(&job.project_root, path),
            fragments: Vec::new(),
        }));
    };

    if !is_supported_language(lang) {
        return Ok(Some(FileScan {
            path: path.to_path_buf(),
            display_path,
            language_skipped: Some(language_name(lang)),
            skipped_reason: None,
            freshness,
            line_count: 0,
            expected_duplicate: false,
            generated: crate::inspect::generated::is_generated_file(&job.project_root, path),
            fragments: Vec::new(),
        }));
    }

    let source = match read_source_text(path) {
        Ok(SourceText::Text(source)) => source,
        Ok(skipped @ (SourceText::NotUtf8 | SourceText::TooLarge)) => {
            return Ok(Some(FileScan {
                path: path.to_path_buf(),
                display_path,
                language_skipped: None,
                skipped_reason: Some(if matches!(skipped, SourceText::TooLarge) {
                    super::source_text::TOO_LARGE
                } else {
                    NOT_VALID_UTF8
                }),
                // The hash was taken before this read, maybe of a good text.
                freshness: if matches!(skipped, SourceText::TooLarge) {
                    SourceStamp::unread(None)
                } else {
                    freshness.with_hash(zero_hash())
                },
                line_count: 0,
                expected_duplicate: false,
                generated: if matches!(skipped, SourceText::TooLarge) {
                    false
                } else {
                    crate::inspect::generated::is_generated_file(&job.project_root, path)
                },
                fragments: Vec::new(),
            }));
        }
        Ok(SourceText::Vanished) => return Ok(None),
        Err(error) => return Err(format!("read failed for {}: {error}", path.display())),
    };
    let line_count = source_line_count(&source);
    // The file may have changed since the first hash. A family record must
    // identify the bytes that actually produced its fragments.
    let parsed_hash = crate::cache_freshness::hash_bytes(source.as_bytes());
    let freshness = if parsed_hash == freshness.content_hash {
        freshness
    } else {
        SourceStamp::unproven(parsed_hash)
    };
    let expected_duplicate = source.contains(EXPECTED_DUPLICATE_MARKER);
    let generated =
        crate::inspect::generated::is_generated_file_from_source(&job.project_root, path, &source);
    let tree = parse_source(path, lang, &source)?;
    let mut fragments = Vec::new();
    let mut hash_scratch = Vec::new();
    collect_fragments(
        tree.root_node(),
        &source,
        lang,
        &mut fragments,
        &mut hash_scratch,
        0,
    );
    fragments.sort_by(|left, right| {
        left.start_line
            .cmp(&right.start_line)
            .then(left.end_line.cmp(&right.end_line))
            .then(left.hash.cmp(&right.hash))
    });

    Ok(Some(FileScan {
        path: path.to_path_buf(),
        display_path,
        language_skipped: None,
        skipped_reason: None,
        freshness,
        line_count,
        expected_duplicate,
        generated,
        fragments,
    }))
}

fn parse_source(path: &Path, lang: LangId, source: &str) -> Result<Tree, String> {
    if crate::parser::markdown_too_deep_to_parse(lang, source) {
        return Err(format!(
            "{}: {}",
            path.display(),
            crate::parser::MARKDOWN_TOO_DEEP
        ));
    }
    if path.extension().and_then(|ext| ext.to_str()) == Some("h") {
        return crate::parser::parse_source_with_cached_parser(path, source, lang)
            .map_err(|error| error.to_string());
    }
    DUPLICATES_PARSERS.with(|parsers| {
        let mut parsers = parsers.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(entry) = parsers.entry(lang) {
            let grammar = grammar_for(lang).map_err(|error| error.to_string())?;
            let mut parser = Parser::new();
            parser
                .set_language(&grammar)
                .map_err(|error| format!("grammar init failed for {:?}: {error}", lang))?;
            entry.insert(parser);
        }

        parsers
            .get_mut(&lang)
            .expect("parser inserted for language")
            .parse(source, None)
            .ok_or_else(|| format!("tree-sitter parse returned None for {}", path.display()))
    })
}

fn collect_fragments(
    node: Node<'_>,
    source: &str,
    lang: LangId,
    fragments: &mut Vec<DuplicateFragment>,
    hash_scratch: &mut Vec<blake3::Hash>,
    depth: u32,
) -> NodeDigest {
    let mut cost = node_cost(lang, node.kind());
    // Stop descending past MAX_FRAGMENT_DEPTH to avoid overflowing the bounded
    // inspect worker stack on pathologically deep trees (minified bundles,
    // generated code, long chains). Hash the node as an opaque leaf so the
    // parent digest stays deterministic; we simply do not emit fragments from
    // the truncated subtree.
    if depth >= MAX_FRAGMENT_DEPTH {
        let leaf = leaf_hash_text(node, source);
        return NodeDigest {
            hash: hash_node(node.kind(), &[], Some(leaf)),
            cost,
        };
    }
    let child_start = hash_scratch.len();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_extra() {
            continue;
        }
        let child_digest =
            collect_fragments(child, source, lang, fragments, hash_scratch, depth + 1);
        cost = cost.saturating_add(child_digest.cost);
        hash_scratch.push(child_digest.hash);
    }

    let child_hashes = &hash_scratch[child_start..];
    let leaf_text = if child_hashes.is_empty() {
        Some(leaf_hash_text(node, source))
    } else {
        None
    };
    let hash = hash_node(node.kind(), child_hashes, leaf_text);
    hash_scratch.truncate(child_start);

    if node.is_named() && (LOWER_BOUND..=MAX_COST).contains(&cost) {
        fragments.push(DuplicateFragment {
            hash: hash.to_hex().to_string(),
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
            cost,
        });
    }

    NodeDigest { hash, cost }
}

fn leaf_hash_text<'source>(node: Node<'_>, source: &'source str) -> &'source str {
    match anonymize_leaf(node) {
        AnonymizeAs::Variable => VARIABLE_SENTINEL,
        AnonymizeAs::Field => FIELD_SENTINEL,
        // Anonymous tree-sitter leaves are usually fixed tokens whose kind is
        // their source text. Reuse the kind only after comparing the source
        // bytes, so generated/external zero-width tokens keep the old hash.
        AnonymizeAs::None if !node.is_named() => {
            let source_text = source
                .as_bytes()
                .get(node.start_byte()..node.end_byte())
                .unwrap_or_default();
            if source_text == node.kind().as_bytes() {
                node.kind()
            } else {
                node.utf8_text(source.as_bytes()).unwrap_or("")
            }
        }
        AnonymizeAs::None => node.utf8_text(source.as_bytes()).unwrap_or(""),
    }
}

fn anonymize_leaf(node: Node<'_>) -> AnonymizeAs {
    // Most leaves (punctuation, keywords, literals, type identifiers) are not
    // anonymizable. Avoid parent/field callee checks unless the kind can be
    // anonymized in the first place.
    let anonymize_as = is_anonymizable(node.kind());
    if anonymize_as == AnonymizeAs::None || node.kind() == "type_identifier" {
        return AnonymizeAs::None;
    }
    if is_method_or_callee_name(node) {
        AnonymizeAs::None
    } else {
        anonymize_as
    }
}

fn is_method_or_callee_name(node: Node<'_>) -> bool {
    if is_direct_callee(node) || is_member_call_name(node) {
        return true;
    }

    let Some(parent) = node.parent() else {
        return false;
    };
    matches!(
        parent.kind(),
        "method_definition" | "method_declaration" | "method_signature" | "method_invocation"
    ) && is_name_field(parent, node)
}

fn is_direct_callee(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    matches!(parent.kind(), "call_expression" | "call" | "function_call")
        && is_field_node(parent, "function", node)
}

fn is_member_call_name(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    if !matches!(
        parent.kind(),
        "member_expression" | "field_expression" | "selector_expression" | "attribute"
    ) || !(is_field_node(parent, "property", node)
        || is_field_node(parent, "field", node)
        || is_field_node(parent, "attribute", node))
    {
        return false;
    }

    let Some(grandparent) = parent.parent() else {
        return false;
    };
    matches!(
        grandparent.kind(),
        "call_expression" | "call" | "function_call"
    ) && is_field_node(grandparent, "function", parent)
}

fn is_name_field(parent: Node<'_>, node: Node<'_>) -> bool {
    is_field_node(parent, "name", node)
        || is_field_node(parent, "property", node)
        || is_field_node(parent, "field", node)
}

fn is_field_node(parent: Node<'_>, field_name: &str, node: Node<'_>) -> bool {
    parent
        .child_by_field_name(field_name)
        .is_some_and(|field_node| same_node(field_node, node))
}

fn same_node(left: Node<'_>, right: Node<'_>) -> bool {
    left.kind() == right.kind()
        && left.start_byte() == right.start_byte()
        && left.end_byte() == right.end_byte()
}

fn hash_node(kind: &str, child_hashes: &[blake3::Hash], leaf_text: Option<&str>) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aft-duplicates-v1");
    hash_bytes(&mut hasher, kind.as_bytes());
    hasher.update(&(child_hashes.len() as u64).to_le_bytes());
    for child_hash in child_hashes {
        hasher.update(child_hash.as_bytes());
    }
    match leaf_text {
        Some(text) => {
            hasher.update(&[1]);
            hash_bytes(&mut hasher, text.as_bytes());
        }
        None => {
            hasher.update(&[0]);
        }
    };
    hasher.finalize()
}

fn hash_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn file_scan_to_contribution(scan: &FileScan) -> FileContribution {
    // Tuples retain the full hash and all span/cost facts without four JSON map keys
    // and a separately allocated map node for every fragment.
    let fragments = scan
        .fragments
        .iter()
        .map(|fragment| {
            json!([
                fragment.hash,
                fragment.start_line,
                fragment.end_line,
                fragment.cost
            ])
        })
        .collect::<Vec<_>>();
    let mut contribution = json!({
        "file": scan.display_path,
        "line_count": scan.line_count,
        "expected_duplicate": scan.expected_duplicate,
    });
    contribution["fragments"] = Value::Array(fragments);
    if scan.generated {
        contribution["generated"] = json!(true);
    }
    if let Some(reason) = scan.skipped_reason {
        contribution["skipped_reason"] = json!(reason);
    }
    FileContribution::new(
        InspectCategory::Duplicates,
        scan.path.clone(),
        scan.freshness,
        contribution,
    )
}

#[cfg(test)]
pub(crate) fn aggregate_duplicate_contributions(
    contributions: &[FileContribution],
    languages_skipped: Vec<String>,
) -> serde_json::Value {
    aggregate_duplicate_contributions_with_limit(
        contributions,
        languages_skipped,
        Some(MAX_GROUP_ITEMS),
        &[],
    )
}

pub(crate) fn aggregate_duplicate_contributions_with_limit(
    contributions: &[FileContribution],
    languages_skipped: Vec<String>,
    drill_down_limit: Option<usize>,
    expected_mirrors: &[[String; 2]],
) -> serde_json::Value {
    let parsed = contributions
        .iter()
        .filter_map(|contribution| duplicate_contribution_ref(&contribution.contribution))
        .collect::<Vec<_>>();
    let mut fragment_counts = HashMap::<&str, usize>::new();
    for scan in &parsed {
        for fragment in scan.fragments {
            let fragment = duplicate_fragment_ref(fragment)
                .expect("duplicate contribution fragments were validated while parsing");
            *fragment_counts.entry(fragment.hash).or_default() += 1;
        }
    }

    let mut by_hash = BTreeMap::<String, Vec<FragmentOccurrence>>::new();
    let mut line_counts = BTreeMap::<String, u32>::new();
    let mut marker_files = BTreeSet::<String>::new();
    for scan in &parsed {
        line_counts.insert(scan.file.to_string(), scan.line_count);
        if scan.expected_duplicate {
            marker_files.insert(scan.file.to_string());
        }
        let file = Rc::<str>::from(scan.file);
        let generated = scan.generated
            || crate::inspect::generated::path_has_generated_shape(Path::new(scan.file));
        for fragment in scan.fragments {
            let fragment = duplicate_fragment_ref(fragment)
                .expect("duplicate contribution fragments were validated while parsing");
            if fragment_counts
                .get(fragment.hash)
                .copied()
                .unwrap_or_default()
                < 2
            {
                continue;
            }
            push_occurrence(
                &mut by_hash,
                fragment.hash,
                FragmentOccurrence {
                    file: Rc::clone(&file),
                    start_line: fragment.start_line,
                    end_line: fragment.end_line,
                    cost: fragment.cost,
                    generated,
                },
            );
        }
    }

    let skipped = parsed
        .iter()
        .filter_map(|scan| {
            scan.skipped_reason
                .map(|reason| (scan.file.to_string(), reason.to_string()))
        })
        .collect();
    let mut aggregate = aggregate_duplicate_occurrences(
        by_hash,
        parsed
            .iter()
            .filter(|scan| scan.skipped_reason.is_none())
            .count(),
        line_counts.values().copied().map(u64::from).sum(),
        marker_files,
        languages_skipped,
        drill_down_limit,
        expected_mirrors,
    );
    write_skipped_files(&mut aggregate, skipped, drill_down_limit);
    aggregate
}

fn duplicate_contribution_ref(value: &Value) -> Option<DuplicateContributionRef<'_>> {
    let object = value.as_object()?;
    let fragments = object.get("fragments")?.as_array()?;
    if !fragments
        .iter()
        .all(|fragment| duplicate_fragment_ref(fragment).is_some())
    {
        return None;
    }
    Some(DuplicateContributionRef {
        file: object.get("file")?.as_str()?,
        line_count: optional_u32(object.get("line_count"))?,
        expected_duplicate: optional_bool(object.get("expected_duplicate"))?,
        generated: optional_bool(object.get("generated"))?,
        skipped_reason: object.get("skipped_reason").and_then(Value::as_str),
        fragments,
    })
}

fn duplicate_fragment_ref(value: &Value) -> Option<DuplicateFragmentRef<'_>> {
    if let Some(tuple) = value.as_array() {
        if tuple.len() != 4 {
            return None;
        }
        return Some(DuplicateFragmentRef {
            hash: tuple[0].as_str()?,
            start_line: required_u32(&tuple[1])?,
            end_line: required_u32(&tuple[2])?,
            cost: required_u32(&tuple[3])?,
        });
    }
    let object = value.as_object()?;
    Some(DuplicateFragmentRef {
        hash: object.get("hash")?.as_str()?,
        start_line: required_u32(object.get("start_line")?)?,
        end_line: required_u32(object.get("end_line")?)?,
        cost: required_u32(object.get("cost")?)?,
    })
}

pub(in crate::inspect) fn contribution_is_current(value: &Value) -> bool {
    value.get("line_count").is_some()
        && duplicate_contribution_ref(value)
            .is_some_and(|scan| scan.fragments.iter().all(Value::is_array))
}

fn optional_u32(value: Option<&Value>) -> Option<u32> {
    value.map_or(Some(0), required_u32)
}

fn required_u32(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

fn optional_bool(value: Option<&Value>) -> Option<bool> {
    value.map_or(Some(false), Value::as_bool)
}

#[cfg(test)]
fn aggregate_duplicate_contributions_with_clone_for_test(
    contributions: &[FileContribution],
    languages_skipped: Vec<String>,
    drill_down_limit: Option<usize>,
    expected_mirrors: &[[String; 2]],
) -> Value {
    let parsed = contributions
        .iter()
        .filter_map(|contribution| {
            serde_json::from_value::<DuplicateContribution>(contribution.contribution.clone()).ok()
        })
        .collect::<Vec<_>>();
    let mut by_hash = BTreeMap::<String, Vec<FragmentOccurrence>>::new();
    let mut line_counts = BTreeMap::<String, u32>::new();
    let mut marker_files = BTreeSet::<String>::new();

    for scan in &parsed {
        line_counts.insert(scan.file.clone(), scan.line_count);
        if scan.expected_duplicate {
            marker_files.insert(scan.file.clone());
        }
        let file = Rc::<str>::from(scan.file.as_str());
        for fragment in &scan.fragments {
            push_occurrence(
                &mut by_hash,
                fragment.hash.as_str(),
                FragmentOccurrence {
                    file: Rc::clone(&file),
                    start_line: fragment.start_line,
                    end_line: fragment.end_line,
                    cost: fragment.cost,
                    generated: scan.generated
                        || crate::inspect::generated::path_has_generated_shape(Path::new(
                            &scan.file,
                        )),
                },
            );
        }
    }

    aggregate_duplicate_occurrences(
        by_hash,
        parsed.len(),
        line_counts.values().copied().map(u64::from).sum(),
        marker_files,
        languages_skipped,
        drill_down_limit,
        expected_mirrors,
    )
}

fn aggregate_file_scans(
    file_scans: &[FileScan],
    languages_skipped: Vec<String>,
    expected_mirrors: &[[String; 2]],
) -> serde_json::Value {
    aggregate_file_scans_with_limit(
        file_scans,
        languages_skipped,
        Some(MAX_GROUP_ITEMS),
        expected_mirrors,
    )
}

fn aggregate_file_scans_with_limit(
    file_scans: &[FileScan],
    languages_skipped: Vec<String>,
    drill_down_limit: Option<usize>,
    expected_mirrors: &[[String; 2]],
) -> serde_json::Value {
    let mut by_hash = BTreeMap::<String, Vec<FragmentOccurrence>>::new();
    let mut marker_files = BTreeSet::<String>::new();

    for scan in file_scans {
        if scan.expected_duplicate {
            marker_files.insert(scan.display_path.clone());
        }
        let file = Rc::<str>::from(scan.display_path.as_str());
        for fragment in &scan.fragments {
            push_occurrence(
                &mut by_hash,
                fragment.hash.as_str(),
                FragmentOccurrence {
                    file: Rc::clone(&file),
                    start_line: fragment.start_line,
                    end_line: fragment.end_line,
                    cost: fragment.cost,
                    generated: scan.generated,
                },
            );
        }
    }

    aggregate_duplicate_occurrences(
        by_hash,
        file_scans
            .iter()
            .filter(|scan| scan.skipped_reason.is_none())
            .count(),
        file_scans
            .iter()
            .map(|scan| u64::from(scan.line_count))
            .sum(),
        marker_files,
        languages_skipped,
        drill_down_limit,
        expected_mirrors,
    )
}

fn occurrence_span_lines(occurrence: &FragmentOccurrence) -> u32 {
    occurrence
        .end_line
        .saturating_sub(occurrence.start_line)
        .saturating_add(1)
}

fn push_occurrence(
    by_hash: &mut BTreeMap<String, Vec<FragmentOccurrence>>,
    hash: &str,
    occurrence: FragmentOccurrence,
) {
    if let Some(occurrences) = by_hash.get_mut(hash) {
        occurrences.push(occurrence);
    } else {
        by_hash.insert(hash.to_string(), vec![occurrence]);
    }
}

fn aggregate_duplicate_occurrences(
    by_hash: BTreeMap<String, Vec<FragmentOccurrence>>,
    scanned_files: usize,
    total_analyzed_lines: u64,
    marker_files: BTreeSet<String>,
    languages_skipped: Vec<String>,
    drill_down_limit: Option<usize>,
    expected_mirrors: &[[String; 2]],
) -> serde_json::Value {
    #[cfg(test)]
    GROUPINGS.with(|groupings| groupings.set(groupings.get() + 1));
    // Collapse nested/overlapping duplicate fragments. tree-sitter records a
    // duplicate hash for EVERY named subtree, so one duplicated block emits the
    // outer node PLUS every nested descendant as a separate group — inflating
    // the count by an order of magnitude (e.g. one shared file → dozens of
    // overlapping groups). A duplicate fragment whose every occurrence is
    // spatially enclosed by a LARGER duplicate fragment in the same file is
    // redundant: its duplication is already implied by the enclosing block.
    // Keep only "maximal" groups — those with at least one occurrence that is
    // NOT enclosed by any other duplicate fragment. A group that is sometimes
    // standalone (a shared idiom duplicated widely on its own AND nested inside
    // a larger dup elsewhere) is preserved, because that standalone occurrence
    // is unenclosed.
    let surfaced_hashes = surfaced_duplicate_hashes(&by_hash);

    let expected_mirrors = compile_expected_mirrors(expected_mirrors);
    let mut suppression = SuppressionStats::default();
    let mut excluded = ExcludedTestTally::default();
    let mut groups = by_hash
        .iter()
        .filter(|(hash, occurrences)| {
            occurrences.len() >= 2
                && surfaced_hashes.contains(hash.as_str())
                && occurrences
                    .iter()
                    .all(|occurrence| occurrence_span_lines(occurrence) >= MIN_SPAN_LINES)
        })
        .filter_map(|(_, occurrences)| {
            let mut occurrences = occurrences.clone();
            occurrences.sort_by(|left, right| {
                left.file
                    .cmp(&right.file)
                    .then(left.start_line.cmp(&right.start_line))
                    .then(left.end_line.cmp(&right.end_line))
            });
            let group = occurrences_to_group(&occurrences);
            if expected_mirror_suppresses_group(&group, &expected_mirrors) {
                suppression.mirror_groups += 1;
                return None;
            }
            if marker_suppresses_group(&group, &marker_files) {
                suppression.marker_groups += 1;
                return None;
            }
            // A clone that lives only in test trees (generated fixtures, test
            // helpers copied between suites) is not a product refactoring
            // target. Groups that touch any product file stay in the count.
            let files = group_files(&group);
            if files.iter().all(|file| is_test_tree_file(file)) {
                excluded.record_in_files(files.iter().map(String::as_str));
                return None;
            }
            Some(group)
        })
        .collect::<Vec<_>>();

    groups.sort_by(|left, right| {
        left.generated
            .cmp(&right.generated)
            .then(right.cost.cmp(&left.cost))
            .then(left.sample_file.cmp(&right.sample_file))
            .then(left.sample_start_line.cmp(&right.sample_start_line))
    });

    let groups_count = groups.len();
    let headline_groups = groups
        .iter()
        .filter(|group| !group.generated)
        .collect::<Vec<_>>();
    let generated_groups = groups
        .iter()
        .filter(|group| group.generated)
        .collect::<Vec<_>>();
    let count = headline_groups.len();
    let generated_count = generated_groups.len();
    let duplicate_stats = duplicate_line_stats(&headline_groups);
    let all_duplicate_stats = duplicate_line_stats(&groups.iter().collect::<Vec<_>>());
    let generated_duplicate_stats = duplicate_line_stats(&generated_groups);
    let duplicated_percent =
        duplicate_percent(duplicate_stats.duplicated_lines, total_analyzed_lines);
    let drill_down_capped = drill_down_limit.is_some_and(|limit| groups_count > limit);
    let generated_drill_down_capped = drill_down_limit.is_some_and(|limit| generated_count > limit);
    let generated_items = generated_groups
        .iter()
        .take(drill_down_limit.unwrap_or(usize::MAX))
        .map(|group| (*group).clone())
        .collect::<Vec<_>>();
    let items = match drill_down_limit {
        Some(limit) => groups.into_iter().take(limit).collect::<Vec<_>>(),
        None => groups,
    };

    // Cost-ranked top-N preview for the summary view (groups are already sorted
    // by cost). One `aft_inspect` call surfaces the biggest duplications without
    // a drill-down.
    let top = items
        .iter()
        .take(TOP_PREVIEW_ITEMS)
        .map(duplicate_top_item)
        .collect::<Vec<_>>();
    let generated_top = generated_items
        .iter()
        .take(TOP_PREVIEW_ITEMS)
        .map(duplicate_top_item)
        .collect::<Vec<_>>();

    let mut aggregate = json!({
        "count": count,
        "generated_count": generated_count,
        "total_count": groups_count,
        "total_groups": groups_count,
        "groups_count": groups_count,
        "duplicated_lines": duplicate_stats.duplicated_lines,
        "duplicated_percent": duplicated_percent,
        "duplicated_file_count": duplicate_stats.file_count,
        "generated_duplicated_lines": generated_duplicate_stats.duplicated_lines,
        "generated_duplicated_file_count": generated_duplicate_stats.file_count,
        "total_duplicated_lines": all_duplicate_stats.duplicated_lines,
        "total_duplicated_file_count": all_duplicate_stats.file_count,
        "total_analyzed_lines": total_analyzed_lines,
        "suppressed_groups": suppression.mirror_groups + suppression.marker_groups,
        "mirror_suppressed_groups": suppression.mirror_groups,
        "marker_suppressed_groups": suppression.marker_groups,
        "items": items,
        "top": top,
        "generated_items": generated_items,
        "generated_top": generated_top,
        "drill_down_capped": drill_down_capped,
        "generated_drill_down_capped": generated_drill_down_capped,
        "scanned_files": scanned_files,
        "languages_skipped": languages_skipped,
    });
    excluded.write_into(&mut aggregate);
    aggregate
}

/// Hashes of duplicate fragments that are "maximal" — i.e. have at least one
/// occurrence NOT spatially enclosed by another duplicate fragment in the same
/// file. A fragment whose every occurrence is enclosed by a larger duplicate
/// fragment is collapsed away (its duplication is implied by the enclosing
/// block). tree-sitter node spans nest properly, so within a file a stack of
/// currently-open intervals yields each fragment's enclosing ancestors.
fn surfaced_duplicate_hashes(
    by_hash: &BTreeMap<String, Vec<FragmentOccurrence>>,
) -> BTreeSet<&str> {
    // Per-file intervals, restricted to fragments whose hash is actually
    // duplicated (>= 2 occurrences project-wide). Only such fragments can
    // subsume — and only such fragments are eligible to surface.
    let mut by_file: BTreeMap<&str, Vec<(u32, u32, &str)>> = BTreeMap::new();
    for (hash, occurrences) in by_hash {
        if occurrences.len() < 2 {
            continue;
        }
        for occ in occurrences {
            by_file.entry(occ.file.as_ref()).or_default().push((
                occ.start_line,
                occ.end_line,
                hash.as_str(),
            ));
        }
    }

    let mut surfaced = BTreeSet::new();
    for intervals in by_file.values_mut() {
        // Enclosing-first: a parent (smaller start, then larger end) precedes
        // its descendants. Equal spans (a wrapper node and its sole child) sort
        // adjacently; the first surfaces and the rest are treated as enclosed,
        // collapsing the pair to one region.
        intervals.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        let mut open: Vec<(u32, u32)> = Vec::new();
        for &(start, end, hash) in intervals.iter() {
            while let Some(&(_, top_end)) = open.last() {
                if top_end < start {
                    open.pop();
                } else {
                    break;
                }
            }
            // Unenclosed by any larger duplicate fragment in this file → this
            // occurrence is maximal here, so the group surfaces.
            if open.is_empty() {
                surfaced.insert(hash);
            }
            open.push((start, end));
        }
    }

    surfaced
}

fn skipped_languages_from_file_scans(file_scans: &[FileScan]) -> Vec<String> {
    file_scans
        .iter()
        .filter_map(|scan| scan.language_skipped)
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn duplicate_top_item(group: &DuplicateGroup) -> Value {
    let mut item = json!({
        "files": group.files,
        "cost": group.cost,
        "duplicated_lines": group.duplicated_lines,
    });
    if group.generated {
        item["generated"] = json!(true);
    }
    item
}

fn occurrences_to_group(occurrences: &[FragmentOccurrence]) -> DuplicateGroup {
    let sample = &occurrences[0];
    DuplicateGroup {
        files: occurrences
            .iter()
            .map(|occurrence| {
                format!(
                    "{}:{}-{}",
                    occurrence.file.as_ref(),
                    occurrence.start_line,
                    occurrence.end_line
                )
            })
            .collect(),
        cost: sample.cost,
        duplicated_lines: occurrences.iter().map(occurrence_line_count).sum(),
        sample_file: sample.file.to_string(),
        sample_start_line: sample.start_line,
        sample_end_line: sample.end_line,
        generated: occurrences.iter().all(|occurrence| occurrence.generated),
    }
}

#[derive(Debug, Default)]
struct DuplicateLineStats {
    duplicated_lines: u64,
    file_count: usize,
}

fn duplicate_line_stats(groups: &[&DuplicateGroup]) -> DuplicateLineStats {
    let mut by_file = BTreeMap::<String, Vec<(u32, u32)>>::new();
    for group in groups {
        for occurrence in &group.files {
            let Some((file, start, end)) = parse_duplicate_occurrence(occurrence) else {
                continue;
            };
            by_file
                .entry(file.to_string())
                .or_default()
                .push((start, end));
        }
    }

    let file_count = by_file.len();
    let duplicated_lines = by_file
        .values_mut()
        .map(|intervals| merged_interval_line_count(intervals))
        .sum();

    DuplicateLineStats {
        duplicated_lines,
        file_count,
    }
}

fn merged_interval_line_count(intervals: &mut [(u32, u32)]) -> u64 {
    if intervals.is_empty() {
        return 0;
    }

    intervals.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    let mut total = 0u64;
    let (mut current_start, mut current_end) = intervals[0];
    for &(start, end) in &intervals[1..] {
        if start <= current_end.saturating_add(1) {
            current_end = current_end.max(end);
        } else {
            total += inclusive_line_count(current_start, current_end);
            current_start = start;
            current_end = end;
        }
    }
    total + inclusive_line_count(current_start, current_end)
}

fn inclusive_line_count(start_line: u32, end_line: u32) -> u64 {
    u64::from(end_line.saturating_sub(start_line).saturating_add(1))
}

fn occurrence_line_count(occurrence: &FragmentOccurrence) -> u32 {
    occurrence
        .end_line
        .saturating_sub(occurrence.start_line)
        .saturating_add(1)
}

fn parse_duplicate_occurrence(value: &str) -> Option<(&str, u32, u32)> {
    let (file, range) = value.rsplit_once(':')?;
    let (start, end) = range.split_once('-')?;
    if !start.chars().all(|char| char.is_ascii_digit())
        || !end.chars().all(|char| char.is_ascii_digit())
    {
        return None;
    }

    Some((file, start.parse().ok()?, end.parse().ok()?))
}

fn duplicate_percent(duplicated_lines: u64, total_analyzed_lines: u64) -> f64 {
    if total_analyzed_lines == 0 {
        0.0
    } else {
        (duplicated_lines as f64 * 100.0) / total_analyzed_lines as f64
    }
}

fn source_line_count(source: &str) -> u32 {
    source.lines().count().try_into().unwrap_or(u32::MAX)
}

fn compile_expected_mirrors(expected_mirrors: &[[String; 2]]) -> Vec<ExpectedMirrorPair> {
    expected_mirrors
        .iter()
        .filter_map(|[left, right]| {
            Some(ExpectedMirrorPair {
                left: compile_single_glob(left)?,
                right: compile_single_glob(right)?,
            })
        })
        .collect()
}

fn compile_single_glob(pattern: &str) -> Option<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    builder.add(Glob::new(pattern).ok()?);
    builder.build().ok()
}

fn expected_mirror_suppresses_group(
    group: &DuplicateGroup,
    expected_mirrors: &[ExpectedMirrorPair],
) -> bool {
    if expected_mirrors.is_empty() {
        return false;
    }
    let files = group_files(group);
    expected_mirrors.iter().any(|pair| {
        let mut has_left = false;
        let mut has_right = false;
        for file in &files {
            let left = pair.left.is_match(file.as_str());
            let right = pair.right.is_match(file.as_str());
            if !left && !right {
                return false;
            }
            has_left |= left;
            has_right |= right;
        }
        has_left && has_right
    })
}

fn marker_suppresses_group(group: &DuplicateGroup, marker_files: &BTreeSet<String>) -> bool {
    !marker_files.is_empty()
        && group_files(group)
            .iter()
            .any(|file| marker_files.contains(file.as_str()))
}

fn group_files(group: &DuplicateGroup) -> BTreeSet<String> {
    group
        .files
        .iter()
        .map(|occurrence| display_file_from_occurrence(occurrence).to_string())
        .collect()
}

fn display_file_from_occurrence(value: &str) -> &str {
    parse_duplicate_occurrence(value)
        .map(|(file, _, _)| file)
        .unwrap_or(value)
}

fn display_path(project_root: &Path, path: &Path) -> String {
    path.strip_prefix(project_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn is_supported_language(lang: LangId) -> bool {
    !matches!(
        lang,
        LangId::Bash
            | LangId::Html
            | LangId::Json
            | LangId::Scala
            | LangId::Solidity
            | LangId::Scss
            | LangId::Vue
            | LangId::Markdown
            | LangId::Java
            | LangId::Ruby
            | LangId::Kotlin
            | LangId::Swift
            | LangId::Php
            | LangId::Lua
            | LangId::Perl
            | LangId::Pascal
            | LangId::R
            | LangId::Groovy
            | LangId::ObjC
            | LangId::Nix
            | LangId::SystemVerilog
    )
}
fn language_name(lang: LangId) -> &'static str {
    match lang {
        LangId::TypeScript => "typescript",
        LangId::Tsx => "tsx",
        LangId::JavaScript => "javascript",
        LangId::Python => "python",
        LangId::Rust => "rust",
        LangId::Go => "go",
        LangId::C => "c",
        LangId::Cpp => "cpp",
        LangId::Cuda => "cuda",
        LangId::Metal => "metal",
        LangId::Zig => "zig",
        LangId::CSharp => "csharp",
        LangId::Bash => "bash",
        LangId::Html => "html",
        LangId::Markdown => "markdown",
        LangId::Yaml => "yaml",
        LangId::Solidity => "solidity",
        LangId::Scss => "scss",
        LangId::Vue => "vue",
        LangId::Json => "json",
        LangId::Scala => "scala",
        LangId::Java => "java",
        LangId::Ruby => "ruby",
        LangId::Kotlin => "kotlin",
        LangId::Swift => "swift",
        LangId::Php => "php",
        LangId::Lua => "lua",
        LangId::Luau => "luau",
        LangId::SystemVerilog => "systemverilog",
        LangId::Hlsl => "hlsl",
        LangId::Perl => "perl",
        LangId::Pascal => "pascal",
        LangId::R => "r",
        LangId::Groovy => "groovy",
        LangId::ObjC => "objc",
        LangId::Toml => "toml",
        LangId::Nix => "nix",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_changed_around_its_read_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "pub fn good() {}\n").unwrap();
        let job = InspectJob {
            job_id: 1,
            key: crate::inspect::JobKey::for_project_category(InspectCategory::Duplicates),
            category: InspectCategory::Duplicates,
            scope_files: vec![path.clone()],
            project_root: dir.path().to_path_buf(),
            inspect_dir: dir.path().join("inspect"),
            config: Default::default(),
            symbol_cache: std::sync::Arc::new(std::sync::RwLock::new(
                crate::parser::SymbolCache::new(),
            )),
            inspect_writer: true,
            callgraph_writer: true,
            callgraph_snapshot: None,
        };
        let scan_is_stale = |skipped| {
            let scan = scan_file(&job, &path).unwrap().unwrap();
            assert_eq!(scan.skipped_reason.is_some(), skipped);
            assert_eq!(
                crate::inspect::verify_contribution_file(&path, &scan.freshness),
                crate::inspect::ContributionFreshness::Stale
            );
        };
        let oversized = vec![b'x'; super::super::source_text::MAX_SOURCE_BYTES as usize + 1];
        for broken in [oversized, vec![0xff]] {
            super::super::source_text::break_during_next_read(&path, broken);
            scan_is_stale(true);
        }
        super::super::source_text::replace_after_next_read(&path, "// edited\n");
        scan_is_stale(false);
    }

    #[test]
    fn nix_is_excluded_from_duplicate_scanning() {
        assert!(!super::is_supported_language(crate::parser::LangId::Nix));
    }

    use super::*;
    use serde_json::json;

    fn freshness() -> SourceStamp {
        SourceStamp::unproven(blake3::hash(b""))
    }

    /// Build a duplicates FileContribution from (start, end, cost, hash) fragments.
    fn contribution(file: &str, fragments: &[(u32, u32, u32, &str)]) -> FileContribution {
        contribution_with_generated(file, 100, false, false, fragments)
    }

    fn contribution_with_options(
        file: &str,
        line_count: u32,
        expected_duplicate: bool,
        fragments: &[(u32, u32, u32, &str)],
    ) -> FileContribution {
        contribution_with_generated(file, line_count, expected_duplicate, false, fragments)
    }

    fn contribution_with_generated(
        file: &str,
        line_count: u32,
        expected_duplicate: bool,
        generated: bool,
        fragments: &[(u32, u32, u32, &str)],
    ) -> FileContribution {
        let frag_json = fragments
            .iter()
            .map(|(start, end, cost, hash)| {
                json!({
                    "hash": hash,
                    "start_line": start,
                    "end_line": end,
                    "cost": cost,
                })
            })
            .collect::<Vec<_>>();
        let mut contribution = json!({
            "file": file,
            "line_count": line_count,
            "expected_duplicate": expected_duplicate,
            "fragments": frag_json,
        });
        if generated {
            contribution["generated"] = json!(true);
        }
        FileContribution::new(InspectCategory::Duplicates, file, freshness(), contribution)
    }

    fn group_count(aggregate: &serde_json::Value) -> u64 {
        aggregate["count"].as_u64().unwrap()
    }

    #[test]
    fn compact_duplicate_records_bound_fragment_allocations() {
        let scan = FileScan {
            path: PathBuf::from("src/example.rs"),
            display_path: "src/example.rs".into(),
            language_skipped: None,
            skipped_reason: None,
            freshness: freshness(),
            line_count: 100,
            expected_duplicate: false,
            generated: false,
            fragments: (0usize..1_000)
                .map(|index| DuplicateFragment {
                    hash: blake3::hash(&index.to_le_bytes()).to_hex().to_string(),
                    start_line: 1,
                    end_line: 20,
                    cost: 100,
                })
                .collect(),
        };
        let (_, allocations) = crate::test_allocations::count(|| file_scan_to_contribution(&scan));
        println!("fragment serialization allocations={allocations} for 1000 fragments");
        assert!(
            allocations < 3_100,
            "compact fragment serialization allocated {allocations} times"
        );
        let contributions = vec![file_scan_to_contribution(&scan)];
        assert_eq!(
            aggregate_file_scans_with_limit(&[scan], vec![], None, &[]),
            aggregate_duplicate_contributions_with_limit(&contributions, vec![], None, &[]),
        );
    }

    #[test]
    fn compact_duplicate_records_preserve_groups_order_and_text() {
        let scans = ["src/a.rs", "src/b.rs", "src/generated/c.rs"].map(|file| FileScan {
            path: PathBuf::from(file),
            display_path: file.into(),
            language_skipped: None,
            skipped_reason: None,
            freshness: freshness(),
            line_count: 100,
            expected_duplicate: false,
            generated: false,
            fragments: vec![
                DuplicateFragment {
                    hash: "outer".into(),
                    start_line: 1,
                    end_line: 40,
                    cost: 400,
                },
                DuplicateFragment {
                    hash: "inner".into(),
                    start_line: 10,
                    end_line: 30,
                    cost: 200,
                },
                DuplicateFragment {
                    hash: "sibling".into(),
                    start_line: 50,
                    end_line: 70,
                    cost: 200,
                },
            ],
        });
        let contributions = scans
            .iter()
            .map(file_scan_to_contribution)
            .collect::<Vec<_>>();
        for limit in [None, Some(1), Some(100)] {
            for mirrors in [vec![], vec![["src/a.rs".into(), "src/b.rs".into()]]] {
                let expected = aggregate_file_scans_with_limit(&scans, vec![], limit, &mirrors);
                let actual = aggregate_duplicate_contributions_with_limit(
                    &contributions,
                    vec![],
                    limit,
                    &mirrors,
                );
                assert!(actual["total_groups"].as_u64().unwrap() > 0);
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
            }
        }
    }

    fn unique_fragment_contributions(fragment_count: usize) -> Vec<FileContribution> {
        let fragments = (0..fragment_count)
            .map(|index| {
                json!({
                    "hash": format!("unique-{index}"),
                    "start_line": index as u32 + 1,
                    "end_line": index as u32 + 10,
                    "cost": 100,
                })
            })
            .collect::<Vec<_>>();
        vec![FileContribution::new(
            InspectCategory::Duplicates,
            "src/unique.ts",
            freshness(),
            json!({
                "file": "src/unique.ts",
                "line_count": 2_000,
                "expected_duplicate": false,
                "fragments": fragments,
            }),
        )]
    }

    #[test]
    fn borrowed_rollup_is_byte_identical_to_clone_rollup() {
        let contributions = vec![
            contribution(
                "src/a.ts",
                &[
                    (1, 20, 900, "shared"),
                    (30, 39, 200, "kept"),
                    (50, 60, 100, "single"),
                ],
            ),
            contribution("src/b.ts", &[(2, 21, 900, "shared"), (40, 49, 200, "kept")]),
            contribution_with_generated("gen/a.ts", 80, false, true, &[(1, 12, 700, "gen")]),
            contribution_with_generated("gen/b.ts", 80, false, true, &[(3, 14, 700, "gen")]),
            contribution("plugin/mirror.ts", &[(5, 16, 500, "mirror")]),
            contribution("pi-plugin/mirror.ts", &[(5, 16, 500, "mirror")]),
            contribution_with_options("src/marked.ts", 60, true, &[(10, 22, 300, "marked")]),
            contribution("src/plain.ts", &[(10, 22, 300, "marked")]),
        ];
        let expected_mirrors = vec![["plugin/**".to_string(), "pi-plugin/**".to_string()]];

        let before = aggregate_duplicate_contributions_with_clone_for_test(
            &contributions,
            vec!["markdown".to_string()],
            Some(3),
            &expected_mirrors,
        );
        let after = aggregate_duplicate_contributions_with_limit(
            &contributions,
            vec!["markdown".to_string()],
            Some(3),
            &expected_mirrors,
        );

        assert_eq!(
            serde_json::to_vec(&after).expect("serialize borrowed rollup"),
            serde_json::to_vec(&before).expect("serialize clone rollup")
        );
    }

    #[test]
    fn borrowed_rollup_allocations_do_not_scale_with_discarded_fragments() {
        let small = unique_fragment_contributions(8);
        let large = unique_fragment_contributions(1_024);
        let (_, small_allocations) = crate::test_allocations::count(|| {
            aggregate_duplicate_contributions_with_limit(&small, Vec::new(), Some(20), &[])
        });
        let (after, large_allocations) = crate::test_allocations::count(|| {
            aggregate_duplicate_contributions_with_limit(&large, Vec::new(), Some(20), &[])
        });
        let (before, clone_allocations) = crate::test_allocations::count(|| {
            aggregate_duplicate_contributions_with_clone_for_test(&large, Vec::new(), Some(20), &[])
        });

        assert_eq!(
            serde_json::to_vec(&after).expect("serialize borrowed rollup"),
            serde_json::to_vec(&before).expect("serialize clone rollup")
        );
        assert!(
            large_allocations <= small_allocations + 24,
            "discarded fragments added too many allocations: small={small_allocations}, large={large_allocations}"
        );
        assert!(
            clone_allocations > large_allocations + 2 * 1_024,
            "allocation seam is vacuous: clone={clone_allocations}, borrowed={large_allocations}"
        );
        eprintln!(
            "duplicates rollup allocations for 1,024 discarded fragments: clone={clone_allocations}, borrowed={large_allocations}"
        );
    }

    #[test]
    fn capped_duplicate_rollup_avoids_cloning_discarded_groups() {
        let mut by_hash = BTreeMap::new();
        for i in 0..1_000 {
            let start = i * 20 + 1;
            by_hash.insert(
                format!("hash-{i}"),
                ["src/a.ts", "src/b.ts"]
                    .into_iter()
                    .map(|file| FragmentOccurrence {
                        file: Rc::from(file),
                        start_line: start,
                        end_line: start + 11,
                        cost: 100,
                        generated: false,
                    })
                    .collect(),
            );
        }
        let aggregate = |hashes, limit| {
            aggregate_duplicate_occurrences(hashes, 2, 40_000, BTreeSet::new(), vec![], limit, &[])
        };
        let full = aggregate(by_hash.clone(), None);
        ROLLUP_CLONED_STRING_BYTES.with(|bytes| bytes.set(0));
        let capped = aggregate(by_hash, Some(2));
        assert_eq!(full["total_groups"], capped["total_groups"]);
        assert_eq!(full["duplicated_lines"], capped["duplicated_lines"]);
        assert_eq!(
            &full["items"].as_array().unwrap()[..2],
            &capped["items"].as_array().unwrap()[..2]
        );
        let baseline_cloned_bytes: usize = full["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|group| {
                group["sample_file"].as_str().unwrap().len()
                    + group["files"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|file| file.as_str().unwrap().len())
                        .sum::<usize>()
            })
            .sum();
        let capped_cloned_bytes = ROLLUP_CLONED_STRING_BYTES.with(|bytes| bytes.get());
        assert_eq!(
            capped_cloned_bytes, 0,
            "headline items must be moved without cloning"
        );
        assert!(baseline_cloned_bytes > 20_000);
        eprintln!("rollup headline cloned string bytes: baseline {baseline_cloned_bytes}, capped {capped_cloned_bytes}");
    }

    #[test]
    fn generated_duplicate_groups_sort_below_headline_and_keep_totals() {
        let aggregate = aggregate_duplicate_contributions_with_limit(
            &[
                contribution("src/a.ts", &[(1, 10, 10, "hand")]),
                contribution("src/b.ts", &[(1, 10, 10, "hand")]),
                contribution_with_generated("gen/a.ts", 100, false, true, &[(1, 12, 100, "gen")]),
                contribution_with_generated("gen/b.ts", 100, false, true, &[(1, 12, 100, "gen")]),
            ],
            Vec::new(),
            None,
            &[],
        );

        assert_eq!(aggregate["count"], 1, "{aggregate:#}");
        assert_eq!(aggregate["generated_count"], 1, "{aggregate:#}");
        assert_eq!(aggregate["total_groups"], 2, "{aggregate:#}");
        assert_eq!(aggregate["total_count"], 2, "{aggregate:#}");
        let items = aggregate["items"].as_array().expect("items");
        assert_eq!(items[0]["files"][0], "src/a.ts:1-10", "{items:#?}");
        assert_eq!(items[1]["generated"], true, "{items:#?}");
        assert_eq!(aggregate["top"][0]["files"][0], "src/a.ts:1-10");
        assert_eq!(aggregate["generated_top"][0]["files"][0], "gen/a.ts:1-12");
    }

    #[test]
    fn duplicate_groups_only_in_test_trees_are_excluded_from_the_count() {
        let aggregate = aggregate_duplicate_contributions_with_limit(
            &[
                contribution("src/a.ts", &[(1, 10, 10, "hand")]),
                contribution("src/b.ts", &[(1, 10, 10, "hand")]),
                contribution(
                    "tests/docker/scenarios/edit/fixture/bulk/bulk.ts",
                    &[(1, 141, 700, "bulk")],
                ),
                contribution(
                    "tests/docker/scenarios/grep/fixture/bulk/bulk.ts",
                    &[(1, 141, 700, "bulk")],
                ),
                // A clone between a product file and a test keeps counting:
                // the product side is still a refactoring target.
                contribution("src/c.ts", &[(1, 12, 20, "mixed")]),
                contribution("src/c.test.ts", &[(1, 12, 20, "mixed")]),
            ],
            Vec::new(),
            None,
            &[],
        );

        assert_eq!(aggregate["count"], 2, "{aggregate:#}");
        assert_eq!(aggregate["total_groups"], 2, "{aggregate:#}");
        assert_eq!(aggregate["excluded_test_count"], 1, "{aggregate:#}");
        assert_eq!(aggregate["excluded_test_files"], 2, "{aggregate:#}");
        let items = aggregate["items"].as_array().expect("items");
        assert!(
            items.iter().all(|group| !group["sample_file"]
                .as_str()
                .unwrap_or_default()
                .contains("fixture")),
            "{items:#?}"
        );
    }

    #[test]
    fn reported_duplicate_groups_require_each_occurrence_to_span_ten_lines() {
        let short = aggregate_duplicate_contributions(
            &[
                contribution("src/a.ts", &[(1, 9, 200, "dense-call-chain")]),
                contribution("src/b.ts", &[(1, 9, 200, "dense-call-chain")]),
            ],
            Vec::new(),
        );
        assert_eq!(short["total_groups"], 0, "aggregate: {short:#}");

        let long = aggregate_duplicate_contributions(
            &[
                contribution("src/a.ts", &[(1, 10, 200, "dense-call-chain")]),
                contribution("src/b.ts", &[(1, 10, 200, "dense-call-chain")]),
            ],
            Vec::new(),
        );
        assert_eq!(long["total_groups"], 1, "aggregate: {long:#}");
    }

    #[test]
    fn nested_fragments_of_one_duplicated_block_collapse_to_one_group() {
        // A duplicated block (hash "block", lines 1-20) whose nested child
        // (hash "child", lines 3-8) is ALSO duplicated across the same files.
        // Without collapse this is 2 groups; the child is enclosed by the block
        // in every occurrence, so it must collapse to 1 maximal group.
        let contributions = vec![
            contribution("src/a.ts", &[(1, 20, 1000, "block"), (3, 8, 400, "child")]),
            contribution("src/b.ts", &[(1, 20, 1000, "block"), (3, 8, 400, "child")]),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());
        assert_eq!(group_count(&aggregate), 1, "aggregate: {aggregate:#}");
        assert_eq!(aggregate["items"][0]["cost"], 1000);
    }

    #[test]
    fn widely_duplicated_idiom_survives_even_when_nested_elsewhere() {
        // "idiom" is nested inside "block" in a.ts/b.ts, BUT also appears
        // standalone (unenclosed) in c.ts/d.ts. Its standalone occurrences are
        // maximal, so the idiom group must be preserved alongside the block.
        let contributions = vec![
            contribution("src/a.ts", &[(1, 20, 1000, "block"), (3, 12, 400, "idiom")]),
            contribution("src/b.ts", &[(1, 20, 1000, "block"), (3, 12, 400, "idiom")]),
            contribution("src/c.ts", &[(40, 49, 400, "idiom")]),
            contribution("src/d.ts", &[(70, 79, 400, "idiom")]),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());
        assert_eq!(group_count(&aggregate), 2, "aggregate: {aggregate:#}");
    }

    #[test]
    fn disjoint_sibling_duplications_are_both_kept() {
        // Two unrelated duplicated blocks, side by side (no enclosure). Both
        // are maximal → both kept.
        let contributions = vec![
            contribution("src/a.ts", &[(1, 10, 300, "alpha"), (20, 30, 300, "beta")]),
            contribution("src/b.ts", &[(1, 10, 300, "alpha"), (20, 30, 300, "beta")]),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());
        assert_eq!(group_count(&aggregate), 2, "aggregate: {aggregate:#}");
    }

    #[test]
    fn non_duplicated_fragment_does_not_subsume() {
        // The enclosing "block" appears only once (NOT duplicated), so it must
        // not subsume the genuinely-duplicated nested "child". The child is the
        // only real duplication and must surface.
        let contributions = vec![
            contribution(
                "src/a.ts",
                &[(1, 20, 1000, "uniqueA"), (3, 12, 400, "child")],
            ),
            contribution(
                "src/b.ts",
                &[(1, 20, 1000, "uniqueB"), (3, 12, 400, "child")],
            ),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());
        assert_eq!(group_count(&aggregate), 1, "aggregate: {aggregate:#}");
        // The surfaced group is the child, not either unique block.
        assert_eq!(aggregate["items"][0]["cost"], 400);
    }

    #[test]
    fn framing_counts_unique_duplicated_lines_against_analyzed_lines() {
        let contributions = vec![
            contribution_with_options("src/a.ts", 20, false, &[(2, 11, 300, "block")]),
            contribution_with_options("src/b.ts", 20, false, &[(6, 15, 300, "block")]),
            contribution_with_options("src/c.ts", 10, false, &[]),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());

        assert_eq!(aggregate["duplicated_lines"], 20);
        assert_eq!(aggregate["total_analyzed_lines"], 50);
        assert_eq!(aggregate["duplicated_percent"].as_f64(), Some(40.0));
        assert_eq!(aggregate["duplicated_file_count"], 2);
        assert_eq!(aggregate["total_groups"], 1);
    }

    #[test]
    fn expected_mirrors_suppress_only_groups_fully_straddling_pair() {
        let contributions = vec![
            contribution("plugin/a.ts", &[(1, 10, 300, "mirror")]),
            contribution("pi-plugin/a.ts", &[(1, 10, 300, "mirror")]),
            contribution("plugin/b.ts", &[(10, 19, 400, "within-left")]),
            contribution("plugin/c.ts", &[(10, 19, 400, "within-left")]),
            contribution("plugin/d.ts", &[(20, 29, 500, "has-neither")]),
            contribution("pi-plugin/d.ts", &[(20, 29, 500, "has-neither")]),
            contribution("other/d.ts", &[(20, 29, 500, "has-neither")]),
        ];
        let expected_mirrors = vec![["plugin/**".to_string(), "pi-plugin/**".to_string()]];

        let aggregate = aggregate_duplicate_contributions_with_limit(
            &contributions,
            Vec::new(),
            None,
            &expected_mirrors,
        );

        assert_eq!(aggregate["total_groups"], 2, "aggregate: {aggregate:#}");
        assert_eq!(aggregate["mirror_suppressed_groups"], 1);
        assert!(aggregate["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file.as_str().unwrap().starts_with("plugin/b.ts:"))));
        assert!(aggregate["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file.as_str().unwrap().starts_with("other/d.ts:"))));
    }

    #[test]
    fn expected_duplicate_marker_suppresses_groups_in_marked_files() {
        let contributions = vec![
            contribution_with_options("src/marked.ts", 20, true, &[(1, 10, 300, "block")]),
            contribution_with_options("src/plain.ts", 20, false, &[(1, 10, 300, "block")]),
        ];

        let aggregate = aggregate_duplicate_contributions(&contributions, Vec::new());

        assert_eq!(aggregate["total_groups"], 0, "aggregate: {aggregate:#}");
        assert_eq!(aggregate["marker_suppressed_groups"], 1);
        assert_eq!(aggregate["suppressed_groups"], 1);
    }

    #[test]
    fn deeply_nested_tree_does_not_overflow_stack() {
        // Regression for the inspect-thread stack overflow / SIGABRT: a
        // pathologically deep expression (here ~6000 nested parentheses, far
        // past MAX_FRAGMENT_DEPTH) must not recurse unbounded. Before the depth
        // guard this overflowed the bounded inspect worker stack and aborted the
        // whole process. We run it on the current (main) thread, which has a
        // larger stack than rayon workers, but the guard is what makes it safe
        // on the bounded pool. Reaching the assert at all proves no overflow.
        let depth = 6_000usize;
        let mut source = String::with_capacity(depth * 2 + 32);
        source.push_str("const x = ");
        for _ in 0..depth {
            source.push('(');
        }
        source.push('1');
        for _ in 0..depth {
            source.push(')');
        }
        source.push_str(";\n");

        let lang = LangId::TypeScript;
        let tree = parse_source(Path::new("deep.ts"), lang, &source).expect("parse deep source");
        let mut fragments = Vec::new();
        // Must return instead of overflowing. Run in a bounded-stack thread to
        // mirror the inspect pool and prove the guard (not just a big stack)
        // is doing the work.
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let mut hash_scratch = Vec::new();
                collect_fragments(
                    tree.root_node(),
                    &source,
                    lang,
                    &mut fragments,
                    &mut hash_scratch,
                    0,
                );
            })
            .expect("spawn bounded-stack worker")
            .join()
            .expect("deep-tree scan must not overflow the bounded stack");
    }
}
