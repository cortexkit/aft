//! Every sentence that names the source of a repository's owner. The signed
//! list's wording must stay unchanged while that list decides.

use super::super::Manifest;
use super::OwnerSource;

/// The `gh auth status` line for a repository with a bot.
pub(in crate::gh_shim) fn auth_status_bound(
    manifest: &Manifest,
    agent_id: &str,
    repository: &str,
) -> String {
    match manifest.owner_source {
        OwnerSource::SignedList => format!(
            "\u{2713} Governed writes: as {agent_id} (the signed routing manifest binds {repository} to it)"
        ),
        OwnerSource::ServiceConnections | OwnerSource::Unreadable => format!(
            "\u{2713} Governed writes: as {agent_id} (Service Connections lists it as the bot of {repository})"
        ),
    }
}

/// The `gh auth status` line and closing reason for a repository without one.
pub(in crate::gh_shim) fn auth_status_unbound(
    manifest: &Manifest,
    repository: &str,
) -> (String, String) {
    let unbound = || {
        format!(
            "X Governed writes: none ({repository} is unbound; writes are refused unless the operator bypass applies)"
        )
    };
    match manifest.owner_source {
        OwnerSource::SignedList => (
            unbound(),
            format!(
                "Governed writes unavailable: {repository} is not bound to a bot in the signed routing manifest, so writes there are refused unless the operator approves them with GH_SHIM_BYPASS=operator"
            ),
        ),
        OwnerSource::ServiceConnections => (
            unbound(),
            format!(
                "Governed writes unavailable: no bot is connected to {repository} in Service Connections, so writes there are refused unless the operator approves them with GH_SHIM_BYPASS=operator"
            ),
        ),
        OwnerSource::Unreadable => (
            "X Governed writes: none (AFT has not read the list of bots from Service Connections)"
                .to_string(),
            format!(
                "Governed writes unavailable: AFT could not read from Service Connections which bot belongs to {repository}, so bot writes there are refused until it can"
            ),
        ),
    }
}

/// Why a repository has no bot, inside a refused write's sentence.
pub(in crate::gh_shim) fn not_bot_bound(source: OwnerSource) -> &'static str {
    match source {
        OwnerSource::SignedList => {
            "which is not a bot-bound repository (the signed gh routing manifest binds no bot to it)"
        }
        OwnerSource::ServiceConnections => {
            "which is not a bot-bound repository (no bot is connected to it in Service Connections)"
        }
        OwnerSource::Unreadable => {
            "whose bot is unknown (AFT could not read the list of bots from Service Connections)"
        }
    }
}

/// The refusal of a write that needs the unread list first. It must not suggest
/// the operator bypass, which does not apply here.
pub(in crate::gh_shim) fn owner_unread(command: &str, repository: Option<&str>) -> String {
    let repository = repository.unwrap_or("the repository this command targets");
    format!(
        "AFT could not read from Service Connections which bot belongs to {repository}, so `{command}` is refused, also with GH_SHIM_BYPASS=operator. Start the command again, and tell the operator if it repeats."
    )
}

/// The refusal of a write to a repository named by a former name when GitHub,
/// and not Service Connections, didn't answer whether it has another name today.
pub(in crate::gh_shim) fn former_name_unread(command: &str, repository: &str) -> String {
    format!(
        "GitHub didn't answer whether {repository} has another name today, so AFT can't tell which bot belongs to it and `{command}` is refused. Try again in a moment."
    )
}

/// Why something that is not a repository can never have a bot.
pub(in crate::gh_shim) fn no_possible_bot(source: OwnerSource) -> &'static str {
    match source {
        OwnerSource::SignedList => "no manifest binding can cover it",
        OwnerSource::ServiceConnections | OwnerSource::Unreadable => {
            "Service Connections can connect no bot to it"
        }
    }
}

/// Why a worker's read is refused for the repository its shell started in.
/// `signed` is the wording of the caller's check of the signed list.
pub(in crate::gh_shim) fn no_bot_for_ticket(
    manifest: &Manifest,
    signed: &'static str,
) -> &'static str {
    match manifest.owner_source {
        OwnerSource::SignedList => signed,
        OwnerSource::ServiceConnections => {
            "no bot is connected in Service Connections to the repository this command started in"
        }
        OwnerSource::Unreadable => {
            "AFT could not read from Service Connections which bot belongs to the repository this command started in"
        }
    }
}

/// The refusal of a write that `gh` would aim at a repository with a bot, while
/// the checkout's `origin`, which the governed path uses, is another one.
pub(in crate::gh_shim) fn other_remote(command: &str, repository: &str) -> String {
    format!(
        "`{command}` would act on {repository}, which has a bot, but this checkout's `origin` is another repository. Nothing was sent. Run the command again with GH_REPO={repository}."
    )
}

/// The refusal of a write whose repository can't be told while bots are known.
/// `like` is the bot's repository that a remote's name matches.
pub(in crate::gh_shim) fn target_unread(command: &str, like: Option<&str>) -> String {
    let name = like.unwrap_or("owner/name");
    format!(
        "AFT can't tell which repository `{command}` would write to, and it may be one with a GitHub bot. Nothing was sent. Name the repository and run it again: GH_REPO={name}."
    )
}

/// The refusal of a bot write by another agent than the bot's own. `owner` is
/// that agent's id: Service Connections lists no name.
pub(crate) fn belongs_to_another(repository: &str, owner: &str) -> String {
    format!(
        "the bot of {repository} belongs to another Fonso ({owner}), so this one can't write there. Nothing was sent; reads still work. Ask that Fonso to write it, or tell the person."
    )
}

/// The refusal of a write to a repository whose bot AFT may not use. `reason` is
/// the word of Service Connections, which can be a new one.
pub(crate) fn unusable_bot(reason: &str) -> &'static str {
    match reason {
        "no_permission" => "This repository's GitHub bot can't be used: AFT's permission for it was removed with `ck plexus-admin revoke-grant`. `ck plexus-admin handle-grant` gives it back. Nothing was sent.",
        _ => "This repository's GitHub bot can't be used right now. Nothing was sent.",
    }
}
