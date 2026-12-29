use super::{retry_duration, Platform, Ran, RemoteTask};
use serde::{Deserialize, Serialize};

/// Why AFT ended a build-server run before it asked the runner.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "code")]
pub(crate) enum RemotePreStartRefusal {
    #[serde(rename = "runon_cd_outside_checkout")]
    CdOutsideCheckout { message: String, ran: Ran },
    #[serde(rename = "runon_edits_checkout")]
    EditsCheckout { message: String, ran: Ran },
    #[serde(rename = "spawn_no_file_handles")]
    NoFileHandles { message: String, ran: Ran },
}

impl RemotePreStartRefusal {
    pub(super) fn as_response(&self) -> super::super::RemoteRefusal {
        match self {
            Self::CdOutsideCheckout { message, .. } => super::super::RemoteRefusal {
                code: "runon_cd_outside_checkout",
                message: message.clone(),
            },
            Self::EditsCheckout { message, .. } => super::super::RemoteRefusal {
                code: "runon_edits_checkout",
                message: message.clone(),
            },
            Self::NoFileHandles { message, .. } => super::super::RemoteRefusal {
                code: crate::process_spawn::NO_FILE_HANDLES_CODE,
                message: message.clone(),
            },
        }
    }
}

/// Derive the error from persisted remote metadata, never from command output.
/// Keeping it in snapshots lets foreground and restarted/background readers
/// report the same named refusal without changing older task records.
pub(crate) fn remote_refusal(
    metadata: &super::super::PersistedTask,
) -> Option<super::super::RemoteRefusal> {
    if metadata.status != super::super::BgTaskStatus::Failed {
        return None;
    }
    let remote = metadata.remote.as_ref().filter(|r| r.explicit_runon)?;
    if let Some(refusal) = remote.pre_start_refusal.as_ref() {
        return Some(refusal.as_response());
    }
    if remote.terminal.is_none() && remote.job_id.is_none() {
        return Some(super::super::RemoteRefusal {
            code: "remote_unavailable",
            message: super::super::rendered_execution_note(metadata)?,
        });
    }
    let crate::exec_remote::Verdict::RunLocally {
        reason,
        refusal_detail,
    } = crate::exec_remote::grade(remote.terminal.as_ref()?)
    else {
        return None;
    };
    let reason = serde_json::to_value(reason).ok()?;
    Some(super::super::RemoteRefusal {
        code: "remote_unavailable",
        message: remote_refusal_message(reason.as_str()?, refusal_detail.as_deref(), remote),
    })
}

pub(crate) fn rendered_refusal_reason(reason: &str, detail: Option<&str>) -> String {
    let Some(detail) = detail else {
        return reason.to_owned();
    };
    // The runner detail is caller-visible text, so keep it bounded and single-line.
    let mut end = detail.len().min(1024);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    let detail = detail[..end]
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    format!("{reason} ({detail})")
}

fn retry_refusal_message(
    reason: &str,
    detail: Option<&str>,
    waited_ms: Option<u64>,
    can_reduce_cpus: bool,
) -> String {
    let (separator, next_step) = match (reason, detail) {
        (_, Some(text))
            if text.split([':', ';', ' ']).next() != Some("hosted_account_transient")
                && [
                    "hosted_no_credit",
                    "hosted_budget_exhausted",
                    "hosted_account_",
                    "hosted_clock_behind",
                ]
                .iter()
                .any(|prefix| text.starts_with(prefix)) =>
        {
            (". ", "A person has to do this. Tell them, and don't retry.")
        }
        ("request_rejected", _) => (
            "; ",
            "correct the request before retrying on the same platform",
        ),
        ("queue_wait_exceeded", Some(text))
            if can_reduce_cpus && text.starts_with("waiting_on=permits;") =>
        {
            ("; ", "retry on the same platform with fewer vCPUs")
        }
        ("workspace_setup_failed", _) => ("", ""),
        _ => ("; ", "retry on the same platform"),
    };
    let reason = rendered_refusal_reason(reason, detail);
    let waited = waited_ms
        .map(|ms| format!(" after retrying for {}", retry_duration(ms)))
        .unwrap_or_default();
    format!("runon refused: remote refused: {reason}{waited}; command was not run{separator}{next_step}")
}

/// Keeps the runner's refusal, timing and job ID unless a more specific
/// explanation is available for this workspace or for unsupported file returns.
pub(super) fn remote_refusal_message(
    reason: &str,
    detail: Option<&str>,
    remote: &RemoteTask,
) -> String {
    let message = match &remote.workspace_holder {
        _ if return_paths_unsupported(reason, detail) => {
            RETURN_PATHS_UNSUPPORTED_MESSAGE.to_string()
        }
        _ if matches!(reason, "named_ignored_files_disabled" | "named_ignored_file_rejected") => {
            let reason = rendered_refusal_reason(reason, detail);
            format!("runon refused: {reason}; command was not run")
        }
        Some(holder) if reason == "queue_wait_exceeded" => format!(
            "runon refused: your earlier job {} in this workspace is still running (task {}); this command waited behind it until the runner's queue wait limit passed and was not run; wait for task {} to end{hint}, then retry",
            holder.job_id, holder.task_id, holder.task_id,
            hint = aft_base::tool_gate::reply_hint("bash_status", " (bash_status shows it)"),
        ),
        _ => {
            let platform = remote.requested_platform.as_ref().or(remote.accepted_platform.as_ref());
            // Linux is the default and is the only runon platform with a CPU option.
            let can_reduce_cpus = !matches!(platform, Some(Platform::Windows | Platform::Macos))
                && remote.requested_vcpus != Some(1);
            retry_refusal_message(reason, detail, remote.retry.as_ref().and_then(|r| r.waited_ms), can_reduce_cpus)
        }
    };
    match remote
        .job_id
        .or_else(|| remote.terminal.as_ref().map(|record| record.job_id))
    {
        Some(job_id) => format!("{message}; remote job {job_id}"),
        None => message,
    }
}

/// ck-motor refuses a job with `return_paths` before start if its selected
/// runner does not support copying files back. This `request_rejected`
/// detail means an unchanged retry gets the same answer.
const RETURN_PATHS_UNSUPPORTED_DETAIL: &str = "return_paths_unsupported";
pub(crate) const RETURN_PATHS_UNSUPPORTED_MESSAGE: &str = "runon refused: return_paths is not supported on the runner that would take this job; the command was not run; an unchanged retry is refused the same way";

pub(super) fn return_paths_unsupported(reason: &str, detail: Option<&str>) -> bool {
    reason == "request_rejected" && detail == Some(RETURN_PATHS_UNSUPPORTED_DETAIL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_refusal_workspace_setup_keeps_details_without_retry_advice() {
        let job_id = "0192a64a-1234-7000-8000-000000000001";
        let remote: RemoteTask = serde_json::from_value(serde_json::json!({
            "harness": "test",
            "session": "test",
            "job_id": job_id,
            "stdout_len": 0,
            "stderr_len": 0,
            "cancel_requested": false,
            "retry": {
                "request_digest": "test",
                "attempts": 1,
                "waited_ms": 66_000
            }
        }))
        .unwrap();
        assert_eq!(
            remote_refusal_message("workspace_setup_failed", Some("packages exceed the limit"), &remote),
            "runon refused: remote refused: workspace_setup_failed (packages exceed the limit) after retrying for 1m6s; command was not run; remote job 0192a64a-1234-7000-8000-000000000001"
        );
        assert_eq!(
            retry_refusal_message("workspace_setup_failed", None, None, true),
            "runon refused: remote refused: workspace_setup_failed; command was not run"
        );
    }

    #[test]
    fn remote_refusal_with_no_detail_keeps_retry_on_the_requested_platform() {
        assert_eq!(
            retry_refusal_message("unreachable", None, None, true),
            "runon refused: remote refused: unreachable; command was not run; retry on the same platform"
        );
    }

    #[test]
    fn remote_refusal_permit_timeout_suggests_fewer_cpus_only_when_supported() {
        let detail = "waiting_on=permits; requested_permits=4; held_permits=4/4";
        for (can_reduce_cpus, next_step) in [
            (true, "retry on the same platform with fewer vCPUs"),
            (false, "retry on the same platform"),
        ] {
            assert_eq!(
                retry_refusal_message("queue_wait_exceeded", Some(detail), Some(66_000), can_reduce_cpus),
                format!("runon refused: remote refused: queue_wait_exceeded ({detail}) after retrying for 1m6s; command was not run; {next_step}")
            );
        }
    }

    #[test]
    fn remote_refusal_invalid_request_needs_correction() {
        assert_eq!(
            retry_refusal_message("request_rejected", Some("invalid path"), None, true),
            "runon refused: remote refused: request_rejected (invalid path); command was not run; correct the request before retrying on the same platform"
        );
    }

    #[test]
    fn remote_refusal_hosted_account_problems_need_a_person() {
        for (reason, detail) in [
            ("request_rejected", "hosted_no_credit: credit is used up"),
            ("request_rejected", "hosted_budget_exhausted"),
            (
                "runner_authentication_failed",
                "hosted_account_auth_required",
            ),
            (
                "request_rejected",
                "hosted_account_closed: hosted account closed",
            ),
            ("request_rejected", "hosted_clock_behind: check the clock"),
        ] {
            assert_eq!(
                retry_refusal_message(reason, Some(detail), None, true),
                format!("runon refused: remote refused: {reason} ({detail}); command was not run. A person has to do this. Tell them, and don't retry.")
            );
        }
    }

    #[test]
    fn remote_refusal_transient_hosted_account_problem_keeps_retry_advice() {
        for detail in [
            "hosted_account_transient",
            "hosted_account_transient: service unavailable",
        ] {
            assert_eq!(
                retry_refusal_message("unreachable", Some(detail), None, true),
                format!("runon refused: remote refused: unreachable ({detail}); command was not run; retry on the same platform")
            );
        }
    }
}
