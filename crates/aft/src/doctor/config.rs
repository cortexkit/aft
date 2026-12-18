use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, Permissions};
use std::io::{self, Read as _};
use std::path::Path;

use aft_base::atomic_replace::{
    atomic_replace_with_hooks, sync_directory_with_hooks, NoReplaceHooks, ReplaceHooks, ReplaceSync,
};
use aft_base::config_fix::{
    acquire_pinned_user_config_migration_lock, migrate_config_text, FixTier,
};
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
    #[cfg(test)]
    before_rename: Option<Box<dyn FnOnce()>>,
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
            #[cfg(test)]
            before_rename: None,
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
            Err(error) if error.kind() == io::ErrorKind::WouldBlock || files_in_use(&error) => {
                FixOutcome::refused(FixRefusal::FilesInUse)
            }
            Err(_) => FixOutcome::failed("config_migration_failed", Vec::new())
                .expect("valid built-in failure code"),
        }
    }

    fn replace(self) -> io::Result<bool> {
        let name = OsStr::new(NAME);
        if !self.dir.same_identity(&PinnedDir::open(self.dir.path())?)? {
            return Ok(false);
        }
        let _lock = acquire_pinned_user_config_migration_lock(&self.dir)?;
        let file = self.dir.open_file(name, false)?;
        let permissions = file.metadata()?.permissions();
        if read_bounded_config(file, CONFIG_LIMIT)? != self.before {
            // The doctor/v1 digest covers the proposed fix, not the file contents.
            // Never apply the originally confirmed rewrite to a newer file.
            return Ok(false);
        }
        let mut hooks = ConfigReplaceHooks {
            dir: &self.dir,
            expected: self.before.as_bytes(),
            permissions,
            #[cfg(test)]
            before_rename: self.before_rename,
        };
        if let Err(error) = atomic_replace_with_hooks(
            &self.dir,
            name,
            self.after.as_bytes(),
            ReplaceSync::File,
            &mut hooks,
        ) {
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<ConfigChanged>())
            {
                return Ok(false);
            }
            return Err(error);
        }
        // A directory sync error cannot undo a replacement already committed.
        let _ = sync_directory_with_hooks(&self.dir, &mut NoReplaceHooks);
        Ok(true)
    }
}

#[derive(Debug)]
struct ConfigChanged;

impl fmt::Display for ConfigChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("settings changed before replacement")
    }
}

impl std::error::Error for ConfigChanged {}

struct ConfigReplaceHooks<'a> {
    dir: &'a PinnedDir,
    expected: &'a [u8],
    permissions: Permissions,
    #[cfg(test)]
    before_rename: Option<Box<dyn FnOnce()>>,
}

impl ReplaceHooks for ConfigReplaceHooks<'_> {
    fn sync_file(&mut self, file: &File, path: &Path) -> io::Result<()> {
        file.set_permissions(self.permissions.clone())?;
        NoReplaceHooks.sync_file(file, path)
    }

    fn before_rename(&mut self) {
        #[cfg(test)]
        if let Some(save) = self.before_rename.take() {
            save();
        }
    }

    fn check_before_rename(&mut self) -> io::Result<()> {
        let file = match self.dir.open_file(OsStr::new(NAME), false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::other(ConfigChanged));
            }
            Err(error) => return Err(error),
        };
        let mut current = Vec::new();
        file.take(self.expected.len() as u64 + 1)
            .read_to_end(&mut current)?;
        // Editors don't take the migration lock and can still save between this comparison and rename.
        if current == self.expected {
            Ok(())
        } else {
            Err(io::Error::other(ConfigChanged))
        }
    }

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
    fn doctor_config_rewrites_provider_env_keys_in_user_settings() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        std::fs::create_dir(config_path.parent().unwrap()).unwrap();
        let original = r#"{
          // Keep the provider configuration.
          "semantic": { "model": "embed", "api_key_env": "EMBED_KEY" },
          "search": { "rerank": {
            // Keep the reranker model.
            "model": "rerank", "api_key_env": "RERANK_KEY",
          } },
          "harnesses": { "pi": { "semantic": { "api_key_env": "PI_KEY" } } },
        }"#;
        std::fs::write(&config_path, original).unwrap();
        let user = aft_base::config_resolve::ConfigTier {
            tier: "user".into(),
            source: config_path.display().to_string(),
            doc: original.into(),
        };
        let refused = aft_base::config_resolve::resolve_config(&[user]);
        assert_eq!(refused.errors, [
            "removed_config_key:semantic.api_key_env; run npx @cortexkit/aft doctor --fix",
            "removed_config_key:search.rerank.api_key_env; run npx @cortexkit/aft doctor --fix",
            "removed_config_key:harnesses.pi.semantic.api_key_env; run npx @cortexkit/aft doctor --fix",
        ]);
        assert!(
            !aft_base::config_fix::migrate_user_config_text(original)
                .unwrap()
                .changed
        );
        let migration = Migration::preview(PinnedDir::open(home.path()).unwrap()).unwrap();
        assert!(migration.replace().unwrap());

        let current = std::fs::read_to_string(config_path).unwrap();
        assert!(current.contains("// Keep the provider configuration."));
        assert!(current.contains("// Keep the reranker model."));
        assert!(!current.contains("api_key_env"));
        let plain = aft_base::jsonc_edit::JsoncDocument::parse(&current)
            .unwrap()
            .value()
            .unwrap();
        assert_eq!(plain["semantic"]["api_key"], "{env:EMBED_KEY}");
        assert_eq!(plain["search"]["rerank"]["api_key"], "{env:RERANK_KEY}");
        assert_eq!(
            plain["harnesses"]["pi"]["semantic"]["api_key"],
            "{env:PI_KEY}"
        );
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

    #[test]
    fn doctor_config_preserves_a_save_during_replacement() {
        let (home, mut migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let current = OLD.replace("false", "true");
        let saved = current.clone();
        let save_path = config_path.clone();
        migration.before_rename = Some(Box::new(move || {
            aft_base::jsonc_edit::write_atomic(&save_path, &saved).unwrap();
        }));

        let replaced = migration.replace().unwrap();
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), current);
        assert!(!replaced);
    }

    #[test]
    fn doctor_config_holds_the_migration_lock_until_replacement() {
        let (home, mut migration) = prepared();
        let lock_path = home.path().join("cortexkit/.aft.jsonc.migrate.lock");
        let open_lock = move || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap()
        };
        let try_during_replace = open_lock.clone();
        migration.before_rename = Some(Box::new(move || {
            assert!(matches!(
                try_during_replace().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }));

        assert!(migration.replace().unwrap());
        open_lock().try_lock().unwrap();
    }
}
