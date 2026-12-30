use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::context::{AppContext, WorkerSearchTool};
use crate::protocol::Response;

use super::multi_path::{canonical_key, resolve_path_or_multi, SearchPathResolution};
pub(crate) mod language;
use language::AstLanguage;

pub(crate) struct AstScope {
    pub files: Vec<PathBuf>,
    pub scope_warnings: Vec<String>,
    pub no_files_matched_scope: bool,
    /// Folders a replacement left out because of their name although they hold
    /// files it was asked to change, relative to the project root. Always
    /// empty for searches.
    pub skipped_folders: Vec<String>,
}

/// Folder names that usually hold build output or dependencies, so the walk
/// leaves them out. A project can also keep its own source in one of them.
const OUTPUT_FOLDER_NAMES: [&str; 4] = ["build", "dist", "target", "venv"];

/// Output-named folders a walk left out. Ignored folders never get here.
type SkippedFolders = Arc<Mutex<Vec<PathBuf>>>;

struct SearchRoot {
    path: PathBuf,
    label: Option<String>,
}

#[allow(clippy::too_many_arguments)]
// Searches supply a read session; replacement scopes retain write authorization.
// `session` is the calling session for both.
pub(crate) fn collect_ast_files(
    req_id: &str,
    session: &str,
    read_session: Option<&str>,
    command: &str,
    ctx: &AppContext,
    project_root: &Path,
    lang: &AstLanguage,
    paths: &[String],
    globs: &[String],
) -> Result<AstScope, Response> {
    refuse_unusable_globs(req_id, command, globs)?;
    let search_tool = read_session.map(|_| WorkerSearchTool::AstGrepSearch);
    let mut roots = resolve_roots(req_id, read_session, ctx, project_root, paths, search_tool)?;
    if read_session.is_none() {
        for root in &mut roots {
            keep_language_link(ctx, lang, root);
        }
    }

    for root in &roots {
        if !root.path.exists() {
            return Err(Response::error(
                req_id,
                "path_not_found",
                format!(
                    "{}: search path does not exist: {}",
                    command,
                    root.path.display()
                ),
            ));
        }
    }

    let incomplete = |error: ignore::Error| {
        Response::error_with_data(
            req_id,
            "incomplete_analysis",
            format!("SystemVerilog AST scope could not be enumerated: {error}"),
            serde_json::json!({"complete": false}),
        )
    };
    let skipped = SkippedFolders::default();
    let mut files = walk_roots(project_root, &roots, lang, globs, &skipped).map_err(incomplete)?;
    // Only the named folders were checked so far. A replacement shows what it
    // finds too, so it leaves out the same files as a search.
    if files.iter().any(|file| !file.starts_with(project_root)) {
        let readable = ctx.found_file_check(req_id, session)?;
        files.retain(|file| file.starts_with(project_root) || readable(file));
    }
    let scope_warnings =
        scope_warnings(project_root, &roots, lang, globs, &files).map_err(incomplete)?;
    let no_files_matched_scope = files.is_empty();
    let skipped_folders = if read_session.is_none() {
        let skipped = std::mem::take(&mut *skipped.lock().expect("skipped folder list"));
        folders_with_files(project_root, skipped, lang, globs, &files).map_err(incomplete)?
    } else {
        Vec::new()
    };

    Ok(AstScope {
        files,
        scope_warnings,
        no_files_matched_scope,
        skipped_folders,
    })
}

/// The skipped folders that hold a file of this language the globs allow and
/// no other root covered, as sorted display paths.
fn folders_with_files(
    project_root: &Path,
    skipped: Vec<PathBuf>,
    lang: &AstLanguage,
    globs: &[String],
    files: &[PathBuf],
) -> Result<Vec<String>, ignore::Error> {
    let mut folders = Vec::new();
    for path in skipped {
        if files.iter().any(|file| file.starts_with(&path)) {
            continue;
        }
        let root = SearchRoot { path, label: None };
        let found = walk_root(
            project_root,
            &root,
            lang,
            globs,
            1,
            &SkippedFolders::default(),
        )?;
        if !found.is_empty() {
            folders.push(
                root.path
                    .strip_prefix(project_root)
                    .unwrap_or(&root.path)
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
    }
    folders.sort();
    folders.dedup();
    Ok(folders)
}

fn resolve_roots(
    req_id: &str,
    read_session: Option<&str>,
    ctx: &AppContext,
    project_root: &Path,
    paths: &[String],
    search_tool: Option<WorkerSearchTool>,
) -> Result<Vec<SearchRoot>, Response> {
    if paths.is_empty() {
        return Ok(vec![SearchRoot {
            path: project_root.to_path_buf(),
            label: None,
        }]);
    }

    let mut roots = Vec::new();
    for path in paths {
        match resolve_path_or_multi(
            path,
            project_root,
            |candidate| match (read_session, search_tool) {
                (Some(session), Some(search_tool)) => {
                    ctx.validate_search_path(req_id, session, candidate, search_tool)
                }
                (Some(session), None) => ctx.validate_read_path(req_id, session, candidate),
                (None, _) => ctx.validate_path(req_id, candidate),
            },
            req_id,
        )? {
            SearchPathResolution::Single(root) => roots.push(SearchRoot {
                path: root,
                label: Some(path.clone()),
            }),
            SearchPathResolution::Multi(expanded) => {
                roots.extend(expanded.into_iter().map(|root| SearchRoot {
                    label: Some(root.display().to_string()),
                    path: root,
                }));
            }
        }
    }

    Ok(dedupe_search_roots(roots))
}

/// Goes by the link that the caller named if only its name tells the language
/// of the file it leads to, for example `app.ts` for `store/3f2a`. A replacement
/// still checks and writes the file behind it.
fn keep_language_link(ctx: &AppContext, lang: &AstLanguage, root: &mut SearchRoot) {
    let Some(label) = &root.label else { return };
    let named = ctx.resolve_relative_path(Path::new(label));
    if named.is_symlink()
        && !lang.matches_path(&root.path)
        && lang.matches_path(&named)
        && root.path.is_file()
    {
        root.path = named;
    }
}

fn dedupe_search_roots(roots: Vec<SearchRoot>) -> Vec<SearchRoot> {
    let mut deduped = Vec::new();
    for root in roots {
        let key = canonical_key(&root.path);
        if deduped
            .iter()
            .any(|existing: &SearchRoot| canonical_key(&existing.path) == key)
        {
            continue;
        }
        deduped.push(root);
    }
    deduped
}

fn scope_warnings(
    project_root: &Path,
    roots: &[SearchRoot],
    lang: &AstLanguage,
    globs: &[String],
    files: &[PathBuf],
) -> Result<Vec<String>, ignore::Error> {
    let mut warnings = Vec::new();
    let has_include_globs = globs.iter().any(|glob| !glob.starts_with('!'));

    for root in roots.iter().filter(|root| root.label.is_some()) {
        let has_files = if files.iter().any(|file| file.starts_with(&root.path)) {
            true
        } else if has_include_globs {
            // The already-collected list may be empty for this root only because
            // include globs filtered every language file out. In that ambiguous
            // case, do one unfiltered walk for the explicit root so we preserve
            // the existing diagnostic distinction: path has no files vs. glob
            // matched no files.
            !walk_root(
                project_root,
                root,
                lang,
                &[],
                usize::MAX,
                &SkippedFolders::default(),
            )?
            .is_empty()
        } else {
            false
        };

        if !has_files {
            warnings.push(format!(
                "{} → no files",
                root.label.as_deref().expect("explicit root label")
            ));
        }
    }

    let matched_relative_paths: HashSet<String> = files
        .iter()
        .map(|file| relative_path_for_globs(project_root, roots, file))
        .collect();

    for include_glob in globs.iter().filter(|glob| !glob.starts_with('!')) {
        // Compile each glob once and test every path against it; compiling it
        // again per path made this check cost a glob build per walked file.
        let matcher = glob_matcher(include_glob);
        if !matcher.is_some_and(|matcher| {
            matched_relative_paths
                .iter()
                .any(|path| matcher.matched(path, false).is_whitelist())
        }) {
            warnings.push(format!("{} → no files", include_glob));
        }
    }

    warnings.sort();
    warnings.dedup();
    Ok(warnings)
}

fn relative_path_for_globs(project_root: &Path, roots: &[SearchRoot], file: &Path) -> String {
    let filter_root = roots
        .iter()
        .find(|root| file.starts_with(&root.path))
        .map(|root| {
            if root.path.starts_with(project_root) {
                project_root
            } else {
                root.path.as_path()
            }
        })
        .unwrap_or(project_root);

    file.strip_prefix(filter_root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

fn glob_matcher(glob: &str) -> Option<ignore::overrides::Override> {
    #[cfg(test)]
    work_counters::GLOB_BUILDS.with(|count| count.set(count.get() + 1));
    let mut builder = ignore::overrides::OverrideBuilder::new("");
    builder.add(glob).ok()?;
    builder.build().ok()
}

fn walk_roots(
    project_root: &Path,
    roots: &[SearchRoot],
    lang: &AstLanguage,
    globs: &[String],
    skipped: &SkippedFolders,
) -> Result<Vec<PathBuf>, ignore::Error> {
    // One walk never yields a path twice (symlinks are not followed), so
    // canonicalizing every file to dedupe is only needed when several roots
    // can overlap. Canonicalizing is a filesystem call per file.
    if let [root] = roots {
        return walk_root(project_root, root, lang, globs, usize::MAX, skipped);
    }
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for root in roots {
        for file in walk_root(project_root, root, lang, globs, usize::MAX, skipped)? {
            #[cfg(test)]
            work_counters::FILE_CANONICALIZATIONS.with(|count| count.set(count.get() + 1));
            if seen.insert(canonical_key(&file)) {
                files.push(file);
            }
        }
    }
    Ok(files)
}

/// Per-thread counts of the filesystem and glob work a scope walk does, so
/// tests can pin it without timing anything.
#[cfg(test)]
mod work_counters {
    use std::cell::Cell;

    thread_local! {
        pub(super) static GLOB_BUILDS: Cell<usize> = const { Cell::new(0) };
        pub(super) static FILE_CANONICALIZATIONS: Cell<usize> = const { Cell::new(0) };
    }
}

/// Files of `lang` under `root` that the globs allow, at most `limit` of
/// them. Output-named folders it leaves out are added to `skipped`.
fn walk_root(
    project_root: &Path,
    root: &SearchRoot,
    lang: &AstLanguage,
    globs: &[String],
    limit: usize,
    skipped: &SkippedFolders,
) -> Result<Vec<PathBuf>, ignore::Error> {
    let filter_root = if root.path.starts_with(project_root) {
        project_root
    } else {
        root.path.as_path()
    };
    let overrides = build_overrides(filter_root, globs)?;

    let skipped = Arc::clone(skipped);
    let read_deny = crate::context::confinement::read_deny::current()
        .filter(|deny| deny.applies_below(&root.path));
    let mut builder = crate::project_walk::GuardedWalkBuilder::new(&root.path);
    // Prevent a disappearing child mount from making ReadDir::drop abort on ENXIO.
    builder.as_mut().same_file_system(true).hidden(true);
    crate::context::apply_project_ignore_rules(
        &mut builder,
        &root.path,
        if crate::data_layer::read_fence::active() {
            crate::project_walk::IgnoreFileAccess::Fenced
        } else {
            crate::project_walk::IgnoreFileAccess::Allowed
        },
    )
    .filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if read_deny.as_ref().is_some_and(|deny| {
            deny.leaves_out_walk_entry(
                entry.path(),
                entry.file_type().is_some_and(|kind| kind.is_dir()),
            )
        }) {
            return false;
        }

        let name = entry.file_name().to_string_lossy();
        if entry.file_type().map_or(false, |ft| ft.is_dir()) {
            if OUTPUT_FOLDER_NAMES.contains(&name.as_ref()) {
                skipped
                    .lock()
                    .expect("skipped folder list")
                    .push(entry.path().to_path_buf());
                return false;
            }
            return !crate::project_walk::has_linked_ignore_file(entry)
                && !matches!(
                    name.as_ref(),
                    "node_modules" | ".venv" | ".git" | "__pycache__" | ".tox"
                );
        }
        true
    });

    if let Some(overrides) = overrides {
        builder.as_mut().overrides(overrides);
    }

    let mut files = Vec::new();
    for entry in builder.build() {
        if lang.is_hdl() && aft_base::work_deadline::expired() {
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if lang.is_hdl() => return Err(error),
            Err(_) => continue,
        };
        crate::tool_progress::report();
        if entry.file_type().is_some_and(|kind| kind.is_file()) && lang.matches_path(entry.path()) {
            files.push(entry.into_path());
            if files.len() == limit {
                break;
            }
        }
    }
    Ok(files)
}

/// Refuses the call when a glob would not take part in the filter.
///
/// A dropped include glob widens the call to the whole project, and a dropped
/// exclude glob lets it into files it was told to leave alone, so neither may
/// be skipped quietly. Blank entries ask for nothing and stay allowed.
fn refuse_unusable_globs(req_id: &str, command: &str, globs: &[String]) -> Result<(), Response> {
    for glob in globs.iter().filter(|glob| !glob.trim().is_empty()) {
        let reason = match build_overrides(Path::new(""), std::slice::from_ref(glob)) {
            Ok(Some(filter)) if !filter.is_empty() => continue,
            // Globs follow gitignore syntax, where such a line is a comment.
            Ok(_) if glob.starts_with('#') => "a leading # starts a comment".to_string(),
            Ok(_) => "it has no pattern".to_string(),
            Err(ignore::Error::Glob { err, .. }) => err,
            Err(error) => error.to_string(),
        };
        return Err(Response::error(
            req_id,
            "invalid_request",
            format!(
                "{command}: invalid glob '{glob}': {reason}. No files were searched. To match [, ] or # literally, escape it with a backslash, or put the folder in paths."
            ),
        ));
    }
    Ok(())
}

fn build_overrides(
    root: &Path,
    globs: &[String],
) -> Result<Option<ignore::overrides::Override>, ignore::Error> {
    if globs.is_empty() {
        return Ok(None);
    }

    let mut override_builder = ignore::overrides::OverrideBuilder::new(root);
    for glob in globs {
        override_builder.add(glob)?;
    }
    override_builder.build().map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::parser::TreeSitterProvider;

    /// Scope collection must compile each include glob once (not once per
    /// walked file) and must not canonicalize every file of a single-root walk.
    #[test]
    fn single_root_scope_compiles_globs_once_and_skips_per_file_canonicalize() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        for index in 0..50 {
            std::fs::write(root.join(format!("src/f{index:02}.ts")), "const x = 1;\n").unwrap();
        }
        let config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        let ctx = crate::test_context(Box::new(TreeSitterProvider::new()), config);
        let lang = AstLanguage::from_str("typescript").unwrap();
        let globs = vec!["src/**".to_string(), "missing/**".to_string()];

        let globs_before = work_counters::GLOB_BUILDS.with(|count| count.get());
        let canon_before = work_counters::FILE_CANONICALIZATIONS.with(|count| count.get());
        let scope = match collect_ast_files(
            "scope",
            "scope-session",
            Some("scope-session"),
            "ast_search",
            &ctx,
            &root,
            &lang,
            &[],
            &globs,
        ) {
            Ok(scope) => scope,
            Err(_) => panic!("scope collection failed"),
        };
        let glob_builds = work_counters::GLOB_BUILDS.with(|count| count.get()) - globs_before;
        let canonicalizations =
            work_counters::FILE_CANONICALIZATIONS.with(|count| count.get()) - canon_before;

        assert_eq!(scope.files.len(), 50);
        assert_eq!(
            scope.scope_warnings,
            vec!["missing/** → no files".to_string()]
        );
        assert_eq!(glob_builds, 2, "one glob build per include glob");
        assert_eq!(
            canonicalizations, 0,
            "a single root needs no per-file dedupe"
        );
    }

    /// Overlapping roots still dedupe files that both walks reach.
    #[test]
    fn overlapping_roots_still_dedupe_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("src/inner")).unwrap();
        std::fs::write(root.join("src/a.ts"), "const a = 1;\n").unwrap();
        std::fs::write(root.join("src/inner/b.ts"), "const b = 1;\n").unwrap();
        let lang = AstLanguage::from_str("typescript").unwrap();
        let roots = vec![
            SearchRoot {
                path: root.join("src"),
                label: Some("src".into()),
            },
            SearchRoot {
                path: root.join("src/inner"),
                label: Some("src/inner".into()),
            },
        ];
        let mut files = walk_roots(&root, &roots, &lang, &[], &SkippedFolders::default()).unwrap();
        files.sort();
        assert_eq!(
            files,
            vec![root.join("src/a.ts"), root.join("src/inner/b.ts")]
        );
    }
}
