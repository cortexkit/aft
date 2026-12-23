//! The bot of each repository, as Service Connections (module `plexus`) lists it.
//!
//! The signed command list names an owner per repository, but nobody signs a
//! new list when a bot is connected or moved. When Service Connections offers
//! [`CAPABILITY`], its list is therefore the only source of ownership. The
//! commands and their classes come from the list built into AFT then, and the
//! signed list has no effect.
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
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{
    canonical_repository_key, resolve_manifest, target_or_checkout_binding, Manifest, R2Reason,
    Rung, RungRecord, StatePaths, TargetRepository,
};
use crate::gh_shim_relay::facade_reply;

pub(super) mod known;
mod texts;
mod unread;
pub(crate) use texts::belongs_to_another;
pub(super) use texts::{
    auth_status_bound, auth_status_unbound, no_bot_for_ticket, no_possible_bot, not_bot_bound,
    other_remote, owner_unread,
};
pub(super) use unread::owner_required;

/// Service Connections names this in `role.describe` when its list of bots is
/// the authority on who owns a repository.
pub(crate) const CAPABILITY: &str = "plexus:github.bindings-authority/v1";
pub(super) const FILE_NAME: &str = "gh-live-owners.json";
const FORMAT_VERSION: u64 = 1;
/// The same limit as the copy of the signed list a worker's shell gets.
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

    /// Put the live owners into a list of commands.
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

    /// Names the owners in force, for a record that must not outlive them. The
    /// generation cannot do that: a permission given or taken away changes the
    /// owners and leaves it alone. `None` while the signed list decides.
    pub(super) fn fingerprint(&self) -> Option<String> {
        let owners = self.decision_basis()?;
        let bytes = serde_json::to_vec(&owners).unwrap_or_default();
        Some(format!("{:x}", Sha256::digest(bytes)))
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
/// checkout, and only this one has a bot. The signed list has always waited for
/// the expiry then; an owner from Service Connections counts at once. So does
/// the built-in list, which an older AFT without a signed list did not have.
pub(super) fn cached_rung_holds(
    paths: &StatePaths,
    record: &RungRecord,
    target: &TargetRepository,
    cwd: &Path,
    now: u64,
) -> bool {
    let unbound = record
        .inputs
        .contains_key(R2Reason::AgentBindingUnavailable.diagnostic())
        || record
            .inputs
            .contains_key(R2Reason::ManifestUnavailable.diagnostic());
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
    known: known::Known,
    /// Since when Service Connections answers with an older list than the last.
    older_since: Option<Instant>,
    /// `role.describe` calls are numbered when they are sent, so an answer
    /// that arrives after a newer one cannot change the mode back.
    describes_sent: u64,
    describe_applied: u64,
    /// The newest `role.describe` call that brought no usable answer.
    describe_failed: u64,
    /// When a shell start last asked for a description again.
    described_again: Option<Instant>,
    /// Counts the answers that did not offer the list. A list read that began
    /// before one must not turn live ownership on.
    withdrawals: u64,
    /// Per agent, the rows that still differed from the current list after a
    /// re-read, and when that was. Service Connections keeps a disabled bot in
    /// one answer and leaves it out of the other, and that must not cost every
    /// shell start a second call. A new list, other rows or `SETTLED_FOR` end it.
    settled: HashMap<String, (BTreeSet<(String, String)>, Instant)>,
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
        let (view, known) = known::load(root);
        Arc::new(LiveOwners {
            state: Mutex::new(State {
                view,
                known,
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

/// Drop the daemon's memory of a state directory, as a restart does.
#[cfg(any(test, feature = "test-support"))]
pub fn forget_for_test(root: &Path) {
    OWNERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(root);
}

/// Make the daemon's memory and file say what `file` says, or that the signed
/// list decides, as an answer from Service Connections does.
#[cfg(any(test, feature = "test-support"))]
pub fn decide_for_test(root: &Path, file: Option<&Value>) {
    let owners = for_root(root);
    let mut state = owners.state();
    state.view = file.map_or(OwnerView::SignedList, |file| {
        OwnerView::decode(file.to_string().as_bytes())
    });
    if let OwnerView::Live(Some(list)) = state.view.clone() {
        state.learn(&list, Instant::now());
    }
    owners.publish(&state);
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

    /// Whether this repository is known to have a bot, or may have one.
    pub(crate) fn knows_bot_of(&self, repository: &str) -> bool {
        let state = self.state();
        known::bot_of(&state.view, &state.known, repository) != known::Bot::None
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
        if !offered {
            state.withdrawals += 1;
            if state.view.is_live() {
                crate::slog_info!(
                    "gh_shim: Service Connections no longer decides who owns a repository; the signed list does"
                );
                state.view = OwnerView::SignedList;
                state.settled.clear();
                self.publish(&state);
            }
        } else if !state.view.is_live() {
            // Say so before the first list is read: until then, the owner of a
            // repository isn't known and must not come from the signed list.
            state.view = OwnerView::Live(None);
            self.publish(&state);
        }
        offered
    }

    /// Note a `role.describe` call that brought no usable answer.
    pub(crate) fn describe_failed(&self, number: u64) {
        let mut state = self.state();
        state.describe_failed = state.describe_failed.max(number);
    }

    /// Whether a shell start should ask for a description again: the newest
    /// answer was a failure, so whether Service Connections decides ownership
    /// by now is not known. Live ownership stays as it was last known, so there
    /// is nothing to find out then. A `true` counts as the attempt.
    pub(crate) fn describe_again(&self, now: Instant) -> bool {
        self.describe_due(now, false)
    }

    /// The same when nothing else asks: without a signed list, a shell start is
    /// the first to need an answer, so none at all counts as unknown, too.
    pub(crate) fn describe_first(&self, now: Instant) -> bool {
        self.describe_due(now, true)
    }

    fn describe_due(&self, now: Instant, first: bool) -> bool {
        let mut state = self.state();
        let unknown = !state.view.is_live()
            && (state.describe_failed > state.describe_applied
                || (first && state.describe_applied == 0));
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
            OwnerView::SignedList => false,
            OwnerView::Live(None) => true,
            OwnerView::Live(Some(list)) => {
                state.older_list_due(now)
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
        self.publish(&state);
    }

    /// Repair a file that was deleted or changed since the daemon wrote it, and
    /// remove one that it never wrote. Shells follow any file they find, also
    /// while the signed list decides.
    pub(crate) fn restore_file(&self) {
        self.publish(&self.state());
    }

    /// Make the file say what the memory says. The state lock is held, so files
    /// are written in the order the memory changed.
    fn publish(&self, state: &State) {
        let known = known::encode(&state.view, &state.known);
        // What is known must be on disk before the list that said it goes, and
        // until the list that says it now is there.
        let known_path = self.path.with_file_name(known::KNOWN_FILE_NAME);
        if known.is_some() {
            Self::store(&known_path, known.as_deref());
            Self::store(&self.path, state.view.encode().as_deref());
        } else if Self::store(&self.path, state.view.encode().as_deref()) {
            Self::store(&known_path, None);
        }
    }

    fn store(path: &Path, bytes: Option<&[u8]>) -> bool {
        let result = match bytes {
            None => match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
            Some(bytes) if bytes.len() as u64 > MAX_FILE_BYTES => {
                Err(io::Error::other("the list exceeds the file's size limit"))
            }
            Some(bytes) => Self::replace_file(path, bytes),
        };
        if let Err(error) = &result {
            crate::slog_warn!("gh_shim: could not update {}: {error}", path.display());
        }
        result.is_ok()
    }

    fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if fs::read(path).is_ok_and(|current| current == bytes) {
            return Ok(());
        }
        if let Some(root) = path.parent() {
            crate::private_storage::create_dir_all(root)?;
        }
        // Other shells may read the file now, so it appears in one rename.
        let temporary = path.with_extension(format!(
            "{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let result = write_new(&temporary, bytes).and_then(|()| fs::rename(&temporary, path));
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
