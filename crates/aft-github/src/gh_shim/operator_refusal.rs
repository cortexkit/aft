//! What a command that runs only under the operator's identity answers without
//! `GH_SHIM_BYPASS=operator`.

use super::*;

/// Refusal text for an administration-tier verb reached without the operator
/// bypass: the `gh stack` writes explain why the extension cannot speak as the
/// bot and name the route that can; every other verb gets the generic text.
pub(super) fn admin_tier_refusal_text(tuple: &str) -> String {
    if V22_STACK_WRITE_TUPLES.contains(&tuple) {
        return STACK_WRITE_REFUSAL_TEXT.replace("{command}", tuple);
    }
    admin_refusal_text(tuple)
}

/// Refusal text for an administration-tier verb reached without the operator
/// bypass.
///
/// It names the verb and describes the tier rather than the mechanism. The
/// bypass is the sanctioned, audited way to run these verbs, so the text must
/// not read as a prohibition or as a bare instruction to set an environment
/// variable: what actually changes is whose identity the call runs under.
pub(super) fn admin_refusal_text(tuple: &str) -> String {
    format!(
        "`{tuple}` is administration-tier — it runs under the operator's identity, not the bot's. Re-run with GH_SHIM_BYPASS=operator; the shim records an operator-attributed audit line."
    )
}

/// What an agent does with a command that only the operator may run. It comes
/// first in the refusal, because a reader who sees only the start of the line
/// would otherwise take the command for forbidden.
const OPERATOR_COMMAND_TEXT: &str = "This GitHub command is not a bot operation. If it should run as the operator, run it again with GH_SHIM_BYPASS=operator; the shim records that use.";

/// Refuse a command that only the operator may run: the way out first, then
/// the code and the reason.
pub(super) fn refuse_operator_command(code: RefusalCode, reason: &str) -> i32 {
    let reason = reason.replace(['\n', '\r'], " ");
    emit_refusal_line(&format!(
        "gh-shim: {OPERATOR_COMMAND_TEXT} {}: {reason}",
        code.as_str()
    ));
    REFUSAL_EXIT_STATUS
}
