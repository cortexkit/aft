use aft_base::folder_git::{Head, Reason, State};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use subc_protocol::ErrorBody;

pub(in crate::subc) const CAPABILITY: &str = "folder-git/v1";
pub(in crate::subc) const READ: &str = "folder_git.read";
pub(in crate::subc) const WATCH: &str = "folder_git.watch";

pub(in crate::subc) fn operation(body: &Value) -> Option<&'static str> {
    match body
        .get("method")
        .or_else(|| body.get("op"))
        .and_then(Value::as_str)
    {
        Some(READ) => Some(READ),
        Some(WATCH) => Some(WATCH),
        _ => None,
    }
}

pub(super) fn folder(body: &Value) -> Result<PathBuf, ErrorBody> {
    body.get("folder")
        .and_then(Value::as_str)
        .filter(|text| text.len() <= 4096 && !text.contains('\0'))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            ErrorBody::new(
                "invalid_request",
                "folder must be an absolute path of at most 4096 bytes",
            )
        })
}

pub(in crate::subc) fn operator_required() -> ErrorBody {
    ErrorBody::new(
        "folder_git_operator_required",
        "folder Git operations require an operator route",
    )
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum Answer<'a> {
    Repository {
        branch: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        commit: Option<&'a str>,
        usual_branch: Option<&'a str>,
        changed_files: Option<usize>,
    },
    NoRepository,
    Unreadable {
        reason: &'static str,
    },
}

impl<'a> From<&'a State> for Answer<'a> {
    fn from(state: &'a State) -> Self {
        match state {
            State::Repository {
                head,
                usual_branch,
                changed_files,
            } => {
                let (branch, commit) = match head {
                    Head::Branch(name) => (Some(name.as_str()), None),
                    Head::Commit(id) => (None, Some(id.as_str())),
                };
                Self::Repository {
                    branch,
                    commit,
                    usual_branch: usual_branch.as_deref(),
                    changed_files: *changed_files,
                }
            }
            State::NoRepository => Self::NoRepository,
            State::Unreadable(reason) => Self::Unreadable {
                reason: match reason {
                    Reason::Missing => "missing",
                    Reason::NotAFolder => "not_a_folder",
                    Reason::NoAccess => "no_access",
                    Reason::NetworkFolder => "network_folder",
                    Reason::NotOpenedYet => "not_opened_yet",
                    Reason::GitMissing => "git_missing",
                    Reason::GitFailed => "git_failed",
                },
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct Response<'a> {
    pub result: Answer<'a>,
}
