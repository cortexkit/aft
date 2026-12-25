use aft_base::network_share::look;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

pub use super::ignore_matcher::IgnoreMatcher;

#[doc(hidden)]
pub use crate::project_walk::apply_project_ignore_rules;

/// Where a rule comes from, in rising precedence. The scan asks every
/// `.aftignore` before any `.ignore`, and those before Git's rules, whichever
/// folder each lies in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum InputKind {
    Global,
    Exclude,
    Gitignore,
    Ignore,
    Aftignore,
}

impl InputKind {
    /// The files that hold a folder's rules.
    const FILES: [(&'static str, Self); 3] = [
        (".gitignore", Self::Gitignore),
        (".ignore", Self::Ignore),
        (".aftignore", Self::Aftignore),
    ];

    /// Git's rules of a repository say nothing about one nested inside it.
    fn stops_at_repository(self) -> bool {
        matches!(self, Self::Exclude | Self::Gitignore)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IgnoreInput {
    kind: InputKind,
    path: PathBuf,
    scope: PathBuf,
    bytes: Vec<u8>,
    nested: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct IgnoreInputSnapshot {
    root: PathBuf,
    inputs: Vec<IgnoreInput>,
    /// Repositories below the root, such as submodules, the deepest first.
    repositories: Vec<PathBuf>,
    content_hash: blake3::Hash,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum IgnoreRuleChange {
    Unchanged,
    AddOnly {
        retired_paths: Vec<PathBuf>,
        scopes: Vec<PathBuf>,
    },
    Scoped {
        affected_paths: Vec<PathBuf>,
        scopes: Vec<PathBuf>,
    },
    Full {
        scopes: Vec<PathBuf>,
    },
}

impl IgnoreInputSnapshot {
    #[doc(hidden)]
    pub fn collect(root: PathBuf, git_common_dir: Option<&Path>) -> Self {
        let mut inputs = Vec::new();
        if let Some(global_ignore) = ignore::gitignore::gitconfig_excludes_path() {
            push_input(
                &mut inputs,
                InputKind::Global,
                global_ignore,
                root.clone(),
                false,
            );
        }
        let info_exclude = git_common_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.join(".git"))
            .join("info")
            .join("exclude");
        push_input(
            &mut inputs,
            InputKind::Exclude,
            info_exclude,
            root.clone(),
            false,
        );
        for (name, kind) in InputKind::FILES {
            push_input(&mut inputs, kind, root.join(name), root.clone(), false);
        }

        // Ignore files below an excluded directory cannot affect membership.
        // Probe names in admitted directories rather than relying on the walk
        // to yield the files: an ignore file can itself have an ignored name.
        let mut repositories = Vec::new();
        for entry in crate::search_index::project_walk_builder(&root)
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_dir()))
        {
            #[cfg(test)]
            SNAPSHOT_DIRECTORY_VISITS.with(|visits| visits.set(visits.get() + 1));
            if entry.depth() == 0 {
                continue;
            }
            let folder = entry.into_path();
            for (name, kind) in InputKind::FILES {
                push_input(&mut inputs, kind, folder.join(name), folder.clone(), true);
            }
            // A submodule's checkout holds a `.git` file.
            if look::exists(&folder.join(".git")) {
                let exclude = folder.join(".git/info/exclude");
                push_input(
                    &mut inputs,
                    InputKind::Exclude,
                    exclude,
                    folder.clone(),
                    true,
                );
                repositories.push(folder);
            }
        }
        let depth = |path: &Path| path.components().count();
        inputs.sort_by(|left, right| {
            (left.kind, depth(&left.scope), &left.scope).cmp(&(
                right.kind,
                depth(&right.scope),
                &right.scope,
            ))
        });
        repositories.sort_by(|left, right| {
            (depth(right), left.as_path()).cmp(&(depth(left), right.as_path()))
        });

        let content_hash = hash_inputs(&root, &inputs, &repositories);
        Self {
            root,
            inputs,
            repositories,
            content_hash,
        }
    }

    #[doc(hidden)]
    pub fn changed_paths_match_bytes(&self, changed_paths: &[PathBuf]) -> bool {
        !changed_paths.is_empty()
            && changed_paths.iter().all(|changed_path| {
                self.inputs
                    .iter()
                    .find(|input| same_path(&input.path, changed_path))
                    .is_some_and(|input| {
                        look::read(changed_path).is_ok_and(|bytes| bytes == input.bytes)
                    })
            })
    }

    #[doc(hidden)]
    pub fn has_same_effective_inputs(&self, previous: Option<&Self>) -> bool {
        previous.is_some_and(|previous| {
            previous.content_hash == self.content_hash
                && previous.inputs == self.inputs
                && previous.repositories == self.repositories
        })
    }

    #[doc(hidden)]
    pub fn classify_against(
        &self,
        old: Option<&Self>,
        old_matcher: Option<&IgnoreMatcher>,
        new_matcher: Option<&IgnoreMatcher>,
    ) -> IgnoreRuleChange {
        let Some(old) = old else {
            return IgnoreRuleChange::Full {
                scopes: vec![self.root.clone()],
            };
        };
        if self.has_same_effective_inputs(Some(old)) {
            return IgnoreRuleChange::Unchanged;
        }

        let scopes = changed_scopes(old, self);
        if additions_only(old, self) {
            let retired_paths = membership_changes(
                &scopes,
                old_matcher,
                new_matcher,
                MembershipChange::NewlyIgnored,
            );
            return IgnoreRuleChange::AddOnly {
                retired_paths,
                scopes,
            };
        }
        if scopes.iter().any(|scope| scope == &self.root) {
            IgnoreRuleChange::Full { scopes }
        } else {
            let affected_paths =
                membership_changes(&scopes, old_matcher, new_matcher, MembershipChange::Any);
            IgnoreRuleChange::Scoped {
                affected_paths,
                scopes,
            }
        }
    }

    /// Compiles the rules. In one compiled list the last match wins, so the
    /// inputs go in by rising precedence.
    #[doc(hidden)]
    pub fn build_matcher(&self) -> Option<Arc<IgnoreMatcher>> {
        let project = self.compile(None)?;
        let nested = self
            .repositories
            .iter()
            .filter_map(|repository| Some((repository.clone(), self.compile(Some(repository))?)))
            .collect();
        let matcher = IgnoreMatcher::new(project, nested);
        (!matcher.is_empty()).then(|| Arc::new(matcher))
    }

    /// The rules for files whose innermost repository is `repository`, or for
    /// those in no nested one.
    fn compile(&self, repository: Option<&PathBuf>) -> Option<Gitignore> {
        let mut builder = GitignoreBuilder::new(&self.root);
        for input in self
            .inputs
            .iter()
            .filter(|input| self.applies(input, repository))
        {
            let contents = match std::str::from_utf8(&input.bytes) {
                Ok(contents) => contents,
                Err(error) => {
                    crate::slog_warn!(
                        "ignore rule input is not UTF-8 in {}: {}",
                        input.path.display(),
                        error
                    );
                    continue;
                }
            };
            for line in contents.lines() {
                let rewritten;
                let line = if input.nested {
                    let Ok(relative_dir) = input.scope.strip_prefix(&self.root) else {
                        continue;
                    };
                    let Some(value) =
                        crate::watcher_filter::rewrite_nested_ignore_line(relative_dir, line)
                    else {
                        continue;
                    };
                    rewritten = value;
                    rewritten.as_str()
                } else {
                    line
                };
                if let Err(error) = builder.add_line(Some(input.path.clone()), line) {
                    crate::slog_warn!(
                        "ignore rule parse error in {}: {}",
                        input.path.display(),
                        error
                    );
                }
            }
        }

        match builder.build() {
            Ok(matcher) => Some(matcher),
            Err(error) => {
                crate::slog_warn!("gitignore matcher build failed: {}", error);
                None
            }
        }
    }

    fn applies(&self, input: &IgnoreInput, repository: Option<&PathBuf>) -> bool {
        if input.kind == InputKind::Global {
            return true;
        }
        if input.kind.stops_at_repository() {
            let own = self
                .repositories
                .iter()
                .find(|repository| input.scope.starts_with(repository));
            return own == repository;
        }
        repository.is_none_or(|repository| {
            input.scope.starts_with(repository) || repository.starts_with(&input.scope)
        })
    }
}

#[cfg(test)]
thread_local! {
    static SNAPSHOT_DIRECTORY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn push_input(
    inputs: &mut Vec<IgnoreInput>,
    kind: InputKind,
    path: PathBuf,
    scope: PathBuf,
    nested: bool,
) {
    if !look::is_file(&path) {
        return;
    }
    match look::read(&path) {
        Ok(bytes) => inputs.push(IgnoreInput {
            kind,
            path,
            scope,
            bytes,
            nested,
        }),
        Err(error) => crate::slog_warn!("ignore rule read error in {}: {}", path.display(), error),
    }
}

fn hash_inputs(root: &Path, inputs: &[IgnoreInput], repositories: &[PathBuf]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aft-effective-ignore-inputs-v2\0");
    hasher.update(root.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    for input in inputs {
        // The source path is part of the effective input: identical nested rule
        // bytes in two directories have different matcher semantics.
        let path = input.path.to_string_lossy();
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update(&(input.bytes.len() as u64).to_le_bytes());
        hasher.update(&input.bytes);
    }
    for repository in repositories {
        hasher.update(b"\0repository\0");
        hasher.update(repository.to_string_lossy().as_bytes());
    }
    hasher.finalize()
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || look::canonicalize(left)
            .ok()
            .zip(look::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn changed_scopes(old: &IgnoreInputSnapshot, new: &IgnoreInputSnapshot) -> Vec<PathBuf> {
    let old_inputs = old
        .inputs
        .iter()
        .map(|input| (input.path.clone(), input))
        .collect::<BTreeMap<_, _>>();
    let new_inputs = new
        .inputs
        .iter()
        .map(|input| (input.path.clone(), input))
        .collect::<BTreeMap<_, _>>();
    let mut scopes = BTreeSet::new();
    // Git's rules above a repository stop or start applying inside it.
    for (one, other) in [(old, new), (new, old)] {
        scopes.extend(
            one.repositories
                .iter()
                .filter(|repository| !other.repositories.contains(repository))
                .cloned(),
        );
    }
    for path in old_inputs.keys().chain(new_inputs.keys()) {
        let changed = match (old_inputs.get(path), new_inputs.get(path)) {
            (Some(old), Some(new)) => old.bytes != new.bytes || old.scope != new.scope,
            _ => true,
        };
        if changed {
            let scope = old_inputs
                .get(path)
                .map(|input| &input.scope)
                .or_else(|| new_inputs.get(path).map(|input| &input.scope))
                .expect("changed ignore input has a scope");
            scopes.insert(scope.clone());
        }
    }
    collapse_scopes(scopes)
}

fn collapse_scopes(scopes: BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut scopes = scopes.into_iter().collect::<Vec<_>>();
    scopes.sort_by_key(|scope| scope.components().count());
    let mut collapsed = Vec::<PathBuf>::new();
    for scope in scopes {
        if collapsed.iter().any(|parent| scope.starts_with(parent)) {
            continue;
        }
        collapsed.push(scope);
    }
    collapsed
}

fn additions_only(old: &IgnoreInputSnapshot, new: &IgnoreInputSnapshot) -> bool {
    if old.repositories != new.repositories {
        return false;
    }
    let new_inputs = new
        .inputs
        .iter()
        .map(|input| (&input.path, input))
        .collect::<BTreeMap<_, _>>();
    let old_inputs = old
        .inputs
        .iter()
        .map(|input| (&input.path, input))
        .collect::<BTreeMap<_, _>>();
    let mut changed = false;
    for old_input in &old.inputs {
        let Some(new_input) = new_inputs.get(&old_input.path) else {
            return false;
        };
        if old_input.bytes == new_input.bytes {
            continue;
        }
        changed = true;
        if old_input.scope != new_input.scope
            || old_input.nested != new_input.nested
            || !appends_exclusions(&old_input.bytes, &new_input.bytes)
        {
            return false;
        }
    }
    for new_input in &new.inputs {
        if old_inputs.contains_key(&new_input.path) {
            continue;
        }
        changed = true;
        if !contains_only_exclusions(&new_input.bytes) {
            return false;
        }
    }
    changed
}

fn appends_exclusions(old: &[u8], new: &[u8]) -> bool {
    let Some(mut suffix) = new.strip_prefix(old) else {
        return false;
    };
    if suffix.is_empty() {
        return false;
    }
    if !old.is_empty() && !old.ends_with(b"\n") && !old.ends_with(b"\r") {
        let Some(stripped_suffix) = suffix
            .strip_prefix(b"\r\n")
            .or_else(|| suffix.strip_prefix(b"\n"))
            .or_else(|| suffix.strip_prefix(b"\r"))
        else {
            return false;
        };
        suffix = stripped_suffix;
        if suffix.is_empty() {
            return true;
        }
    }
    contains_only_exclusions(suffix)
}

fn contains_only_exclusions(bytes: &[u8]) -> bool {
    let Ok(contents) = std::str::from_utf8(bytes) else {
        return false;
    };
    contents
        .lines()
        .all(|line| line.is_empty() || line.starts_with('#') || !line.starts_with('!'))
}

#[derive(Clone, Copy)]
enum MembershipChange {
    Any,
    NewlyIgnored,
}

fn membership_changes(
    scopes: &[PathBuf],
    old_matcher: Option<&IgnoreMatcher>,
    new_matcher: Option<&IgnoreMatcher>,
    change: MembershipChange,
) -> Vec<PathBuf> {
    let mut paths = BTreeSet::new();
    for scope in scopes {
        let mut builder = ignore::WalkBuilder::new(scope);
        builder
            .same_file_system(true)
            .standard_filters(false)
            .hidden(false)
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return !matches!(
                        name.as_ref(),
                        "node_modules"
                            | "target"
                            | "venv"
                            | ".venv"
                            | ".git"
                            | "__pycache__"
                            | ".tox"
                            | "dist"
                            | "build"
                    );
                }
                true
            });
        for entry in builder.build().flatten() {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let path = entry.into_path();
            let old_ignored = matcher_ignores(old_matcher, &path);
            let new_ignored = matcher_ignores(new_matcher, &path);
            let include = match change {
                MembershipChange::Any => old_ignored != new_ignored,
                MembershipChange::NewlyIgnored => !old_ignored && new_ignored,
            };
            if include {
                paths.insert(path);
            }
        }
    }
    paths.into_iter().collect()
}

fn matcher_ignores(matcher: Option<&IgnoreMatcher>, path: &Path) -> bool {
    matcher.is_some_and(|matcher| {
        path.starts_with(matcher.path())
            && matcher
                .matched_path_or_any_parents(path, look::is_dir(&path))
                .is_ignore()
    })
}

/// A project tree whose `.gitignore` files hide part of it, written either as
/// a plain folder or as a git work tree, so each project walker can be checked
/// for the same file set in both.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod ignore_rules_fixture {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    /// Text every fixture file carries, so grep can prove which files the
    /// index holds.
    pub(crate) const NEEDLE: &str = "ignore_rules_needle";

    /// Source files no ignore rule touches.
    pub(crate) const VISIBLE_SOURCES: &[&str] =
        &["src/main.rs", "src/nested/keep.rs", "vendor/other.rs"];

    /// Files hidden by the top-level `.gitignore` (`vendor/deps/`, `*.log`)
    /// or by the nested `src/nested/.gitignore` (`generated/`).
    pub(crate) const IGNORED: &[&str] = &[
        "vendor/deps/lib.rs",
        "vendor/deps/inner/deep.rs",
        "trace.log",
        "src/nested/generated/out.rs",
    ];

    /// Write the fixture under `root`. With `git`, `root` also gets a `.git`
    /// directory, which is what makes the `ignore` crate treat it as a
    /// repository.
    #[doc(hidden)]
    pub fn write(root: &Path, git: bool) {
        let source = format!("fn marker() {{ {NEEDLE}(); }}\n");
        let mut files = vec![
            (".gitignore", "vendor/deps/\n*.log\n".to_string()),
            ("src/nested/.gitignore", "generated/\n".to_string()),
        ];
        for relative in VISIBLE_SOURCES.iter().chain(IGNORED) {
            files.push((relative, source.clone()));
        }
        for (relative, content) in files {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        if git {
            std::fs::create_dir_all(root.join(".git")).unwrap();
        }
    }

    /// Root-relative, `/`-separated paths, for comparing walks of the plain
    /// and the git copy of the fixture.
    #[doc(hidden)]
    pub fn relative_set<'a>(
        root: &Path,
        paths: impl IntoIterator<Item = &'a PathBuf>,
    ) -> BTreeSet<String> {
        paths
            .into_iter()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap_or_else(|_| panic!("{} is outside {}", path.display(), root.display()))
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    /// Assert a walk's file set holds every visible source and no ignored file.
    #[doc(hidden)]
    pub fn assert_honours_ignore_rules(walked: &BTreeSet<String>, label: &str) {
        for ignored in IGNORED {
            assert!(
                !walked.contains(*ignored),
                "{label}: {ignored} is excluded by a .gitignore but was walked: {walked:?}"
            );
        }
        for visible in VISIBLE_SOURCES {
            assert!(
                walked.contains(*visible),
                "{label}: {visible} is not ignored but was not walked: {walked:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_prunes_ignored_directories_outside_git() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "git-excluded/\n").unwrap();
        std::fs::write(root.path().join(".aftignore"), "aft-excluded/\n").unwrap();
        for parent in ["git-excluded", "aft-excluded", "node_modules", "target"] {
            for n in 0..64 {
                let dir = root.path().join(parent).join(format!("repo{n}/src"));
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(".gitignore"), "*.rs\n").unwrap();
            }
        }
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/.gitignore"), "*.tmp\n").unwrap();
        SNAPSHOT_DIRECTORY_VISITS.with(|visits| visits.set(0));
        let inputs = IgnoreInputSnapshot::collect(root.path().to_path_buf(), None);
        assert_eq!(SNAPSHOT_DIRECTORY_VISITS.with(|visits| visits.get()), 2);
        assert_eq!(inputs.inputs.iter().filter(|input| input.nested).count(), 1);
        assert!(inputs
            .inputs
            .iter()
            .any(|input| input.path == root.path().join("src/.gitignore")));
    }

    #[test]
    fn snapshot_reads_self_ignored_policy_and_rediscovers_unignored_subtree() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::create_dir_all(root.path().join("vendor/src")).unwrap();
        let policy = root.path().join("src/.aftignore");
        std::fs::write(&policy, "*.tmp\n").unwrap();
        std::fs::write(root.path().join("vendor/src/.gitignore"), "*.log\n").unwrap();
        std::fs::write(root.path().join(".gitignore"), "vendor/\n.aftignore\n").unwrap();
        let before = IgnoreInputSnapshot::collect(root.path().to_path_buf(), None);
        assert!(before.inputs.iter().any(|input| input.path == policy));
        assert!(!before
            .inputs
            .iter()
            .any(|input| input.path.starts_with(root.path().join("vendor"))));
        std::fs::write(root.path().join(".gitignore"), ".aftignore\n").unwrap();
        let after = IgnoreInputSnapshot::collect(root.path().to_path_buf(), None);
        assert!(after
            .inputs
            .iter()
            .any(|input| input.path == root.path().join("vendor/src/.gitignore")));
        assert!(!after.has_same_effective_inputs(Some(&before)));
    }

    #[test]
    #[ignore = "opt-in CPU measurement on the checkout containing the crate"]
    fn live_cpu_ignore_snapshot_checkout_cost() {
        let root =
            std::fs::canonicalize(Path::new(crate::test_support::manifest_dir()).join("../.."))
                .unwrap();
        let before = std::time::Instant::now();
        let mut inputs = Vec::new();
        if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
            push_input(&mut inputs, InputKind::Global, global, root.clone(), false);
        }
        for path in [
            root.join(".gitignore"),
            root.join(".aftignore"),
            root.join(".git/info/exclude"),
        ] {
            push_input(&mut inputs, InputKind::Gitignore, path, root.clone(), false);
        }
        let mut directories = 0;
        let mut nested = ignore::WalkBuilder::new(&root)
            .same_file_system(true)
            .standard_filters(true)
            .hidden(false)
            .filter_entry(|entry| {
                !matches!(
                    entry.file_name().to_string_lossy().as_ref(),
                    "node_modules" | "target" | ".git" | ".opencode" | ".alfonso"
                )
            })
            .build()
            .flatten()
            .inspect(|entry| {
                directories += usize::from(entry.file_type().is_some_and(|kind| kind.is_dir()));
            })
            .filter_map(|entry| {
                matches!(
                    entry.file_name().to_str(),
                    Some(".gitignore" | ".aftignore")
                )
                .then(|| entry.into_path())
            })
            .filter(|path| path.parent() != Some(root.as_path()))
            .collect::<Vec<_>>();
        nested.sort();
        for path in nested {
            let scope = path.parent().unwrap().to_path_buf();
            push_input(&mut inputs, InputKind::Gitignore, path, scope, true);
        }
        std::hint::black_box(hash_inputs(&root, &inputs, &[]));
        let before_time = before.elapsed();
        SNAPSHOT_DIRECTORY_VISITS.with(|visits| visits.set(0));
        let after = std::time::Instant::now();
        let snapshot = IgnoreInputSnapshot::collect(root, None);
        let after_time = after.elapsed();
        println!("ignore snapshot: before={before_time:?} directories={directories} inputs={} after={after_time:?} directories={} inputs={}",
            inputs.len(), SNAPSHOT_DIRECTORY_VISITS.with(|visits| visits.get()), snapshot.inputs.len());
    }

    fn snapshot(root: &Path, bytes: &[u8]) -> IgnoreInputSnapshot {
        let path = root.join("nested/.gitignore");
        let input = IgnoreInput {
            kind: InputKind::Gitignore,
            scope: path.parent().unwrap().to_path_buf(),
            path,
            bytes: bytes.to_vec(),
            nested: true,
        };
        IgnoreInputSnapshot {
            root: root.to_path_buf(),
            content_hash: hash_inputs(root, std::slice::from_ref(&input), &[]),
            repositories: Vec::new(),
            inputs: vec![input],
        }
    }

    #[test]
    fn add_only_requires_byte_prefix_and_new_positive_rules() {
        let root = Path::new("/workspace");
        let old = snapshot(root, b"cache/\n");
        let appended = snapshot(root, b"cache/\ngenerated/\n");
        let removal = snapshot(root, b"");
        let negation = snapshot(root, b"cache/\n!cache/keep.rs\n");
        assert!(additions_only(&old, &appended));
        assert!(!additions_only(&old, &removal));
        assert!(!additions_only(&old, &negation));
    }

    #[test]
    fn extending_newline_less_exclusion_is_not_add_only() {
        let root = Path::new("/workspace");
        let old = snapshot(root, b"build");
        let extended_rule = snapshot(root, b"build*.log");

        assert!(!additions_only(&old, &extended_rule));
    }

    #[test]
    fn extending_newline_less_exclusion_with_negation_is_not_add_only() {
        let root = Path::new("/workspace");
        let old = snapshot(root, b"cache");
        let extended_rule = snapshot(root, b"cache!cache/keep.rs");

        assert!(!additions_only(&old, &extended_rule));
    }

    #[test]
    fn newline_before_appended_exclusion_remains_add_only() {
        let root = Path::new("/workspace");
        let old = snapshot(root, b"build");
        let appended_rule = snapshot(root, b"build\n*.log");

        assert!(additions_only(&old, &appended_rule));
    }
}
