//! Names a damaged aft.db and says what a person can do about it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aft_db::db::damage::inspect;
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
    // An empty file is a new database, not a damaged one.
    if !std::fs::metadata(&database).is_ok_and(|file| file.is_file() && file.len() > 0) {
        return None;
    }
    let limit = limit(mode);
    match Store::new(&database).read(|uri| inspect(uri, limit)) {
        Ok(found) => found.flatten(),
        // A running AFT has the file open, or a crash left a log beside it. An
        // ordinary read changes neither the database nor the log.
        Err(_) => inspect(database.to_str()?, limit),
    }?;
    let home = super::home_path(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    Some(describe(&database, home.as_deref()))
}

/// `ck doctor --issue` copies this into a public report, so a path under `home`
/// starts with a sign for it: the full one would tell the account's name.
fn describe(database: &Path, home: Option<&Path>) -> Finding {
    const PREFIX: &str =
        "AFT's database is damaged, so AFT refuses edits and commands that need the damaged part: ";
    const SUFFIX: &str = ". Nothing was changed.";
    let shown = super::display_path_from_home(database, home, "aft.db in AFT's data folder");
    let moves = moves(database);
    let new_name = moves[0].1.file_name().unwrap_or_default();
    let detail = format!(
        "The file {shown} is damaged. Nothing was changed.\n\
         You can set it aside: stop CortexKit, rename the file to {}, and start CortexKit again. AFT then starts with a new database. If files named aft.db-wal or aft.db-shm are in the same folder, rename them the same way.\n\
         The permissions you saved (\"Always allow\"), results that still wait for delivery, and usage statistics are gone then, and AFT asks again. Undo copies, finished commands, your files and settings are untouched.\n\
         Keep the damaged file until you're sure that you don't need it.",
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
        .map(|(from, to)| command(from, to, home?))
        .collect::<Option<Vec<_>>>();
    match commands {
        Some(commands) => finding.clone().with_commands(commands).unwrap_or(finding),
        None => finding,
    }
}

/// The database and the files SQLite keeps beside it, each with a free name.
fn moves(database: &Path) -> Vec<(PathBuf, PathBuf)> {
    let sibling = |name: &str| database.with_file_name(name);
    let suffix = std::iter::once(".damaged".to_owned())
        .chain((2..).map(|number| format!(".damaged-{number}")))
        .find(|suffix| {
            ["aft.db", "aft.db-wal", "aft.db-shm"]
                .iter()
                .all(|name| std::fs::symlink_metadata(sibling(&format!("{name}{suffix}"))).is_err())
        })
        .expect("an endless list of names has a free one");
    ["aft.db", "aft.db-wal", "aft.db-shm"]
        .iter()
        .filter(|name| **name == "aft.db" || sibling(name).exists())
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
        let elsewhere = describe(&database, None);
        let detail = elsewhere.detail().unwrap();
        assert!(detail.starts_with("The file aft.db in AFT's data folder is damaged."));
        assert!(elsewhere.commands().is_empty());

        let described = describe(&database, Some(home.path()));
        let detail = described.detail().unwrap();
        for part in [
            &format!("The file ~{}aft.db is damaged.", std::path::MAIN_SEPARATOR),
            "rename the file to aft.db.damaged-2,",
            "Keep the damaged file",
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
