//! Bash permission scanner for hoisted bash.
//!
//! Ports OpenCode's tree-sitter-based permission scan that walks the parsed
//! command tree to identify sub-commands that touch external directories or
//! match permission rules.

pub mod arity;
pub mod host_lane_analyzer;
pub mod scan;
mod scan_limit;
pub mod scan_report;
#[doc(hidden)]
pub mod synthetic_load;
#[doc(hidden)]
pub mod unsafe_kill;
pub(crate) mod writes;

#[cfg(test)]
mod arithmetic_review_tests;
mod bracket_command;
#[cfg(test)]
mod bracket_command_tests;
mod command_ask;
mod comparison_word;
#[cfg(test)]
mod comparison_word_tests;
mod copied_links;
mod copy_options;
mod created_links;
mod descriptor_aliases;
mod empty_cd;
mod empty_rm;
mod empty_rm_written;
mod executable_case;
mod folder_options;
mod function_scope;
mod git_repository;
mod git_subcommand;
#[cfg(test)]
mod git_subcommand_tests;
mod glob_matches;
mod heredoc;
mod heredoc_args;
#[cfg(test)]
mod heredoc_opener_tests;
mod host;
mod indirect;
#[cfg(test)]
mod indirect_tests;
mod indirect_word;
mod inline_code;
#[cfg(test)]
mod line_join_fuzz_tests;
mod line_order;
mod link_regions;
pub(crate) mod locale;
mod msys_path;
mod negated_compound;
#[cfg(test)]
mod negated_compound_tests;
mod network_words;
mod option_paths;
#[cfg(all(test, unix))]
mod outside_access_tests;
mod parse_coverage;
mod path_lookup;
mod powershell;
#[cfg(all(test, unix))]
mod process_folder_answers_tests;
#[cfg(all(test, target_os = "linux"))]
mod process_folder_tests;
mod readability;
#[cfg(test)]
mod readability_tests;
mod redirect_args;
#[cfg(test)]
mod redirect_args_tests;
#[cfg(test)]
mod review_eight_tests;
#[cfg(test)]
mod review_eleven_tests;
#[cfg(test)]
mod review_fifteen_tests;
#[cfg(test)]
mod review_five_tests;
#[cfg(test)]
mod review_nine_tests;
#[cfg(test)]
mod review_seven_tests;
#[cfg(test)]
mod review_seventeen_tests;
#[cfg(all(test, unix))]
mod review_six_tests;
#[cfg(test)]
mod review_sixteen_tests;
#[cfg(test)]
mod review_ten_tests;
#[cfg(test)]
mod review_thirty_tests;
#[cfg(test)]
mod review_twenty_eight_tests;
#[cfg(test)]
mod review_twenty_five_tests;
#[cfg(test)]
mod review_twenty_four_precision_tests;
#[cfg(test)]
mod review_twenty_four_tests;
#[cfg(test)]
mod review_twenty_nine_tests;
#[cfg(test)]
mod review_twenty_one_tests;
#[cfg(test)]
mod review_twenty_seven_tests;
#[cfg(test)]
mod review_twenty_six_tests;
#[cfg(test)]
mod review_twenty_tests;
#[cfg(test)]
mod review_twenty_three_tests;
#[cfg(test)]
mod review_twenty_two_tests;
#[cfg(all(test, unix))]
mod scanner_review_four_tests;
#[cfg(all(test, unix))]
mod scanner_review_one_tests;
#[cfg(all(test, unix))]
mod scanner_review_three_tests;
#[cfg(all(test, unix))]
mod scanner_review_two_tests;
#[cfg(test)]
mod token_boundaries_tests;
#[cfg(test)]
mod tool_review_tests;
mod tracked_cwd;
#[cfg(all(test, unix))]
mod unreadable_paths_tests;
mod working_directory;
use aft_base::path_resolution;
pub use host::PermissionScanHost;
pub use network_words::network_share_asks;
use serde::{Deserialize, Serialize};
use std::cell::Cell;

thread_local! {
    static NO_SHELL_PERMISSION_RESPONDER: Cell<bool> = const { Cell::new(false) };
}

/// Only the server sets this flag from the authenticated route, never from
/// tool arguments. A model without a host cannot answer shell questions.
pub fn with_no_shell_permission_responder<T>(value: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            NO_SHELL_PERMISSION_RESPONDER.set(self.0);
        }
    }
    let _restore = Restore(NO_SHELL_PERMISSION_RESPONDER.replace(value));
    run()
}

pub fn no_shell_permission_responder() -> bool {
    NO_SHELL_PERMISSION_RESPONDER.get()
}

// Apply guards only to the launch payload. Test both against the original
// text so neither guard's generated shell function affects the other.
pub(crate) fn guard_empty_paths(source: &str) -> std::borrow::Cow<'_, str> {
    guard_empty_paths_with_home(source, None)
}

pub(crate) fn guard_empty_paths_with_home<'a>(
    source: &'a str,
    home: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    let command = empty_cd::guard(source);
    empty_rm::guard(source, command, home)
}

pub fn permission_required(
    request_id: &str,
    command: &str,
    asks: Vec<PermissionAsk>,
) -> crate::protocol::Response {
    use crate::access_policy::AccessOperation;
    let message = if no_shell_permission_responder() {
        let target = asks
            .iter()
            .filter(|ask| !ask.has_refusal_only_targets())
            .flat_map(|ask| &ask.targets)
            .next();
        let summary = match target {
            Some(target) => {
                let operation = match target.operation {
                    AccessOperation::Read => "read",
                    AccessOperation::Write => "write",
                };
                format!(
                    "{operation} {}",
                    permission_label(&target.path.to_string_lossy())
                )
            }
            None => format!("run {}", permission_label(command)),
        };
        format!("Permission required to {summary}. This session cannot approve shell permissions. The command was not run.")
    } else {
        "bash command requires permission".into()
    };
    crate::protocol::Response::error_with_data(
        request_id,
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        message,
        serde_json::json!({"asks": asks}),
    )
}

/// Name `part` of `command`, which the scan can't read, in a reply that asks
/// for permission. A host that can't ask tells the agent this part. When the
/// scan blames the whole command, there is no part to name.
pub fn name_unreadable_part(
    response: &mut crate::protocol::Response,
    command: &str,
    part: Option<&str>,
) {
    if let Some(part) = part.filter(|part| *part != command.trim()) {
        response.data["unreadable_part"] = permission_label(part).into();
    }
}

fn permission_label(value: &str) -> String {
    const DISPLAY_CHARS: usize = 160;
    let mut label = String::new();
    for (index, ch) in value.chars().enumerate() {
        if index == DISPLAY_CHARS {
            label.push('…');
            break;
        }
        label.push(if ch.is_control() { ' ' } else { ch });
    }
    label
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionAsk {
    pub kind: PermissionKind,
    pub patterns: Vec<String>,
    pub always: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Marks a line the scanner cannot fully model. Its `*` stands for
    /// unknown commands, not a match against each shell permission rule.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
    /// On an unreadable ask, the folders outside the project that the scanner
    /// still knows: literal paths of the line and its starting folder. A host
    /// that compares rules with the text of the line asks for them separately.
    /// Set, also when empty, only when the scanner read the line as a POSIX
    /// shell does. Such a comparison is not correct for another shell.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub directories: Option<Directories>,
    /// The only reason for this unreadable ask is the copy-tree scan budget.
    /// Local shells allowed to leave the project can omit budget-only asks.
    #[serde(skip)]
    pub copy_budget_only: bool,
    /// Actual command targets, before an optional parent-folder scope is
    /// offered. Retry coverage must not depend on whether that probe succeeded.
    /// On an unreadable Bash ask these are literal absolute paths and the
    /// starting folder, checked only for outside-project refusal, not
    /// additional paths to approve; the host gets their folders in
    /// `directories`.
    #[serde(skip)]
    pub targets: Vec<crate::access_policy::AccessGrant>,
}

/// The folders of [`PermissionAsk::directories`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directories {
    pub directories: Vec<String>,
    /// The part of `directories` that a saved rule can name. In a process
    /// folder such as `/proc/self/cwd`, each process finds another folder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub savable_directories: Vec<String>,
}

impl PermissionAsk {
    /// These recovered paths are only used by the outside-project refusal check.
    pub fn has_refusal_only_targets(&self) -> bool {
        self.kind == PermissionKind::Bash && self.unreadable && !self.targets.is_empty()
    }

    /// Let an answer for a folder reached through `/proc/self` or its kin
    /// cover this call only. The next command is another process and finds
    /// another folder there. The same goes for `/proc`, which holds the
    /// folders of all processes. An empty `always` is what a host reads as
    /// "nothing to save".
    fn keep_process_folders_unsaved(&mut self) {
        if self.kind == PermissionKind::ExternalDirectory
            && self
                .targets
                .iter()
                .any(|target| path_resolution::differs_per_process(&target.path))
        {
            self.always.clear();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionKind {
    #[serde(rename = "external_directory")]
    ExternalDirectory,
    #[serde(rename = "bash")]
    Bash,
}

/// Scan a bash command and return the list of permission asks needed.
pub fn scan(command: &str, ctx: &dyn PermissionScanHost) -> Vec<PermissionAsk> {
    scan::scan(command, ctx)
}

use crate::path_identity::lexical_normalize as normalize_path;
pub(crate) use crate::system_temp::is_system_temp_path;
