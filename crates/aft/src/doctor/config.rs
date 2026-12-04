use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io;
use std::path::Path;

use aft_base::atomic_replace::{
    atomic_replace_with_hooks, sync_directory_with_hooks, NoReplaceHooks, ReplaceHooks, ReplaceSync,
};
use aft_base::config_fix::{migrate_config_text, FixTier};
use aft_base::pinned_dir::PinnedDir;
use aft_base::subc_config::read_bounded_config;
use cortexkit_doctor::module::{FixOutcome, FixRefusal, PreflightError};
use cortexkit_doctor::{Finding, FindingId, Fix, Severity};

const NAME: &str = "aft.jsonc";
const CONFIG_LIMIT: usize = 1024 * 1024;

pub(super) fn finding() -> Finding {
    let id = FindingId::new("config.retired_keys").expect("valid built-in finding id");
    let fix = Fix::risky(
        &id,
        false,
        vec![
            "Rewrite retired config keys to their canonical replacements in the AFT user config."
                .into(),
            "Remove unsupported keys and their values from that file.".into(),
        ],
        10_000,
    )
    .expect("valid built-in plan");
    Finding::new(
        id,
        Severity::Warning,
        "The AFT user config contains retired keys.",
        Vec::new(),
        fix,
    )
    .expect("valid built-in finding")
}

pub(super) struct Migration {
    dir: PinnedDir,
    before: String,
    after: String,
}

impl Migration {
    pub(super) fn preview(home: PinnedDir) -> Option<Self> {
        let dir = home.open_dir_at(OsStr::new("cortexkit")).ok()?;
        let before =
            read_bounded_config(dir.open_file(OsStr::new(NAME), false).ok()?, CONFIG_LIMIT).ok()?;
        let migration = migrate_config_text(&before, FixTier::User).ok()?;
        migration.changed.then_some(Self {
            dir,
            before,
            after: migration.text,
        })
    }

    pub(super) fn preflight(&self) -> Result<(), PreflightError> {
        check_replace_access(&self.dir)
            .and_then(|()| {
                if self.dir.same_identity(&PinnedDir::open(self.dir.path())?)? {
                    Ok(())
                } else {
                    Err(io::Error::other("config directory changed"))
                }
            })
            .map_err(|error| {
                if files_in_use(&error) {
                    PreflightError::FilesInUse
                } else {
                    PreflightError::Failed
                }
            })
    }

    pub(super) fn apply(self) -> FixOutcome {
        match self.replace() {
            Ok(true) => FixOutcome::fixed(Vec::new()).expect("valid fixed result"),
            Ok(false) => FixOutcome::refused(FixRefusal::PlanChanged),
            Err(error) if files_in_use(&error) => FixOutcome::refused(FixRefusal::FilesInUse),
            Err(_) => FixOutcome::failed("config_migration_failed", Vec::new())
                .expect("valid built-in failure code"),
        }
    }

    fn replace(self) -> io::Result<bool> {
        let name = OsStr::new(NAME);
        if !self.dir.same_identity(&PinnedDir::open(self.dir.path())?)? {
            return Ok(false);
        }
        let file = self.dir.open_file(name, false)?;
        let permissions = file.metadata()?.permissions();
        if read_bounded_config(file, CONFIG_LIMIT)? != self.before {
            // The doctor/v1 digest covers the proposed fix, not the file contents.
            // Never apply the originally confirmed rewrite to a newer file.
            return Ok(false);
        }
        let mut hooks = PreservePermissions(permissions);
        atomic_replace_with_hooks(
            &self.dir,
            name,
            self.after.as_bytes(),
            ReplaceSync::File,
            &mut hooks,
        )?;
        // A directory sync error cannot undo a replacement already committed.
        let _ = sync_directory_with_hooks(&self.dir, &mut NoReplaceHooks);
        Ok(true)
    }
}

struct PreservePermissions(Permissions);

impl ReplaceHooks for PreservePermissions {
    fn sync_file(&mut self, file: &File, path: &Path) -> io::Result<()> {
        file.set_permissions(self.0.clone())?;
        NoReplaceHooks.sync_file(file, path)
    }

    fn before_rename(&mut self) {}
    fn after_rename(&mut self) {}
}

#[cfg(not(windows))]
fn check_replace_access(dir: &PinnedDir) -> io::Result<()> {
    // POSIX open readers do not prevent an atomic replacement.
    dir.open_file(OsStr::new(NAME), false).map(drop)
}

#[cfg(windows)]
fn check_replace_access(dir: &PinnedDir) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    // Request DELETE access without deleting anything. A handle that does not
    // share deletion would otherwise block the rename after confirmation.
    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.path().join(NAME))?;
    aft_base::pinned_dir::validate_regular_handle(&file)?;
    dir.ensure_current_identity()
}

fn files_in_use(_error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};
        return _error.raw_os_error().is_some_and(|code| {
            code as u32 == ERROR_SHARING_VIOLATION || code as u32 == ERROR_LOCK_VIOLATION
        });
    }
    #[cfg(not(windows))]
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "{\n  // Keep this comment.\n  \"tool_surface\": \"all\",\n  \"bash\": {\"enabled\": false}\n}\n";

    fn prepared() -> (tempfile::TempDir, Migration) {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("cortexkit")).unwrap();
        std::fs::write(home.path().join("cortexkit/aft.jsonc"), OLD).unwrap();
        let migration = Migration::preview(PinnedDir::open(home.path()).unwrap()).unwrap();
        (home, migration)
    }

    #[test]
    fn doctor_config_apply_rewrites_only_retired_keys_and_is_idempotent() {
        let (home, migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), OLD);
        assert!(migration.replace().unwrap());
        let current = std::fs::read_to_string(config_path).unwrap();
        assert!(current.contains("// Keep this comment."));
        assert!(current.contains(r#""bash": {"enabled": false}"#));
        assert!(!current.contains("tool_surface"));
        assert!(Migration::preview(PinnedDir::open(home.path()).unwrap()).is_none());
    }

    #[test]
    fn doctor_config_refuses_to_overwrite_a_changed_config() {
        let (home, migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let current = OLD.replace("false", "true");
        std::fs::write(&config_path, &current).unwrap();
        assert!(!migration.replace().unwrap());
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), current);
    }
}
