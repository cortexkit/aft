//! Durable task selectors for sign-in continuity. The reader keeps TLS setup
//! and descriptors in memory; these files contain identities and names only.

use super::persistence::{randomized_atomic_replace, PinnedDir, ResolvedTask};
use crate::local_secret::caller::ProcessIdentity;
use crate::local_secret::output_reader::handover::{self, Bootstrap, Lease, Material};
use crate::local_secret::scrub::ReaderProcess;
use aft_net::secret_proxy::{Continuity, DispatchJournal, DispatchUse};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use subc_protocol::scope::ScopeStamp;
use zeroize::Zeroizing;

const VERSION: u8 = 1;
pub(in crate::bash_background) const DIR: &str = "sign-in";
const OWNER: &str = "owner";
const JOURNAL: &str = "dispatches";
pub(crate) const SOCKET: &str = "handover.sock";
const MAX_RECORD_BYTES: usize = 128 * 1024;

pub(super) fn prepare(task: &ResolvedTask, plan: &mut crate::sandbox_spawn::SpawnPlan) -> bool {
    let Ok(dir) = task.dirs.control.create_dir_at(OsStr::new(DIR)) else {
        return false;
    };
    let fenced = plan.fence_sign_in_record(dir.path());
    if !fenced {
        let _ = std::fs::remove_dir(dir.path());
    }
    fenced
}

fn private_dir(task: &ResolvedTask) -> io::Result<PinnedDir> {
    task.dirs.control.open_dir_at(OsStr::new(DIR))
}

pub(in crate::bash_background) fn offered(task: &ResolvedTask) -> bool {
    private_dir(task)
        .and_then(|dir| dir.open_file(OsStr::new(OWNER), false))
        .is_ok()
}

#[derive(Default)]
pub(in crate::bash_background) enum Custody {
    #[default]
    Ordinary,
    Held(Lease),
    Detached,
}

impl Custody {
    pub(super) fn detached(&self) -> bool {
        matches!(self, Self::Detached)
    }

    pub(super) fn stop(&mut self) {
        if let Self::Held(lease) = std::mem::take(self) {
            lease.stop();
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
    pub(super) git: Image,
    pub(super) https: Image,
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
    address_id: u128,
    policy: Policy,
}

impl Drop for Owner {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.cookie.zeroize();
    }
}

pub(super) fn install(
    task: &ResolvedTask,
    reader: &ReaderProcess,
    leader: ProcessIdentity,
    policy: Policy,
    material: Material,
    agent_directory: Option<&std::path::Path>,
) -> io::Result<(Lease, Continuity)> {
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
        address_id: u128::from_be_bytes(address),
        policy,
    };
    getrandom::fill(&mut owner.cookie).map_err(io::Error::other)?;
    let alias = alias(owner.address_id)?;
    let dir = Arc::new(private_dir(task)?);
    // Darwin's sockaddr_un is shorter than many task paths. The alias is
    // only a short spelling; the socket itself remains in the task's control
    // directory and does not inherit the temporary directory's sandbox grants.
    std::os::unix::fs::symlink(dir.path(), &alias)?;
    let setup = (|| {
        let journal = Journal::new(dir.clone())?;
        let bytes = Zeroizing::new(serde_json::to_vec(&owner)?);
        write_new(&dir, OWNER, &bytes)?;
        let lease = reader.install_handover(Bootstrap {
            socket: &alias.join(SOCKET),
            cookie: &owner.cookie,
            leader,
            agent_directory,
            material,
        })?;
        Ok((lease, Continuity::new(Arc::new(journal), Vec::new())))
    })();
    if setup.is_err() {
        let _ = dir.remove_file(OsStr::new(OWNER));
        let _ = dir.remove_file(OsStr::new(JOURNAL));
        let _ = std::fs::remove_file(alias);
    }
    setup
}

pub(super) fn take(
    task: &ResolvedTask,
    leader: ProcessIdentity,
) -> io::Result<(Policy, Material, Lease, Continuity)> {
    let dir = Arc::new(private_dir(task)?);
    let owner: Owner = read(&dir, OWNER)?;
    if owner.v != VERSION
        || (owner.leader_pid, owner.leader_start) != (leader.pid, leader.start_time)
    {
        return Err(invalid());
    }
    let socket = alias(owner.address_id)?.join(SOCKET);
    let (material, lease) = handover::take(
        &socket,
        &owner.cookie,
        ProcessIdentity {
            pid: owner.reader_pid,
            start_time: owner.reader_start,
        },
    )?;
    // The old holder can still dispatch while we wait for its lease to close.
    // Take the journal only after the reader has granted the new lease.
    let journal: Dispatches = match read::<Dispatches>(&dir, JOURNAL) {
        Ok(journal) if journal.v == VERSION && !journal.disabled => journal,
        _ => {
            lease.stop();
            return Err(invalid());
        }
    };
    let continuity = Continuity::new(
        Arc::new(Journal {
            dir,
            state: Mutex::new(journal.clone()),
        }),
        journal.uses,
    );
    Ok((owner.policy.clone(), material, lease, continuity))
}

fn alias(address_id: u128) -> io::Result<PathBuf> {
    Ok(crate::local_secret::helper::local_secret_temp_root()?.join(format!("h-{address_id:032x}")))
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn read<T: DeserializeOwned>(dir: &PinnedDir, name: &str) -> io::Result<T> {
    let mut file = dir.open_file(OsStr::new(name), false)?;
    let length = usize::try_from(file.metadata()?.len()).map_err(|_| invalid())?;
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

struct Journal {
    dir: Arc<PinnedDir>,
    state: Mutex<Dispatches>,
}

impl Journal {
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
