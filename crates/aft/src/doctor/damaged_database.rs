//! Names a damaged aft.db and says what a person can do about it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_db::db::damage::{inspect, orphaned_wal};
use cortexkit_doctor::{store::Store, Finding, Mode, PathCategory, Severity};

/// The quick check has ten seconds for everything, the full one 30 minutes. A
/// database can have several gigabytes, so both stop looking before that.
fn limit(mode: Mode) -> Duration {
    match mode {
        Mode::Full => Duration::from_secs(20 * 60),
        _ => Duration::from_secs(3),
    }
}

pub(super) fn finding(storage: &Path, mode: Mode) -> Option<Finding> {
    let database = storage.join("aft.db");
    let orphan = orphaned_wal(&database).ok().flatten();
    if orphan.is_none() {
        // Without a surviving log, an empty file is a new database.
        if !std::fs::metadata(&database).is_ok_and(|file| file.is_file() && file.len() > 0) {
            return None;
        }
        let limit = limit(mode);
        match Store::new(&database).read(|uri| inspect(uri, limit)) {
            Ok(found) => found.flatten(),
            // A running AFT has the file open, or a crash left a log beside it.
            Err(_) => inspect(database.to_str()?, limit),
        }?;
    }
    let home = super::home_path(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    Some(describe(&database, home.as_deref(), orphan.as_deref()))
}

/// `ck doctor --issue` copies this into a public report, so a path under `home`
/// starts with a sign for it: the full one would tell the account's name.
fn describe(database: &Path, home: Option<&Path>, orphan: Option<&str>) -> Finding {
    const PREFIX: &str =
        "AFT's database is damaged, so AFT refuses edits and commands that need the damaged part: ";
    const SUFFIX: &str = ". Nothing was changed.";
    let shown = super::display_path_from_home(database, home, "aft.db in AFT's data folder");
    let moves = moves(database);
    let new_name = moves[0].1.file_name().unwrap_or_default();
    let problem = match orphan {
        Some(cause) => format!("AFT can't use {shown}: {cause}."),
        None => format!("The file {shown} is damaged."),
    };
    let detail = format!(
        "{problem} Nothing was changed.\n\
         You can set the files aside: stop CortexKit, then rename aft.db (if present) to {}. In the same folder, rename any aft.db-wal, aft.db-shm and aft.db-journal files by adding the same suffix. Start CortexKit again. AFT then starts with a new database.\n\
         The permissions you saved (\"Always allow\"), results that still wait for delivery, and usage statistics are gone then, and AFT asks again. Undo copies, finished commands, your files and settings are untouched.\n\
         Keep the set-aside files until you're sure that you don't need them.",
        new_name.to_string_lossy(),
    );
    let finding = super::finding(
        "store.damaged",
        Severity::Error,
        format!(
            "{PREFIX}{}{SUFFIX}",
            super::shorten(&shown, 200 - PREFIX.len() - SUFFIX.len())
        ),
        super::path_evidence("path", PathCategory::Data, database)
            .into_iter()
            .collect(),
        aft::subc::database_damaged(),
    );
    // A path can hold characters that neither field accepts. The summary, which
    // names the file as well, stands on its own then.
    let finding = finding.clone().with_detail(detail).unwrap_or(finding);
    // Without a path under the home folder, the explanation has to do.
    let commands = moves
        .iter()
        .filter(|(from, _)| std::fs::symlink_metadata(from).is_ok())
        .map(|(from, to)| command(from, to, home?))
        .collect::<Option<Vec<_>>>();
    match commands {
        Some(commands) => finding.clone().with_commands(commands).unwrap_or(finding),
        None => finding,
    }
}

/// The database and the files SQLite keeps beside it, each with a free name.
fn moves(database: &Path) -> Vec<(PathBuf, PathBuf)> {
    const FILES: [&str; 4] = ["aft.db", "aft.db-wal", "aft.db-shm", "aft.db-journal"];
    let sibling = |name: &str| database.with_file_name(name);
    let suffix = std::iter::once(".damaged".to_owned())
        .chain((2..).map(|number| format!(".damaged-{number}")))
        .find(|suffix| {
            FILES
                .iter()
                .all(|name| std::fs::symlink_metadata(sibling(&format!("{name}{suffix}"))).is_err())
        })
        .expect("an endless list of names has a free one");
    FILES
        .iter()
        .map(|name| (sibling(name), sibling(&format!("{name}{suffix}"))))
        .collect()
}

/// The command that renames a file, or `None` when it doesn't lie under `home`.
fn command(from: &Path, to: &Path, home: &Path) -> Option<String> {
    let (from, to) = (from.strip_prefix(home).ok()?, to.strip_prefix(home).ok()?);
    let (from, to) = (from.to_str()?, to.to_str()?);
    Some(if cfg!(windows) {
        let quote = |path: &str| {
            let path = path
                .replace('`', "``")
                .replace('$', "`$")
                .replace('"', "`\"");
            format!("\"$env:USERPROFILE\\{path}\"")
        };
        format!("Move-Item -LiteralPath {} {}", quote(from), quote(to))
    } else {
        // The shell reads `~` only outside the quotes.
        let quote = |path: &str| format!("~/'{}'", path.replace('\'', "'\\''"));
        format!("mv {} {}", quote(from), quote(to))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_reports_an_orphaned_wal_and_suggests_moving_only_existing_files() {
        for state in ["missing", "empty"] {
            let home = tempfile::tempdir().unwrap();
            let database = home.path().join("aft.db");
            if state == "empty" {
                std::fs::write(&database, b"").unwrap();
            }
            let sidecars = ["aft.db-wal", "aft.db-shm", "aft.db-journal"];
            for name in sidecars {
                std::fs::write(home.path().join(name), name.as_bytes()).unwrap();
            }
            let found = finding(home.path(), Mode::Quick).expect("orphaned WAL finding");
            let cause = format!("aft.db is {state}, but its log aft.db-wal still holds data");
            assert_eq!(found.id().as_str(), "store.damaged");
            assert!(found.detail().unwrap().contains(&cause));

            let described = describe(&database, Some(home.path()), Some(&cause));
            let commands = described.commands();
            assert_eq!(commands.len(), 3 + usize::from(state == "empty"));
            for name in sidecars {
                assert!(commands
                    .iter()
                    .any(|cmd| cmd.contains(&format!("{name}.damaged"))));
                assert_eq!(
                    std::fs::read(home.path().join(name)).unwrap(),
                    name.as_bytes()
                );
            }
            if state == "empty" {
                assert_eq!(std::fs::read(&database).unwrap(), b"");
            } else {
                assert!(!database.exists());
            }
        }
    }

    #[test]
    fn doctor_names_a_damaged_database_and_leaves_it_alone() {
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("aft.db");
        assert!(finding(home.path(), Mode::Quick).is_none(), "no database");
        std::fs::write(&database, b"").unwrap();
        assert!(finding(home.path(), Mode::Quick).is_none(), "empty file");
        std::fs::remove_file(&database).unwrap();
        drop(aft_db::db::open(&database).unwrap());
        assert!(finding(home.path(), Mode::Quick).is_none(), "sound file");

        let mut bytes = std::fs::read(&database).unwrap();
        bytes[..100].fill(0xa7);
        std::fs::write(&database, &bytes).unwrap();
        std::fs::write(home.path().join("aft.db.damaged"), b"an earlier one").unwrap();
        let found = finding(home.path(), Mode::Quick).unwrap();
        assert_eq!(found.id().as_str(), "store.damaged");
        assert_eq!(found.severity(), Severity::Error);
        assert!(found.summary().ends_with(". Nothing was changed."));
        let elsewhere = describe(&database, None, None);
        let detail = elsewhere.detail().unwrap();
        assert!(detail.starts_with("The file aft.db in AFT's data folder is damaged."));
        assert!(elsewhere.commands().is_empty());

        let described = describe(&database, Some(home.path()), None);
        let detail = described.detail().unwrap();
        for part in [
            &format!("The file ~{}aft.db is damaged.", std::path::MAIN_SEPARATOR),
            "rename aft.db (if present) to aft.db.damaged-2.",
            "Keep the set-aside files",
        ] {
            assert!(detail.contains(part), "{part}: {detail}");
        }
        let renames = if cfg!(windows) {
            r#"Move-Item -LiteralPath "$env:USERPROFILE\aft.db" "$env:USERPROFILE\aft.db.damaged-2""#
        } else {
            "mv ~/'aft.db' ~/'aft.db.damaged-2'"
        };
        assert_eq!(described.commands(), [renames]);
        super::super::cause_list()
            .allows(&found.causes()[0])
            .unwrap();
        assert_eq!(std::fs::read(&database).unwrap(), bytes);
        let mut names: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["aft.db", "aft.db.damaged"], "looking left a file");
    }
}
