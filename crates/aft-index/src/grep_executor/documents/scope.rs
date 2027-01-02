use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use aft_documents::Format;

use super::super::{
    collect_fallback_walk, explicit_file_matches, fallback_walk_budget, fallback_walk_limit,
    GrepParams, GrepScope, PathFilters,
};
use crate::data_layer::host::{IndexHost, TextSource, TextView};
use crate::data_layer::text_scope::{self, ViewScope};
use crate::document_list::document_limit;
use crate::pattern_compile::{compile, CompileOpts, CompileResult, CompiledPattern, LiteralSearch};

pub(super) struct Candidate {
    pub(super) path: PathBuf,
    pub(super) list_root: Arc<Path>,
    pub(super) listed_name: bool,
    modified: SystemTime,
    pub(super) picture: bool,
    pub(super) recognize_picture: bool,
    pub(super) omit_picture: bool,
}

#[derive(Default)]
pub struct PictureSelection {
    pub includes: PathFilters,
    pub paths: Option<PathFilters>,
    /// At least one of the request's selectors can only name pictures.
    pub only: bool,
}

pub(super) struct Candidates {
    pub(super) files: Vec<Candidate>,
    pub(super) excess: usize,
    pub(super) incomplete: bool,
    pub(super) omitted: Omitted,
    pub(super) excess_mail: Vec<PathBuf>,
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
    scope: &mut GrepScope,
    project: &Path,
    filters: &PathFilters,
    params: &GrepParams,
    named_files: &[PathBuf],
    named_formats: &[Format],
    pictures: &PictureSelection,
    scans: bool,
    notes: bool,
    deadline: Instant,
    reuse_walk: bool,
) -> Option<Candidates> {
    let mut files = HashMap::new();
    let mut note_folders = HashMap::new();
    let mut picture_folders = HashMap::new();
    let mut omitted = Omitted::default();
    let mut incomplete = false;
    let current = view(ctx);
    let canonical_root: Arc<Path> = ctx
        .canonical_cache_root_opt()
        .unwrap_or_else(|| project.to_path_buf())
        .into();
    for root in &mut scope.roots {
        let named_file = named_files.contains(&root.search_root);
        if named_file
            && Format::candidate(&root.search_root, scans).is_none()
            && !(notes && crate::document_plane::is_note(&root.search_root))
        {
            continue;
        }
        let plain = named_file || is_plain(&root.search_root);
        if !crate::data_layer::read_fence::admits_walk_root(&root.search_root) {
            continue;
        }
        let filters = root.path_filters(filters, named_file);
        let photo_includes = root.path_filters(&pictures.includes, named_file);
        let check = root
            .external_read_request
            .as_ref()
            .map(|(request, session, resolved)| {
                ctx.external_grep_member_check(request, session, resolved.as_deref())
            });
        let list_root: Arc<Path> = root.held_source.as_ref().map_or_else(
            || Arc::from(root.search_root.as_path()),
            |source| Arc::from(source.0.view.root()),
        );
        let mut consider =
            |path: &Path, time: Option<SystemTime>, single_name, can_note_omission| {
                let format = Format::candidate(path, scans);
                let picture = format.is_some_and(Format::is_picture);
                let named_picture = picture
                    && (named_file
                        || photo_includes.matches_include_name(&root.filter_root, path)
                        || pictures
                            .paths
                            .as_ref()
                            .is_some_and(|paths| paths.matches(&root.filter_root, path)));
                if format.is_none() && !(notes && plain && crate::document_plane::is_note(path)) {
                    return;
                }
                // The first document counts even when the time is up. Without
                // one, a late search would blame the index instead of saying
                // that documents are still being read.
                if !files.is_empty() && Instant::now() >= deadline {
                    incomplete = true;
                    return;
                }
                if params
                    .path_exclusion
                    .is_some_and(|exclude| exclude(path, project))
                    || crate::data_layer::read_fence::refuses(path)
                    || aft_base::read_deny::holds(path)
                    || check
                        .as_ref()
                        .is_some_and(|check| !check(path, single_name))
                {
                    return;
                }
                let outside_picture_scope = picture
                    && !named_picture
                    && (!plain || !crate::document_plane::plain_parent(path, &mut picture_folders));
                if let Some(format) = format {
                    if !picture && !plain && !format.is_mail() && !named_formats.contains(&format) {
                        if can_note_omission {
                            omitted.add(path, format);
                        }
                        return;
                    }
                } else if !crate::document_plane::plain_parent(path, &mut note_folders) {
                    return;
                }
                let recognize_picture = named_picture && (named_file || pictures.only);
                let list_root = if path.starts_with(&canonical_root) {
                    canonical_root.clone()
                } else if root.held_source.is_none() && named_file {
                    Arc::from(path.parent().unwrap_or(path))
                } else {
                    list_root.clone()
                };
                let omit_picture = outside_picture_scope
                    || (picture && !recognize_picture && {
                        let indexed_root = list_root.clone();
                        !crate::bounded_io::run(path, Some(deadline), move |path| {
                            Ok(crate::document_plane::picture_can_fill(
                                &indexed_root,
                                &path,
                            ))
                        })
                        .unwrap_or(false)
                    });
                files
                    .entry(path.to_path_buf())
                    .and_modify(|candidate: &mut Candidate| {
                        candidate.recognize_picture |= recognize_picture;
                        candidate.omit_picture &= omit_picture;
                        candidate.listed_name &= !named_file;
                    })
                    .or_insert_with(|| Candidate {
                        path: PathBuf::new(),
                        listed_name: !named_file,
                        picture,
                        recognize_picture,
                        omit_picture,
                        modified: if picture && !recognize_picture {
                            SystemTime::UNIX_EPOCH
                        } else {
                            time.or_else(|| {
                                // A timestamp used to order the candidates is not
                                // a required file read. Preserve the partial search
                                // when looking one up reaches the request deadline.
                                let read = crate::bounded_io::with_optional_read(|| {
                                    crate::bounded_io::metadata(path)
                                        .and_then(|metadata| metadata.modified())
                                });
                                incomplete |= read.is_none();
                                read.and_then(Result::ok)
                            })
                            .unwrap_or(SystemTime::UNIX_EPOCH)
                        },
                        list_root,
                    });
            };
        if named_file {
            if explicit_file_matches(&root.filter_root, &root.search_root, &filters) {
                consider(
                    &root.search_root,
                    Some(SystemTime::UNIX_EPOCH),
                    false,
                    false,
                );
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
            // The view keeps a list of its documents. Notes are ordinary files of
            // it, and only a plain folder is asked for them.
            if let Some(listing) = source
                .filter(|_| notes && plain)
                .and_then(|source| ViewScope::for_source(source, &root.search_root))
            {
                if listing.is_whole_checkout() || listing.has_files() {
                    for (path, modified) in listing.listing_rows() {
                        if filters.matches(&root.filter_root, &path) {
                            consider(&path, Some(modified), false, true);
                        }
                    }
                    continue;
                }
            } else if let Some(listing) = source.and_then(|source| {
                ViewScope::for_documents(source.view.clone(), &root.search_root, scans)
            }) {
                if listing.covers_directory() {
                    for (path, modified) in listing.document_rows(scans) {
                        if filters.matches(&root.filter_root, &path) {
                            consider(&path, Some(modified), false, true);
                        }
                    }
                    continue;
                }
            }
        }
        let Some(walk) = crate::bounded_io::with_optional_read(|| {
            collect_fallback_walk(
                &root.filter_root,
                &root.search_root,
                &filters,
                project,
                params.path_exclusion,
                fallback_walk_limit(),
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(fallback_walk_budget()),
                root.ignored_target,
                check.is_some(),
                true,
            )
        }) else {
            incomplete = true;
            continue;
        };
        let complete = walk.progress.bound.is_none()
            && walk.progress.error.is_none()
            && walk.progress.skipped_foreign_mounts == 0;
        for (path, single_name, entry) in &walk.files {
            // When search needs a separate walk to discover mail, use only a
            // small name sample for the omission note. Grep reuses a complete
            // walk, so it can already account for every name in it.
            let can_note_omission = (reuse_walk && complete) || *entry <= 200;
            consider(path, None, *single_name, can_note_omission);
        }
        if reuse_walk && complete {
            root.document_walk = Some(std::sync::Arc::new(walk));
        }
        incomplete |= !complete;
    }
    if files.is_empty() && omitted.paths.is_empty() && !incomplete {
        return None;
    }
    // The map key already owns the path; move it into the candidate for reading.
    let mut files = files
        .into_iter()
        .map(|(path, mut candidate)| {
            candidate.path = path;
            candidate
        })
        .collect::<Vec<_>>();
    #[cfg(feature = "test-support")]
    let sort_started = Instant::now();
    files.sort_unstable_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    #[cfg(feature = "test-support")]
    if std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some() {
        eprintln!(
            "document_phase candidate_sort_ms={:.3}",
            sort_started.elapsed().as_secs_f64() * 1000.0
        );
    }
    let mut documents = 0;
    let admission_limit = document_limit();
    let mut excess_mail = Vec::new();
    files.retain(|file| {
        if file.picture {
            return true;
        }
        documents += 1;
        if documents <= admission_limit {
            return true;
        }
        if Format::from_name(&file.path).is_some_and(Format::is_mail) {
            excess_mail.push(file.path.clone());
        }
        false
    });
    let excess = documents.saturating_sub(admission_limit);
    Some(Candidates {
        files,
        excess,
        incomplete,
        omitted,
        excess_mail,
    })
}

/// Document names already seen while looking for searchable documents.
#[derive(Default)]
pub struct Omitted {
    paths: BTreeSet<PathBuf>,
    formats: BTreeSet<&'static str>,
}

impl Omitted {
    fn add(&mut self, path: &Path, format: Format) {
        self.formats.insert(format_name(format));
        self.paths.insert(path.to_path_buf());
    }

    pub fn note(&self, include: bool) -> Option<String> {
        (!self.paths.is_empty()).then(|| {
            let count = self.paths.len();
            let noun = if count == 1 { "document" } else { "documents" };
            let verb = if count == 1 { "wasn't" } else { "weren't" };
            let pronoun = if count == 1 { "it" } else { "them" };
            let advice = if include {
                format!("name {pronoun} with `include` to search {pronoun}.")
            } else {
                "name a document file in `path` to search it.".into()
            };
            let formats = self.formats.iter().copied().collect::<Vec<_>>().join(", ");
            format!("{count} {noun} ({formats}) {verb} searched; {advice}")
        })
    }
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
        Format::Jpeg | Format::Png | Format::Webp | Format::Tiff => "pictures",
        #[cfg(target_os = "macos")]
        Format::Heic => "pictures",
        Format::Unsupported(_) => "unsupported document",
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
