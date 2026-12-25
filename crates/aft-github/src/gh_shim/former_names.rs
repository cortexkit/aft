//! Today's name of a repository that a write names by a former one.
//!
//! GitHub forwards what is sent to a renamed or transferred repository, but
//! Service Connections lists a bot only under today's name. So the person's own
//! `gh` asks GitHub for that name, and the answer is kept in [`FILE_NAME`] beside
//! the shim's other small files.
//!
//! The answer decides only the name. Whether the repository has a bot, and who
//! may use it, comes from Service Connections alone.

use super::live_owners::{self, known::Bots, LiveOwners};
use super::repo_scope::repository_path_key;
use super::*;

const FILE_NAME: &str = "gh-former-names.json";
const FORMAT_VERSION: u64 = 1;
const MAX_FILE_BYTES: u64 = 1_048_576;
/// A new repository can take a former name, so no answer is used for longer.
const HOLDS_FOR_SECS: u64 = 24 * 60 * 60;

/// What GitHub says about the name that a write uses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Today {
    Name(String),
    /// GitHub shows the person no such repository.
    NotFound,
    /// The question failed, so the repository may be one with a bot.
    Unknown,
}

#[derive(Default, Deserialize, Serialize)]
struct Record {
    format_version: u64,
    names: BTreeMap<String, Answer>,
}

/// GitHub's answer for one name, which can be that same name.
#[derive(Deserialize, Serialize)]
struct Answer {
    today: String,
    asked_unix_secs: u64,
    /// The bots that were known then ([`Bots::fingerprint`]).
    bots: String,
}

impl Record {
    /// The answers that still hold. A file that can't be read has none.
    fn read(root: &Path) -> Self {
        let read = || {
            let mut bytes = Vec::new();
            let file = open_plain(&root.join(FILE_NAME), fs::OpenOptions::new().read(true)).ok()?;
            file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
            serde_json::from_slice::<Self>(&bytes).ok()
        };
        let mut record = read()
            .filter(|record| record.format_version == FORMAT_VERSION)
            .unwrap_or_default();
        record.format_version = FORMAT_VERSION;
        let now = unix_seconds();
        record.names.retain(|_, answer| {
            now.checked_sub(answer.asked_unix_secs)
                .is_some_and(|age| age < HOLDS_FOR_SECS)
                && repository_path_key(&answer.today).as_ref() == Some(&answer.today)
        });
        record
    }

    /// Without the file, the next write asks GitHub again.
    fn write(&self, root: &Path) {
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = LiveOwners::replace_file(&root.join(FILE_NAME), &bytes);
        }
    }
}

/// Today's name of a repository that has no bot under this one.
///
/// A remembered name that has a bot is used as it is. One without a bot may have
/// got it since, or may have been renamed once more, and both change the list of
/// bots. So it counts only while that list is the same.
pub(super) fn today(root: &Path, repository: &str, bots: &Bots) -> Today {
    let mut record = Record::read(root);
    let known = bots.fingerprint();
    if let Some(answer) = record.names.get(repository) {
        if bots.has(&answer.today) || answer.bots == known {
            return Today::Name(answer.today.clone());
        }
    }
    let today = match question(repository) {
        // Without a `gh`, the write goes nowhere either.
        None => return Today::NotFound,
        Some(Ok(name)) => match repository_path_key(name.trim()) {
            Some(name) => Today::Name(name),
            None => return Today::Unknown,
        },
        Some(Err(error)) if error.contains("(HTTP 404)") => Today::NotFound,
        Some(Err(_)) => return Today::Unknown,
    };
    match &today {
        Today::Name(name) => {
            let answer = Answer {
                today: name.clone(),
                asked_unix_secs: unix_seconds(),
                bots: known,
            };
            record.names.insert(repository.to_string(), answer);
            record.write(root);
        }
        _ => {
            if record.names.remove(repository).is_some() {
                record.write(root);
            }
        }
    }
    today
}

/// Whether this name is remembered as a former one of a repository that the
/// daemon knows to have a bot. Asks nobody.
pub(crate) fn leads_to_a_bot(repository: &str) -> bool {
    Record::read(&StatePaths::process_root())
        .names
        .get(repository)
        .is_some_and(|answer| live_owners::for_daemon().names_bot_of(&answer.today))
}

/// Ask GitHub with the person's own `gh`, which follows the redirect from a
/// former name. `None` when there is no `gh`.
#[cfg(not(test))]
fn question(repository: &str) -> Option<Result<String, String>> {
    const LONGEST_WAIT: Duration = Duration::from_secs(10);
    let gh = resolve_real_gh(&executing_image())?;
    let endpoint = format!("repos/{repository}");
    let args = [
        "api",
        &endpoint,
        "--hostname",
        "github.com",
        "--jq",
        ".full_name",
    ]
    .map(String::from);
    let deadline = std::time::Instant::now() + LONGEST_WAIT;
    Some(rename_guard::read_gh(&gh, &args, deadline, 65_536))
}

#[cfg(test)]
use tests::question;

#[cfg(test)]
#[path = "former_names_tests.rs"]
pub(super) mod tests;
