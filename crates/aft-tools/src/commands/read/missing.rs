//! The reply of a read whose file does not exist.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::commands::zoom::levenshtein_distance;
use crate::context::AppContext;
use crate::path_identity::normalize_path;
use crate::protocol::{RawRequest, Response};

/// Some folders have very many entries, so the reply looks at the first ones only.
const MAX_LISTED_ENTRIES: usize = 2_000;
const MAX_NAMES: usize = 3;
/// Each candidate needs a full path check, so a folder with many denied names
/// must not make the refusal slow.
const MAX_CHECKED_NAMES: usize = 12;
/// The time of an edit distance grows with the product of the two lengths.
const MAX_COMPARED_CHARS: usize = 100;

/// The first sentence alone. It tells only what the caller already named.
pub(super) fn plain(id: &str, path: &Path) -> Response {
    Response::error(
        id,
        "not_found",
        format!("read: file not found: {}", path.display()),
    )
}

/// The reply with the nearest folder that exists and similar names there, for
/// what this session may read. Text after the path is only ever added, because
/// callers compare the start of this message.
pub(super) fn response(req: &RawRequest, ctx: &AppContext, path: &Path) -> Response {
    // The hint is optional: a folder that answers too slowly must not replace
    // the reply that the file is missing.
    let nearest = crate::bounded_io::with_optional_read(|| nearest(req, ctx, path));
    let Some((folder, names)) = nearest.flatten() else {
        return plain(&req.id, path);
    };
    let similar = if names.is_empty() {
        String::new()
    } else {
        format!("; similar names there: `{}`", names.join("`, `"))
    };
    Response::error(
        &req.id,
        "not_found",
        format!(
            "read: file not found: {}. The nearest folder that exists is `{}`{similar}. If a different call or agent writes this file, wait for its result.",
            path.display(),
            folder.display()
        ),
    )
}

/// The nearest existing folder above `path` and up to [`MAX_NAMES`] similar
/// names in it. `None` when the session may not read that folder now: the
/// check never asks a person, because nobody asked to read the folder.
fn nearest(req: &RawRequest, ctx: &AppContext, path: &Path) -> Option<(PathBuf, Vec<String>)> {
    let (folder, wanted, is_parent) =
        crate::bounded_io::run(path, None, |path| Ok(nearest_folder(&path))).ok()??;
    if !admits(req, ctx, &folder) {
        return None;
    }
    // The caller asked for a file in the parent folder. It did not ask for
    // one in a higher folder, so outside the project only name that folder.
    let in_project = || {
        let config = ctx.config();
        let root = config.project_root.as_deref()?;
        Some(normalize_path(&folder).starts_with(normalize_path(root)))
    };
    if !is_parent && in_project() != Some(true) {
        return Some((folder, Vec::new()));
    }
    let names = crate::bounded_io::run(&folder, None, move |folder| {
        similar_names(&folder, &wanted, !is_parent)
    })
    .unwrap_or_default()
    .into_iter()
    .filter(|name| admits(req, ctx, &folder.join(name)))
    .take(MAX_NAMES)
    .collect();
    Some((folder, names))
}

fn admits(req: &RawRequest, ctx: &AppContext, path: &Path) -> bool {
    ctx.validate_read_path_without_approval(&req.id, req.session(), path)
        .is_ok()
}

/// The nearest folder above `path` that exists, the first name below it that
/// does not, and whether the folder is the parent of `path`.
fn nearest_folder(path: &Path) -> Option<(PathBuf, String, bool)> {
    let parent = path.parent()?;
    let folder = parent
        .ancestors()
        .find(|folder| !folder.as_os_str().is_empty() && folder.is_dir())?;
    let Component::Normal(wanted) = path.strip_prefix(folder).ok()?.components().next()? else {
        return None;
    };
    Some((
        folder.to_path_buf(),
        wanted.to_str()?.to_owned(),
        folder == parent,
    ))
}

/// At most [`MAX_CHECKED_NAMES`] names in `folder` close to `wanted`, best first.
/// Looks at no more than [`MAX_LISTED_ENTRIES`] entries and at no folder below.
fn similar_names(folder: &Path, wanted: &str, only_folders: bool) -> std::io::Result<Vec<String>> {
    let wanted = wanted.to_lowercase();
    let mut scored = Vec::new();
    for entry in listed(folder)?.flatten() {
        if crate::watcher_backend::flush::is_marker_path(&entry.path()) {
            continue;
        }
        let name = entry.file_name();
        // A name that is not plain text could break out of the quoted list.
        let Some(name) = name
            .to_str()
            .filter(|name| !name.contains(|c: char| c == '`' || c.is_control()))
        else {
            continue;
        };
        // The type comes from the listing. A link is not followed: on Windows,
        // its target can be a server that nobody approved.
        if only_folders && !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Some(score) = distance(&wanted, &name.to_lowercase()) {
            scored.push((score, name.to_owned()));
        }
    }
    scored.sort();
    Ok(scored
        .into_iter()
        .take(MAX_CHECKED_NAMES)
        .map(|(_, name)| name)
        .filter(|name| !has_other_names(&folder.join(name)))
        .collect())
}

fn listed(folder: &Path) -> std::io::Result<impl Iterator<Item = std::io::Result<fs::DirEntry>>> {
    Ok(fs::read_dir(folder)?.take(MAX_LISTED_ENTRIES))
}

/// Whether `path` leads to a file with more than one hard link, or to nothing. A
/// read of it can be refused because of its other name, which the path does not
/// show.
fn has_other_names(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).map_or(true, |entry| !entry.is_dir() && entry.nlink() > 1)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// How far two lowercase names are apart, or `None` when they are not similar.
fn distance(wanted: &str, name: &str) -> Option<usize> {
    let stem = |name: &str| match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_owned(),
        _ => name.to_owned(),
    };
    let (wanted_stem, name_stem) = (stem(wanted), stem(name));
    if wanted == name {
        return Some(0);
    }
    if wanted_stem == name_stem {
        return Some(1);
    }
    let (wanted_len, name_len) = (wanted.chars().count(), name.chars().count());
    let limit = (wanted_len.min(name_len) / 3).max(1);
    if wanted_len.max(name_len) <= MAX_COMPARED_CHARS && wanted_len.abs_diff(name_len) <= limit {
        let edits = levenshtein_distance(wanted, name);
        if edits <= limit {
            return Some(1 + edits);
        }
    }
    let shorter = wanted_stem.chars().count().min(name_stem.chars().count());
    let contained = name_stem.contains(&wanted_stem) || wanted_stem.contains(&name_stem);
    (shorter >= 4 && contained).then(|| 1_000 + wanted_len.abs_diff(name_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access_policy::{ask_route_guard, AskRoute};
    use crate::config::Config;
    use serde_json::json;

    const WAIT: &str = "If a different call or agent writes this file, wait for its result.";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    fn fixture(files: &[&str]) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::path_identity::canonicalize_normalized(temp.path());
        let (root, outside) = (base.join("root"), base.join("outside"));
        for folder in [&root, &outside] {
            fs::create_dir(folder).unwrap();
        }
        for file in files {
            let path = base.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "text\n").unwrap();
        }
        Fixture {
            _temp: temp,
            root,
            outside,
        }
    }

    fn message(f: &Fixture, denied: &[PathBuf], path: &Path) -> String {
        let mut config = Config {
            project_root: Some(f.root.clone()),
            ..Config::default()
        };
        config.sandbox.read_deny = denied.to_vec();
        let ctx = crate::test_context(Box::new(crate::language::StubProvider), config);
        let request = RawRequest {
            id: "missing".into(),
            command: "read".into(),
            session_id: Some("missing-session".into()),
            lsp_hints: None,
            params: json!({"file": path}),
        };
        let reply = crate::commands::read::handle_read(&request, &ctx);
        assert_eq!(reply.data["code"], "not_found", "{:?}", reply.data);
        reply.data["message"].as_str().unwrap().to_owned()
    }

    fn first_sentence(path: &Path) -> String {
        format!("read: file not found: {}", path.display())
    }

    #[test]
    fn read_missing_names_the_parent_and_three_similar_names() {
        let f = fixture(&[
            "root/src/config.rs",
            "root/src/config.tsx",
            "root/src/confg.ts",
            "root/src/config_live.ts",
            "root/src/zebra.md",
        ]);
        let path = f.root.join("src/config.ts");
        assert_eq!(
            message(&f, &[], &path),
            format!(
                "{}. The nearest folder that exists is `{}`; similar names there: `config.rs`, `config.tsx`, `confg.ts`. {WAIT}",
                first_sentence(&path),
                f.root.join("src").display()
            )
        );
    }

    #[test]
    fn read_missing_without_similar_names_leaves_that_part_out() {
        let f = fixture(&["root/src/zebra.md"]);
        let path = f.root.join("src/config.ts");
        assert_eq!(
            message(&f, &[], &path),
            format!(
                "{}. The nearest folder that exists is `{}`. {WAIT}",
                first_sentence(&path),
                f.root.join("src").display()
            )
        );
    }

    #[test]
    fn read_missing_folder_in_the_project_names_similar_folders_only() {
        let f = fixture(&["root/package/a.ts", "root/packages.md"]);
        let path = f.root.join("packages/src/a.ts");
        assert_eq!(
            message(&f, &[], &path),
            format!(
                "{}. The nearest folder that exists is `{}`; similar names there: `package`. {WAIT}",
                first_sentence(&path),
                f.root.display()
            )
        );
    }

    #[test]
    fn read_missing_never_tells_a_denied_name() {
        let f = fixture(&["root/src/config.rs", "root/src/config.key"]);
        let path = f.root.join("src/config.ts");
        let text = message(&f, &[f.root.join("src/config.key")], &path);
        assert!(text.contains("similar names there: `config.rs`."), "{text}");
        assert!(!text.contains("config.key"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn read_missing_never_tells_a_link_to_a_denied_file() {
        let f = fixture(&["root/src/zebra.md", "root/secret.txt"]);
        std::os::unix::fs::symlink(f.root.join("secret.txt"), f.root.join("src/config.key"))
            .unwrap();
        let text = message(
            &f,
            &[f.root.join("secret.txt")],
            &f.root.join("src/config.ts"),
        );
        assert!(!text.contains("config.key"), "{text}");
    }

    #[test]
    fn read_missing_outside_the_project_gives_only_the_first_sentence_and_no_ask() {
        let f = fixture(&["outside/config.rs"]);
        for path in [
            f.outside.join("config.ts"),
            f.outside.join("gone/config.ts"),
        ] {
            assert_eq!(message(&f, &[], &path), first_sentence(&path));
            let _route = ask_route_guard(Some(AskRoute::Consent {
                once: Vec::new(),
                launch: None,
            }));
            assert_eq!(message(&f, &[], &path), first_sentence(&path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_missing_never_tells_a_hard_link_of_a_denied_file() {
        let f = fixture(&["root/src/config.rs", "root/secret.txt"]);
        fs::hard_link(f.root.join("secret.txt"), f.root.join("src/config.key")).unwrap();
        std::os::unix::fs::symlink("config.key", f.root.join("src/config.txt")).unwrap();
        let text = message(
            &f,
            &[f.root.join("secret.txt")],
            &f.root.join("src/config.ts"),
        );
        assert!(text.contains("similar names there: `config.rs`."), "{text}");
        assert!(
            !text.contains("config.key") && !text.contains("config.txt"),
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_missing_does_not_follow_a_link_for_a_similar_folder() {
        let f = fixture(&["root/packages/main.rs"]);
        std::os::unix::fs::symlink(f.root.join("packages"), f.root.join("package1")).unwrap();
        let path = f.root.join("package/src/main.rs");
        let text = message(&f, &[], &path);
        assert!(text.contains("similar names there: `packages`."), "{text}");
    }

    #[test]
    fn read_missing_looks_at_a_limited_number_of_entries() {
        let f = fixture(&[]);
        let folder = f.root.join("many");
        fs::create_dir(&folder).unwrap();
        for index in 0..MAX_LISTED_ENTRIES + 50 {
            fs::write(folder.join(format!("config{index:05}")), "").unwrap();
        }
        let names = similar_names(&folder, "config", false).unwrap();
        assert_eq!(names.len(), MAX_CHECKED_NAMES);
        assert_eq!(listed(&folder).unwrap().count(), MAX_LISTED_ENTRIES);
    }

    #[test]
    fn read_missing_similarity_needs_a_close_name() {
        for (wanted, name) in [
            ("report.md", "report.txt"),
            ("index.ts", "indx.ts"),
            ("brief.md", "watch-brief.md"),
        ] {
            assert!(distance(wanted, name).is_some(), "{wanted} {name}");
        }
        for (wanted, name) in [
            ("report.md", ".env"),
            ("a.ts", "bc.rs"),
            ("index.ts", "main.rs"),
            ("log", "catalog.json"),
        ] {
            assert!(distance(wanted, name).is_none(), "{wanted} {name}");
        }
        let long = "a".repeat(MAX_COMPARED_CHARS);
        assert!(distance(&format!("{long}b"), &format!("{long}c")).is_none());
    }
}
