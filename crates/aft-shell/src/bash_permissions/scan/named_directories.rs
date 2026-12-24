//! The folders that a question about an unreadable text names.

use super::*;

impl Directories {
    pub(super) fn add(&mut self, target: &AccessGrant) {
        super::super::scan_report::folder(&target.path);
        let pattern = external_pattern(target);
        if self.directories.contains(&pattern) {
            return;
        }
        if !super::super::path_resolution::differs_per_process(&target.path) {
            self.savable_directories.push(pattern.clone());
        }
        self.directories.push(pattern);
    }

    /// One reading without a list makes the list of the other incomplete.
    pub(super) fn both(first: Option<Self>, second: Option<Self>) -> Option<Self> {
        let (mut all, more) = (first?, second?);
        for (all, more) in [
            (&mut all.directories, more.directories),
            (&mut all.savable_directories, more.savable_directories),
        ] {
            for pattern in more {
                if !all.contains(&pattern) {
                    all.push(pattern);
                }
            }
        }
        Some(all)
    }
}

/// Add the starting folder to the targets of each unreadable ask, and name the
/// folders of these targets. A folder that has its own ask is not added again.
/// An ask without the field stands for a text that was not read. It gets no
/// list if the text can name an outside path, because the list would not have it.
pub(in super::super) fn name_directories(
    command: &str,
    mut asks: Vec<PermissionAsk>,
    project_root: &Path,
    cwd: &Path,
) -> Vec<PermissionAsk> {
    let external: Vec<PermissionAsk> = asks
        .iter()
        .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .cloned()
        .collect();
    let start = external_target(project_root, cwd, AccessOperation::Write, None).filter(|start| {
        !external
            .iter()
            .flat_map(|ask| &ask.targets)
            .any(|target| same_external_target(target, start))
    });
    for ask in asks.iter_mut().filter(|ask| ask.unreadable) {
        if let Some(start) = &start {
            ask.targets
                .retain(|target| !same_external_target(target, start));
            ask.targets.insert(0, start.clone());
        }
        if ask.directories.is_none() && may_name_outside_path(command, project_root) {
            continue;
        }
        let asked = |pattern: &String| external.iter().any(|ask| ask.patterns.contains(pattern));
        let mut known = ask.directories.take().unwrap_or_default();
        for target in &ask.targets {
            known.add(target);
        }
        known.directories.retain(|pattern| !asked(pattern));
        known.savable_directories.retain(|pattern| !asked(pattern));
        ask.directories = Some(known);
    }
    asks
}

/// Whether a text can have an absolute path outside the project. Quotes are
/// only removed, so each doubt counts as such a path.
pub(super) fn may_name_outside_path(command: &str, project_root: &Path) -> bool {
    const BEFORE_PATH: &str = "=:<>(){},;&|`";
    // An escape can hide the start of a path.
    if command.contains("$'\\") || (cfg!(windows) && command.contains(":\\")) {
        return true;
    }
    // The home folder is usually outside the project.
    if command.contains("$HOME") || command.contains("${HOME") {
        return true;
    }
    let text = command.replace("\\\n", "").replace(['\'', '"', '\\'], "");
    let ends_word = |ch: char| ch.is_whitespace() || BEFORE_PATH.contains(ch);
    let mut before = ' ';
    text.char_indices().any(|(at, ch)| {
        let starts_path = matches!(ch, '/' | '~') && ends_word(before);
        before = ch;
        if !starts_path {
            return false;
        }
        let word = text[at..].split(ends_word).next().unwrap_or_default();
        let Some(word) = expand_tilde_prefix(word) else {
            return true;
        };
        let path = aft_base::git_root_resolution::expand_tilde(&word);
        // A quoted blank can stand before a later `..`, so the word is not enough.
        if text.contains("/..") {
            return true;
        }
        match literal_path_target(&path.to_string_lossy(), None) {
            PathArgTarget::None => false,
            PathArgTarget::Path(path) => {
                external_target(project_root, &path, AccessOperation::Write, None).is_some()
            }
            _ => true,
        }
    })
}
