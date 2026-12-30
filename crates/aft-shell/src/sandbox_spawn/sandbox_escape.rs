//! Shared validation and wire data for a person-approved one-command escape.

use crate::config::SandboxMode;
#[cfg(unix)]
use aft_db::db::saved_authority::SavedAuthority;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

pub const REQUIRED_CODE: &str = "sandbox_escape_required";
pub const REFUSED_CODE: &str = "sandbox_escape_refused";
pub const UNAVAILABLE_CODE: &str = "sandbox_escape_unavailable";
pub const DECLINED_CODE: &str = "sandbox_escape_declined";
pub const EXPIRED_CODE: &str = "sandbox_escape_expired";
pub const WITHDRAWN_CODE: &str = "sandbox_escape_withdrawn";

pub const NO_CARD: &str = "Sandbox escape needs the person's approval, but this session can't show an approval card. The command did not run.";
pub const LOCAL_ONLY: &str = "Sandbox escape is local only; remove `runon`.";
pub const COMMAND_INVALID: &str =
    "Sandbox escape needs a nonblank command of at most 2,000 characters.";
pub const COMMAND_UNSHOWABLE: &str =
    "The command contains characters the sandbox escape card cannot show.";
pub const REASON_INVALID: &str =
    "Give one nonblank line of at most 160 characters in `escape_sandbox`.";
pub const DECLINED: &str = "Sandbox escape declined; the command did not run.";
pub const EXPIRED: &str = "Sandbox escape approval expired; the command did not run.";
pub const WITHDRAWN: &str = "Sandbox escape approval was withdrawn; the command did not run.";
pub const UNAVAILABLE: &str = "Sandbox escape is unavailable; the command did not run.";
pub const APPROVAL_REQUIRED: &str = "Sandbox escape needs approval on an approving device.";

pub const EXPIRES_IN_MS: u64 = 600_000;

/// Set beside the plan of an escape whose card also stands for a question
/// about a folder outside the project, or for one about a command that AFT
/// can't read and that may use such a folder. Such an escape always gets its
/// card, even when the settings let escapes run without one.
pub const CARD_COVERS_OUTSIDE: &str = "card_covers_outside";

#[cfg(unix)]
mod grant;
#[cfg(unix)]
pub(super) use grant::consume_host_escalation_grant_at;
#[cfg(all(unix, test))]
pub(super) use grant::mint_host_escalation_grant_at;
#[cfg(unix)]
pub use grant::{
    mint_host_escalation_grant, mint_host_escape_card, CardProof, EscapePayload, PreparedGrant,
};

#[cfg(all(unix, any(test, feature = "test-support")))]
pub use super::host_lane_bounds::registration_reads;

#[cfg(unix)]
pub fn is_registered_worktree_of(root: &Path, worktree: &Path) -> bool {
    super::host_lane_bounds::registered_worktrees(root)
        .is_ok_and(|trees| trees.iter().any(|tree| tree == worktree))
}

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlwaysPrograms {
    pub project_root: String,
    pub programs: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_worktrees"
    )]
    pub worktrees: Option<Vec<String>>,
}

#[cfg(unix)]
fn present_worktrees<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(d).map(Some)
}

#[cfg(unix)]
impl AlwaysPrograms {
    pub fn path_is_representable(path: &str) -> bool {
        path.starts_with('/') && path.len() <= 1024 && !path.contains('\0')
    }

    pub fn is_valid(&self) -> bool {
        let paths_valid = |paths: &[String]| {
            (1..=32).contains(&paths.len()) && paths.iter().all(|p| Self::path_is_representable(p))
        };
        Self::path_is_representable(&self.project_root)
            && paths_valid(&self.programs)
            && self.programs.windows(2).all(|pair| pair[0] < pair[1])
            && self.worktrees.as_ref().is_none_or(|trees| {
                paths_valid(trees)
                    && trees.iter().collect::<std::collections::HashSet<_>>().len() == trees.len()
                    && !trees.contains(&self.project_root)
            })
    }

    pub(crate) fn for_project(
        root: &Path,
        programs: &std::collections::BTreeSet<PathBuf>,
    ) -> Option<Self> {
        let project_root = root
            .to_str()
            .filter(|s| Self::path_is_representable(s))?
            .to_owned();
        // Cingulate sorts programs by their path strings, not their components.
        let mut programs = paths_for_offer(programs.iter())?;
        programs.sort_unstable();
        let worktrees = super::host_lane_bounds::registered_worktrees(root)
            .ok()
            .and_then(|trees| paths_for_offer(trees.iter()));
        Some(Self {
            project_root,
            programs,
            worktrees,
        })
    }
}

#[cfg(all(test, unix))]
mod offer_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn sandbox_escape_program_offer_validates_path_bytes_before_sending() {
        let programs = BTreeSet::from([PathBuf::from("/a/tool"), PathBuf::from("/a-tool")]);
        let root = format!("/{}", "a/".repeat(511)) + "a";
        assert_eq!(root.len(), 1024);
        let offer = AlwaysPrograms::for_project(Path::new(&root), &programs).unwrap();
        assert_eq!(offer.project_root, root);
        assert_eq!(offer.programs, ["/a-tool", "/a/tool"]);
        assert!(offer.is_valid());
        assert!(AlwaysPrograms::for_project(Path::new(&format!("{root}a")), &programs).is_none());
        let invalid = PathBuf::from(std::ffi::OsString::from_vec(b"/bad-\xff".to_vec()));
        assert!(AlwaysPrograms::for_project(&invalid, &programs).is_none());
        assert!(AlwaysPrograms::for_project(Path::new("/a"), &BTreeSet::from([invalid])).is_none());
    }
}

#[cfg(unix)]
fn paths_for_offer<'a>(paths: impl ExactSizeIterator<Item = &'a PathBuf>) -> Option<Vec<String>> {
    if !(1..=32).contains(&paths.len()) {
        return None;
    }
    paths
        .map(|path| {
            path.to_str()
                .filter(|s| AlwaysPrograms::path_is_representable(s))
                .map(str::to_owned)
        })
        .collect()
}

/// Shared by the two settlement observers. Only the live grant owns this plan;
/// the database ask retains the card's identity, never the offered paths.
#[cfg(unix)]
#[derive(Debug)]
pub struct ProgramOffer {
    pub member: AlwaysPrograms,
    pub project_id: Option<String>,
    save: std::sync::OnceLock<()>,
    watch: std::sync::OnceLock<()>,
}

#[cfg(unix)]
impl ProgramOffer {
    /// Run synchronously on a blocking thread. Other observers wait for this
    /// attempt, including an unsuccessful one, before approving the launch.
    pub fn save_once(&self, save: impl FnOnce()) {
        self.save.get_or_init(save);
    }

    pub fn start_watch(&self) -> bool {
        self.watch.set(()).is_ok()
    }
}

/// The programs a card may offer to save, and the saved authority the proof
/// about them was worked out from.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub(super) struct OfferBasis {
    programs: Result<std::collections::BTreeSet<PathBuf>, ProgramOfferRefusal>,
    saved: std::sync::Arc<SavedAuthority>,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramOfferRefusal {
    AgentWritable,
}

#[cfg(any(unix, windows))]
#[derive(Clone, Debug)]
pub(super) struct EscapeCardApproval {
    worker_minted: bool,
    approved_escape_card: bool,
    /// Targets outside the project that the scan found when the card was
    /// filed. The approved launch may touch only these without a question.
    outside: Vec<aft_db::access_policy::AccessGrant>,
    /// The card was filed for a command that AFT couldn't read.
    unread: bool,
    #[cfg(unix)]
    pub(super) programs: Option<OfferBasis>,
    #[cfg(unix)]
    pub(super) offer: Option<std::sync::Arc<ProgramOffer>>,
    #[cfg(unix)]
    pub(super) retained_image: bool,
}

#[cfg(any(unix, windows))]
impl EscapeCardApproval {
    pub(super) fn at_mint() -> Self {
        Self {
            worker_minted: super::worker_jail_active(),
            approved_escape_card: false,
            outside: Vec::new(),
            unread: false,
            #[cfg(unix)]
            programs: None,
            #[cfg(unix)]
            offer: None,
            #[cfg(unix)]
            retained_image: false,
        }
    }

    pub(super) fn approval_missing(&self) -> bool {
        // A worker's grant keeps its approval requirement even if the spender
        // is not jailed. A jailed spender also cannot use an ordinary grant.
        #[cfg(unix)]
        let offered_programs = self.offer.is_some();
        #[cfg(windows)]
        let offered_programs = false;
        (offered_programs || self.worker_minted || super::worker_jail_active())
            && !self.approved_escape_card
    }
}

#[cfg(unix)]
pub fn program_offer(
    ctx: &dyn super::SandboxHost,
    grant_id: &str,
) -> Option<std::sync::Arc<ProgramOffer>> {
    let store = ctx.escalation_grants().inner_lock();
    let grant = store.grants.get(grant_id)?;
    (!grant.consumed && std::time::Instant::now() < grant.expires_at)
        .then(|| grant.escape_card.offer.clone())
        .flatten()
}

/// The save offer a card could carry, worked out before the card is filed.
#[cfg(unix)]
pub struct ProgramOfferDraft {
    grant_id: String,
    root: PathBuf,
    member: Result<AlwaysPrograms, ProgramOfferRefusal>,
    saved: std::sync::Arc<SavedAuthority>,
    project_id: Option<String>,
}

/// Reads the project's worktree registrations, so call it with the database
/// lock released. The grant keeps its programs until the draft is offered.
#[cfg(unix)]
pub fn draft_program_offer(
    ctx: &dyn super::SandboxHost,
    grant_id: &str,
) -> Option<ProgramOfferDraft> {
    let (root, basis) = {
        let store = ctx.escalation_grants().inner_lock();
        let grant = store.grants.get(grant_id)?;
        (grant.root.clone(), grant.escape_card.programs.clone()?)
    };
    let member = match basis.programs {
        Ok(programs) => Ok(AlwaysPrograms::for_project(&root, &programs)?),
        Err(reason) => {
            root.to_str()
                .filter(|s| AlwaysPrograms::path_is_representable(s))?;
            Err(reason)
        }
    };
    Some(ProgramOfferDraft {
        grant_id: grant_id.to_owned(),
        root,
        member,
        saved: basis.saved,
        project_id: None,
    })
}

#[cfg(unix)]
impl ProgramOfferDraft {
    pub fn identify(
        mut self,
        lookup: impl FnOnce(&Path) -> aft_base::project_permission::ProjectLookup,
    ) -> Option<Self> {
        let project = lookup(&self.root);
        if matches!(
            project,
            aft_base::project_permission::ProjectLookup::Unavailable
        ) {
            return None;
        }
        self.project_id = project.id().map(str::to_owned);
        Some(self)
    }

    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    /// Resolve the offer when filing the card. If the saved authority has
    /// changed, neither an offer nor an explanation based on it is current.
    /// `current` must be read under the database lock that files the card.
    pub fn resolve(
        self,
        ctx: &dyn super::SandboxHost,
        current: &SavedAuthority,
    ) -> Option<Result<std::sync::Arc<ProgramOffer>, ProgramOfferRefusal>> {
        if !current.program_store_writable || *self.saved != *current {
            return None;
        }
        let mut store = ctx.escalation_grants().inner_lock();
        let grant = store.grants.get_mut(&self.grant_id)?;
        if grant.consumed || std::time::Instant::now() >= grant.expires_at {
            return None;
        }
        // A refusal may still be needed if the worker has to ask its head
        // again before filing. Only a program offer consumes the draft basis.
        grant.escape_card.programs.as_ref()?;
        let member = match self.member {
            Ok(member) => member,
            Err(reason) => return Some(Err(reason)),
        };
        grant.escape_card.programs.take()?;
        let offer = std::sync::Arc::new(ProgramOffer {
            member,
            project_id: self.project_id,
            save: Default::default(),
            watch: Default::default(),
        });
        grant.escape_card.offer = Some(offer.clone());
        Some(Ok(offer))
    }
}

#[cfg(unix)]
pub fn refuse_host_escape(ctx: &dyn super::SandboxHost, grant_id: &str) {
    let mut store = ctx.escalation_grants().inner_lock();
    if let Some(grant) = store
        .grants
        .get_mut(grant_id)
        .filter(|grant| !grant.consumed)
    {
        grant.escape_card.offer = None;
        grant.consumed = true;
        grant.refused = true;
        grant.provider_snapshot = None;
    }
    let payloads = store.take_unclaimable_payloads(std::time::Instant::now());
    drop(store);
    super::delete_unclaimable_payloads(payloads);
}

#[cfg(any(unix, windows))]
pub fn retain_host_escalation_for_escape(
    ctx: &dyn super::SandboxHost,
    grant_id: &str,
) -> Result<(), String> {
    use std::time::{Duration, Instant};

    let mut store = ctx.escalation_grants().inner_lock();
    let grant = store
        .grants
        .get_mut(grant_id)
        .ok_or_else(|| "sandbox escape grant is unavailable".to_string())?;
    grant.expires_at = Instant::now() + Duration::from_millis(EXPIRES_IN_MS + 10_000);
    Ok(())
}

/// Record the targets outside the project that this grant's card stands for,
/// and whether it stands for a command that AFT couldn't read.
#[cfg(any(unix, windows))]
pub fn cover_outside_targets(
    ctx: &dyn super::SandboxHost,
    grant_id: &str,
    targets: Vec<aft_db::access_policy::AccessGrant>,
    unread: bool,
) {
    let mut store = ctx.escalation_grants().inner_lock();
    if let Some(grant) = store.grants.get_mut(grant_id) {
        grant.escape_card.outside = targets;
        grant.escape_card.unread = unread;
    }
}

/// Whether the grant's card stood for every one of `targets`, and for a
/// command that AFT can't read if it is `unread` now. A folder link changed
/// while the card waited leads to a target the card never covered.
#[cfg(any(unix, windows))]
pub fn outside_targets_covered(
    ctx: &dyn super::SandboxHost,
    grant_id: &str,
    targets: &[aft_db::access_policy::AccessGrant],
    unread: bool,
) -> bool {
    let store = ctx.escalation_grants().inner_lock();
    store.grants.get(grant_id).is_some_and(|grant| {
        (grant.escape_card.unread || !unread)
            && targets.iter().all(|target| {
                grant
                    .escape_card
                    .outside
                    .iter()
                    .any(|covered| covered.covers_kind(target.operation, &target.path, target.kind))
            })
    })
}

/// Whether the grant `fresh` of a call that was sent again needs approval for
/// exactly the outside targets that the card of its grant `saved` stood for.
/// Grants live in memory only: after a restart nothing tells what `saved`
/// covered, so only a call without outside targets matches it.
#[cfg(any(unix, windows))]
pub fn same_outside_targets(ctx: &dyn super::SandboxHost, saved: &str, fresh: &str) -> bool {
    let store = ctx.escalation_grants().inner_lock();
    let outside = |id: &str| {
        store
            .grants
            .get(id)
            .map(|grant| grant.escape_card.outside.as_slice())
    };
    let fresh = outside(fresh).unwrap_or_default();
    let saved = outside(saved).unwrap_or_default();
    saved == fresh
        || (saved.iter().all(|target| fresh.contains(target))
            && fresh.iter().all(|target| saved.contains(target)))
}

/// Allow the worker to spend its one-shot grant after the person answers
/// "Run once" on the sandbox escape card.
#[cfg(any(unix, windows))]
pub fn approve_worker_grant(ctx: &dyn super::SandboxHost, grant_id: &str) {
    let mut store = ctx.escalation_grants().inner_lock();
    if let Some(grant) = store.grants.get_mut(grant_id) {
        grant.escape_card.approved_escape_card = true;
    }
}

/// Approve the grant after a verified answer to the card's explicit "Run once" choice.
#[cfg(target_os = "linux")]
pub fn approve_run_once_grant(ctx: &dyn super::SandboxHost, grant_id: &str) {
    let mut store = ctx.escalation_grants().inner_lock();
    if let Some(grant) = store.grants.get_mut(grant_id) {
        grant.escape_card.approved_escape_card = true;
        if let Some(snapshot) = &mut grant.provider_snapshot {
            snapshot.approve_run_once();
        }
    }
}

/// The exact invocation and one-shot host grant waiting for a person's answer.
/// `command` is the agent's original command, not a shell-escaped reconstruction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscapePlan {
    pub grant_id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub shell: PathBuf,
    pub escapes_level: SandboxMode,
    pub background: bool,
    pub reason: String,
    /// The scanner couldn't read every part of `command`. A mark for
    /// Approvals only; never changes what the card asks or allows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partly_read: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: &'static str,
}

pub const fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message }
}

pub(crate) fn has_forbidden_command_character(command: &str) -> bool {
    command.chars().any(|character| {
        (character.is_control() && !matches!(character, '\n' | '\t'))
            || matches!(
                character,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
    })
}

/// Validate the fields AFT must reject locally. Cingulate remains the authority
/// for the same bounds when the closed card body arrives.
pub fn validate_fields(command: &str, reason: &str) -> Option<Refusal> {
    validate_card_fields(command, reason, false)
}

/// A door card can have no description. Whole-command escapes still require one.
pub fn validate_door_fields(command: &str, reason: &str) -> Option<Refusal> {
    validate_card_fields(command, reason, true)
}

fn validate_card_fields(command: &str, reason: &str, empty_reason: bool) -> Option<Refusal> {
    if command.trim().is_empty() || command.chars().count() > 2_000 {
        return Some(refusal(REFUSED_CODE, COMMAND_INVALID));
    }
    if has_forbidden_command_character(command) {
        return Some(refusal(REFUSED_CODE, COMMAND_UNSHOWABLE));
    }
    if (reason.trim().is_empty() && !(empty_reason && reason.is_empty()))
        || reason.chars().count() > 160
        || reason.contains(['\r', '\n'])
    {
        return Some(refusal(REFUSED_CODE, REASON_INVALID));
    }
    None
}

pub fn escaped_level_name(mode: SandboxMode) -> Option<&'static str> {
    match mode {
        SandboxMode::Off => None,
        other => Some(other.as_str()),
    }
}
