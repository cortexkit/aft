//! One sudo command between finding that it needs the person's approval and the
//! start which that approval allows.
//!
//! The command handler checks a sudo command and answers with a [`SudoPlan`]
//! instead of waiting for the person. The daemon shows the card outside the
//! command's startup, keeps the approved password here under a random grant,
//! and dispatches the command again with that grant. The handler then repeats
//! every check and takes the approval once.
//!
//! Approvals live only in this process's memory: after a restart no grant is
//! valid and no password is left.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use subc_protocol::scope::ScopeStamp;

use super::approval::{Approved, Broker, Context, Result, SudoRequest};
use super::cards::CardDb;
use super::refusal::{NothingGiven, Program, Refusal};
use super::statement::Undoable;
use super::sudo;
use crate::protocol::Response;
use crate::secret::vault::Material;

/// Where the handler's answer carries the plan. Only the daemon reads it; the
/// answer's own code and message are the ordinary refusal of a sudo command
/// that nobody can be asked about.
const PLAN_FIELD: &str = "sudo_approval";
const GRANT_PREFIX: &str = "sudo_";

/// Everything one approval is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SudoPlan {
    pub authorization: ScopeStamp,
    pub lifetime: ScopeStamp,
    pub project_root: PathBuf,
    pub session: String,
    /// The exact program and arguments that the card shows and that start.
    pub argv: Vec<String>,
    pub account: String,
    pub workdir: String,
    /// The folder that `workdir` named when the person was asked.
    pub folder: Option<Folder>,
    pub purpose: String,
    pub expects: String,
    pub undoable: Undoable,
}

/// The identity of a folder, so that a link or a new folder put in its place
/// while the person decides isn't taken for the approved one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Folder {
    pub fn of(workdir: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let path = std::fs::canonicalize(workdir).ok()?;
        let metadata = std::fs::metadata(&path).ok()?;
        Some(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl SudoPlan {
    /// The handler's answer to a command that passed its checks but has no
    /// approval yet.
    pub fn approval_required(&self, request_id: &str) -> Response {
        let refusal = Refusal::SecretApprovalUnavailable;
        let mut response = Response::error(
            request_id,
            refusal.code(),
            refusal.render_for(Program::Sudo),
        );
        if let Ok(plan) = serde_json::to_value(self) {
            response.data[PLAN_FIELD] = plan;
        }
        response
    }

    pub fn from_response(response: &Response) -> Option<Self> {
        if response.success {
            return None;
        }
        serde_json::from_value(response.data.get(PLAN_FIELD)?.clone()).ok()
    }

    /// Keep the plan from the caller when nobody can be asked after all.
    pub fn remove_from(response: &mut Response) {
        if let Some(data) = response.data.as_object_mut() {
            data.remove(PLAN_FIELD);
        }
    }

    /// The card's broker and request. Call it with the caller's identity
    /// installed on this thread: the vault connection is opened under it.
    pub fn broker(&self, db: CardDb) -> Result<(Broker, SudoRequest)> {
        let authorization = super::authorization::for_call(&self.authorization, &self.lifetime)
            .ok_or(nothing(NothingGiven::AskerEnded))?;
        let context = Context {
            stamp: self.authorization.clone(),
            project_root: self.project_root.clone(),
            session: self.session.clone(),
            task_id: None,
            approval_waits: None,
            argv: self.argv.clone(),
            workdir: self.workdir.clone(),
            purpose: self.purpose.clone(),
        };
        let broker = Broker::production_sudo(context, db, authorization)?;
        let (invoking_user, computer) = sudo::invoking_identity();
        Ok((
            broker,
            SudoRequest {
                target_user: self.account.clone(),
                invoking_user,
                computer,
                expects: self.expects.clone(),
                undoable: self.undoable,
                door_display: None,
            },
        ))
    }
}

fn nothing(reason: NothingGiven) -> Refusal<'static> {
    Refusal::nothing(Program::Sudo, reason)
}

struct Entry {
    plan: SudoPlan,
    approved: Approved<Material>,
    may_start: Box<dyn Fn() -> bool + Send + Sync>,
}

static APPROVED: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

fn approvals() -> MutexGuard<'static, Option<HashMap<String, Entry>>> {
    APPROVED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The waiting call's hold on an approval that has not started its command.
/// Dropping it before the start withdraws the card and wipes the password.
pub struct SudoGrant(String);

impl SudoGrant {
    /// `may_start` is asked once more when the command takes the approval, so a
    /// call that ended after the person answered starts nothing.
    pub fn new(
        plan: SudoPlan,
        approved: Approved<Material>,
        may_start: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut random = [0u8; 16];
        if getrandom::fill(&mut random).is_err() {
            sudo::discard(approved);
            return Err(nothing(NothingGiven::SudoNotStarted));
        }
        let id = format!("{GRANT_PREFIX}{:032x}", u128::from_le_bytes(random));
        approvals().get_or_insert_default().insert(
            id.clone(),
            Entry {
                plan,
                approved,
                may_start: Box::new(may_start),
            },
        );
        Ok(Self(id))
    }

    pub fn id(&self) -> &str {
        &self.0
    }
}

impl Drop for SudoGrant {
    fn drop(&mut self) {
        // Release the table before the entry: dropping it withdraws a card.
        let unused = approvals()
            .as_mut()
            .and_then(|entries| entries.remove(&self.0));
        sudo::discard(unused);
    }
}

pub fn is_grant(permission: &str) -> bool {
    permission.starts_with(GRANT_PREFIX)
}

/// Take an approval out of the table. Whoever takes it is its only owner; a
/// second dispatch, or one for anything but the approved plan, gets nothing.
pub fn take(id: &str, plan: &SudoPlan) -> Result<Approved<Material>> {
    let entry = approvals()
        .as_mut()
        .and_then(|entries| entries.remove(id))
        .ok_or(nothing(NothingGiven::SudoNotStarted))?;
    let reason = if entry.plan != *plan {
        NothingGiven::SudoCommandChanged
    } else if (entry.may_start)() {
        return Ok(entry.approved);
    } else {
        NothingGiven::SudoNotStarted
    };
    let refusal = entry.approved.card_log().refuse(nothing(reason));
    sudo::discard(entry);
    Err(refusal)
}

/// Whether the arguments of a bash call ask for sudo, before anything is checked.
pub fn requested(arguments: &Value) -> bool {
    arguments
        .get("params")
        .unwrap_or(arguments)
        .get("sudo")
        .is_some_and(|fields| !fields.is_null())
}

/// Check the system's sudo program for a command of `session`.
pub fn verify_binary(session: &str) -> std::result::Result<(), PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(trusted) = test_support::binary_trusted(session) {
        return trusted
            .then_some(())
            .ok_or_else(|| super::sudo_shape::SUDO_PATH.into());
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = session;
    sudo::verify_binary()
}

/// Stand-ins for one session's sudo program, card service and vault. A test
/// must install them before it runs a sudo command: without them the command
/// would reach the real program.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::super::approval::Consent;
    use crate::secret::vault::SecretUseTransport;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    pub struct FakeSudo {
        pub executable: PathBuf,
        pub trusted: Arc<AtomicBool>,
        pub consent: Arc<dyn Consent>,
        pub vault: Arc<dyn SecretUseTransport>,
        pub lost: tokio::sync::watch::Receiver<bool>,
    }

    impl FakeSudo {
        pub fn without_approval_sources(
            executable: PathBuf,
        ) -> (Self, tokio::sync::watch::Sender<bool>) {
            let (keep, lost) = tokio::sync::watch::channel(false);
            (
                Self {
                    executable,
                    trusted: Arc::new(AtomicBool::new(true)),
                    consent: Arc::new(UnexpectedApproval),
                    vault: Arc::new(UnexpectedApproval),
                    lost,
                },
                keep,
            )
        }
    }

    struct UnexpectedApproval;

    impl Consent for UnexpectedApproval {
        fn request<'a>(
            &'a self,
            _: serde_json::Value,
            _: Option<&'a super::super::sealed_text::SealedText>,
        ) -> super::super::approval::ApprovalFuture<'a, String> {
            panic!("the test did not install a password card transport")
        }
        fn read<'a>(
            &'a self,
            _: &'a str,
            _: bool,
        ) -> super::super::approval::ApprovalFuture<'a, serde_json::Value> {
            panic!("the test did not install a password card transport")
        }
        fn withdraw<'a>(
            &'a self,
            _: &'a super::super::cards::PendingCard,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = super::super::cards::Withdrawal> + Send + 'a>,
        > {
            panic!("the test did not install a password card transport")
        }
    }

    impl SecretUseTransport for UnexpectedApproval {
        fn secret_use(
            &self,
            _: serde_json::Value,
        ) -> std::result::Result<zeroize::Zeroizing<Vec<u8>>, String> {
            panic!("the test did not install a vault transport")
        }
    }

    static FAKES: Mutex<Option<HashMap<String, FakeSudo>>> = Mutex::new(None);

    pub struct Installed(String);

    pub fn install(session: &str, fake: FakeSudo) -> Installed {
        let mut fakes = FAKES.lock().unwrap();
        fakes.get_or_insert_default().insert(session.into(), fake);
        Installed(session.into())
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            if let Some(fakes) = FAKES.lock().unwrap().as_mut() {
                fakes.remove(&self.0);
            }
        }
    }

    pub(crate) fn get(session: &str) -> Option<FakeSudo> {
        FAKES.lock().unwrap().as_ref()?.get(session).cloned()
    }

    pub(super) fn binary_trusted(session: &str) -> Option<bool> {
        Some(get(session)?.trusted.load(Ordering::SeqCst))
    }

    pub(crate) fn executable(session: &str) -> Option<PathBuf> {
        Some(get(session)?.executable)
    }

    /// How many approvals wait for their command to start.
    pub fn unused_approvals(session: &str) -> usize {
        super::approvals().as_ref().map_or(0, |entries| {
            entries
                .values()
                .filter(|entry| entry.plan.session == session)
                .count()
        })
    }
}
