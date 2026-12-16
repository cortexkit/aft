use super::*;
use aft_db::sandbox_profile::read_split::ListedReadChild;

pub(in crate::cli::sandbox_launch) const ROOT_ENV: &str = "AFT_SANDBOX_GOLDEN_TRACE_ROOT";

pub(super) fn trace(line: std::fmt::Arguments<'_>) {
    if std::env::var_os(ROOT_ENV).is_some() {
        println!("landlock-rule {line}");
    }
}

pub(super) fn trace_rule(path: &Path, access: BitFlags<AccessFs>) {
    trace(format_args!("grant {access:?} {}", path.display()));
}

pub(super) fn fixture_lister() -> Option<FixtureLister> {
    std::env::var_os(ROOT_ENV).map(|path| FixtureLister(PathBuf::from(path)))
}

pub(super) struct FixtureLister(PathBuf);

impl ReadDirectoryLister for FixtureLister {
    fn children(&mut self, parent: &Path) -> std::io::Result<Vec<ListedReadChild>> {
        let mut children = SecureReadDirectoryLister.children(parent)?;
        if self.0 != parent && self.0.starts_with(parent) {
            // Keep the entire fixture tree but omit unrelated inventory from
            // its host ancestors. Keep one independent root branch as a grant.
            children
                .retain(|child| self.0.starts_with(&child.path) || child.path == Path::new("/dev"));
        }
        Ok(children)
    }
}
