//! Durable task selectors for sign-in continuity. The reader keeps TLS setup
//! and descriptors in memory; these files contain identities and names only.

#[cfg(test)]
mod tests;

use super::persistence::{randomized_atomic_replace, PinnedDir, ResolvedTask};
use crate::local_secret::caller::ProcessIdentity;
use crate::local_secret::output_reader::handover::{self, Bootstrap, Lease, Material};
use crate::local_secret::scrub::ReaderProcess;
use aft_net::secret_proxy::{Continuity, DispatchJournal, DispatchUse};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use subc_protocol::scope::ScopeStamp;
use zeroize::Zeroizing;

const VERSION: u8 = 2;
const DIR: &str = "sign-in";
const OWNER: &str = "owner";
const JOURNAL: &str = "dispatches";
pub(crate) const SOCKET: &str = "handover.sock";
const MAX_RECORD_BYTES: usize = 128 * 1024;

pub(crate) fn prepare_root(storage: &Path) -> io::Result<PathBuf> {
    let storage = PinnedDir::open(&storage.canonicalize()?)?;
    let root = match storage.open_dir_at(OsStr::new(DIR)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match storage.create_dir_at(OsStr::new(DIR)) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    storage.open_dir_at(OsStr::new(DIR))
                }
                result => result,
            }
        }
        result => result,
    }?;
    Ok(root.path().to_owned())
}

fn private_dir(storage: &Path, task: &ResolvedTask, create: bool) -> io::Result<PinnedDir> {
    super::persistence::validate_task_id(&task.paths.task_id)?;
    let dir = PinnedDir::open(&storage.canonicalize()?)?.open_dir_at(OsStr::new(DIR))?;
    let name = OsStr::new(&task.paths.task_id);
    if create {
        dir.create_dir_at(name)
    } else {
        dir.open_dir_at(name)
    }
}

pub(in crate::bash_background) fn offered(storage: &Path, task: &ResolvedTask) -> bool {
    private_dir(storage, task, false)
        .and_then(|dir| dir.open_file(OsStr::new(OWNER), false))
        .is_ok()
}

pub(super) fn request_close(storage: &Path, task: &ResolvedTask, force: bool) -> io::Result<()> {
    let dir = private_dir(storage, task, false)?;
    let marker = if force {
        handover::RETIRE
    } else {
        handover::RETRACT
    };
    match dir.open_new_file(OsStr::new(marker)) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result.map(drop),
    }
}

#[derive(Default)]
pub(in crate::bash_background) enum Custody {
    #[default]
    Ordinary,
    Held(Held),
    Detached,
}

impl Custody {
    pub(super) fn detached(&self) -> bool {
        matches!(self, Self::Detached)
    }

    pub(super) fn stop(&mut self) {
        if let Self::Held(held) = std::mem::take(self) {
            (held.revoke)();
        }
    }

    pub(super) fn detach(&mut self) -> bool {
        if !matches!(self, Self::Held(_)) {
            return false;
        }
        // Closing the old control connection permits one replacement without
        // revoking the hand-over.
        *self = Self::Detached;
        true
    }
}

pub(super) struct Held {
    revoke: Arc<crate::sandbox_spawn::sign_in_floor::RevokeOffer>,
}

impl Held {
    pub(super) fn new(
        generation: u64,
        lease: Lease,
        journal: Arc<Journal>,
        alias: Option<PathBuf>,
    ) -> io::Result<Self> {
        let revoke: Arc<crate::sandbox_spawn::sign_in_floor::RevokeOffer> = Arc::new(move || {
            journal.remove_record();
            lease.revoke();
            if let Some(alias) = &alias {
                let _ = std::fs::remove_file(alias);
            }
        });
        if !crate::sandbox_spawn::sign_in_floor::register(generation, &revoke) {
            revoke();
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self { revoke })
    }
}

impl Policy {
    pub(super) fn authority(&self) -> Authority {
        Authority {
            authorization: self.authorization.clone(),
            labels: self.labels.clone(),
            forbidden_loopback_ports: self.forbidden_loopback_ports.clone(),
        }
    }

    pub(super) fn matches_task(
        &self,
        metadata: &super::persistence::PersistedTask,
        task: &ResolvedTask,
    ) -> bool {
        use super::registry::canonicalized_path;
        use super::secret_restart::Helpers;
        let Some(authority) = &metadata.secret_continuity else {
            return false;
        };
        if metadata.scope.as_ref() != Some(&self.lifetime)
            || authority.authorization != self.authorization
            || authority.labels != self.labels
            || authority.forbidden_loopback_ports != self.forbidden_loopback_ports
        {
            return false;
        }
        let project = metadata
            .project_root
            .as_deref()
            .unwrap_or(&metadata.workdir);
        match &self.local {
            Some(local) => {
                metadata.secret_helpers == Some(Helpers::SignIns)
                    && local.session == metadata.session_id
                    && task.paths.control_dir.join("git-trust.pem") == self.bundle
                    && canonicalized_path(&local.project) == canonicalized_path(project)
            }
            None => {
                metadata.secret_helpers == Some(Helpers::SavedKeys)
                    && metadata
                        .sandbox_temp_dir
                        .as_ref()
                        .is_some_and(|temp| temp.join("secret-trust.pem") == self.bundle)
                    && self
                        .consent_context
                        .as_ref()
                        .is_some_and(|(root, session)| {
                            session == &metadata.session_id
                                && canonicalized_path(root) == canonicalized_path(project)
                        })
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::bash_background) struct Authority {
    pub(super) authorization: ScopeStamp,
    pub(super) labels: Vec<String>,
    pub(super) forbidden_loopback_ports: Vec<u16>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub(super) authorization: ScopeStamp,
    pub(super) lifetime: ScopeStamp,
    pub(super) labels: Vec<String>,
    pub(super) forbidden_loopback_ports: Vec<u16>,
    pub(super) consent_context: Option<(PathBuf, String)>,
    pub(super) bundle: PathBuf,
    pub(super) local: Option<LocalPolicy>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::bash_background) struct LocalPolicy {
    pub(super) project: PathBuf,
    pub(super) session: String,
    pub(super) git: Option<GitPolicy>,
    pub(super) ssh: super::secrets::SshPolicy,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::bash_background) struct GitPolicy {
    #[serde(rename = "git")]
    pub(super) caller_git: Image,
    #[serde(rename = "https")]
    pub(super) caller_https: Image,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::bash_background) struct Image {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Image {
    pub(super) fn capture(image: &crate::local_secret::trusted_binary::TrustedBinary) -> Self {
        let identity = image.identity();
        Self {
            path: image.path().to_path_buf(),
            device: identity.device,
            inode: identity.inode,
        }
    }

    pub(super) fn verify(
        &self,
        plan: &crate::sandbox_spawn::SpawnPlan,
        program: crate::local_secret::refusal::Program,
    ) -> Option<crate::local_secret::trusted_binary::TrustedBinary> {
        let uid = unsafe { libc::geteuid() };
        let image = crate::local_secret::trusted_binary::verify_path_for_plan(
            &self.path, uid, plan, program,
        )
        .ok()?;
        let id = image.identity();
        (id.device == self.device && id.inode == self.inode).then_some(image)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    v: u8,
    cookie: [u8; 32],
    reader_pid: u32,
    reader_start: u64,
    leader_pid: u32,
    leader_start: u64,
    address_id: Option<u128>,
    policy: Policy,
}

impl Drop for Owner {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.cookie.zeroize();
    }
}

pub(super) fn install(
    storage: &Path,
    task: &ResolvedTask,
    reader: &ReaderProcess,
    leader: ProcessIdentity,
    policy: Policy,
    material: Material,
    agent_directory: Option<&std::path::Path>,
    generation: u64,
) -> io::Result<(Held, Continuity)> {
    let reader_id = ProcessIdentity::from_peer_pid(reader.id()).ok_or_else(invalid)?;
    let mut address = [0; 16];
    getrandom::fill(&mut address).map_err(io::Error::other)?;
    let mut owner = Owner {
        v: VERSION,
        cookie: [0; 32],
        reader_pid: reader_id.pid,
        reader_start: reader_id.start_time,
        leader_pid: leader.pid,
        leader_start: leader.start_time,
        address_id: None,
        policy,
    };
    getrandom::fill(&mut owner.cookie).map_err(io::Error::other)?;
    let dir = Arc::new(private_dir(storage, task, true)?);
    let socket = dir.path().join(SOCKET);
    let mut link = None;
    let setup = (|| {
        use std::os::unix::ffi::OsStrExt;
        let socket = if socket.as_os_str().as_bytes().len()
            >= unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
                .sun_path
                .len()
        {
            // The short spelling points into the same masked storage tree.
            let id = u128::from_be_bytes(address);
            let alias = alias(id)?;
            std::os::unix::fs::symlink(dir.path(), &alias)?;
            owner.address_id = Some(id);
            link = Some(alias.clone());
            alias.join(SOCKET)
        } else {
            socket
        };
        let journal = Arc::new(Journal::new(dir.clone())?);
        let bytes = Zeroizing::new(serde_json::to_vec(&owner)?);
        write_new(&dir, OWNER, &bytes)?;
        let lease = reader.install_handover(Bootstrap {
            socket: &socket,
            cookie: &owner.cookie,
            leader,
            agent_directory,
            material,
        })?;
        let held = Held::new(generation, lease, journal.clone(), link.clone())?;
        Ok((held, Continuity::new(journal, Vec::new())))
    })();
    if setup.is_err() {
        let _ = dir.remove_file(OsStr::new(OWNER));
        let _ = dir.remove_file(OsStr::new(JOURNAL));
        let _ = std::fs::remove_dir(dir.path());
        if let Some(link) = link {
            let _ = std::fs::remove_file(link);
        }
    }
    setup
}

pub(super) fn take(
    storage: &Path,
    task: &ResolvedTask,
    leader: ProcessIdentity,
    shutting_down: impl Fn() -> bool,
    policy_allowed: impl FnOnce(&Policy) -> bool,
) -> io::Result<(
    Policy,
    Material,
    Lease,
    Arc<Journal>,
    Option<PathBuf>,
    Vec<DispatchUse>,
)> {
    let dir = Arc::new(private_dir(storage, task, false)?);
    let owner = match read_owner(&dir, leader)? {
        owner if policy_allowed(&owner.policy) => owner,
        _ => return Err(invalid()),
    };
    if shutting_down() {
        return Err(invalid());
    }
    let link = owner.address_id.map(alias).transpose()?;
    if let Some(link) = &link {
        if std::fs::read_link(link)? != dir.path() {
            return Err(invalid());
        }
    }
    let socket = link.as_deref().unwrap_or_else(|| dir.path()).join(SOCKET);
    let (material, lease) = handover::take_until_cancelled(
        &socket,
        &owner.cookie,
        ProcessIdentity {
            pid: owner.reader_pid,
            start_time: owner.reader_start,
        },
        &shutting_down,
    )?;
    // The old holder can still dispatch while we wait for its lease to close.
    // Take the journal only after the reader has granted the new lease.
    let journal: Dispatches = match read::<Dispatches>(&dir, JOURNAL) {
        Ok(journal) if journal.v == VERSION && !journal.disabled => journal,
        _ => {
            if !shutting_down() {
                lease.stop();
            }
            return Err(invalid());
        }
    };
    let stored = Arc::new(Journal {
        dir,
        state: Mutex::new(journal.clone()),
    });
    Ok((
        owner.policy.clone(),
        material,
        lease,
        stored,
        link,
        journal.uses,
    ))
}

fn read_owner(dir: &PinnedDir, leader: ProcessIdentity) -> io::Result<Owner> {
    let owner: Owner = read(dir, OWNER)?;
    if owner.v != VERSION
        || owner.reader_pid == 0
        || owner.reader_start == 0
        || (owner.leader_pid, owner.leader_start) != (leader.pid, leader.start_time)
    {
        return Err(invalid());
    }
    Ok(owner)
}

fn alias(address_id: u128) -> io::Result<PathBuf> {
    Ok(crate::local_secret::helper::local_secret_temp_root()?.join(format!("h-{address_id:032x}")))
}

/// Recognize only our short-name links, and never follow one to clean up its
/// target. A live helper's own cleanup may already have removed the link.
pub(crate) fn stale_alias(path: &Path) -> bool {
    let Some(suffix) = path
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix("h-"))
    else {
        return false;
    };
    let Ok(id) = u128::from_str_radix(suffix, 16) else {
        return false;
    };
    if suffix.len() != 32 {
        return false;
    }
    let Ok(target) = std::fs::read_link(path) else {
        return false;
    };
    if !target.is_absolute() || target.parent().and_then(Path::file_name) != Some(OsStr::new(DIR)) {
        return false;
    }
    let dir = match PinnedDir::open(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Ok(dir) => dir,
        Err(_) => return false,
    };
    let Ok(owner) = read::<Owner>(&dir, OWNER) else {
        return false;
    };
    if owner.v != VERSION || owner.address_id != Some(id) || owner.reader_pid == 0 {
        return false;
    }
    match ProcessIdentity::from_peer_pid(owner.reader_pid) {
        Some(identity) => identity.start_time != owner.reader_start,
        None => i32::try_from(owner.reader_pid).ok().is_some_and(|pid| {
            // SAFETY: Signal zero only queries the existence of this process.
            (unsafe { libc::kill(pid, 0) }) == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }),
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn read<T: DeserializeOwned>(dir: &PinnedDir, name: &str) -> io::Result<T> {
    use std::os::unix::fs::MetadataExt;
    let mut file = dir.open_file(OsStr::new(name), false)?;
    let metadata = file.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(invalid());
    }
    let length = usize::try_from(metadata.len()).map_err(|_| invalid())?;
    if length > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    let mut bytes = Zeroizing::new(vec![0; length]);
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(invalid());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_new(dir: &PinnedDir, name: &str, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    dir.open_new_file(OsStr::new(name))?.write_all(bytes)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatches {
    v: u8,
    disabled: bool,
    uses: Vec<DispatchUse>,
}

pub(super) struct Journal {
    dir: Arc<PinnedDir>,
    state: Mutex<Dispatches>,
}

impl Journal {
    fn remove_record(&self) {
        let mut state = self.state.lock().unwrap();
        state.disabled = true;
        state.uses.clear();
        let _ = self.dir.remove_file(OsStr::new(OWNER));
        let _ = self.dir.remove_file(OsStr::new(JOURNAL));
        let _ = self.dir.remove_file(OsStr::new(SOCKET));
        let _ = self.dir.remove_file(OsStr::new(handover::RETRACT));
        let _ = self.dir.remove_file(OsStr::new(handover::RETIRE));
        let _ = std::fs::remove_dir(self.dir.path());
    }

    fn new(dir: Arc<PinnedDir>) -> io::Result<Self> {
        let state = Dispatches {
            v: VERSION,
            disabled: false,
            uses: Vec::new(),
        };
        write_new(&dir, JOURNAL, &serde_json::to_vec(&state)?)?;
        Ok(Self {
            dir,
            state: Mutex::new(state),
        })
    }
}

impl DispatchJournal for Journal {
    fn record(&self, dispatch: DispatchUse) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.disabled
            || state
                .uses
                .iter()
                .any(|previous| previous.same_credential_at_server(&dispatch))
        {
            return Ok(());
        }
        state.uses.push(dispatch);
        let saved = (|| {
            let bytes = serde_json::to_vec(&*state)?;
            if bytes.len() > MAX_RECORD_BYTES {
                return Err(invalid());
            }
            randomized_atomic_replace(&self.dir, OsStr::new(JOURNAL), &bytes)
        })();
        if saved.is_err() {
            state.uses.pop();
        }
        saved
    }

    fn disable(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.disabled {
            return Ok(());
        }
        let disabled = Dispatches {
            v: VERSION,
            disabled: true,
            uses: Vec::new(),
        };
        randomized_atomic_replace(
            &self.dir,
            OsStr::new(JOURNAL),
            &serde_json::to_vec(&disabled)?,
        )?;
        *state = disabled;
        Ok(())
    }
}
