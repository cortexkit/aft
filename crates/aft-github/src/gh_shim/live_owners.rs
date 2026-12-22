//! The bot of each repository, as Service Connections (module `plexus`) lists it.
//!
//! The signed command list names an owner per repository, but nobody signs a
//! new list when a bot is connected or moved. When Service Connections offers
//! [`CAPABILITY`], its list is therefore the only source of ownership, and the
//! signed list keeps deciding only which commands exist and in which class.
//!
//! The daemon keeps the list in memory and writes it to [`FILE_NAME`] beside
//! the shim's other state, for the short-lived shim processes and for its own
//! next start. That file grants nothing: a shell can edit it, so the daemon
//! decides every write with its memory and a fresh binding read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    canonical_repository_key, resolve_manifest, target_or_checkout_binding, Manifest, R2Reason,
    Rung, RungRecord, StatePaths, TargetRepository,
};
use crate::gh_shim_relay::facade_reply;

mod texts;
pub(super) use texts::{
    auth_status_bound, auth_status_unbound, no_bot_for_ticket, no_possible_bot, not_bot_bound,
};

/// Service Connections names this in `role.describe` when its list of bots is
/// the authority on who owns a repository.
pub(crate) const CAPABILITY: &str = "plexus:github.bindings-authority/v1";
pub(super) const FILE_NAME: &str = "gh-live-owners.json";
const FORMAT_VERSION: u64 = 1;
/// The same limit as the copy of the signed list a worker's shell gets.
const MAX_FILE_BYTES: u64 = 1_048_576;

/// Where the owners in a resolved [`Manifest`] come from. It is never
/// serialized: a stored or compared manifest is always the signed one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum OwnerSource {
    #[default]
    SignedList,
    ServiceConnections,
    /// Service Connections decides, but no valid list of it is at hand. No
    /// repository has a known owner then, so every bot write is refused.
    Unreadable,
}

/// One complete, valid list from Service Connections.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct OwnerList {
    generation: u64,
    owners: BTreeMap<String, String>,
}

impl OwnerList {
    /// Read the reply to `github.bindings.list`. One bad row rejects the whole
    /// list: a partial list would make some repositories look unowned.
    pub(crate) fn from_reply(reply: &Value) -> Result<Self, &'static str> {
        let reply = facade_reply(reply);
        if !reply["error"].is_null() || reply["isError"] == true {
            return Err("Service Connections refused the list");
        }
        let result = reply.get("result").unwrap_or(&reply);
        let generation = result["generation"]
            .as_u64()
            .ok_or("the list has no generation")?;
        let rows = result["bindings"]
            .as_array()
            .ok_or("the list has no rows")?;
        let mut owners = BTreeMap::new();
        for row in rows {
            let repository = row["repository"]
                .as_str()
                .map(str::to_ascii_lowercase)
                .filter(|name| canonical_repository_key(name).as_deref() == Some(name.as_str()))
                .ok_or("a row has no valid repository")?;
            let agent = row["agent_id"]
                .as_str()
                .filter(|agent| valid_agent(agent))
                .ok_or("a row has no valid agent id")?;
            if row["app_handle_id"].as_str().is_none_or(str::is_empty) {
                return Err("a row has no app handle");
            }
            if owners.insert(repository, agent.to_string()).is_some() {
                return Err("the list names a repository twice");
            }
        }
        Ok(Self { generation, owners })
    }

    pub(crate) fn owner(&self, repository: &str) -> Option<&str> {
        self.owners.get(repository).map(String::as_str)
    }

    pub(crate) fn owners(&self) -> &BTreeMap<String, String> {
        &self.owners
    }

    fn rows_of(&self, agent: &str) -> BTreeSet<(String, String)> {
        self.owners
            .iter()
            .filter(|(_, owner)| owner.as_str() == agent)
            .map(|(repository, owner)| (repository.clone(), owner.clone()))
            .collect()
    }
}

fn valid_agent(agent: &str) -> bool {
    !agent.is_empty() && agent.trim() == agent
}

/// Who decides ownership now.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum OwnerView {
    #[default]
    SignedList,
    /// Service Connections decides. `None` until a valid list was read.
    Live(Option<Arc<OwnerList>>),
}

impl OwnerView {
    pub(crate) fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    /// Put the live owners into a manifest that already passed every check of
    /// the signed list.
    pub(super) fn apply(&self, manifest: &mut Manifest) {
        match self {
            Self::SignedList => {}
            Self::Live(Some(list)) => {
                manifest.bindings = list.owners.clone();
                manifest.owner_source = OwnerSource::ServiceConnections;
            }
            Self::Live(None) => {
                manifest.bindings.clear();
                manifest.owner_source = OwnerSource::Unreadable;
            }
        }
    }

    /// The part of this view a command's routing depends on. The generation is
    /// left out: it also moves when no owner changed.
    pub(super) fn decision_basis(&self) -> Option<Option<BTreeMap<String, String>>> {
        match self {
            Self::SignedList => None,
            Self::Live(list) => Some(list.as_ref().map(|list| list.owners.clone())),
        }
    }

    fn encode(&self) -> Option<Vec<u8>> {
        let Self::Live(list) = self else { return None };
        serde_json::to_vec(&FileRecord {
            format_version: FORMAT_VERSION,
            generation: list.as_ref().map(|list| list.generation),
            repositories: list.as_ref().map(|list| list.owners.clone()),
        })
        .ok()
    }

    fn decode(bytes: &[u8]) -> Self {
        // Only a file in a format this build does not know is ignored. Any
        // other damage must not bring the signed owners back.
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return Self::Live(None);
        };
        match value["format_version"].as_u64() {
            Some(FORMAT_VERSION) => {}
            Some(_) => return Self::SignedList,
            None => return Self::Live(None),
        }
        let list = serde_json::from_value::<FileRecord>(value)
            .ok()
            .and_then(|record| {
                Some(OwnerList {
                    generation: record.generation?,
                    owners: record.repositories?,
                })
            })
            .filter(|list| {
                list.owners.iter().all(|(repository, agent)| {
                    canonical_repository_key(repository).as_deref() == Some(repository.as_str())
                        && valid_agent(agent)
                })
            });
        Self::Live(list.map(Arc::new))
    }

    fn read(path: &Path) -> Self {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::SignedList,
            Err(_) => return Self::Live(None),
        };
        let mut bytes = Vec::new();
        match file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes) {
            Ok(_) if bytes.len() as u64 <= MAX_FILE_BYTES => Self::decode(&bytes),
            _ => Self::Live(None),
        }
    }
}

/// `generation` and `repositories` are absent while Service Connections
/// decides but no valid list was read yet.
#[derive(Deserialize, Serialize)]
struct FileRecord {
    format_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repositories: Option<BTreeMap<String, String>>,
}

/// The owners for whoever resolves the signed list under `paths`. The daemon
/// answers from memory, because a shell can change the file.
pub(super) fn view(paths: &StatePaths) -> OwnerView {
    if paths.daemon_trust {
        for_root(&paths.root).view()
    } else {
        OwnerView::read(&paths.root.join(FILE_NAME))
    }
}

/// Whether the cached check of the write route (the "rung") still answers for
/// this target.
///
/// A record that no bot was bound there would refuse a bot connected a moment
/// later until the record expires. A new signed list has always waited for
/// that; an owner from Service Connections counts at once.
pub(super) fn cached_rung_holds(
    paths: &StatePaths,
    record: &RungRecord,
    target: &TargetRepository,
    cwd: &Path,
    now: u64,
) -> bool {
    let unbound = record
        .inputs
        .contains_key(R2Reason::AgentBindingUnavailable.diagnostic());
    if record.rung != Rung::R3 && !(unbound && view(paths).is_live()) {
        return true;
    }
    let bound = resolve_manifest(paths, now)
        .manifest()
        .and_then(|manifest| target_or_checkout_binding(manifest, target, cwd))
        .is_some();
    bound == (record.rung == Rung::R3)
}

/// What a reply to `bindings.read_for_agent` says about one agent.
pub(crate) struct Observed {
    agent: String,
    generation: u64,
    rows: BTreeSet<(String, String)>,
}

impl Observed {
    pub(crate) fn from_reply(reply: &Value, agent: &str) -> Option<Self> {
        let reply = facade_reply(reply);
        let result = reply
            .get("result")
            .filter(|result| result.get("repo_binding_generation").is_some())
            .unwrap_or(&reply);
        let rows = result["bindings"]
            .as_array()?
            .iter()
            .map(|row| {
                Some((
                    row["repository"].as_str()?.to_ascii_lowercase(),
                    row["agent_id"].as_str()?.to_string(),
                ))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            agent: agent.to_string(),
            generation: result["repo_binding_generation"].as_u64()?,
            rows,
        })
    }
}

#[derive(Default)]
struct State {
    view: OwnerView,
    /// `role.describe` calls are numbered when they are sent, so an answer
    /// that arrives after a newer one cannot change the mode back.
    describes_sent: u64,
    describe_applied: u64,
    /// Counts the returns to the signed list. A list read that began before
    /// one must not turn live ownership on again.
    withdrawals: u64,
    /// Per agent, the rows that still differed from the current list after a
    /// re-read. Service Connections keeps a disabled bot in one answer and
    /// leaves it out of the other, and that must not cost every shell start a
    /// second call. A new list or other rows end it.
    settled: HashMap<String, BTreeSet<(String, String)>>,
}

/// The daemon's copy of the owners for one state directory.
pub(crate) struct LiveOwners {
    path: PathBuf,
    state: Mutex<State>,
    /// Held while the list is read, so shells that start together share one read.
    pub(crate) reading: tokio::sync::Mutex<()>,
}

static OWNERS: LazyLock<Mutex<HashMap<PathBuf, Arc<LiveOwners>>>> = LazyLock::new(Mutex::default);

/// The daemon's owners for a state directory. The first use loads the file, so
/// a restart keeps the last known mode and list.
pub(crate) fn for_root(root: &Path) -> Arc<LiveOwners> {
    let mut owners = OWNERS.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(owners.entry(root.to_path_buf()).or_insert_with(|| {
        let path = root.join(FILE_NAME);
        Arc::new(LiveOwners {
            state: Mutex::new(State {
                view: OwnerView::read(&path),
                ..State::default()
            }),
            path,
            reading: tokio::sync::Mutex::default(),
        })
    }))
}

/// The daemon's owners for the state directory this process uses.
pub(crate) fn for_daemon() -> Arc<LiveOwners> {
    for_root(&StatePaths::process_root())
}

/// Drop the daemon's memory of a state directory, as a restart does.
#[cfg(any(test, feature = "test-support"))]
pub fn forget_for_test(root: &Path) {
    OWNERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(root);
}

impl LiveOwners {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn view(&self) -> OwnerView {
        self.state().view.clone()
    }

    pub(crate) fn has_list(&self) -> bool {
        matches!(self.state().view, OwnerView::Live(Some(_)))
    }

    /// Number a `role.describe` call just before it is sent.
    pub(crate) fn describe_started(&self) -> u64 {
        let mut state = self.state();
        state.describes_sent += 1;
        state.describes_sent
    }

    /// Apply a successful answer to `role.describe`. Returns whether the list
    /// must be the source of ownership, so the caller should read it.
    pub(crate) fn described(&self, number: u64, offered: bool) -> bool {
        let mut state = self.state();
        if number <= state.describe_applied {
            return false;
        }
        state.describe_applied = number;
        if !offered && state.view.is_live() {
            crate::slog_info!(
                "gh_shim: Service Connections no longer decides who owns a repository; the signed list does"
            );
            state.view = OwnerView::SignedList;
            state.withdrawals += 1;
            state.settled.clear();
            self.publish(&state);
        }
        offered
    }

    /// Whether the list must be read again before ownership is decided.
    pub(crate) fn needs_list(&self, observed: &Observed) -> bool {
        let state = self.state();
        match &state.view {
            OwnerView::SignedList => false,
            OwnerView::Live(None) => true,
            OwnerView::Live(Some(list)) => {
                list.generation != observed.generation
                    || (list.rows_of(&observed.agent) != observed.rows
                        && state.settled.get(&observed.agent) != Some(&observed.rows))
            }
        }
    }

    /// Remember a difference that a fresh list did not remove.
    pub(crate) fn settle(&self, observed: &Observed) {
        let mut state = self.state();
        let differs = matches!(&state.view, OwnerView::Live(Some(list))
            if list.rows_of(&observed.agent) != observed.rows);
        if differs {
            state
                .settled
                .insert(observed.agent.clone(), observed.rows.clone());
        }
    }

    /// Call before a list read; its result is dropped if Service Connections
    /// stopped offering the list in between.
    pub(crate) fn read_started(&self) -> u64 {
        self.state().withdrawals
    }

    /// Apply the outcome of a list read. A failure keeps the last good list.
    /// Without one the mode is still live, so bot writes stay refused.
    pub(crate) fn list_read(&self, started: u64, outcome: Result<OwnerList, String>) {
        let mut state = self.state();
        if state.withdrawals != started {
            return;
        }
        match outcome {
            Ok(list) => {
                if !matches!(&state.view, OwnerView::Live(Some(current)) if **current == list) {
                    crate::slog_info!(
                        "gh_shim: Service Connections decides who owns a repository: {} repositories, generation {}",
                        list.owners.len(),
                        list.generation
                    );
                    state.settled.clear();
                    state.view = OwnerView::Live(Some(Arc::new(list)));
                }
            }
            Err(reason) => {
                let kept = matches!(state.view, OwnerView::Live(Some(_)));
                crate::slog_warn!(
                    "gh_shim: could not read the list of bots from Service Connections ({reason}); {}",
                    if kept { "keeping the last list" } else { "bot writes stay refused" }
                );
                if !kept {
                    state.view = OwnerView::Live(None);
                }
            }
        }
        self.publish(&state);
    }

    /// Repair a file that was deleted or changed since the daemon wrote it.
    pub(crate) fn restore_file(&self) {
        let state = self.state();
        if state.view.is_live() {
            self.publish(&state);
        }
    }

    /// Make the file say what the memory says. The state lock is held, so files
    /// are written in the order the memory changed.
    fn publish(&self, state: &State) {
        let result = match state.view.encode() {
            None => match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
            Some(bytes) if bytes.len() as u64 > MAX_FILE_BYTES => {
                Err(io::Error::other("the list exceeds the file's size limit"))
            }
            Some(bytes) => self.replace_file(&bytes),
        };
        if let Err(error) = result {
            crate::slog_warn!("gh_shim: could not update {FILE_NAME}: {error}");
        }
    }

    fn replace_file(&self, bytes: &[u8]) -> io::Result<()> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if fs::read(&self.path).is_ok_and(|current| current == bytes) {
            return Ok(());
        }
        if let Some(root) = self.path.parent() {
            crate::private_storage::create_dir_all(root)?;
        }
        // Other shells may read the file now, so it appears in one rename.
        let temporary = self.path.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let result = write_new(&temporary, bytes).and_then(|()| fs::rename(&temporary, &self.path));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = crate::private_storage::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Give a worker's shell its own copy, written from the daemon's memory. When
/// no list was read yet the copy says so, and the shell refuses bot writes.
#[cfg(unix)]
pub(super) fn seed_worker(source: &Path, worker: &Path) -> io::Result<()> {
    match for_root(source).view().encode() {
        Some(bytes) => write_new(&worker.join(FILE_NAME), &bytes),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "live_owners_tests.rs"]
mod tests;
