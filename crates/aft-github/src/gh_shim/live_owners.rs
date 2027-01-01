//! The bot of each repository, as Service Connections (module `plexus`) lists it.
//!
//! While Service Connections offers [`CAPABILITY`], its list is the only source
//! of ownership, and the commands and their classes come from the list built
//! into AFT. While it doesn't, nobody decides, and the shim refuses every write.
//!
//! The daemon keeps the list in memory and writes it to [`FILE_NAME`] beside
//! the shim's other state, for the short-lived shim processes and for its own
//! next start. That file grants nothing: a shell can edit it, so the daemon
//! decides every write with its memory and a fresh binding read.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{
    canonical_repository_key, list_in_force, target_or_checkout_binding, Manifest, R2Reason, Rung,
    RungRecord, StatePaths, TargetRepository,
};
use crate::gh_shim_relay::facade_reply;

mod files;
pub(super) mod known;
mod texts;
mod unread;
pub(super) use texts::{
    auth_status_bound, auth_status_unbound, former_name_unread, no_bot_for_ticket, not_bot_bound,
    other_remote, owner_unread, target_unread, unusable_bot, NO_POSSIBLE_BOT,
};
pub(crate) use texts::{belongs_to_another, unusable_bot as unusable_bot_text};
pub(super) use unread::owner_required;
#[cfg(unix)]
mod door;
#[cfg(unix)]
#[doc(hidden)]
pub use door::{DoorOwners, DOOR_OWNERS_CHANGED};

/// Service Connections names this in `role.describe` when its list of bots is
/// the authority on who owns a repository.
pub(crate) const CAPABILITY: &str = "plexus:github.bindings-authority/v1";
pub(super) const FILE_NAME: &str = "gh-live-owners.json";
const FORMAT_VERSION: u64 = 1;
/// AFT never writes a longer list, and reads no longer file as one.
const MAX_FILE_BYTES: u64 = 1_048_576;
/// How long a difference between the two answers of Service Connections is
/// taken as settled. Enabling a disabled bot again changes neither the
/// generation nor its agent's rows, so only asking again finds it.
const SETTLED_FOR: Duration = Duration::from_secs(5 * 60);
/// The least time between two descriptions that shell starts ask for.
const DESCRIBE_AGAIN_AFTER: Duration = Duration::from_secs(60);

/// Where the owners in a resolved [`Manifest`] come from. It is never
/// serialized.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum OwnerSource {
    ServiceConnections,
    /// Service Connections decides, but no valid list of it is at hand. No
    /// repository has a known owner then, so every bot write is refused.
    #[default]
    Unreadable,
}

#[cfg(any(test, feature = "test-support"))]
impl OwnerSource {
    /// The fixtures of the classifier's tests name the owners themselves.
    pub(super) fn named_by_a_fixture() -> Self {
        Self::ServiceConnections
    }
}

/// One complete, valid list from Service Connections.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct OwnerList {
    generation: u64,
    owners: BTreeMap<String, String>,
    /// Repositories with a bot that AFT may not use. They are in no other field.
    unusable: BTreeMap<String, Unusable>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Unusable {
    agent: String,
    /// A word that this build may not know. It counts the same then.
    reason: String,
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
            let (repository, agent) = repository_and_agent(row)?;
            if row["app_handle_id"].as_str().is_none_or(str::is_empty) {
                return Err("a row has no app handle");
            }
            if owners.insert(repository, agent).is_some() {
                return Err("the list names a repository twice");
            }
        }
        // An older Service Connections says nothing about such bots.
        let mut unusable = BTreeMap::new();
        if let Some(rows) = result.get("unusable") {
            for row in rows.as_array().ok_or("the unusable bots are no list")? {
                let (repository, agent) = repository_and_agent(row)?;
                let reason = row["reason"].as_str().unwrap_or_default().to_string();
                owners.remove(&repository);
                unusable.insert(repository, Unusable { agent, reason });
            }
        }
        Ok(Self {
            generation,
            owners,
            unusable,
        })
    }

    /// Why AFT may not use the bot of this repository, in a word of Service
    /// Connections.
    pub(crate) fn unusable(&self, repository: &str) -> Option<&str> {
        self.unusable.get(repository).map(|row| row.reason.as_str())
    }

    pub(super) fn has_unusable(&self) -> bool {
        !self.unusable.is_empty()
    }

    /// Every repository that has a bot, usable or not.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.owners
            .keys()
            .chain(self.unusable.keys())
            .map(String::as_str)
    }

    fn has_bot(&self, repository: &str) -> bool {
        self.owners.contains_key(repository) || self.unusable.contains_key(repository)
    }

    pub(crate) fn owner(&self, repository: &str) -> Option<&str> {
        self.owners.get(repository).map(String::as_str)
    }

    pub(crate) fn owners(&self) -> &BTreeMap<String, String> {
        &self.owners
    }

    fn rows_of(&self, agent: &str) -> AgentRows {
        let own = |owner: &str| owner == agent;
        let usable = self.owners.iter().filter(|(_, owner)| own(owner));
        let unusable = self.unusable.iter().filter(|(_, row)| own(&row.agent));
        usable
            .map(|(repository, owner)| (repository.clone(), owner.clone(), true))
            .chain(unusable.map(|(name, row)| (name.clone(), row.agent.clone(), false)))
            .collect()
    }
}

fn repository_and_agent(row: &Value) -> Result<(String, String), &'static str> {
    let repository = row["repository"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .filter(|name| canonical_repository_key(name).as_deref() == Some(name.as_str()))
        .ok_or("a row has no valid repository")?;
    let agent = row["agent_id"]
        .as_str()
        .filter(|agent| valid_agent(agent))
        .ok_or("a row has no valid agent id")?;
    Ok((repository, agent.to_string()))
}

fn valid_agent(agent: &str) -> bool {
    !agent.is_empty() && agent.trim() == agent
}

/// Who decides ownership now.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum OwnerView {
    /// Nobody does: Service Connections isn't there or is too old, or it hasn't
    /// answered yet.
    #[default]
    Undecided,
    /// Service Connections decides. `None` until a valid list was read.
    Live(Option<Arc<OwnerList>>),
}

impl OwnerView {
    pub(crate) fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    /// Put the live owners into a list of commands.
    pub(super) fn apply(&self, manifest: &mut Manifest) {
        match self {
            Self::Undecided => {}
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
            Self::Undecided => None,
            Self::Live(list) => Some(list.as_ref().map(|list| list.owners.clone())),
        }
    }

    /// Names the owners in force, for a record that must not outlive them. The
    /// generation cannot do that: a permission given or taken away changes the
    /// owners and leaves it alone. `None` while nobody decides.
    pub(super) fn fingerprint(&self) -> Option<String> {
        let owners = self.decision_basis()?;
        let bytes = serde_json::to_vec(&owners).unwrap_or_default();
        Some(format!("{:x}", Sha256::digest(bytes)))
    }

    fn encode(&self) -> Option<Vec<u8>> {
        let Self::Live(list) = self else { return None };
        let repositories = list.as_ref().map(|list| {
            let unusable = list.unusable.iter();
            let unusable = unusable.map(|(name, row)| (name.clone(), row.agent.clone()));
            list.owners.clone().into_iter().chain(unusable).collect()
        });
        let reasons = |list: &Arc<OwnerList>| {
            let rows = list.unusable.iter();
            rows.map(|(name, row)| (name.clone(), row.reason.clone()))
                .collect()
        };
        serde_json::to_vec(&FileRecord {
            format_version: FORMAT_VERSION,
            generation: list.as_ref().map(|list| list.generation),
            repositories,
            unusable: list
                .as_ref()
                .filter(|list| list.has_unusable())
                .map(reasons),
        })
        .ok()
    }

    fn decode(bytes: &[u8]) -> Self {
        // A file in a format this build doesn't know says nothing to it. Any
        // other damage is a list that can't be read.
        let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
            return Self::Live(None);
        };
        match value["format_version"].as_u64() {
            Some(FORMAT_VERSION) => {}
            Some(_) => return Self::Undecided,
            None => return Self::Live(None),
        }
        let list = serde_json::from_value::<FileRecord>(value)
            .ok()
            .and_then(|record| {
                let mut owners = record.repositories?;
                let valid = owners.iter().all(|(repository, agent)| {
                    canonical_repository_key(repository).as_deref() == Some(repository.as_str())
                        && valid_agent(agent)
                });
                let unusable = record.unusable.unwrap_or_default().into_iter();
                let unusable = unusable
                    .map(|(repository, reason)| {
                        let agent = owners.remove(&repository)?;
                        Some((repository, Unusable { agent, reason }))
                    })
                    .collect::<Option<_>>()?;
                valid.then_some(OwnerList {
                    generation: record.generation?,
                    owners,
                    unusable,
                })
            });
        Self::Live(list.map(Arc::new))
    }

    fn read(path: &Path) -> Self {
        files::Content::of(path).view()
    }
}

/// `generation` and `repositories` are absent while Service Connections
/// decides but no valid list was read yet.
#[derive(Deserialize, Serialize)]
struct FileRecord {
    format_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    /// Also those whose bot can't be used, with its agent. An AFT that doesn't
    /// know the next field takes them for usual ones: it never runs a write
    /// there as the person, and the daemon finds no binding and refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repositories: Option<BTreeMap<String, String>>,
    /// The reason for each repository above whose bot can't be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unusable: Option<BTreeMap<String, String>>,
}

/// The owners for whoever asks under `paths`. The daemon answers from memory,
/// because a shell can change the file.
pub(super) fn view(paths: &StatePaths) -> OwnerView {
    if paths.daemon {
        for_root(&paths.root).view()
    } else if super::automatic::owner_unread() {
        OwnerView::Live(None)
    } else {
        OwnerView::read(&paths.root.join(FILE_NAME))
    }
}

/// Whether the cached check of the write route (the "rung") still answers for
/// this target.
///
/// A record that no bot was bound there would refuse a bot connected a moment
/// later until the record expires. A record made under other owners is already
/// left out (`rung_cache::for_target`), but this one may also come from another
/// checkout, and only this one has a bot. A new owner takes effect at once.
pub(super) fn cached_rung_holds(
    paths: &StatePaths,
    record: &RungRecord,
    target: &TargetRepository,
    cwd: &Path,
) -> bool {
    let unbound = record
        .inputs
        .contains_key(R2Reason::AgentBindingUnavailable.diagnostic())
        || record
            .inputs
            .contains_key(R2Reason::ManifestUnavailable.diagnostic());
    if record.rung != Rung::R3 && !unbound {
        return true;
    }
    let bound = list_in_force(paths)
        .and_then(|manifest| target_or_checkout_binding(&manifest, target, cwd))
        .is_some();
    bound == (record.rung == Rung::R3)
}

/// The repositories of one agent's bots: name, agent, and whether AFT may use the
/// bot. The generation doesn't move when only the last one changes.
type AgentRows = BTreeSet<(String, String, bool)>;

/// What a reply to `bindings.read_for_agent` says about one agent.
pub(crate) struct Observed {
    agent: String,
    generation: u64,
    rows: AgentRows,
}

impl Observed {
    pub(crate) fn from_reply(reply: &Value, agent: &str) -> Option<Self> {
        let reply = facade_reply(reply);
        let result = reply
            .get("result")
            .filter(|result| result.get("repo_binding_generation").is_some())
            .unwrap_or(&reply);
        let read = |rows: &Value, usable: bool| {
            let rows = rows.as_array()?.iter();
            rows.map(|row| {
                let repository = row["repository"].as_str()?.to_ascii_lowercase();
                Some((repository, row["agent_id"].as_str()?.to_string(), usable))
            })
            .collect::<Option<AgentRows>>()
        };
        let mut rows = read(&result["bindings"], true)?;
        if let Some(unusable) = result.get("unusable") {
            for row in read(unusable, false)? {
                // Like the list, a repository in both counts as unusable.
                rows.remove(&(row.0.clone(), row.1.clone(), true));
                rows.insert(row);
            }
        }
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
    known: known::Known,
    /// The answer of Service Connections while it is older than the last list.
    older: Option<known::Older>,
    /// Another process recorded something else, so the list must be read again.
    read_again: bool,
    disk: files::Disk,
    /// `role.describe` calls are numbered when they are sent, so an answer
    /// that arrives after a newer one cannot change the mode back.
    describes_sent: u64,
    describe_applied: u64,
    /// The newest `role.describe` call that brought no usable answer.
    describe_failed: u64,
    /// The first failure in the current run of unanswered descriptions.
    describe_failed_since: Option<Instant>,
    /// When a shell start last asked for a description again.
    described_again: Option<Instant>,
    /// Counts the answers that did not offer the list. A list read that began
    /// before one must not turn live ownership on.
    withdrawals: u64,
    /// Per agent, the rows that still differed from the current list after a
    /// re-read, and when that was. Service Connections keeps a disabled bot in
    /// one answer and leaves it out of the other, and that must not cost every
    /// shell start a second call. A new list, other rows or `SETTLED_FOR` end it.
    settled: HashMap<String, (AgentRows, Instant)>,
}

/// The daemon's copy of the owners for one state directory.
pub(crate) struct LiveOwners {
    path: PathBuf,
    /// For the thread that writes the files later.
    this: Weak<LiveOwners>,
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
        let disk = files::Disk::load(root);
        let (view, known) = known::of_files(&disk);
        Arc::new_cyclic(|this| LiveOwners {
            this: Weak::clone(this),
            state: Mutex::new(State {
                view,
                known,
                disk,
                ..State::default()
            }),
            path: root.join(FILE_NAME),
            reading: tokio::sync::Mutex::default(),
        })
    }))
}

/// The daemon's owners for the state directory this process uses.
pub(crate) fn for_daemon() -> Arc<LiveOwners> {
    for_root(&StatePaths::process_root())
}

/// A health probe only reads bot ownership already loaded by this process.
pub fn bot_writes_unavailable() -> bool {
    let owners = OWNERS
        .try_lock()
        .ok()
        .and_then(|owners| owners.get(&StatePaths::process_root()).cloned());
    owners.is_some_and(|owners| {
        owners
            .state
            .try_lock()
            .is_ok_and(|state| state.bot_writes_unavailable(Instant::now()))
    })
}

impl State {
    fn bot_writes_unavailable(&self, now: Instant) -> bool {
        // An unread first list can protect a possible bot, but does not mean
        // this computer has used one. A damaged record may hold known bots.
        if self.known == known::Known::Never || !known::any(&self.view, &self.known) {
            return false;
        }
        !matches!(self.view, OwnerView::Live(Some(_)))
            || self.describe_failed_since.is_some_and(|since| {
                now.saturating_duration_since(since) > Duration::from_secs(120)
            })
    }
}

/// Drop the daemon's memory of a state directory, as a restart does.
#[cfg(any(test, feature = "test-support"))]
pub fn forget_for_test(root: &Path) {
    OWNERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(root);
}

/// Make the daemon's memory and file say what `file` says, or that nobody
/// decides, as an answer from Service Connections does.
#[cfg(any(test, feature = "test-support"))]
pub fn decide_for_test(root: &Path, file: Option<&Value>) {
    let owners = for_root(root);
    let mut state = owners.state();
    state.view = file.map_or(OwnerView::Undecided, |file| {
        OwnerView::decode(file.to_string().as_bytes())
    });
    if let OwnerView::Live(Some(list)) = state.view.clone() {
        state.learn(&list, Instant::now());
    }
    owners.publish(&mut state);
}

/// Make the newest description of a state directory a failed one.
#[cfg(any(test, feature = "test-support"))]
pub fn fail_describe_for_test(root: &Path) {
    let owners = for_root(root);
    owners.describe_failed(owners.describe_started());
}

impl LiveOwners {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn view(&self) -> OwnerView {
        self.state().view.clone()
    }

    #[cfg(test)]
    pub(super) fn answered_at(&self, list: &Arc<OwnerList>, now: Instant) {
        let mut state = self.state();
        state.learn(list, now);
        state.view = OwnerView::Live(Some(Arc::clone(list)));
    }

    /// Whether any repository is known to have a bot.
    pub(crate) fn knows_a_bot(&self) -> bool {
        let state = self.state();
        known::any(&state.view, &state.known)
    }

    /// Whether this repository is known by its name to have a bot.
    pub(crate) fn names_bot_of(&self, repository: &str) -> bool {
        let state = self.state();
        let names = |list: &OwnerList| list.has_bot(repository);
        matches!(&state.view, OwnerView::Live(Some(list)) if names(list))
            || matches!(&state.known, known::Known::List(list) if names(list))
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
        if number >= state.describe_failed {
            state.describe_failed_since = None;
        }
        if !offered {
            state.withdrawals += 1;
            if state.view.is_live() {
                crate::slog_info!(
                    "gh_shim: Service Connections no longer decides who owns a repository; GitHub writes are refused until it does"
                );
                state.view = OwnerView::Undecided;
                state.settled.clear();
                self.publish(&mut state);
            }
        } else if !state.view.is_live() {
            // Say so before the first list is read: until then, the owner of a
            // repository isn't known.
            state.view = OwnerView::Live(None);
            self.publish(&mut state);
        }
        offered
    }

    /// Note a `role.describe` call that brought no usable answer.
    pub(crate) fn describe_failed(&self, number: u64) {
        self.describe_failed_at(number, Instant::now());
    }

    fn describe_failed_at(&self, number: u64, now: Instant) {
        let mut state = self.state();
        if number > state.describe_failed.max(state.describe_applied) {
            state.describe_failed = number;
            state.describe_failed_since.get_or_insert(now);
        }
    }

    /// Whether a start of a command should ask for a description: the newest
    /// answer was a failure, nothing was answered since this process started
    /// (whatever the stored list of an earlier process says), or the list never
    /// came. Nothing else would ask then. A `true` counts as the attempt.
    pub(crate) fn describe_due(&self, now: Instant) -> bool {
        let mut state = self.state();
        let unknown = state.describe_failed > state.describe_applied
            || state.describe_applied == 0
            || state.read_again
            || state.view == OwnerView::Live(None);
        let waited = state
            .described_again
            .is_none_or(|last| now.saturating_duration_since(last) >= DESCRIBE_AGAIN_AFTER);
        if unknown && waited {
            state.described_again = Some(now);
        }
        unknown && waited
    }

    /// Whether the list must be read again before ownership is decided.
    pub(crate) fn needs_list(&self, observed: &Observed) -> bool {
        self.needs_list_at(observed, Instant::now())
    }

    fn needs_list_at(&self, observed: &Observed, now: Instant) -> bool {
        let state = self.state();
        match &state.view {
            OwnerView::Undecided => false,
            OwnerView::Live(None) => true,
            OwnerView::Live(Some(list)) => {
                state.known == known::Known::Lost
                    || state.read_again
                    || state.older_list_due(now)
                    || list.generation != observed.generation
                    || (list.rows_of(&observed.agent) != observed.rows
                        && !state
                            .settled
                            .get(&observed.agent)
                            .is_some_and(|(rows, since)| {
                                *rows == observed.rows
                                    && now.saturating_duration_since(*since) < SETTLED_FOR
                            }))
            }
        }
    }

    /// Remember a difference that a fresh list did not remove.
    pub(crate) fn settle(&self, observed: &Observed) {
        let mut state = self.state();
        let differs = matches!(&state.view, OwnerView::Live(Some(list))
            if list.rows_of(&observed.agent) != observed.rows);
        if differs {
            state.settled.insert(
                observed.agent.clone(),
                (observed.rows.clone(), Instant::now()),
            );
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
                let list = Arc::new(list);
                state.learn(&list, Instant::now());
                state.disk.fresh = true;
                if !matches!(&state.view, OwnerView::Live(Some(current)) if *current == list) {
                    crate::slog_info!(
                        "gh_shim: Service Connections decides who owns a repository: {} repositories, generation {}",
                        list.owners.len(),
                        list.generation
                    );
                    state.settled.clear();
                    state.view = OwnerView::Live(Some(list));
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
        self.publish(&mut state);
    }
}

/// Give a worker's shell its own copy, written from the daemon's memory. When
/// no list was read yet the copy says so, and the shell refuses bot writes.
#[cfg(unix)]
pub(super) fn seed_worker(source: &Path, worker: &Path) -> io::Result<()> {
    match for_root(source).view().encode() {
        // The copy ends with the command it was made for.
        Some(bytes) => files::create_new(&worker.join(FILE_NAME), &bytes).map(drop),
        None => Ok(()),
    }
}

#[cfg(test)]
#[path = "live_owners_tests.rs"]
mod tests;
