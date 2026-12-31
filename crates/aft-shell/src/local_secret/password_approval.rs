//! Private plans and one-time start grants for commands that wait for a password.

use super::approval::Approved;
use super::cards::CardDb;
use super::refusal::{NothingGiven, Program, Refusal};
use super::sudo_approval::SudoPlan;
use crate::protocol::Response;
use crate::secret::vault::Material;
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{program_input, refusal::program_input::Reason};

const SUDO_GRANT: &str = "sudo_";
const INPUT_GRANT: &str = "program_input_";

#[derive(Clone)]
pub enum Plan {
    Sudo(SudoPlan),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Input(std::sync::Arc<program_input::approval::Plan>),
}

pub enum Failure {
    Sudo(Refusal<'static>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Input(Reason),
}

type Answer = Result<Approval, Failure>;
type Wait = Pin<Box<dyn Future<Output = Answer> + Send>>;
type Retry = Box<dyn FnOnce() -> Result<Plan, Failure> + Send>;

pub struct Approval {
    material: Approved<Material>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    lost: Option<tokio::sync::watch::Receiver<bool>>,
}

impl Plan {
    pub fn from_response(response: &Response) -> Option<Self> {
        (!response.success).then(|| response.notices.internal_plan.get::<Self>().cloned())?
    }

    pub fn without_plan(mut response: Response) -> Response {
        response.notices.internal_plan = Default::default();
        response
    }

    pub fn approval_required(self, id: &str) -> Response {
        let mut response = self.refused(id, self.unavailable());
        response.notices.internal_plan = aft_base::pending_notices::InternalPlan::new(self);
        response
    }

    /// Connect under the caller's installed identity, then wait without it.
    pub fn ask(&self, db: CardDb) -> Result<Wait, Failure> {
        match self {
            Self::Sudo(plan) => {
                let (broker, request) = plan.broker(db).map_err(Failure::Sudo)?;
                Ok(Box::pin(async move {
                    let material = broker.sudo(request).await.map_err(Failure::Sudo)?;
                    Ok(Approval {
                        material,
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        lost: None,
                    })
                }))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Input(plan) => {
                let (broker, request) = plan.broker(db).map_err(Failure::Input)?;
                let lost = broker.lost.clone();
                Ok(Box::pin(async move {
                    let material = broker
                        .program_input(request)
                        .await
                        .map_err(Failure::Input)?;
                    Ok(Approval {
                        material,
                        lost: Some(lost),
                    })
                }))
            }
        }
    }

    pub fn stale_retry(&self, failure: &Failure) -> Option<Retry> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Self::Input(plan), Failure::Input(Reason::Stale)) = (self, failure) {
            let plan = plan.clone();
            return Some(Box::new(move || {
                plan.retry().map(Self::Input).map_err(Failure::Input)
            }));
        }
        let _ = failure;
        None
    }

    pub fn unavailable(&self) -> Failure {
        match self {
            Self::Sudo(_) => Failure::Sudo(Refusal::SecretApprovalUnavailable),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Input(_) => Failure::Input(Reason::Other(Refusal::SecretApprovalUnavailable)),
        }
    }

    pub fn stopped(&self, reason: NothingGiven) -> Failure {
        match self {
            Self::Sudo(_) => Failure::Sudo(sudo_nothing(reason)),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Input(_) => Failure::Input(Reason::Interrupted),
        }
    }

    pub fn refused(&self, id: &str, failure: Failure) -> Response {
        match (self, failure) {
            (Self::Sudo(_), Failure::Sudo(refusal)) => {
                Response::error(id, refusal.code(), refusal.render_for(Program::Sudo))
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            (Self::Input(plan), Failure::Input(reason)) => plan.refusal(id, reason),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            _ => self.refused(id, self.unavailable()),
        }
    }
}

fn sudo_nothing(reason: NothingGiven) -> Refusal<'static> {
    Refusal::nothing(Program::Sudo, reason)
}

struct Entry {
    plan: Plan,
    approval: Approval,
    may_start: Box<dyn Fn() -> bool + Send + Sync>,
}

static GRANTS: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

fn grants() -> std::sync::MutexGuard<'static, Option<HashMap<String, Entry>>> {
    GRANTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn claim(id: &str) -> Option<Entry> {
    grants().as_mut()?.remove(id)
}

pub struct Grant(String);

impl Grant {
    pub fn new(
        plan: Plan,
        approval: Approval,
        may_start: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self, Failure> {
        let prefix = match plan {
            Plan::Sudo(_) => SUDO_GRANT,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Plan::Input(_) => INPUT_GRANT,
        };
        let mut nonce = [0; 16];
        if getrandom::fill(&mut nonce).is_err() {
            super::sudo::discard(approval);
            return Err(plan.stopped(NothingGiven::SudoNotStarted));
        }
        let id = format!("{prefix}{:032x}", u128::from_le_bytes(nonce));
        grants().get_or_insert_default().insert(
            id.clone(),
            Entry {
                plan,
                approval,
                may_start: Box::new(may_start),
            },
        );
        Ok(Self(id))
    }

    pub fn id(&self) -> &str {
        &self.0
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        // The card and password must not be dropped while holding the table lock.
        super::sudo::discard(claim(self.id()));
    }
}

pub fn is_sudo_grant(id: &str) -> bool {
    id.starts_with(SUDO_GRANT)
}
pub fn is_input_grant(id: &str) -> bool {
    id.starts_with(INPUT_GRANT)
}

pub fn take_sudo(id: &str, plan: &SudoPlan) -> Result<Approved<Material>, Refusal<'static>> {
    let entry = claim(id).ok_or(sudo_nothing(NothingGiven::SudoNotStarted))?;
    let reason = if !matches!(&entry.plan, Plan::Sudo(saved) if saved == plan) {
        NothingGiven::SudoCommandChanged
    } else if (entry.may_start)() {
        return Ok(entry.approval.material);
    } else {
        NothingGiven::SudoNotStarted
    };
    let refusal = entry
        .approval
        .material
        .card_log()
        .refuse(sudo_nothing(reason));
    super::sudo::discard(entry);
    Err(refusal)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn take_input(
    id: &str,
    current: &program_input::approval::Start,
    registry: &crate::bash_background::BgTaskRegistry,
    session_dir: &std::path::Path,
) -> Result<program_input::Handoff, Reason> {
    let entry = claim(id).ok_or(Reason::Interrupted)?;
    let checked = match &entry.plan {
        Plan::Input(plan) if (entry.may_start)() => plan.check(current),
        _ => Err(Reason::Interrupted),
    };
    if let Err(reason) = checked {
        super::sudo::discard(entry);
        return Err(reason);
    }
    let Plan::Input(plan) = entry.plan else {
        unreachable!("checked the input grant")
    };
    let lost = entry
        .approval
        .lost
        .expect("input approval has a runtime watch");
    plan.handoff(entry.approval.material, lost, registry, session_dir)
}

pub fn input_requested(arguments: &Value) -> bool {
    arguments
        .get("params")
        .unwrap_or(arguments)
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(input_requested_command)
}

pub fn input_requested_command(command: &str) -> bool {
    // Admission can recognize the likely form without running a shell parser
    // on the receive loop; the actual handler still checks the exact shape.
    cfg!(any(target_os = "linux", target_os = "macos"))
        && command.match_indices("<<<").any(|(start, redirect)| {
            let operand = command[start + redirect.len()..].trim_start();
            operand
                .strip_prefix(['\'', '"'])
                .unwrap_or(operand)
                .starts_with("{{ck-secret:")
        })
}

pub fn is_input_command(command: &str) -> bool {
    input_requested_command(command)
        && matches!(
            super::program_input_shape::classify(command, false),
            super::program_input_shape::Shape::Program(_)
        )
}

pub fn requested(arguments: &Value) -> bool {
    super::sudo_approval::requested(arguments) || input_requested(arguments)
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn unused_sudo_approvals(session: &str) -> usize {
    grants().as_ref().map_or(0, |entries| {
        entries
            .values()
            .filter(|entry| matches!(&entry.plan, Plan::Sudo(plan) if plan.session == session))
            .count()
    })
}
