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
    Some(describe(&database))
}

fn describe(database: &Path) -> Finding {
    const PREFIX: &str =
        "AFT's database is damaged, so AFT refuses edits and commands that need the damaged part: ";
    const SUFFIX: &str = ". Nothing was changed.";
    let shown = super::display_path(database, "aft.db in AFT's data folder");
    let moves = moves(database);
    let detail = format!(
        "The file {} is damaged. Nothing was changed.\n\
         You can set it aside: stop CortexKit, rename the file to {}, and start CortexKit again. AFT then starts with a new database. If files named aft.db-wal or aft.db-shm are in the same folder, rename them the same way.\n\
         The permissions you saved (\"Always allow\"), results that still wait for delivery, and usage statistics are gone then, and AFT asks again. Undo copies, finished commands, your files and settings are untouched.\n\
         Keep the damaged file until you're sure that you don't need it.",
        super::summary_text(&database.to_string_lossy()),
        super::summary_text(&moves[0].1.to_string_lossy()),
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
    let commands = moves.iter().map(|(from, to)| command(from, to)).collect();
    finding.clone().with_commands(commands).unwrap_or(finding)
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

fn command(from: &Path, to: &Path) -> String {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    if cfg!(windows) {
        // PowerShell takes everything between single quotes literally.
        let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
        format!("Move-Item -LiteralPath {} {}", quote(&from), quote(&to))
    } else {
        let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
        format!("mv {} {}", quote(&from), quote(&to))
    }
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
        let detail = found.detail().unwrap();
        // The doctor masks a Mac's temporary folder, whose name looks like a key.
        for part in [
            "aft.db is damaged. Nothing was changed.",
            "aft.db.damaged-2,",
            "Keep the damaged file",
        ] {
            assert!(detail.contains(part), "{part}: {detail}");
        }
        // A command with a masked path couldn't run, so the doctor leaves it out.
        if detail.contains("[redacted]") {
            assert!(found.commands().is_empty());
        } else {
            assert_eq!(found.commands().len(), 1);
            assert!(found.commands()[0].ends_with("aft.db.damaged-2'"));
        }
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
