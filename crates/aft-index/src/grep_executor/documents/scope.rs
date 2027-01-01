use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use aft_documents::Format;

use super::super::{
    explicit_file_matches, fallback_walk_budget, fallback_walk_limit,
    for_each_bounded_fallback_walk_file_with_limits, GrepParams, GrepScope, PathFilters,
};
use crate::data_layer::host::{IndexHost, TextSource, TextView};
use crate::data_layer::text_scope::{self, ViewScope};
use crate::document_list::MAX_DOCUMENTS;
use crate::pattern_compile::{compile, CompileOpts, CompileResult, CompiledPattern, LiteralSearch};

pub(super) struct Candidate {
    pub(super) path: PathBuf,
    modified: SystemTime,
}

pub(super) struct Candidates {
    pub(super) files: Vec<Candidate>,
    pub(super) excess: usize,
    pub(super) incomplete: bool,
}

pub fn is_plain(root: &Path) -> bool {
    // At a checkout root, the marker answers the ordinary code-grep question
    // without setting up a repository absence probe or visiting any parents.
    if root.join(".git").symlink_metadata().is_ok() {
        return false;
    }
    // Repository discovery starts at a directory. An inconclusive probe must
    // not opt a repository into a document search.
    aft_base::git_probe::repository_absence_confirmed(root)
}

fn view(ctx: &impl IndexHost) -> Option<TextSource> {
    match text_scope::text_view(ctx) {
        TextView::Ready(source) => Some(source),
        TextView::Building | TextView::Unavailable => None,
    }
}

pub(super) fn candidates(
    ctx: &impl IndexHost,
    scope: &GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    deadline: Instant,
) -> Option<Candidates> {
    let active = scope
        .roots
        .iter()
        .filter_map(|root| {
            if named_files.contains(&root.search_root) {
                return Format::from_name(&root.search_root).map(|_| (root, true, true));
            }
            let plain = is_plain(&root.search_root);
            (plain || !named_formats.is_empty()).then_some((root, false, plain))
        })
        .collect::<Vec<_>>();
    if active.is_empty() {
        return None;
    }
    let mut files = HashMap::new();
    let mut incomplete = false;
    let current = view(ctx);
    for (root, named_file, plain) in active {
        if !crate::data_layer::read_fence::admits_walk_root(&root.search_root) {
            continue;
        }
        let filters = root.path_filters(filters, named_file);
        let check = root
            .external_read_request
            .as_ref()
            .map(|(request, session, resolved)| {
                ctx.external_grep_member_check(request, session, resolved.as_deref())
            });
        let mut consider = |path: &Path, time: Option<SystemTime>, single_name| {
            if !Format::from_name(path)
                .is_some_and(|format| plain || named_formats.contains(&format))
                || params
                    .path_exclusion
                    .is_some_and(|exclude| exclude(path, project))
                || crate::data_layer::read_fence::refuses(path)
                || check
                    .as_ref()
                    .is_some_and(|check| !check(path, single_name))
            {
                return;
            }
            files.entry(path.to_path_buf()).or_insert_with(|| {
                time.or_else(|| crate::bounded_io::metadata(path).ok()?.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH)
            });
        };
        if named_file {
            if explicit_file_matches(&root.filter_root, &root.search_root, &filters) {
                consider(&root.search_root, Some(SystemTime::UNIX_EPOCH), false);
            }
            continue;
        }
        if !root.ignored_target
            && !crate::data_layer::read_fence::active()
            && !aft_base::project_walk::WalkGuard::for_root(&root.search_root).is_active()
        {
            let source = root
                .held_source
                .as_ref()
                .map(|source| &source.0)
                .or(current.as_ref().filter(|_| root.use_index));
            if let Some(listing) =
                source.and_then(|source| ViewScope::for_source(source, &root.search_root))
            {
                if listing.is_whole_checkout() || listing.has_files() {
                    for (path, modified) in listing.listing_rows() {
                        if filters.matches(&root.filter_root, &path) {
                            consider(&path, Some(modified), false);
                        }
                    }
                    continue;
                }
            }
        }
        let progress = for_each_bounded_fallback_walk_file_with_limits(
            &root.filter_root,
            &root.search_root,
            &filters,
            project,
            params.path_exclusion,
            fallback_walk_limit(),
            deadline
                .saturating_duration_since(Instant::now())
                .min(fallback_walk_budget()),
            &mut |path, single_name| consider(path, None, single_name),
            root.ignored_target,
            check.is_some(),
            true,
        );
        incomplete |= progress.bound.is_some()
            || progress.error.is_some()
            || progress.skipped_foreign_mounts > 0;
    }
    let mut files = files
        .into_iter()
        .map(|(path, modified)| Candidate { path, modified })
        .collect::<Vec<_>>();
    files.sort_unstable_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    let excess = files.len().saturating_sub(MAX_DOCUMENTS);
    files.truncate(MAX_DOCUMENTS);
    Some(Candidates {
        files,
        excess,
        incomplete,
    })
}

/// A Git miss can name omitted document formats from a view already in hand.
/// It must not walk or open anything to produce the note.
pub fn omitted(
    ctx: &impl IndexHost,
    scope: &GrepScope,
    filters: &PathFilters,
    project: &Path,
    params: &GrepParams,
    searched: &[Format],
) -> Option<String> {
    let current = view(ctx);
    let mut paths = BTreeSet::new();
    let mut formats = BTreeSet::new();
    for root in &scope.roots {
        if root.ignored_target
            || is_plain(&root.search_root)
            || root.is_external
            || crate::data_layer::read_fence::active()
        {
            continue;
        }
        let source = root
            .held_source
            .as_ref()
            .map(|source| &source.0)
            .or(current.as_ref().filter(|_| root.use_index));
        let Some(listing) =
            source.and_then(|source| ViewScope::for_source(source, &root.search_root))
        else {
            continue;
        };
        let filters = root.path_filters(filters, false);
        for (file, _) in listing.listing_rows() {
            if let Some(format) = Format::from_name(&file) {
                if !searched.contains(&format)
                    && filters.matches(&root.filter_root, &file)
                    && !params
                        .path_exclusion
                        .is_some_and(|exclude| exclude(&file, project))
                    && !aft_base::read_deny::holds(&file)
                {
                    formats.insert(format_name(format));
                    paths.insert(file);
                }
            }
        }
    }
    (!paths.is_empty()).then(|| {
        let count = paths.len();
        let noun = if count == 1 { "document" } else { "documents" };
        let verb = if count == 1 { "wasn't" } else { "weren't" };
        format!(
            "{count} {noun} ({}) {verb} searched; name {} with `include` to search {}.",
            formats.into_iter().collect::<Vec<_>>().join(", "),
            if count == 1 { "it" } else { "them" },
            if count == 1 { "it" } else { "them" }
        )
    })
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Word => "Word",
        Format::Excel | Format::OldExcel => "Excel",
        Format::OpenSheet => "ODS",
        Format::OpenText => "ODT",
        Format::OpenPresentation => "ODP",
        Format::PowerPoint => "PowerPoint",
        Format::Epub => "EPUB",
        Format::Email | Format::Mailbox => "email",
        Format::Pdf => "PDF",
    }
}

#[cfg(test)]
#[test]
fn odf_hint_names_templates_with_their_document_family() {
    for (extension, label) in [
        ("odt", "ODT"),
        ("ott", "ODT"),
        ("odp", "ODP"),
        ("otp", "ODP"),
    ] {
        assert_eq!(
            format_name(Format::from_extension(extension).unwrap()),
            label
        );
    }
}

pub(super) fn nfc_pattern(pattern: &CompiledPattern) -> std::borrow::Cow<'_, CompiledPattern> {
    use std::borrow::Cow;
    match pattern {
        CompiledPattern::Literal(literal) => {
            if let Ok(needle) = std::str::from_utf8(&literal.needle) {
                if let Cow::Owned(nfc) = aft_documents::nfc(needle) {
                    return Cow::Owned(CompiledPattern::Literal(LiteralSearch {
                        needle: nfc.into_bytes(),
                        case_insensitive_ascii: literal.case_insensitive_ascii,
                    }));
                }
            }
        }
        CompiledPattern::Regex {
            raw_pattern,
            case_insensitive,
            ..
        } => {
            if let Cow::Owned(nfc) = aft_documents::nfc(raw_pattern) {
                if let CompileResult::Ok(compiled) = compile(
                    &nfc,
                    CompileOpts {
                        case_insensitive: *case_insensitive,
                        ..CompileOpts::default()
                    },
                ) {
                    return Cow::Owned(compiled);
                }
            }
        }
    }
    Cow::Borrowed(pattern)
}
