//! The question for network folders that comes before anything about a shell
//! command is looked up on disk.
//!
//! Windows signs in at `\\server\share` as soon as something resolves a path
//! there. So the working folder and the words of the command are compared as
//! text, and the scan and the other checks start only after the answer.

use std::path::{Path, PathBuf};

use aft_base::network_share::{outside_allowance, rule_applies};

use super::BashParams;
use crate::access_policy::AskRoute;
use crate::bash_permissions::{
    network_share_asks, no_shell_permission_responder, permission_required, scan::ScanShell,
    PermissionAsk,
};
use crate::context::{confinement::NetworkShareGuard, AppContext};
use crate::protocol::{RawRequest, Response};
use crate::sandbox_spawn::{self, AuthenticatedPrincipal};

/// What the check leaves for the rest of the call.
#[derive(Default)]
pub(super) struct Checked {
    /// The shares that the call may touch, until it ends.
    _shares: Option<NetworkShareGuard>,
    /// The questions that stand for the whole scan. A strict sandbox can make
    /// them unnecessary, so they wait until the launch is planned.
    pub instead_of_scan: Option<Vec<PermissionAsk>>,
}

pub(super) struct Shell<'a> {
    pub principal: &'a AuthenticatedPrincipal,
    pub workdir: &'a Path,
    pub remote: bool,
    pub host_requested: bool,
}

pub(super) fn check(
    ctx: &AppContext,
    req: &RawRequest,
    params: &BashParams,
    shell: &Shell<'_>,
) -> Result<Checked, Response> {
    if !rule_applies() {
        return Ok(Checked::default());
    }
    let confined = !shell.remote && sandbox_spawn::native_sandbox_enforced(ctx, shell.principal);
    let requires_strict = sandbox_spawn::principal_requires_strict(shell.principal);
    let strict = confined
        && !requires_strict
        && !shell.host_requested
        && sandbox_spawn::effective_sandbox_mode(ctx, shell.principal)
            == crate::config::SandboxMode::Strict;
    let scans = strict
        || shell.host_requested
        || params.permissions_requested
        || ctx.config().bash_permissions;
    // A command that nobody checks and no sandbox holds back opens its
    // folders itself, with every right of the person.
    if !scans && !confined && !shell.remote {
        return Ok(Checked::default());
    }
    let shares = ctx.shell_network_share_scope(&req.id, approved_folders(params))?;
    // The whole text of a PowerShell tool call is approved as it is. Its words
    // are followed only for the check before it leaves the sandbox.
    let powershell = params.shell.is_powershell();
    let read_words = scans && (!powershell || shell.host_requested);
    let scan_shell = if shell.remote {
        ScanShell::BuildServer
    } else if confined {
        ScanShell::WindowsSandbox
    } else {
        ScanShell::ThisComputer
    };
    let mut asks = network_share_asks(
        read_words.then_some(params.command.as_str()),
        shell.workdir,
        powershell,
        scan_shell,
    );
    ctx.filter_network_share_asks(&req.id, &mut asks, !shell.remote && !requires_strict)?;
    if asks.is_empty() {
        return Ok(Checked {
            _shares: shares,
            instead_of_scan: None,
        });
    }
    let Some(first) = asks.iter().flat_map(|ask| &ask.targets).next() else {
        // The line was too much work to read to its end, so it is unreadable.
        let answered = shell.host_requested
            && !no_shell_permission_responder()
            && super::permissions_granted_cover(&asks, &params.permissions_granted);
        if shell.host_requested && !answered {
            return Err(permission_required(&req.id, &params.command, asks));
        }
        return Ok(Checked {
            _shares: shares,
            instead_of_scan: (!shell.host_requested).then_some(asks),
        });
    };
    if strict && !outside_allowance(shell.workdir) {
        return Ok(Checked {
            _shares: shares,
            instead_of_scan: Some(asks),
        });
    }
    if params.escape_sandbox.is_some()
        && matches!(
            crate::access_policy::current_ask_route(),
            AskRoute::Consent { .. }
        )
    {
        // This call waits for the person's answer. The question about leaving
        // the sandbox can't cover the folder too, because the checks before
        // that question would look at the folder.
        ctx.ask_for_network_share(&req.id, first)?;
    }
    Err(permission_required(&req.id, &params.command, asks))
}

/// The folders in the host's approvals for this command, which it sends back
/// in the form of the asked patterns.
fn approved_folders(params: &BashParams) -> impl Iterator<Item = PathBuf> + '_ {
    params
        .permissions_granted
        .iter()
        .filter_map(|pattern| pattern.strip_suffix('*'))
        .map(PathBuf::from)
}
