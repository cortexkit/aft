use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, Permissions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use aft_base::atomic_replace::{
    atomic_replace_with_hooks, sync_directory_with_hooks, NoReplaceHooks, ReplaceHooks, ReplaceSync,
};
use aft_base::config_fix::{
    acquire_pinned_user_config_migration_lock, check_settings_syntax, migrate_config_text,
    write_backup, FixTier,
};
use aft_base::feature_config::CARD_CHECK_KEY;
use aft_base::pinned_dir::PinnedDir;
use aft_base::subc_config::{
    module_user_config_path, read_bounded_config, MODULE_USER_CONFIG_NAME, USER_CONFIG_NAME,
};
use cortexkit_doctor::module::{FixOutcome, FixRefusal, PreflightError};
use cortexkit_doctor::{Evidence, EvidenceValue, Finding, FindingId, Fix, PathCategory, Severity};

const CONFIG_LIMIT: usize = 1024 * 1024;

use super::causes;
use cortexkit_causes::Value as CauseValue;

pub(super) fn selected_name(home: &Path) -> &'static str {
    let shared = home.join("cortexkit").join(USER_CONFIG_NAME);
    let selected = module_user_config_path(&shared, || shared.clone());
    if selected == shared {
        USER_CONFIG_NAME
    } else {
        MODULE_USER_CONFIG_NAME
    }
}

pub(super) fn separate_settings_finding(home: &Path, name: &str) -> Option<Finding> {
    (name == MODULE_USER_CONFIG_NAME && home.join("cortexkit").join(USER_CONFIG_NAME).is_file())
        .then(|| {
            Finding::new(
                FindingId::new("config.module_user_file").expect("valid built-in finding id"),
                Severity::Info,
                "AFT under CortexKit uses aft.module.jsonc. The old plugins use aft.jsonc.",
                Vec::new(),
                Fix::none(false),
            )
            .expect("valid built-in finding")
        })
}

pub(super) fn card_check_move_finding(home: &PinnedDir, name: &str) -> Option<Finding> {
    let dir = settings_folder(home).ok()?;
    let file = dir.open_file(OsStr::new(name), false).ok()?;
    let text = read_bounded_config(file, CONFIG_LIMIT).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&aft_base::jsonc::strip_jsonc(&text)).ok()?;
    let asks_for_check = |block: &serde_json::Value| {
        block
            .pointer("/approvals/card_check")
            .and_then(serde_json::Value::as_str)
            == Some("tap_and_check")
    };
    if !asks_for_check(&doc)
        && !doc["harnesses"]
            .as_object()
            .is_some_and(|blocks| blocks.values().any(asks_for_check))
    {
        return None;
    }
    Some(super::finding(
        "config.card_check_moved",
        Severity::Info,
        "The check that it's you before an approval is a setting of Approvals now. AFT no longer reads approvals.card_check.",
        Vec::new(),
        causes::make(causes::CARD_CHECK_MOVED),
    ))
}

fn retired_finding(file_name: &str, names: &BTreeSet<String>) -> Finding {
    let id = FindingId::new("config.retired_keys").expect("valid built-in finding id");
    let fix = Fix::risky(
        &id,
        false,
        vec![
            if file_name == USER_CONFIG_NAME {
                "Save a copy of AFT's settings file first.".into()
            } else {
                // The fix digest must change if the selected file changes.
                format!("Save a copy of {file_name} first.")
            },
            "Rename old setting names to their current names.".into(),
            "Remove settings this AFT no longer supports.".into(),
        ],
        10_000,
    )
    .expect("valid built-in plan");
    let names_value = CauseValue::names(
        names
            .iter()
            .filter(|name| {
                !name.trim().is_empty()
                    && name.chars().count() <= 400
                    && !name.chars().any(char::is_control)
            })
            .take(cortexkit_causes::MAX_NAMES)
            .map(String::as_str),
        names.len() as u64,
    );
    const PREFIX: &str = "AFT's settings file uses old setting names: ";
    let names = names
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let names = super::shorten(&super::summary_text(&names), 200 - PREFIX.len() - 1);
    let finding = Finding::new(
        id,
        Severity::Warning,
        format!("{PREFIX}{names}."),
        Vec::new(),
        fix,
    )
    .expect("valid built-in finding");
    causes::with(
        finding,
        causes::make(causes::SETTINGS_RETIRED_KEYS).with_value("settings", names_value),
    )
}

/// The folder that holds AFT's settings. People keep theirs elsewhere, for
/// example with their other settings, and put a link here; AFT itself follows it.
fn settings_folder(home: &PinnedDir) -> io::Result<PinnedDir> {
    let name = OsStr::new("cortexkit");
    let folder = home.path().join(name);
    if std::fs::symlink_metadata(&folder).is_ok_and(|entry| entry.is_symlink()) {
        return PinnedDir::open(&folder.canonicalize()?);
    }
    home.open_dir_at(name)
}

pub(super) struct Migration {
    dir: PinnedDir,
    name: &'static str,
    before: String,
    after: String,
    retired_keys: BTreeSet<String>,
    #[cfg(test)]
    before_rename: Option<Box<dyn FnOnce()>>,
}

impl Migration {
    pub(super) fn preview(
        home: &PinnedDir,
        name: &'static str,
    ) -> Result<Option<Self>, Unreadable> {
        let path = home.path().join("cortexkit").join(name);
        let dir = match settings_folder(home) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Unreadable::io(path, error)),
        };
        let file = match dir.open_file(OsStr::new(name), false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Unreadable::io(path, error)),
        };
        let before = read_bounded_config(file, CONFIG_LIMIT)
            .map_err(|error| Unreadable::io(path.clone(), error))?;
        check_settings_syntax(&before).map_err(|error| Unreadable {
            path,
            line: error.line,
            kind: UnreadableKind::Syntax,
            detail: error
                .reason
                .rsplit_once(" at line ")
                .map_or_else(|| error.reason.clone(), |(reason, _)| reason.to_owned()),
        })?;
        let Ok(mut migration) = migrate_config_text(&before, FixTier::User) else {
            return Ok(None);
        };
        // AFT accepts the moved setting, so it does not justify a repair on its
        // own. If another old key needs a fix, keep clearing it in that rewrite.
        migration.retired_keys.remove(CARD_CHECK_KEY);
        Ok(
            (migration.changed && !migration.retired_keys.is_empty()).then_some(Self {
                dir,
                name,
                before,
                after: migration.text,
                retired_keys: migration.retired_keys,
                #[cfg(test)]
                before_rename: None,
            }),
        )
    }

    pub(super) fn finding(&self) -> Finding {
        retired_finding(self.name, &self.retired_keys)
    }

    pub(super) fn preflight(&self) -> Result<(), PreflightError> {
        check_replace_access(&self.dir, OsStr::new(self.name))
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

    pub(super) fn apply(self, data_home: Option<&Path>) -> FixOutcome {
        match self.replace(data_home) {
            Ok(Some(backup)) => FixOutcome::fixed(vec![backup]).expect("valid fixed result"),
            Ok(None) => FixOutcome::refused(FixRefusal::PlanChanged),
            Err(ReplaceError::Backup) => FixOutcome::failed("config_backup_failed", Vec::new())
                .expect("valid built-in failure code"),
            Err(ReplaceError::Io(error))
                if error.kind() == io::ErrorKind::WouldBlock || files_in_use(&error) =>
            {
                FixOutcome::refused(FixRefusal::FilesInUse)
            }
            Err(_) => FixOutcome::failed("config_migration_failed", Vec::new())
                .expect("valid built-in failure code"),
        }
    }

    fn replace(self, data_home: Option<&Path>) -> Result<Option<Evidence>, ReplaceError> {
        let name = OsStr::new(self.name);
        if !self.dir.same_identity(&PinnedDir::open(self.dir.path())?)? {
            return Ok(None);
        }
        let _lock = acquire_pinned_user_config_migration_lock(&self.dir)?;
        let file = self.dir.open_file(name, false)?;
        let permissions = file.metadata()?.permissions();
        if read_bounded_config(file, CONFIG_LIMIT)? != self.before {
            // The doctor/v1 digest covers the proposed fix, not the file contents.
            // Never apply the originally confirmed rewrite to a newer file.
            return Ok(None);
        }
        let data_dir = data_home.ok_or(ReplaceError::Backup)?.join("cortexkit/aft");
        let backup = write_backup(&data_dir, &self.before).map_err(|_| ReplaceError::Backup)?;
        let backup = super::path_evidence("backup_path", PathCategory::Data, &backup)
            .ok_or(ReplaceError::Backup)?;
        let mut hooks = ConfigReplaceHooks {
            dir: &self.dir,
            name,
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
                return Ok(None);
            }
            return Err(error.into());
        }
        // A directory sync error cannot undo a replacement already committed.
        let _ = sync_directory_with_hooks(&self.dir, &mut NoReplaceHooks);
        Ok(Some(backup))
    }
}

#[derive(Debug)]
enum ReplaceError {
    Backup,
    Io(io::Error),
}

impl From<io::Error> for ReplaceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
pub(super) struct Unreadable {
    path: PathBuf,
    line: Option<usize>,
    kind: UnreadableKind,
    detail: String,
}

#[derive(Clone, Copy, Debug)]
enum UnreadableKind {
    Syntax,
    TooLarge,
    NotUtf8,
    Io,
}

impl UnreadableKind {
    fn description(
        self,
    ) -> (
        &'static str,
        &'static str,
        cortexkit_causes::StaticCauseDefinition,
    ) {
        match self {
            Self::Syntax => (
                "jsonc_syntax",
                "invalid JSONC",
                causes::SETTINGS_INVALID_JSONC,
            ),
            Self::TooLarge => (
                "too_large",
                "the file is too large",
                causes::SETTINGS_FILE_TOO_LARGE,
            ),
            Self::NotUtf8 => (
                "not_utf8",
                "the file is not UTF-8",
                causes::SETTINGS_FILE_NOT_UTF8,
            ),
            Self::Io => (
                "unreadable",
                "the file is unreadable",
                causes::SETTINGS_FILE_COULD_NOT_READ,
            ),
        }
    }
}

impl Unreadable {
    fn io(path: PathBuf, error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::FileTooLarge => UnreadableKind::TooLarge,
            _ if error
                .get_ref()
                .is_some_and(|error| error.is::<std::string::FromUtf8Error>()) =>
            {
                UnreadableKind::NotUtf8
            }
            _ => UnreadableKind::Io,
        };
        Self {
            path,
            line: None,
            kind,
            detail: String::new(),
        }
    }

    pub(super) fn finding(&self) -> Finding {
        let name = self
            .path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(USER_CONFIG_NAME);
        let display =
            super::display_path(&self.path, &format!("$XDG_CONFIG_HOME/cortexkit/{name}"));
        self.finding_with_display_path(&display)
    }

    fn finding_with_display_path(&self, display: &str) -> Finding {
        const PREFIX: &str = "AFT can't read its settings file ";
        const SUFFIX: &str = ". Correct the file.";
        let location = self
            .line
            .map_or_else(|| ": ".into(), |line| format!(": line {line}: "));
        let budget = 200 - PREFIX.len() - location.len() - SUFFIX.len();
        let (code, plain_reason, definition) = self.kind.description();
        let mut cause = causes::with_name(causes::make(definition), "path", display);
        if let Some(line) = self.line {
            cause = cause.with_value("line", CauseValue::count(line as u64));
        }
        let path = super::shorten(display, budget - plain_reason.len());
        let detail = super::summary_text(self.detail.trim_end_matches('.'));
        let reason =
            if !detail.is_empty() && path.chars().count() + detail.chars().count() <= budget {
                &detail
            } else {
                plain_reason
            };
        let mut evidence: Vec<_> = super::path_evidence("path", PathCategory::Config, &self.path)
            .into_iter()
            .collect();
        evidence.push(Evidence::new("reason_code", EvidenceValue::Code(code.to_owned())).unwrap());
        if let Some(line) = self.line {
            evidence.push(Evidence::new("line", EvidenceValue::Count(line as u64)).unwrap());
        }
        super::finding(
            "settings.unreadable",
            Severity::Error,
            format!("{PREFIX}{path}{location}{reason}{SUFFIX}"),
            evidence,
            cause,
        )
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
    name: &'a OsStr,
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
        let file = match self.dir.open_file(self.name, false) {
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
fn check_replace_access(dir: &PinnedDir, name: &OsStr) -> io::Result<()> {
    // POSIX open readers do not prevent an atomic replacement.
    dir.open_file(name, false).map(drop)
}

#[cfg(windows)]
fn check_replace_access(dir: &PinnedDir, name: &OsStr) -> io::Result<()> {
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
        .open(dir.path().join(name))?;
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
        let migration = preview(home.path()).unwrap().unwrap();
        (home, migration)
    }

    fn preview(home: &Path) -> Result<Option<Migration>, Unreadable> {
        Migration::preview(&PinnedDir::open(home).unwrap(), selected_name(home))
    }

    #[test]
    fn doctor_config_reports_and_repairs_only_the_selected_module_file() {
        let (home, legacy_migration) = prepared();
        let data = tempfile::tempdir().unwrap();
        let folder = home.path().join("cortexkit");
        let shared = folder.join(USER_CONFIG_NAME);
        let module = folder.join(MODULE_USER_CONFIG_NAME);
        std::fs::write(&module, "not JSONC").unwrap();

        let notice = separate_settings_finding(home.path(), selected_name(home.path())).unwrap();
        assert_eq!(notice.severity(), Severity::Info);
        assert_eq!(
            notice.summary(),
            "AFT under CortexKit uses aft.module.jsonc. The old plugins use aft.jsonc."
        );
        let unreadable = preview(home.path()).err().unwrap();
        assert_eq!(unreadable.path, module);
        assert!(unreadable
            .finding()
            .summary()
            .contains(MODULE_USER_CONFIG_NAME));

        std::fs::write(&module, OLD).unwrap();
        let migration = preview(home.path()).unwrap().unwrap();
        assert_ne!(
            migration.finding().fix().plan().unwrap().steps(),
            legacy_migration.finding().fix().plan().unwrap().steps()
        );
        migration.preflight().unwrap();
        assert!(migration.replace(Some(data.path())).unwrap().is_some());
        assert!(!std::fs::read_to_string(&module)
            .unwrap()
            .contains("tool_surface"));
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), OLD);
        assert!(preview(home.path()).unwrap().is_none());

        std::fs::remove_file(shared).unwrap();
        assert_eq!(selected_name(home.path()), MODULE_USER_CONFIG_NAME);
        assert!(separate_settings_finding(home.path(), selected_name(home.path())).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn doctor_config_follows_a_linked_settings_folder_like_aft_does() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let link = home.path().join("cortexkit");
        std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
        let file = elsewhere.path().join(USER_CONFIG_NAME);
        assert!(preview(home.path()).unwrap().is_none());
        std::fs::write(&file, "{}").unwrap();
        assert!(preview(home.path()).unwrap().is_none());

        std::fs::write(&file, OLD).unwrap();
        let migration = preview(home.path()).unwrap().unwrap();
        migration.preflight().unwrap();
        assert!(migration.replace(Some(data.path())).unwrap().is_some());
        assert!(preview(home.path()).unwrap().is_none());
        assert_ne!(std::fs::read_to_string(&file).unwrap(), OLD);
        assert!(link.is_symlink());

        // A broken file is still named by the path that the person knows.
        std::fs::write(&file, "not JSONC").unwrap();
        let broken = preview(home.path()).err().unwrap();
        assert_eq!(broken.path, link.join(USER_CONFIG_NAME));

        // A link to a folder that is gone means that there are no settings.
        drop(elsewhere);
        assert!(preview(home.path()).unwrap().is_none());
    }

    #[test]
    fn doctor_config_reports_moved_card_check_only_when_enabled() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("cortexkit/aft.jsonc");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let pinned = PinnedDir::open(home.path()).unwrap();
        for (text, expected) in [
            ("{}", false),
            (r#"{"approvals":{"card_check":"tap"}}"#, false),
            (r#"{"approvals":{"card_check":"unknown"}}"#, false),
            (r#"{"approvals":{"card_check":"tap_and_check",}}"#, true),
            (
                r#"{"harnesses":{"pi":{"approvals":{"card_check":"tap_and_check"}}}}"#,
                true,
            ),
        ] {
            std::fs::write(&path, text).unwrap();
            let finding = card_check_move_finding(&pinned, selected_name(home.path()));
            assert_eq!(finding.is_some(), expected, "{text}");
            if let Some(finding) = finding {
                assert_eq!(finding.severity(), Severity::Info);
                assert_eq!(finding.summary(), "The check that it's you before an approval is a setting of Approvals now. AFT no longer reads approvals.card_check.");
            }
            assert!(preview(home.path()).unwrap().is_none());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::write(
            &path,
            r#"{"tool_surface":"all","approvals":{"card_check":"tap_and_check"}}"#,
        )
        .unwrap();
        let migration = preview(home.path()).unwrap().unwrap();
        assert_eq!(
            migration.retired_keys,
            BTreeSet::from(["tool_surface".to_owned()])
        );
        assert!(!migration.after.contains("card_check"));
    }

    #[test]
    fn doctor_config_apply_rewrites_only_retired_keys_and_is_idempotent() {
        let (home, migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let data = tempfile::tempdir().unwrap();
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), OLD);
        assert!(migration.replace(Some(data.path())).unwrap().is_some());
        let current = std::fs::read_to_string(config_path).unwrap();
        assert!(current.contains("// Keep this comment."));
        assert!(current.contains(r#""bash": {"enabled": false}"#));
        assert!(!current.contains("tool_surface"));
        assert!(preview(home.path()).unwrap().is_none());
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
        let migration = preview(home.path()).unwrap().unwrap();
        assert_eq!(migration.finding().summary(), "AFT's settings file uses old setting names: search.rerank.api_key_env, semantic.api_key_env.");
        let data = tempfile::tempdir().unwrap();
        assert!(migration.replace(Some(data.path())).unwrap().is_some());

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
        assert!(preview(home.path()).unwrap().is_none());
    }

    #[test]
    fn doctor_config_reports_and_repairs_a_lone_provider_env_key() {
        const ORIGINAL: &str = r#"{"semantic":{"api_key_env":"EMBED_KEY"}}"#;
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        std::fs::create_dir(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, ORIGINAL).unwrap();
        let mut migration = preview(home.path())
            .unwrap()
            .expect("a lone semantic.api_key_env needs a repair finding");
        let finding = migration.finding();
        assert_eq!(finding.id().as_str(), "config.retired_keys");
        assert_eq!(
            finding.summary(),
            "AFT's settings file uses old setting names: semantic.api_key_env."
        );

        let data = tempfile::tempdir().unwrap();
        let backup_dir = data.path().join("cortexkit/aft");
        let before_rename_path = config_path.clone();
        migration.before_rename = Some(Box::new(move || {
            let backup = std::fs::read_dir(backup_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), ORIGINAL);
            assert_eq!(
                std::fs::read_to_string(before_rename_path).unwrap(),
                ORIGINAL
            );
        }));
        assert!(migration.replace(Some(data.path())).unwrap().is_some());

        let current = std::fs::read_to_string(config_path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&current).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"semantic": {"api_key": "{env:EMBED_KEY}"}})
        );
        assert!(preview(home.path()).unwrap().is_none());
    }

    #[test]
    fn doctor_config_refuses_to_overwrite_a_changed_config() {
        let (home, migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let current = OLD.replace("false", "true");
        std::fs::write(&config_path, &current).unwrap();
        assert!(migration.replace(None).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), current);
    }

    #[test]
    fn doctor_config_preserves_a_save_during_replacement() {
        let (home, mut migration) = prepared();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let current = OLD.replace("false", "true");
        let saved = current.clone();
        let save_path = config_path.clone();
        let data = tempfile::tempdir().unwrap();
        migration.before_rename = Some(Box::new(move || {
            aft_base::jsonc_edit::write_atomic(&save_path, &saved).unwrap();
        }));

        let replaced = migration.replace(Some(data.path())).unwrap();
        assert_eq!(std::fs::read_to_string(config_path).unwrap(), current);
        assert!(replaced.is_none());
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
        let data = tempfile::tempdir().unwrap();
        migration.before_rename = Some(Box::new(move || {
            assert!(matches!(
                try_during_replace().try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }));

        assert!(migration.replace(Some(data.path())).unwrap().is_some());
        open_lock().try_lock().unwrap();
    }

    #[test]
    fn doctor_config_saves_the_original_before_rename_and_returns_the_backup_path() {
        let (home, mut migration) = prepared();
        let data = tempfile::tempdir().unwrap();
        let config_path = home.path().join("cortexkit/aft.jsonc");
        let backup_dir = data.path().join("cortexkit/aft");
        let before_rename_dir = backup_dir.clone();
        migration.before_rename = Some(Box::new(move || {
            let backup = std::fs::read_dir(before_rename_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), OLD);
            assert_eq!(std::fs::read_to_string(config_path).unwrap(), OLD);
        }));

        let outcome = migration.apply(Some(data.path()));
        let backups: Vec<_> = std::fs::read_dir(&backup_dir).unwrap().collect();
        assert_eq!(backups.len(), 1);
        let path = backups.into_iter().next().unwrap().unwrap().path();
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("aft.jsonc.bak-"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let evidence =
            super::super::path_evidence("backup_path", PathCategory::Data, &path).unwrap();
        assert_eq!(outcome, FixOutcome::fixed(vec![evidence]).unwrap());
    }

    #[test]
    fn doctor_config_leaves_settings_unchanged_when_the_backup_fails() {
        let (home, mut migration) = prepared();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("cortexkit"), "blocks the backup directory").unwrap();
        migration.before_rename = Some(Box::new(|| {
            panic!("replacement ran despite backup failure")
        }));
        assert_eq!(
            migration.apply(Some(data.path())),
            FixOutcome::failed("config_backup_failed", Vec::new()).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("cortexkit/aft.jsonc")).unwrap(),
            OLD
        );
    }

    #[test]
    fn doctor_config_lists_only_present_retired_keys() {
        let (home, _) = prepared();
        std::fs::write(
            home.path().join("cortexkit/aft.jsonc"),
            r#"{"restrict_to_project_root":true,"harnesses":{"pi":{"tool_surface":"all"}},"worktree":{"ram_overlay":false}}"#,
        ).unwrap();
        let finding = preview(home.path()).unwrap().unwrap().finding();
        assert_eq!(finding.summary(), "AFT's settings file uses old setting names: restrict_to_project_root, tool_surface, worktree.ram_overlay.");
    }

    #[test]
    fn doctor_config_keeps_rewritten_setting_names_on_one_line() {
        let (home, _) = prepared();
        std::fs::write(
            home.path().join("cortexkit/aft.jsonc"),
            r#"{"lsp":{"servers":{"rust\nserver":{"initialization_options":{}}}}}"#,
        )
        .unwrap();
        let finding = preview(home.path()).unwrap().unwrap().finding();
        assert_eq!(finding.summary(), "AFT's settings file uses old setting names: lsp.servers.rust server.initialization_options.");
    }

    #[test]
    fn doctor_settings_unreadable_reports_the_original_jsonc_line() {
        let home = tempfile::tempdir().unwrap();
        assert!(preview(home.path()).unwrap().is_none());
        std::fs::create_dir(home.path().join("cortexkit")).unwrap();
        let path = home.path().join("cortexkit/aft.jsonc");
        assert!(preview(home.path()).unwrap().is_none());
        std::fs::write(
            &path,
            "{\n /* a comment\n across lines */\n \"github\": !\n}",
        )
        .unwrap();
        let finding = preview(home.path()).err().unwrap().finding();
        assert_eq!(finding.id().as_str(), "settings.unreadable");
        assert_eq!(finding.severity(), Severity::Error);
        assert!(finding
            .summary()
            .ends_with(": line 4: expected value. Correct the file."));
        assert!(finding
            .evidence()
            .iter()
            .any(|e| e.name() == "line" && e.value() == &EvidenceValue::Count(4)));

        std::fs::write(&path, "{\n /* never closed").unwrap();
        let finding = preview(home.path()).err().unwrap().finding();
        assert!(finding
            .summary()
            .ends_with(": line 2: unterminated block comment. Correct the file."));

        std::fs::write(path, "{ /* valid */ \"lsp\": {\"idle_minutes\": 5,}, }").unwrap();
        assert!(preview(home.path()).unwrap().is_none());
    }

    #[test]
    fn doctor_settings_unreadable_io_cases_have_no_line() {
        let (home, _) = prepared();
        let path = home.path().join("cortexkit/aft.jsonc");
        for (contents, code, reason) in [
            (vec![0xff], "not_utf8", "the file is not UTF-8"),
            (
                vec![b' '; CONFIG_LIMIT + 1],
                "too_large",
                "the file is too large",
            ),
        ] {
            std::fs::write(&path, contents).unwrap();
            let error = preview(home.path()).err().unwrap();
            assert_eq!(error.kind.description().0, code);
            assert_eq!(error.line, None);
            assert_eq!(
                error.finding_with_display_path("~/aft.jsonc").summary(),
                format!(
                    "AFT can't read its settings file ~/aft.jsonc: {reason}. Correct the file."
                ),
            );
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(path).unwrap();
        let error = preview(home.path()).err().unwrap();
        assert_eq!(error.kind.description().0, "unreadable");
        assert_eq!(error.line, None);
    }

    #[test]
    fn doctor_settings_summary_shortens_projected_path_and_reason_without_losing_evidence() {
        let home = tempfile::tempdir().unwrap();
        let path = home
            .path()
            .join(format!("private@example.test\n{}", "界".repeat(350)))
            .join(USER_CONFIG_NAME);
        let display = super::super::display_path_from_home(&path, Some(home.path()), "unused");
        let error = Unreadable {
            path: path.clone(),
            line: Some(12),
            kind: UnreadableKind::Syntax,
            detail: "𐐷parser detail\n".repeat(300),
        };
        let finding = error.finding_with_display_path(&display);
        let summary = finding.summary();
        assert!(summary.starts_with(&format!(
            "AFT can't read its settings file ~{}[redacted] ",
            std::path::MAIN_SEPARATOR
        )));
        assert!(summary.ends_with("…: line 12: invalid JSONC. Correct the file."));
        assert_eq!(summary.chars().count(), 200);
        assert!(!summary.chars().any(char::is_control));
        assert_eq!(
            finding.evidence()[0].value(),
            &EvidenceValue::Path {
                category: PathCategory::Config,
                path: path.to_string_lossy().into_owned(),
            }
        );
        assert_eq!(
            finding.evidence()[1].value(),
            &EvidenceValue::Code("jsonc_syntax".to_owned())
        );
    }
}
