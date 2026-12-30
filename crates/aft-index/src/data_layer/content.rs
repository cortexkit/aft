//! Content records from AFT's extractors.
//!
//! The data layer stores what parsing one content yields as a
//! [`ContentRecord`]. AFT's extractor still produces the call-graph parse
//! output it always has; this module chooses a file's language and converts
//! that output to and from the stored record without losing a field.

use std::path::Path;

use aft_store::content::{
    Body, CallSite, ContentRecord, FieldFact, Import, MethodFact, OutlineSymbol, PythonBinding,
    RecordBody, RefKind, Reference, ReturnFact, Surface, Symbol, TypeFact,
};
use tree_sitter::Tree;

use crate::callgraph::python::CallBinding;
use crate::callgraph_store::join::dispatch::{
    DispatchFacts, FieldHint, MethodHint, ReturnHint, SiteHint, TypeHint,
};
use crate::callgraph_store::join::{
    self, BlobImport, BlobRef, BlobRefKind, BlobSymbol, CallgraphBlob, ConfigBlob,
    ManifestJoinError, ParseBlob,
};
use crate::error::AftError;
use crate::parser::todo_markers::{self as todos, TodoLanguage};
use crate::parser::LangId;

/// The version of the extractor whose output the records hold. Records
/// carry it, so output from another version is extracted again. Stored
/// resolutions are keyed by their records, so a new version resolves every
/// file again too, which is also how a change to what resolutions record
/// reaches stored ones. It is the call-graph producer's version with the
/// data layer's own suffix, which counts the changes since that producer
/// version: 1 added the file's outline; 2 added the names inside Rust
/// macros that could not be parsed; 3 added the method-call sites of `self`
/// calls between the functions a `macro_rules!` template defines; 4 dropped
/// the dynamic sites of JavaScript and TypeScript computed member calls
/// whose member is a string literal; 5 added C++ member functions and the
/// sites of C++ member calls whose receiver's type is declared; 6 added each
/// symbol's entry facts (where a program starts, its entry attribute),
/// which `trace_to` and `impact` label roots with; 7 marked Go `func init()`
/// as a program start, made a Rust resolution record each workspace crate
/// name it looked up rather than only the whole crate map, and made a
/// resolution record each config file it found by its path rather than one
/// key for every config file; 8 stopped parsing minified bundles, and made
/// a JavaScript workspace package lookup record the looked-up name's key
/// rather than every member's manifest; 9 stored each file's call-graph
/// slice as a record with its fragment, so publications written before it
/// are built again with those records; 10 added the facts dead-code
/// analysis reads from the syntax tree, so an analysis never parses a file
/// again; 11 stopped recording a method-call site for a Python call through
/// a dotted module import (`import pkg.mod` then `pkg.mod.f()`), whose
/// unresolved site replaced the call's resolved module binding; 12 added
/// each file's TODO markers, and records holding only the markers of the
/// files whose comments are counted but which the call graph does not parse
/// (see [`MARKERS_PREFIX`]), so counting TODOs never parses a file; 14
/// named, in a configuration file's language, the grammar its TODO comments
/// are read in (see [`CONFIG`]), so two configuration files with the same
/// bytes and different names have different records; it also retained the
/// contained type of proven standard-library smart-pointer fields (for example,
/// `Runner` in `Arc<Runner>`), so calls can resolve to that type's methods;
/// 15 stores each distinct method-call answer once in each file's slice of
/// the call graph.
/// 25 adds Rust constants, statics, and type aliases to the outline table.
/// The TypeScript extractor marks only exported declarations and records each
/// exported destructuring binding as a symbol. 26 adds Rust `macro_rules!`
/// definitions to the outline table. For call resolution, it also records
/// Rust module scope and types that macro invocations declare without
/// substituting arguments into the type names. 27 adds JavaScript and
/// TypeScript class fields initialized with functions or function-wrapping
/// calls to the outline table.
pub const EXTRACTOR_VERSION: &str = "ruled-callgraph-v15-callback-ownership+record-27";

/// The version of what a resolution stores, apart from the records it is made
/// from. A checkout's state names it with its call graph, so a graph of
/// another version is built again from the records, which stay as they are:
/// text and meaning are not touched. 2 stores the rows of the methods a file
/// declares, and in place of the methods an unknown receiver keeps alive
/// their name. 3 binds a JavaScript or TypeScript import to the file the
/// module resolver prefers when several files share its stem, such as
/// `user.service.ts` over `user.service.js`. 4 applies TypeScript's suffix
/// substitution order when the importer writes a JavaScript extension.
const RESOLUTION_VERSION: u32 = 4;

/// The language of a resolver configuration file the call graph reads raw,
/// or the start of it. A configuration record also holds the TODO markers
/// of the file's comments, read in the grammar the file's name calls for
/// (TOML for `Cargo.toml`, YAML for `pnpm-workspace.yaml`), so its language
/// names that grammar after a `-` (`config-toml`): a record's key is its
/// content, language and extractor version, and two files with the same
/// bytes whose comments are read in different grammars must not share one.
pub const CONFIG: &str = "config";
pub(super) const CSHARP_PROJECT_CONFIG: &str = "config-csproj";

/// Whether `language` (as [`language_for`] chose it) is a configuration
/// file's (see [`CONFIG`]).
#[must_use]
pub fn is_config_language(language: &str) -> bool {
    language
        .strip_prefix(CONFIG)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// The language of the configuration file at `path`: [`CONFIG`], followed
/// by the grammar its TODO comments are read in, if they are.
fn config_language(path: &Path) -> String {
    match todos::path_todo_language(path) {
        Some(language @ TodoLanguage::Tree(_)) => format!("{CONFIG}-{}", language.name()),
        _ => CONFIG.to_string(),
    }
}

/// The start of the language of a file whose record holds only its TODO
/// markers: a Markdown file, a minified bundle, or a C header no grammar
/// resolves. The rest names the language its comments are read as (see
/// [`TodoLanguage::name`]), such as `markers-markdown`.
pub const MARKERS_PREFIX: &str = "markers-";

fn builtin_language_revision(language: &str) -> Option<&'static str> {
    match language {
        // Swift outlines keep declaration lines and include init, deinit and subscripts.
        "swift" => Some("swift@outline-v1"),
        _ => None,
    }
}

/// Qualify one language's record key without invalidating other languages'
/// records. Extraction always receives the bare name.
pub fn keyed_language(language: &str) -> std::borrow::Cow<'_, str> {
    if let (Some(entry), Some(version)) = (
        crate::grammar::manifest(language),
        crate::grammar::extractor_version(language),
    ) {
        format!("{language}@{}:{version}", entry.sha256).into()
    } else {
        builtin_language_revision(language)
            .unwrap_or(language)
            .into()
    }
}

/// The single key builder for extracted content, including dynamic identity.
pub fn record_key(
    content: aft_store::ids::ContentKey,
    language: &str,
) -> aft_store::content::RecordKey {
    aft_store::content::RecordKey::new(content, &keyed_language(language), EXTRACTOR_VERSION)
}

/// Graph version of a checkout whose languages have no revision of their own.
pub(super) fn base_graph_version() -> String {
    format!("{EXTRACTOR_VERSION}{GRAPH_PART}{RESOLUTION_VERSION}")
}

/// Stands before [`RESOLUTION_VERSION`] in a graph's version.
const GRAPH_PART: &str = "+graph-";

/// The version of the records that a graph of `version` was made from. A
/// version without [`GRAPH_PART`] is from an AFT that had none yet.
fn record_version(version: &str) -> String {
    let Some((before, rest)) = version.split_once(GRAPH_PART) else {
        return version.to_string();
    };
    let after = rest.find('+').map_or("", |at| &rest[at..]);
    format!("{before}{after}")
}

/// The call graph a checkout's published state names, as this build sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StateGraph {
    /// Made by this build's version, which is named.
    Current(String),
    /// Made by another version of AFT. This build cannot read it.
    Other { theirs: String, ours: String },
    /// None, or one that does not say what made it.
    None,
}

impl StateGraph {
    /// Whether the graph is of another version while the records it was made
    /// from are the ones this build reads. Then outlines and TODO markers can
    /// be read, and only the call graph has to be built.
    pub(super) fn only_graph_differs(&self) -> bool {
        matches!(self, Self::Other { theirs, ours }
            if record_version(theirs) == record_version(ours))
    }
}

/// Extractor dependencies gathered while processing the checkout's paths.
#[derive(Default)]
pub(super) struct GraphDependencies(std::collections::BTreeSet<&'static str>);

impl GraphDependencies {
    pub(super) fn observe(&mut self, record: &aft_store::checkout::PathRecord) {
        #[cfg(test)]
        GRAPH_PATH_VISITS.with(|visits| visits.set(visits.get() + 1));
        let language = record.language.as_str();
        if builtin_language_revision(language).is_some() {
            self.0.insert(language);
        } else if let Ok(path) = std::str::from_utf8(&record.path) {
            // A downloaded grammar matters even if this file has no parse.
            self.0
                .extend(super::grammar::downloaded_language(Path::new(path)));
        }
    }

    pub(super) fn version(self) -> String {
        let mut version = base_graph_version();
        for language in self.0 {
            version.push('+');
            version.push_str(&keyed_language(language));
        }
        version
    }

    pub(super) fn validate(self, state: &aft_store::checkout::CheckoutState) -> Option<String> {
        let version = self.version();
        state.has_fragments_for(&version).then_some(version)
    }

    pub(super) fn graph_of(self, state: &aft_store::checkout::CheckoutState) -> StateGraph {
        let ours = self.version();
        match state.graph_extractor() {
            Some(theirs) if theirs == ours => StateGraph::Current(ours),
            Some(theirs) => StateGraph::Other {
                theirs: theirs.to_string(),
                ours,
            },
            None => StateGraph::None,
        }
    }
}

pub(super) fn stamp_fragments(
    state: aft_store::checkout::CheckoutState,
    mut fragment: impl FnMut(&aft_store::checkout::PathRecord) -> Option<aft_store::ids::Digest128>,
) -> Result<aft_store::checkout::CheckoutState, aft_store::checkout::StateError> {
    let mut dependencies = GraphDependencies::default();
    let fragments = state
        .paths()
        .iter()
        .map(|record| {
            dependencies.observe(record);
            fragment(record)
        })
        .collect();
    state.with_fragments_for(fragments, &dependencies.version())
}

#[cfg(test)]
thread_local! {
    pub(super) static GRAPH_PATH_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `language` (as [`language_for`] chose it) is one the call graph
/// parses: not a configuration file read raw, nor a file whose record holds
/// only its TODO markers.
#[must_use]
pub fn is_parsed_language(language: &str) -> bool {
    !language.is_empty() && !is_config_language(language) && !language.starts_with(MARKERS_PREFIX)
}

/// The scan policy every data-layer scan uses: a file a plane parses or
/// embeds is read up to the larger read limit even past the text-index
/// limit, as the inspect scanners read graph sources and today's semantic
/// index reads what it embeds, so a large source file still has its calls
/// in the graph and its chunks in meaning search.
#[must_use]
pub fn scan_policy() -> aft_store::scan::ScanPolicy {
    aft_store::scan::ScanPolicy {
        read_large: Some(parsed_or_embedded_path),
        read_limit: Some(|path| {
            use crate::callgraph_store::join::dispatch::CSharpProjects;
            CSharpProjects::is_membership_config_path(path)
                .then_some(CSharpProjects::PROJECT_READ_LIMIT)
        }),
        // A marker exists for a moment, and the watcher never reports its
        // removal, so a scan that recorded one would keep it for good. Marker
        // folders are skipped whole so the walk never enters them either.
        skip_file: Some(crate::watcher_markers::is_marker_path),
        skip_dir: Some(crate::watcher_markers::is_marker_path),
        check_opened: Some(aft_base::call_places::check_member),
        leaves_ignore_files: Some(aft_base::project_walk::leaves_ignore_files),
        ..aft_store::scan::ScanPolicy::default()
    }
}

/// Whether a plane reads the file at `path` (relative to the root) whole:
/// [`language_for`] can choose a language for it (a resolver configuration
/// file or a source file), or today's semantic index embeds files with its
/// name or extension.
fn parsed_or_embedded_path(path: &[u8]) -> bool {
    if crate::callgraph_extractor::is_resolution_input(path) {
        return true;
    }
    let Ok(path) = std::str::from_utf8(path) else {
        return false;
    };
    let path = Path::new(path);
    path.extension().is_some_and(|extension| extension == "h")
        || crate::callgraph_extractor::source_language(path).is_some()
        || super::grammar::downloaded_language(path).is_some()
        || crate::semantic_index::is_semantic_indexed_extension(path)
}

/// The language the call graph parses the file at `path` as, a [`CONFIG`]
/// language for resolver configuration it reads raw, a [`MARKERS_PREFIX`] language
/// for a file whose record holds only its TODO markers (a Markdown file, a
/// minified bundle, a C header no grammar resolves), or `None` for a file
/// with neither.
#[must_use]
pub fn language_for(path: &str, source: &[u8]) -> Option<String> {
    language_for_with_hdl(path, source, |path, text| {
        crate::parser::downloaded::confirm_hdl_source(path, text).unwrap_or(true)
    })
}

/// Keep the classification parse (or its error) until immediate extraction.
/// The ordinary language lookup does not need to own a tree.
pub(super) struct ClassifiedLanguage {
    pub name: String,
    pub hdl_parse: Option<Result<Tree, AftError>>,
}

pub(super) fn language_for_extraction(path: &str, source: &[u8]) -> Option<ClassifiedLanguage> {
    use crate::parser::downloaded::{cached_hdl_confirmation, classify_hdl_source};

    let mut hdl_parse = None;
    let name = language_for_with_hdl(path, source, |path, text| {
        // A confirmed language is enough to look up an existing content
        // record. Only extraction needs a tree on a record miss.
        if let Some(confirmed) = cached_hdl_confirmation(text) {
            return confirmed;
        }
        match classify_hdl_source(path, text) {
            Ok(None) => false,
            Ok(Some(tree)) => {
                hdl_parse = Some(Ok(tree));
                true
            }
            Err(error) => {
                hdl_parse = Some(Err(error));
                true
            }
        }
    })?;
    Some(ClassifiedLanguage { name, hdl_parse })
}

fn language_for_with_hdl(
    path: &str,
    source: &[u8],
    is_hdl: impl FnOnce(&Path, &str) -> bool,
) -> Option<String> {
    #[cfg(any(test, feature = "test-support"))]
    if super::grammar::extraction_for_test(source)
        == Some(super::grammar::TestExtraction::MarkersOnly)
    {
        return Some(format!("{MARKERS_PREFIX}{}", TodoLanguage::Lexical.name()));
    }
    use crate::callgraph_store::join::dispatch::CSharpProjects;
    if CSharpProjects::is_membership_config_path(path.as_bytes()) {
        return Some(CSHARP_PROJECT_CONFIG.to_string());
    }
    if crate::callgraph_extractor::is_resolution_input(path.as_bytes()) {
        return Some(config_language(Path::new(path)));
    }
    let path_text = path;
    let path = Path::new(path);
    if crate::file_kind::is_minified(path_text, source) {
        return markers_language(path);
    }
    let language = if path.extension().is_some_and(|extension| extension == "h") {
        // A header's language comes from parsing these bytes: C, then C++,
        // then Objective-C. A header that is not text parses as nothing;
        // one that no grammar resolves has its comments read lexically.
        let text = std::str::from_utf8(source).ok()?;
        match crate::parser::detect_language_from_source(path, text) {
            Some(language) => language,
            None => return Some(format!("{MARKERS_PREFIX}{}", TodoLanguage::Lexical.name())),
        }
    } else {
        if let Some(language) = super::grammar::downloaded_language(path) {
            if language == "systemverilog" && crate::parser::downloaded::ambiguous_hdl_path(path) {
                // Keep inability to load/parse as a candidate so extraction reports
                // its typed gap; only a completed negative check rejects HDL.
                if parsed_text(source).is_ok_and(|text| !is_hdl(path, text)) {
                    return None;
                }
            }
            return Some(language.into());
        }
        match crate::callgraph_extractor::source_language(path) {
            Some(language) => language,
            None if CSharpProjects::has_project_root(source) => {
                return Some(CSHARP_PROJECT_CONFIG.to_string())
            }
            None => return markers_language(path),
        }
    };
    Some(format!("{language:?}").to_lowercase())
}

/// The markers-only language of the file at `path`, when its TODOs are
/// counted.
fn markers_language(path: &Path) -> Option<String> {
    let language = todos::path_todo_language(path)?;
    Some(format!("{MARKERS_PREFIX}{}", language.name()))
}

/// The record holding only the TODO markers of `source`, whose comments are
/// read as `name` (a [`MARKERS_PREFIX`] language without its prefix).
fn markers_record(source: &[u8], language: &str) -> Result<ContentRecord, ManifestJoinError> {
    Ok(ContentRecord {
        language: language.to_string(),
        extractor_version: EXTRACTOR_VERSION.to_string(),
        data: RecordBody::Markers,
        todos: Some(marker_comments(source, language)?),
    })
}

fn marker_comments(
    source: &[u8],
    language: &str,
) -> Result<aft_store::content::TodoMarkers, ManifestJoinError> {
    let name = language.strip_prefix(MARKERS_PREFIX).unwrap_or(language);
    Ok(match TodoLanguage::from_name(name) {
        Some(TodoLanguage::Lexical) => todos::markers_lexical(source),
        Some(TodoLanguage::Tree(lang))
            if parsed_text(source)
                .is_ok_and(|text| crate::parser::markdown_too_deep_to_parse(lang, text)) =>
        {
            // The Markdown grammar would abort the process on this file;
            // its markers are read without parsing it instead.
            todos::markers_lexical(source)
        }
        Some(TodoLanguage::Tree(lang)) => {
            let tree = parse(source, lang)?;
            todos::markers_from_tree(source, lang, &tree)
        }
        None => return Err(ManifestJoinError::UnsupportedLanguage(language.to_string())),
    })
}

/// Adds to `record`, when it is the configuration record of the file at
/// `path` (relative to the root) holding `source`, the TODO markers of the
/// file's comments, read as the language its name calls for (TOML for
/// `Cargo.toml`, YAML for `pnpm-workspace.yaml`). The record's language,
/// and so its key, names that grammar too (see [`CONFIG`]), and the
/// markers say which they were read as.
///
/// # Errors
///
/// When the source cannot be parsed.
pub fn add_config_markers(
    record: &mut ContentRecord,
    path: &str,
    source: &[u8],
) -> Result<(), ManifestJoinError> {
    if !matches!(record.data, RecordBody::Config { .. }) {
        return Ok(());
    }
    if let Some(markers) = config_comments(source, Path::new(path))? {
        record.todos = Some(markers);
    }
    Ok(())
}

fn config_comments(
    source: &[u8],
    path: &Path,
) -> Result<Option<aft_store::content::TodoMarkers>, ManifestJoinError> {
    match todos::path_todo_language(path) {
        Some(TodoLanguage::Tree(lang)) => {
            let tree = parse(source, lang)?;
            Ok(Some(todos::markers_from_tree(source, lang, &tree)))
        }
        _ => Ok(None),
    }
}

/// Reads the same comments as a full extraction, without assembling symbols,
/// calls or dead-code facts just to answer a TODO query.
pub(super) fn source_todos(
    source: &[u8],
    language: &str,
    path: &Path,
) -> Result<Option<aft_store::content::TodoMarkers>, ManifestJoinError> {
    super::grammar::request(language)?;
    #[cfg(any(test, feature = "test-support"))]
    if super::grammar::extraction_for_test(source) == Some(super::grammar::TestExtraction::Failure)
    {
        return Err(ManifestJoinError::UnsupportedLanguage(language.into()));
    }
    if is_config_language(language) {
        // A bad comment grammar does not invalidate a resolver's config.
        return Ok(config_comments(source, path).unwrap_or(None));
    }
    if language.starts_with(MARKERS_PREFIX) {
        return marker_comments(source, language).map(Some);
    }
    let lang = join::language_id(language)
        .ok_or_else(|| ManifestJoinError::UnsupportedLanguage(language.to_string()))?;
    let tree = if lang == LangId::SystemVerilog {
        crate::parser::downloaded::parse_hdl(path, parsed_text(source)?)
            .map_err(join::extraction_error)?
    } else {
        parse(source, lang)?
    };
    Ok(Some(todos::markers_from_tree(source, lang, &tree)))
}

/// Extracts the record of `source` in `language` (as [`language_for`]
/// chose it).
///
/// # Errors
///
/// When the extractor fails on the source.
/// A missing dynamic grammar is a typed `GrammarUnavailable` error, not a
/// successful empty record. The scan owns download requests; extraction alone
/// consults only the stored grammar.
pub fn extract(source: &[u8], language: &str) -> Result<ContentRecord, ManifestJoinError> {
    extract_with_tree(source, language).map(|(record, _)| record)
}

/// The syntax tree a content parsed to, kept so the next version of the
/// same file can be parsed incrementally by [`extract_incremental`].
#[derive(Clone)]
pub struct SyntaxTree {
    pub(super) tree: tree_sitter::Tree,
    pub(super) language: LangId,
}

fn parsed_text(source: &[u8]) -> Result<&str, ManifestJoinError> {
    std::str::from_utf8(source).map_err(|_| ManifestJoinError::InvalidSourceEncoding)
}

/// Parses `source` as `lang` for extraction. Every parse of this module
/// goes through here.
fn parse(source: &[u8], lang: LangId) -> Result<tree_sitter::Tree, ManifestJoinError> {
    #[cfg(any(test, feature = "test-support"))]
    note_parsed_for_test(source);
    join::single_walk::parse_source(parsed_text(source)?, lang)
}

/// The contents extraction has parsed, for tests that check what a reader
/// leaves unparsed. Every parse in this module goes through [`parse`], or
/// through [`reparse`], which notes its parses too.
#[cfg(any(test, feature = "test-support"))]
static PARSED_FOR_TEST: std::sync::Mutex<Vec<aft_store::ids::ContentKey>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
fn note_parsed_for_test(source: &[u8]) {
    PARSED_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(aft_store::ids::ContentKey::of(source));
}

/// How many times extraction has parsed `source`'s content so far.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn parses_of_for_test(source: &[u8]) -> usize {
    let key = aft_store::ids::ContentKey::of(source);
    PARSED_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|parsed| **parsed == key)
        .count()
}

/// Extracts the record of `source` in `language`, as [`extract`] does, and
/// returns the syntax tree it parsed, or `None` for a configuration input,
/// which is stored raw and never parsed.
///
/// # Errors
///
/// When the extractor fails on the source.
pub fn extract_with_tree(
    source: &[u8],
    language: &str,
) -> Result<(ContentRecord, Option<SyntaxTree>), ManifestJoinError> {
    if is_config_language(language) {
        if language == CSHARP_PROJECT_CONFIG {
            use crate::callgraph_store::join::dispatch::CSharpProjects;
            let markers = CSharpProjects::project_markers(source);
            let blob = CallgraphBlob::Config(ConfigBlob {
                extractor_version: EXTRACTOR_VERSION.into(),
                language: language.into(),
                source: markers,
            });
            return Ok((record_from_blob(&blob), None));
        }
        let blob = CallgraphBlob::config(source.to_vec(), EXTRACTOR_VERSION);
        return Ok((record_from_blob(&blob), None));
    }
    if language.starts_with(MARKERS_PREFIX) {
        return Ok((markers_record(source, language)?, None));
    }
    let lang = join::language_id(language)
        .ok_or_else(|| ManifestJoinError::UnsupportedLanguage(language.to_string()))?;
    let tree = SyntaxTree {
        tree: parse(source, lang)?,
        language: lang,
    };
    let record = extract_parsed(source, language, &tree)?;
    Ok((record, Some(tree)))
}

/// Parses `source` again after an edit, reusing the tree of the version it
/// was edited from: `previous` is the tree [`extract_with_tree`] or this
/// function returned for `previous_source`. The edit is taken to be the one
/// span between the texts' common prefix and common suffix, so tree-sitter
/// reparses only what that span touches. The tree equals a fresh parse of
/// `source`. Returns `None` for a configuration input.
///
/// # Errors
///
/// When the language is not one the call graph parses, or parsing fails.
pub fn reparse(
    previous_source: &[u8],
    previous: &SyntaxTree,
    source: &[u8],
    language: &str,
) -> Result<Option<SyntaxTree>, ManifestJoinError> {
    if is_config_language(language) || language.starts_with(MARKERS_PREFIX) {
        return Ok(None);
    }
    let lang = join::language_id(language)
        .ok_or_else(|| ManifestJoinError::UnsupportedLanguage(language.to_string()))?;
    #[cfg(any(test, feature = "test-support"))]
    note_parsed_for_test(source);
    let text = parsed_text(source)?;
    if previous.language != lang {
        // A header can parse as another language after an edit; its old
        // tree is of no use to the new grammar.
        return Ok(Some(SyntaxTree {
            tree: join::single_walk::parse_source(text, lang)?,
            language: lang,
        }));
    }
    let tree = join::single_walk::reparse_source(
        parsed_text(previous_source)?,
        &previous.tree,
        text,
        lang,
    )?;
    Ok(Some(SyntaxTree {
        tree,
        language: lang,
    }))
}

/// Extracts the record of `source` in `language` from `tree`, the tree
/// [`extract_with_tree`] or [`reparse`] returned for this same source.
///
/// # Errors
///
/// When the extractor fails on the source, or `tree` was parsed as another
/// language.
pub fn extract_parsed(
    source: &[u8],
    language: &str,
    tree: &SyntaxTree,
) -> Result<ContentRecord, ManifestJoinError> {
    if is_config_language(language) {
        return Ok(record_from_blob(&CallgraphBlob::config(
            source.to_vec(),
            EXTRACTOR_VERSION,
        )));
    }
    if language.starts_with(MARKERS_PREFIX) {
        return markers_record(source, language);
    }
    if join::language_id(language) != Some(tree.language) {
        return Err(ManifestJoinError::Parse(format!(
            "a {:?} syntax tree cannot be extracted as {language}",
            tree.language
        )));
    }
    // The call graph and stored dead-code facts reparse the same opaque macro
    // tokens. Share their trees for this extraction without retaining them in
    // the content record or after the file has been processed.
    let _macro_fragments =
        (tree.language == LangId::Rust).then(crate::calls::cache_rust_macro_fragments);
    let (blob, outline) = CallgraphBlob::extract_tree_with_outline(
        parsed_text(source)?,
        language,
        EXTRACTOR_VERSION,
        &tree.tree,
    )?;
    let mut record = record_from_blob(&blob);
    // The comments' markers come from the same tree, so the count never
    // parses the file again.
    record.todos = Some(todos::markers_from_tree(source, tree.language, &tree.tree));
    if let RecordBody::Parsed { body, .. } = &mut record.data {
        body.outline = Some(outline.iter().map(outline_symbol).collect());
        body.dead_code = Some(
            crate::parser::dead_code_facts::StoredFileFacts::encode_for_record(
                source,
                tree.language,
                &tree.tree,
            ),
        );
    }
    Ok(record)
}

/// Extracts the record of `source` after an edit from `previous_source`,
/// reparsing incrementally from `previous`, the tree that version parsed
/// to. The record equals [`extract`]'s for `source`; the returned tree
/// serves the next edit.
///
/// # Errors
///
/// When the extractor fails on the source.
pub fn extract_incremental(
    previous_source: &[u8],
    previous: &SyntaxTree,
    source: &[u8],
    language: &str,
) -> Result<(ContentRecord, Option<SyntaxTree>), ManifestJoinError> {
    let Some(tree) = reparse(previous_source, previous, source, language)? else {
        return extract_with_tree(source, language);
    };
    let record = extract_parsed(source, language, &tree)?;
    Ok((record, Some(tree)))
}

/// The stored record of a parse output. Lossless apart from the extractor's
/// temporary syntax-tree index, which no reader uses after extraction. Parse
/// output carries no outline, so the record holds none; [`extract_parsed`]
/// adds it.
#[must_use]
pub fn record_from_blob(blob: &CallgraphBlob) -> ContentRecord {
    match blob {
        CallgraphBlob::Config(config) => ContentRecord {
            language: config.language.clone(),
            extractor_version: config.extractor_version.clone(),
            data: RecordBody::Config {
                source: config.source.clone(),
            },
            todos: None,
        },
        CallgraphBlob::Parse(parse) => ContentRecord {
            language: parse.language.clone(),
            extractor_version: parse.extractor_version.clone(),
            data: RecordBody::Parsed {
                surface: Box::new(Surface {
                    symbols: parse.symbols.iter().map(symbol).collect(),
                    default_export_symbol: parse.default_export_symbol.clone(),
                    exported_symbols: parse.exported_symbols.clone(),
                    callable_symbols: parse.callable_symbols.clone(),
                    entry_point_symbols: parse.entry_point_symbols.clone(),
                    go_package: parse.dispatch.go_package.clone(),
                    types: parse
                        .dispatch
                        .types
                        .iter()
                        .map(|fact| TypeFact {
                            name: fact.name.clone(),
                            bases: fact.bases.clone(),
                            interface: fact.interface,
                            closed: fact.closed,
                        })
                        .collect(),
                    methods: parse
                        .dispatch
                        .methods
                        .iter()
                        .map(|fact| MethodFact {
                            owner: fact.owner.clone(),
                            trait_name: fact.trait_name.clone(),
                            name: fact.name.clone(),
                            symbol: fact.symbol.clone(),
                            has_body: fact.has_body,
                            shape: fact.shape.clone(),
                            private: fact.private,
                        })
                        .collect(),
                    fields: parse
                        .dispatch
                        .fields
                        .iter()
                        .map(|fact| FieldFact {
                            owner: fact.owner.clone(),
                            name: fact.name.clone(),
                            ty: fact.ty.clone(),
                        })
                        .collect(),
                    returns: parse
                        .dispatch
                        .returns
                        .iter()
                        .map(|fact| ReturnFact {
                            symbol: fact.symbol.clone(),
                            ty: fact.ty.clone(),
                        })
                        .collect(),
                }),
                body: Box::new(Body {
                    imports: parse.imports.iter().map(import).collect(),
                    python_bindings: parse
                        .python_bindings
                        .iter()
                        .map(|binding| PythonBinding {
                            byte_start: binding.byte_start as u64,
                            byte_end: binding.byte_end as u64,
                            target: binding.target.clone(),
                        })
                        .collect(),
                    references: parse.refs.iter().map(reference).collect(),
                    call_sites: parse
                        .dispatch
                        .sites
                        .iter()
                        .map(|site| CallSite {
                            ordinal: site.ordinal,
                            caller: site.caller.clone(),
                            line: site.line,
                            member: site.member.clone(),
                            receiver: site.receiver.clone(),
                            dynamic: site.dynamic,
                        })
                        .collect(),
                    outline: None,
                    dead_code: None,
                    static_dispatch: parse
                        .dispatch
                        .static_facts
                        .as_deref()
                        .map(|facts| facts.encode()),
                    rust_scopes: parse.rust_scopes.as_deref().map(|scopes| {
                        serde_json::to_vec(scopes).expect("Rust scope facts serialize")
                    }),
                }),
            },
            todos: None,
        },
    }
}

/// The parse output a stored record holds.
///
/// # Errors
///
/// When a stored byte offset does not fit this platform's `usize`.
pub fn blob_from_record(record: &ContentRecord) -> Result<CallgraphBlob, ManifestJoinError> {
    let offset = |value: u64| {
        usize::try_from(value)
            .map_err(|_| ManifestJoinError::InvalidBlob(format!("offset {value} exceeds usize")))
    };
    Ok(match &record.data {
        RecordBody::Markers => {
            return Err(ManifestJoinError::InvalidBlob(format!(
                "a {} record holds no parse",
                record.language
            )))
        }
        RecordBody::Config { source } => CallgraphBlob::Config(ConfigBlob {
            extractor_version: record.extractor_version.clone(),
            language: record.language.clone(),
            source: source.clone(),
        }),
        RecordBody::Parsed { surface, body } => CallgraphBlob::Parse(ParseBlob {
            entry_point_symbols: surface.entry_point_symbols.clone(),
            dispatch: DispatchFacts {
                static_facts: body
                    .static_dispatch
                    .as_deref()
                    .map(|bytes| {
                        crate::callgraph_store::join::dispatch::StaticFacts::decode(bytes)
                            .map(Box::new)
                            .map_err(|error| ManifestJoinError::InvalidBlob(error.to_string()))
                    })
                    .transpose()?,
                go_package: surface.go_package.clone(),
                types: surface
                    .types
                    .iter()
                    .map(|fact| TypeHint {
                        name: fact.name.clone(),
                        bases: fact.bases.clone(),
                        interface: fact.interface,
                        closed: fact.closed,
                    })
                    .collect(),
                methods: surface
                    .methods
                    .iter()
                    .map(|fact| MethodHint {
                        owner: fact.owner.clone(),
                        trait_name: fact.trait_name.clone(),
                        name: fact.name.clone(),
                        symbol: fact.symbol.clone(),
                        has_body: fact.has_body,
                        shape: fact.shape.clone(),
                        private: fact.private,
                    })
                    .collect(),
                sites: body
                    .call_sites
                    .iter()
                    .map(|site| SiteHint {
                        ordinal: site.ordinal,
                        caller: site.caller.clone(),
                        line: site.line,
                        member: site.member.clone(),
                        receiver: site.receiver.clone(),
                        dynamic: site.dynamic,
                    })
                    .collect(),
                fields: surface
                    .fields
                    .iter()
                    .map(|fact| FieldHint {
                        owner: fact.owner.clone(),
                        name: fact.name.clone(),
                        ty: fact.ty.clone(),
                    })
                    .collect(),
                returns: surface
                    .returns
                    .iter()
                    .map(|fact| ReturnHint {
                        symbol: fact.symbol.clone(),
                        ty: fact.ty.clone(),
                    })
                    .collect(),
            },
            extractor_version: record.extractor_version.clone(),
            language: record.language.clone(),
            ast_nodes: Vec::new(),
            symbols: surface.symbols.iter().map(blob_symbol).collect(),
            default_export_symbol: surface.default_export_symbol.clone(),
            exported_symbols: surface.exported_symbols.clone(),
            callable_symbols: surface.callable_symbols.clone(),
            rust_scopes: body
                .rust_scopes
                .as_deref()
                .map(|bytes| {
                    serde_json::from_slice(bytes)
                        .map(std::sync::Arc::new)
                        .map_err(|err| ManifestJoinError::InvalidBlob(err.to_string()))
                })
                .transpose()?,
            imports: body
                .imports
                .iter()
                .map(|import| {
                    Ok(BlobImport {
                        ordinal: import.ordinal,
                        module_path: import.module_path.clone(),
                        names: import.names.clone(),
                        default_import: import.default_import.clone(),
                        namespace_import: import.namespace_import.clone(),
                        byte_start: offset(import.byte_start)?,
                        byte_end: offset(import.byte_end)?,
                        raw_text: import.raw_text.clone(),
                        type_only: import.type_only,
                        side_effect: import.side_effect,
                    })
                })
                .collect::<Result<_, ManifestJoinError>>()?,
            python_bindings: body
                .python_bindings
                .iter()
                .map(|binding| {
                    Ok(CallBinding {
                        byte_start: offset(binding.byte_start)?,
                        byte_end: offset(binding.byte_end)?,
                        target: binding.target.clone(),
                    })
                })
                .collect::<Result<_, ManifestJoinError>>()?,
            refs: body
                .references
                .iter()
                .cloned()
                .map(blob_reference)
                .collect::<Result<_, ManifestJoinError>>()?,
        }),
    })
}

pub(crate) fn blob_reference(reference: Reference) -> Result<BlobRef, ManifestJoinError> {
    let offset = |value: u64| {
        usize::try_from(value)
            .map_err(|_| ManifestJoinError::InvalidBlob(format!("offset {value} exceeds usize")))
    };
    Ok(BlobRef {
        ordinal: reference.ordinal,
        kind: blob_ref_kind(reference.kind),
        caller_symbol: reference.caller_symbol,
        short_name: reference.short_name,
        full_ref: reference.full_ref,
        module_path: reference.module_path,
        line: reference.line,
        byte_start: offset(reference.byte_start)?,
        byte_end: offset(reference.byte_end)?,
        path_override: reference.path_override,
        local_name: reference.local_name,
        requested_name: reference.requested_name,
        namespace_alias: reference.namespace_alias,
        wildcard: reference.wildcard,
        import_kind: reference.import_kind,
    })
}

pub(crate) fn symbol(symbol: &BlobSymbol) -> Symbol {
    Symbol {
        is_test: symbol.is_test,
        ordinal: symbol.ordinal,
        name: symbol.name.clone(),
        scoped_name: symbol.scoped_name.clone(),
        kind: symbol.kind.clone(),
        exported: symbol.exported,
        is_default_export: symbol.is_default_export,
        start_line: symbol.start_line,
        start_col: symbol.start_col,
        end_line: symbol.end_line,
        end_col: symbol.end_col,
        signature: symbol.signature.clone(),
        program_start: symbol.program_start,
        entry_attribute: symbol.entry_attribute.clone(),
    }
}

fn blob_symbol(symbol: &Symbol) -> BlobSymbol {
    BlobSymbol {
        is_test: symbol.is_test,
        ordinal: symbol.ordinal,
        name: symbol.name.clone(),
        scoped_name: symbol.scoped_name.clone(),
        kind: symbol.kind.clone(),
        exported: symbol.exported,
        is_default_export: symbol.is_default_export,
        start_line: symbol.start_line,
        start_col: symbol.start_col,
        end_line: symbol.end_line,
        end_col: symbol.end_col,
        signature: symbol.signature.clone(),
        program_start: symbol.program_start,
        entry_attribute: symbol.entry_attribute.clone(),
    }
}

/// The stored form of one symbol of the parser's table.
#[must_use]
pub fn outline_symbol(symbol: &crate::symbols::Symbol) -> OutlineSymbol {
    OutlineSymbol {
        name: symbol.name.clone(),
        kind: outline_kind_name(&symbol.kind).to_string(),
        start_line: symbol.range.start_line,
        start_col: symbol.range.start_col,
        end_line: symbol.range.end_line,
        end_col: symbol.range.end_col,
        signature: symbol.signature.clone(),
        scope_chain: symbol.scope_chain.clone(),
        exported: symbol.exported,
        parent: symbol.parent.clone(),
    }
}

/// The parser's symbol a stored outline symbol holds, or `None` when its
/// kind is not one this build knows.
#[must_use]
pub fn symbol_from_outline(symbol: &OutlineSymbol) -> Option<crate::symbols::Symbol> {
    Some(crate::symbols::Symbol {
        name: symbol.name.clone(),
        kind: outline_kind(&symbol.kind)?,
        range: crate::symbols::Range {
            start_line: symbol.start_line,
            start_col: symbol.start_col,
            end_line: symbol.end_line,
            end_col: symbol.end_col,
        },
        signature: symbol.signature.clone(),
        scope_chain: symbol.scope_chain.clone(),
        exported: symbol.exported,
        parent: symbol.parent.clone(),
    })
}

/// Adds Rust trait members from stored call-graph symbols to a navigation
/// table. The record itself stays unchanged, so existing publications need no
/// rebuild just to expose members they already contain.
#[doc(hidden)]
pub fn complete_rust_outline(
    symbols: Vec<OutlineSymbol>,
    surface: &aft_store::content::Surface,
) -> Vec<OutlineSymbol> {
    let Some(mut navigation) = symbols
        .iter()
        .map(symbol_from_outline)
        .collect::<Option<Vec<_>>>()
    else {
        return symbols;
    };
    let members = surface
        .symbols
        .iter()
        .filter(|symbol| symbol.kind == "method")
        .map(|symbol| {
            let scope_chain = symbol
                .scoped_name
                .rsplit_once("::")
                .map_or_else(Vec::new, |(scope, _)| {
                    scope.split("::").map(str::to_string).collect::<Vec<_>>()
                });
            crate::symbols::Symbol {
                name: symbol.name.clone(),
                kind: crate::symbols::SymbolKind::Method,
                range: crate::symbols::Range {
                    start_line: symbol.start_line,
                    start_col: symbol.start_col,
                    end_line: symbol.end_line,
                    end_col: symbol.end_col,
                },
                signature: symbol.signature.clone(),
                parent: scope_chain.last().cloned(),
                scope_chain,
                exported: symbol.exported,
            }
        });
    crate::parser::complete_rust_trait_members(&mut navigation, members);
    navigation.iter().map(outline_symbol).collect()
}

/// The name a record stores a parser symbol kind under: its serialized
/// name.
fn outline_kind_name(kind: &crate::symbols::SymbolKind) -> &'static str {
    use crate::symbols::SymbolKind;
    match kind {
        SymbolKind::Function => "function",
        SymbolKind::Kernel => "kernel",
        SymbolKind::Class => "class",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Interface => "interface",
        SymbolKind::Enum => "enum",
        SymbolKind::TypeAlias => "type_alias",
        SymbolKind::Variable => "variable",
        SymbolKind::Heading => "heading",
        SymbolKind::FileSummary => "file_summary",
        SymbolKind::Macro => "macro",
        SymbolKind::Module => "module",
        SymbolKind::Package => "package",
        SymbolKind::Task => "task",
    }
}

fn outline_kind(name: &str) -> Option<crate::symbols::SymbolKind> {
    use crate::symbols::SymbolKind;
    Some(match name {
        "function" => SymbolKind::Function,
        "kernel" => SymbolKind::Kernel,
        "class" => SymbolKind::Class,
        "method" => SymbolKind::Method,
        "struct" => SymbolKind::Struct,
        "interface" => SymbolKind::Interface,
        "enum" => SymbolKind::Enum,
        "type_alias" => SymbolKind::TypeAlias,
        "variable" => SymbolKind::Variable,
        "heading" => SymbolKind::Heading,
        "file_summary" => SymbolKind::FileSummary,
        "macro" => SymbolKind::Macro,
        "module" => SymbolKind::Module,
        "package" => SymbolKind::Package,
        "task" => SymbolKind::Task,
        _ => return None,
    })
}

fn import(import: &BlobImport) -> Import {
    Import {
        ordinal: import.ordinal,
        module_path: import.module_path.clone(),
        names: import.names.clone(),
        default_import: import.default_import.clone(),
        namespace_import: import.namespace_import.clone(),
        byte_start: import.byte_start as u64,
        byte_end: import.byte_end as u64,
        raw_text: import.raw_text.clone(),
        type_only: import.type_only,
        side_effect: import.side_effect,
    }
}

fn reference(reference: &BlobRef) -> Reference {
    Reference {
        ordinal: reference.ordinal,
        kind: ref_kind(reference.kind),
        caller_symbol: reference.caller_symbol.clone(),
        short_name: reference.short_name.clone(),
        full_ref: reference.full_ref.clone(),
        module_path: reference.module_path.clone(),
        line: reference.line,
        byte_start: reference.byte_start as u64,
        byte_end: reference.byte_end as u64,
        path_override: reference.path_override.clone(),
        local_name: reference.local_name.clone(),
        requested_name: reference.requested_name.clone(),
        namespace_alias: reference.namespace_alias.clone(),
        wildcard: reference.wildcard,
        import_kind: reference.import_kind.clone(),
    }
}

fn ref_kind(kind: BlobRefKind) -> RefKind {
    match kind {
        BlobRefKind::Construction => RefKind::Construction,
        BlobRefKind::CallbackRef => RefKind::CallbackRef,
        BlobRefKind::Call => RefKind::Call,
        BlobRefKind::ValueRef => RefKind::ValueRef,
        BlobRefKind::Import => RefKind::Import,
        BlobRefKind::Module => RefKind::Module,
        BlobRefKind::Reexport => RefKind::Reexport,
        BlobRefKind::ExportAlias => RefKind::ExportAlias,
        BlobRefKind::MacroMention => RefKind::MacroMention,
    }
}

fn blob_ref_kind(kind: RefKind) -> BlobRefKind {
    match kind {
        RefKind::Construction => BlobRefKind::Construction,
        RefKind::CallbackRef => BlobRefKind::CallbackRef,
        RefKind::Call => BlobRefKind::Call,
        RefKind::ValueRef => BlobRefKind::ValueRef,
        RefKind::Import => BlobRefKind::Import,
        RefKind::Module => BlobRefKind::Module,
        RefKind::Reexport => BlobRefKind::Reexport,
        RefKind::ExportAlias => BlobRefKind::ExportAlias,
        RefKind::MacroMention => BlobRefKind::MacroMention,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_todos_match_full_extraction_markers() {
        for (path, language, source) in [
            (
                "lib.rs",
                "rust",
                "// TODO(reader): keep this\nconst S: &str = \"BUG: not a comment\";",
            ),
            (
                "main.java",
                "java",
                "class Main { /* FIXME: keep this */ String s = \"TODO: not a comment\"; }",
            ),
            (
                "Cargo.toml",
                "config-toml",
                "# HACK: keep this\n[workspace]\nmembers = []\n",
            ),
            ("opaque.h", "markers-lexical", "// TODO: keep this\n"),
        ] {
            let source = source.as_bytes();
            let mut record = super::extract(source, language).unwrap();
            super::add_config_markers(&mut record, path, source).unwrap();
            assert!(
                record
                    .todos
                    .as_ref()
                    .and_then(|markers| markers.items.as_ref())
                    .is_some_and(|items| items.len() == 1),
                "{path}"
            );
            assert_eq!(
                super::source_todos(source, language, std::path::Path::new(path)).unwrap(),
                record.todos,
                "{path}"
            );
        }
    }

    #[test]
    fn graph_version_includes_downloaded_extension_even_without_a_parse() {
        use aft_store::checkout::{CheckoutState, PathKind, PathRecord, StatEvidence};
        use aft_store::ids::{ContentKey, Digest128};

        let state = |path: &str| {
            CheckoutState::new(
                Vec::new(),
                Digest128::of(b""),
                vec![PathRecord {
                    path: path.into(),
                    mode: 0o100_644,
                    kind: PathKind::Text,
                    content: ContentKey::of(b"empty recorded language"),
                    link: Default::default(),
                    stat: StatEvidence::default().into(),
                    language: Default::default(),
                }],
            )
            .unwrap()
        };
        let plain = super::base_graph_version();
        let luau = if cfg!(feature = "wasm-grammars") {
            format!("{plain}+{}", super::keyed_language("luau"))
        } else {
            plain.clone()
        };
        for (path, expected) in [("file.luau", &luau), ("file.txt", &plain)] {
            let stamped = super::stamp_fragments(state(path), |_| None).unwrap();
            let mut dependencies = super::GraphDependencies::default();
            let decoded = CheckoutState::decode_payload_with_paths(&stamped.encode(), |record| {
                dependencies.observe(record);
            })
            .unwrap();
            assert_eq!(dependencies.validate(&decoded).as_ref(), Some(expected));
            assert_eq!(
                stamped.encode(),
                state(path)
                    .with_fragments_for(vec![None], expected)
                    .unwrap()
                    .encode()
            );
        }
    }

    #[test]
    fn grammar_unavailable_survives_the_content_record_boundary() {
        const CHILD: &str = "AFT_TEST_CONTENT_MISSING_GRAMMAR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // A compiled grammar survives changes to the registry's storage
            // root. Start a fresh harness so another test cannot leave it ready.
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "data_layer::content::tests::grammar_unavailable_survives_the_content_record_boundary",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("AFT_TEST_GRAMMAR_STORAGE")
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "isolated grammar test did not pass: {}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let config = crate::config::Config {
            storage_dir: Some(directory.path().into()),
            ..Default::default()
        };
        crate::grammar::configure(&config);
        let registry = crate::grammar::registry("luau").unwrap();
        let source = b"local function f() return 1 end";
        let classified = super::language_for("f.luau", source);
        assert_eq!(
            classified.as_deref() == Some("luau"),
            cfg!(feature = "wasm-grammars")
        );
        let error = super::extract_with_tree(source, "luau")
            .err()
            .expect("no record without a grammar");
        let super::ManifestJoinError::GrammarUnavailable(error) = error else {
            panic!("grammar availability was flattened")
        };
        assert_eq!(
            error.state,
            if cfg!(feature = "wasm-grammars") {
                crate::grammar::GrammarState::NotDownloaded
            } else {
                crate::grammar::GrammarState::SupportDisabled
            }
        );
        assert_eq!(error.language, "luau");
        assert_eq!(error.retry_after_ms, None);
        assert_eq!(error.cause, None);
        assert!(registry.stored().is_err());
        assert!(
            !directory.path().join("grammars").exists(),
            "index extraction must not download"
        );
    }
    use super::*;

    #[test]
    fn syntax_fact_record_bytes_stay_compatible() {
        let corpus = [
            ("main.rs", "// TODO(alice): keep entry facts\n#[derive(serde::Serialize)]\nstruct Message { value: u32 }\nfn main() { helper(); }\nfn helper() {}\n#[cfg(test)] mod tests { fn check() {} }\n"),
            ("lib.rs", "pub mod api;\nmod private { pub fn callback() {} }\npub use private::callback;\nmacro_rules! invoke { ($f:ident) => { $f() }; }\n// FIXME: keep macro references\nfn run() { invoke!(callback); }\n"),
            ("main.go", "package main\n// TODO: keep dispatch facts\ntype Reader interface { Read() int }\ntype File struct {}\nfunc (f File) Read() int { return 1 }\nfunc main() { var r Reader = File{}; r.Read() }\n"),
            ("main.js", "import { helper } from './lib.js';\n// TODO(bob): keep imports\nexport { helper as run };\nexport const value = helper();\n"),
            ("lib.ts", "import type { Shape } from './types';\nexport * from './other';\n// FIXME: keep type references\nexport function draw(shape: Shape): Shape { return shape; }\n"),
            ("notes.md", "# Notes\n<!-- TODO(writer): document the API -->\n<!-- FIXME: check examples -->\n"),
        ];
        // Compare the exact surface/body bytes, including the extractor epoch.
        // Only an intentional persisted-format change should alter the fixture.
        let expected: Vec<(String, Vec<u8>, Vec<u8>)> =
            serde_json::from_str(include_str!("content_compatibility.json")).unwrap();
        assert_eq!(expected.len(), corpus.len());
        for ((path, source), (name, surface, body)) in corpus.into_iter().zip(expected) {
            assert_eq!(path, name);
            let language = language_for(path, source.as_bytes()).unwrap();
            let record = extract(source.as_bytes(), &language).unwrap();
            assert_eq!(record.encode(), (surface, body), "{path}");
        }
    }

    /// The record's version names the call-graph producer it extracts with,
    /// so a producer bump cannot leave records of its old output under the
    /// new name; the suffix keeps them apart from views' blobs of the same
    /// producer, which hold no outline.
    #[test]
    fn the_extractor_version_follows_the_call_graph_producer() {
        let producer = crate::callgraph_extractor::PRODUCER;
        assert!(
            EXTRACTOR_VERSION.starts_with(producer) && EXTRACTOR_VERSION != producer,
            "{EXTRACTOR_VERSION} does not extend {producer}"
        );
    }

    /// Every stored kind name is the parser's serialized name, and reads
    /// back as the same kind.
    #[test]
    fn configuration_files_of_different_comment_grammars_have_different_record_keys() {
        let bytes = b"# TODO: fix this\n";
        let toml = language_for("tools/Cargo.toml", bytes).unwrap();
        let yaml = language_for("tools/pnpm-workspace.yaml", bytes).unwrap();
        assert_eq!(toml, "config-toml");
        assert_eq!(yaml, "config-yaml");
        for language in [&toml, &yaml, &CONFIG.to_string()] {
            assert!(is_config_language(language), "{language}");
            assert!(!is_parsed_language(language), "{language}");
            assert!(matches!(
                extract(bytes, language).unwrap().data,
                RecordBody::Config { .. }
            ));
        }
        assert!(!is_config_language("configuration"));
        let content = aft_store::ids::ContentKey::from_digest(aft_store::ids::Digest128::of(bytes));
        assert_ne!(
            aft_store::content::RecordKey::new(content, &toml, EXTRACTOR_VERSION),
            aft_store::content::RecordKey::new(content, &yaml, EXTRACTOR_VERSION),
        );
    }

    #[test]
    fn outline_kinds_round_trip_under_their_serialized_names() {
        use crate::symbols::SymbolKind;
        for kind in [
            SymbolKind::Function,
            SymbolKind::Kernel,
            SymbolKind::Class,
            SymbolKind::Method,
            SymbolKind::Struct,
            SymbolKind::Interface,
            SymbolKind::Enum,
            SymbolKind::TypeAlias,
            SymbolKind::Variable,
            SymbolKind::Heading,
            SymbolKind::FileSummary,
            SymbolKind::Macro,
        ] {
            let name = outline_kind_name(&kind);
            assert_eq!(serde_json::to_value(&kind).unwrap(), name);
            assert_eq!(outline_kind(name), Some(kind));
        }
        assert_eq!(outline_kind("unknown_kind"), None);
    }

    #[test]
    fn stored_macro_outline_does_not_change_callgraph_or_search_chunks() {
        use crate::semantic_index::{symbols_to_chunks_with_caps, EmbedTextCaps};
        use crate::symbols::SymbolKind;
        use std::path::Path;

        let source =
            "macro_rules! fixture { () => { pub fn generated() {} }; }\npub fn stable() {}\n";
        // A record written before macro outlines must not satisfy the current lookup.
        let content = aft_store::ids::ContentKey::of(source.as_bytes());
        let previous = aft_store::content::RecordKey::new(
            content,
            "rust",
            "ruled-callgraph-v14-resolver-precision+record-25",
        );
        assert_ne!(record_key(content, "rust"), previous);
        let (record, tree) = extract_with_tree(source.as_bytes(), "rust").unwrap();
        let (surface_part, body_part) = record.encode();
        let decoded = ContentRecord::decode(&surface_part, &body_part).unwrap();
        let RecordBody::Parsed { surface, body } = decoded.data else {
            panic!("Rust source must have a parsed record");
        };
        let outline: Vec<_> = body
            .outline
            .unwrap()
            .iter()
            .map(symbol_from_outline)
            .collect::<Option<_>>()
            .unwrap();
        assert!(outline
            .iter()
            .any(|s| s.kind == SymbolKind::Macro && s.name == "fixture"));
        assert!(surface.symbols.iter().any(|s| s.name == "generated"));
        assert!(surface.symbols.iter().all(|s| s.name != "fixture"));

        let tree = tree.unwrap();
        let raw =
            crate::parser::extract_symbols_from_tree(source, &tree.tree, LangId::Rust).unwrap();
        assert!(raw.iter().all(|s| s.kind != SymbolKind::Macro));
        let chunks = |symbols: &[crate::symbols::Symbol]| {
            symbols_to_chunks_with_caps(
                Path::new("project/fixture.rs"),
                symbols,
                source,
                Path::new("project"),
                EmbedTextCaps::default(),
            )
        };
        assert_eq!(chunks(&outline), chunks(&raw));
    }

    /// Files of many languages: the repository's test fixtures and a sample
    /// of AFT's own sources, among them files with `#[cfg(unix)]` and
    /// `#[cfg(windows)]` twins and Rust impl methods.
    pub(crate) fn sample_files() -> Vec<std::path::PathBuf> {
        let crate_dir = crate::test_support::manifest_dir();
        let fixtures = crate_dir.join("tests/fixtures");
        let mut files = Vec::new();
        for dir in [fixtures.clone(), fixtures.join("callgraph")] {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    files.push(path);
                }
            }
        }
        for source in [
            "../aft-store/src/stat.rs",
            "../aft-store/src/content/mod.rs",
            "../aft-base/src/effective_path.rs",
            "../aft-edit/src/format.rs",
            "../aft-base/src/symbols.rs",
            "src/data_layer/runtime.rs",
            "src/data_layer/content.rs",
        ] {
            files.push(crate_dir.join(source));
        }
        files.sort();
        files
    }

    /// How many symbols carry each name.
    fn name_counts<'a>(
        names: impl Iterator<Item = &'a str>,
    ) -> std::collections::HashMap<&'a str, usize> {
        let mut counts = std::collections::HashMap::new();
        for name in names {
            *counts.entry(name).or_default() += 1;
        }
        counts
    }

    /// A record's outline, as navigation serves it, is exactly the table a
    /// parse of the file gives outline, while the record's call-graph symbols
    /// are not: the call graph keeps one of each scoped name, so platform
    /// twins collapse. For Rust, navigation adds trait members from the
    /// stored call-graph symbols (`complete_rust_outline`), so the comparison
    /// applies the same completion the checkout view does.
    #[test]
    fn stored_outlines_equal_the_parsers_symbol_table() {
        let mut compared = 0;
        let mut collapsed = Vec::new();
        for path in sample_files() {
            let bytes = std::fs::read(&path).unwrap();
            let name = path.display().to_string();
            let Some(language) = language_for(&name, &bytes) else {
                continue;
            };
            if !is_parsed_language(&language) {
                continue;
            }
            let record = extract(&bytes, &language).unwrap();
            let RecordBody::Parsed { surface, body } = &record.data else {
                panic!("{name}: a parsed language gives a parsed record");
            };
            let outline = body
                .outline
                .clone()
                .unwrap_or_else(|| panic!("{name}: no outline"));
            let served = if language == "rust" {
                complete_rust_outline(outline, surface)
            } else {
                outline
            };
            let stored = served
                .iter()
                .map(|symbol| symbol_from_outline(symbol).unwrap())
                .collect::<Vec<_>>();
            let parsed = crate::parser::FileParser::new()
                .extract_symbols(&path)
                .unwrap();
            assert_eq!(stored, parsed, "{name}");
            let (surface_part, body_part) = record.encode();
            assert_eq!(
                ContentRecord::decode(&surface_part, &body_part).unwrap(),
                record,
                "{name}"
            );
            let in_surface = name_counts(surface.symbols.iter().map(|s| s.name.as_str()));
            if name_counts(parsed.iter().map(|s| s.name.as_str()))
                .iter()
                .any(|(symbol, n)| in_surface.get(symbol).copied().unwrap_or(0) < *n)
            {
                collapsed.push(name);
            }
            compared += 1;
        }
        assert!(compared >= 40, "only {compared} files compared");
        assert!(
            collapsed.iter().any(|name| name.ends_with("stat.rs")),
            "the platform twins of stat.rs should outnumber the call graph's symbols: {collapsed:?}"
        );
    }

    #[test]
    fn files_meaning_search_embeds_are_read_past_the_text_index_limit() {
        struct Kinds(std::sync::Mutex<Vec<(Vec<u8>, aft_store::scan::ContentKind)>>);
        impl aft_store::scan::ContentSink for Kinds {
            fn read(
                &self,
                path: &[u8],
                _key: aft_store::ids::ContentKey,
                kind: aft_store::scan::ContentKind,
                _bytes: &[u8],
            ) {
                self.0.lock().unwrap().push((path.to_vec(), kind));
            }
        }
        let dir = tempfile::tempdir().unwrap();
        // YAML is embedded by meaning search, and not parsed by the call
        // graph: only the semantic extension test admits it.
        let line = "key: value with some words in it\n";
        let text_of = |bytes: usize| line.repeat(bytes / line.len() + 1);
        let large = text_of(2 << 20);
        let huge = text_of(5 << 20);
        std::fs::write(dir.path().join("large.yaml"), &large).unwrap();
        std::fs::write(dir.path().join("huge.yaml"), &huge).unwrap();
        // A 2 MiB file with no plane reading it stays unread.
        std::fs::write(dir.path().join("large.txt"), &large).unwrap();
        let sink = Kinds(std::sync::Mutex::new(Vec::new()));
        let scanned = aft_store::scan::scan(dir.path(), &scan_policy(), None, &sink).unwrap();
        let record = |path: &[u8]| scanned.state.get(path).unwrap().clone();
        let read = record(b"large.yaml");
        assert_eq!(read.kind, aft_store::checkout::PathKind::Large);
        assert_eq!(
            read.content,
            aft_store::ids::ContentKey::of(large.as_bytes()),
            "a Large file is keyed by its real bytes"
        );
        assert_eq!(
            record(b"huge.yaml").kind,
            aft_store::checkout::PathKind::Oversize,
            "past the 4 MiB read limit a file is not read"
        );
        assert_eq!(
            record(b"large.txt").kind,
            aft_store::checkout::PathKind::Oversize
        );
        assert_eq!(
            *sink.0.lock().unwrap(),
            vec![(b"large.yaml".to_vec(), aft_store::scan::ContentKind::Large)]
        );
    }
    #[test]
    fn a_header_language_comes_from_its_own_bytes() {
        // Bytes no other test parses, so no earlier parse can have chosen
        // their language.
        let cpp = b"// a_header_language_comes_from_its_own_bytes\nnamespace demo { class Widget { public: int size() const; }; }\n";
        let c = b"// a_header_language_comes_from_its_own_bytes\nstruct point { int x; int y; };\nint area(struct point p);\n";
        assert_eq!(
            language_for("include/widget.h", cpp).as_deref(),
            Some("cpp")
        );
        assert_eq!(language_for("include/point.h", c).as_deref(), Some("c"));
        assert_eq!(language_for("include/binary.h", &[0xff, 0xfe, 0x00]), None);
    }

    #[test]
    fn records_round_trip_every_field_of_real_parses() {
        let sources = [
            (
                "src/lib.rs",
                "use std::path::PathBuf;\npub struct Store { path: PathBuf }\nimpl Store {\n    pub fn open() -> Self { Store { path: PathBuf::new() } }\n    fn join(&self) { self.path.join(\"x\"); }\n}\n#[test]\nfn works() { Store::open(); }\n",
            ),
            (
                "web/app.ts",
                "import { load, type Config } from './config';\nexport default class App { run(c: Config) { return load(c).start(); } }\nexport const make = () => new App();\n",
            ),
            (
                "tool/main.py",
                "from pkg.mod import helper\nimport os\nclass Tool(Base):\n    def run(self):\n        return helper(os.getcwd())\n",
            ),
            (
                "pkg/go.go",
                "package pkg\nimport \"fmt\"\ntype T struct{}\nfunc (t T) Show() { fmt.Println(t) }\n",
            ),
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
        ];
        for (path, source) in sources {
            let language = language_for(path, source.as_bytes()).unwrap();
            let record = extract(source.as_bytes(), &language).unwrap();
            let (surface, body) = record.encode();
            let decoded = ContentRecord::decode(&surface, &body).unwrap();
            assert_eq!(decoded, record, "{path}");
            let mut original = if is_config_language(&language) {
                CallgraphBlob::config(source.as_bytes().to_vec(), EXTRACTOR_VERSION)
            } else {
                CallgraphBlob::extract(source, &language, EXTRACTOR_VERSION).unwrap()
            };
            if let CallgraphBlob::Parse(parse) = &mut original {
                parse.ast_nodes.clear();
            }
            assert_eq!(blob_from_record(&decoded).unwrap(), original, "{path}");
        }
        // Markdown is not parsed by the call graph: its record holds only
        // its TODO markers, and converts to no call-graph parse.
        let markdown = language_for("README.md", b"# x").unwrap();
        assert_eq!(markdown, "markers-markdown");
        assert!(!is_parsed_language(&markdown));
        let record = extract(b"# x", &markdown).unwrap();
        assert_eq!(record.data, RecordBody::Markers);
        assert!(blob_from_record(&record).is_err());
    }

    #[test]
    fn incremental_records_equal_full_extractions() {
        let base =
            "use std::fmt;\nfn caller() {\n    helper(1);\n}\nfn helper(x: u8) -> u8 { x }\n";
        // Each version is edited from the one before it.
        let versions = [
            // Insert a call inside a body.
            "use std::fmt;\nfn caller() {\n    helper(1);\n    other();\n}\nfn helper(x: u8) -> u8 { x }\n",
            // Delete a whole item.
            "use std::fmt;\nfn caller() {\n    helper(1);\n    other();\n}\n",
            // Edit at the start, in a multi-byte character.
            "// é\nuse std::fmt;\nfn caller() {\n    helper(1);\n    other();\n}\n",
            // Leave the file unparsable, then repair it.
            "// é\nuse std::fmt;\nfn caller() {\n    helper(1\n    other();\n}\n",
            "// é\nuse std::fmt;\nfn caller() {\n    helper(1);\n    other();\n}\nmod m;\n",
            // The same text again.
            "// é\nuse std::fmt;\nfn caller() {\n    helper(1);\n    other();\n}\nmod m;\n",
            "",
            "fn again() { helper(); }",
        ];
        let (_, tree) = extract_with_tree(base.as_bytes(), "rust").unwrap();
        let mut previous = (base, tree.unwrap());
        for version in versions {
            let (record, tree) = extract_incremental(
                previous.0.as_bytes(),
                &previous.1,
                version.as_bytes(),
                "rust",
            )
            .unwrap();
            assert_eq!(
                record,
                extract(version.as_bytes(), "rust").unwrap(),
                "{version:?}"
            );
            let tree = tree.unwrap();
            let (_, fresh) = extract_with_tree(version.as_bytes(), "rust").unwrap();
            assert_eq!(
                tree.tree.root_node().to_sexp(),
                fresh.unwrap().tree.root_node().to_sexp(),
                "{version:?}"
            );
            previous = (version, tree);
        }
        // A tree of another language is not reused.
        let (_, typescript) = extract_with_tree(b"f();", "typescript").unwrap();
        let (record, _) =
            extract_incremental(b"f();", &typescript.unwrap(), b"f();", "rust").unwrap();
        assert_eq!(record, extract(b"f();", "rust").unwrap());
        // Configuration inputs have no tree.
        let (record, tree) = extract_with_tree(b"[package]\n", "config").unwrap();
        assert!(tree.is_none());
        assert_eq!(record, extract(b"[package]\n", "config").unwrap());
    }

    /// A Markdown file nested too deeply for its grammar, which would abort
    /// the whole process, is never parsed by the store: its TODO markers are
    /// read without a syntax tree instead. One block fewer is parsed as
    /// usual.
    #[test]
    fn too_deeply_nested_markdown_keeps_its_markers_without_a_parse() {
        let limit = crate::parser::MARKDOWN_MAX_OPEN_BLOCKS;
        let source =
            |blocks: usize| format!("// TODO: unwind the nesting\n{}x\n", "> ".repeat(blocks));
        let over = source(limit);
        let language = language_for("deep.md", over.as_bytes()).unwrap();
        let record = extract(over.as_bytes(), &language).unwrap();
        assert_eq!(record.todos, Some(todos::markers_lexical(over.as_bytes())));
        assert_ne!(
            record.todos,
            Some(todos::markers_lexical(b"")),
            "the lexical read finds the marker"
        );
        assert_eq!(parses_of_for_test(over.as_bytes()), 0);

        let under = source(limit - 1);
        extract(under.as_bytes(), &language).unwrap();
        assert_eq!(parses_of_for_test(under.as_bytes()), 1);
    }

    /// How deep the deeply nested inputs below nest. The Swift compiler's
    /// own test suite holds a file of about 50,000 nested parentheses. Ten
    /// thousand levels overflow a 2 MiB stack for any walk that spends more
    /// than about 200 bytes of stack per level, which every recursive walk
    /// found here did, while keeping the work that grows faster than the
    /// depth (some outline passes look up a node's parent, which tree-sitter
    /// answers by descending from the root) to seconds.
    const NESTING: usize = 10_000;

    /// `open`, then `inner`, then `close`, each of the brackets repeated
    /// [`NESTING`] times.
    fn nested(open: &str, inner: &str, close: &str) -> String {
        format!("{}{inner}{}", open.repeat(NESTING), close.repeat(NESTING))
    }

    /// Fails loudly when a generated Nix fixture is malformed: tree-sitter's
    /// error recovery can otherwise keep a walker test green on a shape it
    /// never actually parses.
    fn assert_nix_fixture_parses_clean(source: &str) {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&crate::parser::grammar_for(LangId::Nix).unwrap())
            .expect("nix grammar loads");
        let tree = parser.parse(source, None).expect("parse nix source");
        assert!(!tree.root_node().has_error(), "fixture must parse clean");
    }

    /// Extracts `source`, named `path`, on a thread with a 2 MiB stack, and
    /// fails the test if extraction errs. Store scans extract on the file
    /// walker's threads, whose stacks are 2 MiB; a walk that recursed once
    /// per tree level overflowed one on a deeply nested file, and a stack
    /// overflow aborts the whole process rather than failing one file.
    /// Extraction must hold its depth on the heap (or stop descending at a
    /// fixed bound), so a stack this small still copes with any nesting.
    fn extract_on_a_small_stack(path: &'static str, source: String) {
        let language =
            language_for(path, source.as_bytes()).unwrap_or_else(|| panic!("{path}: no language"));
        std::thread::Builder::new()
            .name(format!("deep-{path}"))
            .stack_size(2 << 20)
            .spawn(move || {
                extract(source.as_bytes(), &language)
                    .unwrap_or_else(|error| panic!("{path}: {error}"));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// The same 2 MiB-stack constraint as [`extract_on_a_small_stack`], but
    /// returns the outline names so a Nix case can assert the binding nested
    /// inside the nest was still found. A walk that abandoned descent under
    /// stack pressure would return `Ok` with a truncated outline; asserting
    /// the name catches that where `is_ok` alone would pass.
    fn extract_names_on_a_small_stack(path: &'static str, source: String) -> Vec<String> {
        extract_outline_on_a_small_stack(path, source)
            .into_iter()
            .map(|symbol| symbol.name)
            .collect()
    }

    /// [`extract_names_on_a_small_stack`] returning the stored outline
    /// symbols, so a case can assert signature fields as the record holds
    /// them, not just names.
    fn extract_outline_on_a_small_stack(
        path: &'static str,
        source: String,
    ) -> Vec<aft_store::content::OutlineSymbol> {
        let language =
            language_for(path, source.as_bytes()).unwrap_or_else(|| panic!("{path}: no language"));
        std::thread::Builder::new()
            .name(format!("deep-names-{path}"))
            .stack_size(2 << 20)
            .spawn(move || {
                let record = extract(source.as_bytes(), &language)
                    .unwrap_or_else(|error| panic!("{path}: {error}"));
                let RecordBody::Parsed { body, .. } = record.data else {
                    panic!("{path}: a parsed language gives a parsed record");
                };
                body.outline.unwrap_or_else(|| panic!("{path}: no outline"))
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn nix_deeply_nested_parens_extracts_binding_on_a_small_stack() {
        // nix_collect_entry descends the paren/let/apply wrapper chain once
        // per level; a nest this deep had to be carried on the heap, and the
        // binding wrapped inside it still has to be reported.
        // Alternate the wrappers exactly as the wrappers come: parentheses
        // and `let … in` layers interleaved, one binding wrapped inside.
        let mut source = "{ deep = 1; }".to_string();
        for level in 0..NESTING {
            source = if level % 2 == 0 {
                format!("({source})")
            } else {
                // The `let` layers bind a sibling flag and leave the wrapped
                // expression as the body: entry discovery descends bodies
                // syntactically and never resolves variable references (no
                // evaluation), so the entry must stay an expression.
                format!("let flag_{level} = true; in {source}")
            };
        }
        let source = format!("{source}\n");
        assert_nix_fixture_parses_clean(&source);
        let names = extract_names_on_a_small_stack("deep.nix", source);
        assert!(names.iter().any(|name| name == "deep"), "{names:?}");
    }

    #[test]
    fn nix_deeply_nested_formal_default_extracts_binding_on_a_small_stack() {
        // nix_comment_ranges branches over every non-body child of a function
        // header, including a formal's default value; a default nested this
        // deep had to be carried on the heap, and the function binding inside
        // it still has to be reported.
        // A comment sits inside the innermost wrapper so the doc-comment
        // walk traverses the full depth with real comments in range. That
        // core comment sits at byte ~10,016 of the header, past the 1024-byte
        // signature truncation every outline symbol passes through before
        // storage (extract_symbols_from_tree_with, cloned into the outline
        // at callgraph.rs:1784-1787), so it cannot answer whether comments
        // are stripped at depth; a second comment sits right after the
        // outermost paren, inside the retained prefix, where its presence
        // would prove the splice failed — the same placement rule the
        // attrset test above uses with `# early`. The `# c` assertion stays
        // as a latent guard should the window ever widen; the deep region
        // itself is oracled where no cap has run yet, in
        // nix_deep_formal_comment_strips_below_the_window_in_the_parser.
        let source = format!(
            "{{ f = {{ x ? ( # outer\n{} ) }}: x; }}\n",
            nested("(", "# c\n1", ")")
        );
        assert_nix_fixture_parses_clean(&source);
        let outline = extract_outline_on_a_small_stack("deep_formal.nix", source);
        let binding = outline
            .iter()
            .find(|symbol| symbol.name == "f")
            .expect("f must survive the nest");
        assert!(
            !binding
                .signature
                .as_deref()
                .is_some_and(|s| s.contains("# c")),
            "the reviewer's named comment must stay out of the signature: {:?}",
            binding.signature
        );
        let signature = binding
            .signature
            .as_deref()
            .expect("f is a function binding and carries a signature");
        assert!(
            !signature.contains('#'),
            "header comments must be spliced out of f's signature: {signature}"
        );
    }

    #[test]
    fn nix_deeply_nested_attrset_and_list_values_complete_comments_on_a_small_stack() {
        // The spec's literal shape: attrset and list values alternating ten
        // thousand deep with comments inside. The nest hangs off a formal
        // default so `nix_comment_ranges` — the walker hardened for exactly
        // this traversal — carries it on the heap worklist, and the function
        // binding's signature and doc-comment attachment still have to
        // complete on the 2 MiB stack. Three oracles, each able to fail:
        // the name proves entry descent completed (with the RED-transplant
        // evidence pinning the overflow this fixture used to cause); the
        // `# early` comment sits inside the header window that survives
        // signature truncation, so a comment-free root signature fails if
        // the splice walk skips header comments; the `# TODO deep` marker
        // harvested from the core proves the marker walk reached the
        // ten-thousand-deep level.
        let mut nest = String::new();
        let mut closes: Vec<&str> = Vec::with_capacity(NESTING);
        for layer in 0..NESTING {
            if layer % 2 == 0 {
                // The outermost attrset carries `# early` inside the header
                // byte range: retained by signature truncation, so a splice
                // regression leaves `#` in the stored signature.
                if layer == 0 {
                    nest.push_str("{ # early\n wrap = ");
                } else {
                    nest.push_str("{ wrap = ");
                }
                closes.push("; }");
            } else {
                nest.push_str("[ ");
                closes.push(" ]");
            }
        }
        nest.push_str("{ # TODO deep\ndeep = 1; }");
        for close in closes.iter().rev() {
            nest.push_str(close);
        }
        // Formal default position: a non-body child of the function header,
        // which the signature walk traverses for comment splicing.
        let src = format!("{{ root = {{ x ? {nest} }}: x; }}\n");
        assert_nix_fixture_parses_clean(&src);
        let (names, todo_at_core, root_signature) = std::thread::Builder::new()
            .name("deep-comments-deep_values.nix".to_string())
            .stack_size(2 << 20)
            .spawn(move || {
                let record = extract(src.as_bytes(), "nix")
                    .unwrap_or_else(|error| panic!("deep_values.nix: {error}"));
                let RecordBody::Parsed { body, .. } = record.data else {
                    panic!("deep_values.nix: a parsed language gives a parsed record");
                };
                let outline = body.outline.unwrap_or_default();
                let names: Vec<String> = outline.iter().map(|symbol| symbol.name.clone()).collect();
                let root_signature = outline
                    .iter()
                    .find(|symbol| symbol.name == "root")
                    .and_then(|symbol| symbol.signature.clone());
                let todo = record
                    .todos
                    .as_ref()
                    .and_then(|todos| todos.items.as_ref())
                    .is_some_and(|items| items.iter().any(|marker| marker.marker == "TODO"));
                (names, todo, root_signature)
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(
            names.iter().any(|name| name == "root"),
            "entry binding must survive the value nest: {names:?}"
        );
        assert!(
            todo_at_core,
            "the TODO comment at the ten-thousand-deep core must be harvested"
        );
        let root_signature = root_signature.expect("the formal-default header is the signature");
        assert!(
            !root_signature.contains('#'),
            "header comments must be spliced out at depth: {root_signature}"
        );
    }

    /// One test per language, so a stack overflow names the language that
    /// caused it.
    macro_rules! deep_nesting_tests {
        ($($name:ident: $path:literal => $source:expr;)*) => {$(
            #[test]
            fn $name() {
                extract_on_a_small_stack($path, $source);
            }
        )*};
    }

    mod deeply_nested_files_extract_on_a_small_stack {
        use super::{extract_on_a_small_stack, nested, NESTING};

        deep_nesting_tests! {
            swift: "deep.swift" => format!("import Foundation\nlet x = {}\n", nested("(", "1", ")"));
            kotlin: "deep.kt" => format!("import a.b\nval x = {}\n", nested("(", "1", ")"));
            csharp: "deep.cs" => format!("using System;\nclass C {{ int x = {}; }}\n", nested("(", "1", ")"));
            c_expression: "deep.c" => format!("#include <stdio.h>\nint x = {};\n", nested("(", "1", ")"));
            c_preprocessor: "deep_if.c" => nested("#ifdef A\n", "#include <stdio.h>\n", "#endif\n");
            cpp: "deep.cpp" => format!("#include <vector>\nint x = {};\n", nested("(", "1", ")"));
            cuda: "deep.cu" => format!("#include <cuda.h>\nint x = {};\n", nested("(", "1", ")"));
            metal: "deep.metal" => format!("#include <metal_stdlib>\nint x = {};\n", nested("(", "1", ")"));
            objc: "deep.m" => format!("#import <Foundation/Foundation.h>\nint x = {};\n", nested("(", "1", ")"));
            typescript: "deep.ts" => format!("import {{ a }} from './a';\nconst x = {};\n", nested("(", "1", ")"));
            tsx: "deep.tsx" => format!("import {{ a }} from './a';\nconst x = {};\n", nested("(", "1", ")"));
            javascript: "deep.js" => format!("import {{ a }} from './a';\nconst x = {};\n", nested("(", "1", ")"));
            python: "deep.py" => format!("import os\nx = {}\n", nested("(", "1", ")"));
            rust: "deep.rs" => format!("use std::fmt;\nfn f() {{ let x = {}; }}\n", nested("(", "1", ")"));
            rust_macro_tokens: "deep_macro.rs" => format!("fn f() {{ m!{}; }}\n", nested("(", "x", ")"));
            rust_field_chain: "deep_field.rs" => format!("fn f(a: A) {{ a{}.g(); }}\n", ".b".repeat(NESTING));
            rust_use_tree: "deep_use.rs" => format!("use {};\n", nested("a::{", "b", "}"));
            cpp_qualified_name: "deep_name.cpp" => format!("int x = {}f();\n", "a::".repeat(NESTING));
            javascript_closures: "deep_closures.js" => format!("const f = {};\n", nested("() => (", "g()", ")"));
            yaml_mappings: "deep_map.yaml" => format!("image: {}\n", nested("{a: ", "1", "}"));
            go: "deep.go" => format!("package p\nimport \"fmt\"\nvar x = {}\n", nested("(", "1", ")"));
            zig: "deep.zig" => format!("const std = @import(\"std\");\nconst x = {};\n", nested("(", "1", ")"));
            bash: "deep.sh" => format!("source ./a.sh\n{}\n", nested("( ", "true", " )"));
            html: "deep.html" => nested("<div>", "<h1>x</h1>", "</div>");
            html_heading: "deep_heading.html" => format!("<h1>{}</h1>\n", nested("<b>", "x", "</b>"));
            // No Markdown case: the Markdown grammar's external scanner
            // aborts on deeply nested block quotes while parsing, because
            // its saved state outgrows tree-sitter's fixed buffer. That is a
            // parser limit, separate from the walks this test covers.
            solidity: "deep.sol" => format!("import \"./a.sol\";\ncontract C {{ function f() public {{ uint x = {}; }} }}\n", nested("(", "1", ")"));
            scss: "deep.scss" => format!("@use 'a';\n{}\n", nested("a { ", "color: red;", " }"));
            vue: "deep.vue" => format!("<template>{}</template>\n<script>\nimport a from './a';\nconst x = {};\n</script>\n", nested("<div>", "x", "</div>"), nested("(", "1", ")"));
            json: "deep.json" => nested("[", "1", "]");
            scala: "deep.scala" => format!("import a.b\nobject O {{ val x = {} }}\n", nested("(", "1", ")"));
            java: "deep.java" => format!("import a.b;\nclass C {{ int x = {}; }}\n", nested("(", "1", ")"));
            ruby: "deep.rb" => format!("require 'a'\nx = {}\n", nested("(", "1", ")"));
            php_expression: "deep.php" => format!("<?php\nuse A\\B;\n$x = {};\n", nested("(", "1", ")"));
            lua: "deep.lua" => format!("local a = require('a')\nlocal x = {}\n", nested("(", "1", ")"));
            perl: "deep.pl" => format!("use strict;\nmy $x = {};\n", nested("(", "1", ")"));
            yaml: "deep.yaml" => format!("x: {}\n", nested("[", "1", "]"));
            pascal: "deep.pas" => format!("program P;\nuses SysUtils;\nbegin\n  x := {};\nend.\n", nested("(", "1", ")"));
            r: "deep.R" => format!("library(a)\nx <- {}\n", nested("(", "1", ")"));
            groovy: "deep.groovy" => format!("import a.b\ndef x = {}\n", nested("(", "1", ")"));
            toml: "deep.toml" => format!("x = {}\n", nested("[", "1", "]"));
            // Nested Rust modules and PHP namespace blocks have narrower tests
            // next to their walks (in the dead-code scanner and the PHP import
            // collector): a whole file of them spends minutes in outline
            // passes whose cost grows with the square of the depth.
        }
    }
}

/// The index keeps nothing from a second name of a file in a closed folder.
#[cfg(test)]
#[test]
fn a_scan_does_not_read_a_second_name_of_a_closed_file() {
    use aft_store::scan::{scan, ContentKind, ContentSink};
    #[derive(Default)]
    struct Paths(std::sync::Mutex<Vec<Vec<u8>>>);
    impl ContentSink for Paths {
        fn read(&self, path: &[u8], _: aft_store::ids::ContentKey, _: ContentKind, _: &[u8]) {
            self.0.lock().unwrap().push(path.to_vec());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (root, closed) = (base.join("root"), base.join("closed"));
    for folder in [&root, &closed] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("own.rs"), "fn own() {}\n").unwrap();
    }
    std::fs::hard_link(root.join("own.rs"), root.join("copy.rs")).unwrap();
    std::fs::hard_link(closed.join("own.rs"), root.join("second.rs")).unwrap();
    aft_base::opened_floor::register([closed], []);
    let paths = Paths::default();
    let done = scan(&root, &scan_policy(), None, &paths).unwrap();
    let mut read = paths.0.into_inner().unwrap();
    read.sort();
    assert_eq!(read, [b"copy.rs".to_vec(), b"own.rs".to_vec()]);
    assert_eq!(done.counters.unreadable, 1);
}
