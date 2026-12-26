//! The report on returned files as AFT 0.75.0 reads it from a saved task,
//! copied from that release. If it can't read the report, it loses the whole
//! task, so every report saved today must decode into these types. Don't
//! change them together with the current ones.

use serde::Deserialize;

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct ReturnedPath {
    pub path: String,
    #[serde(default)]
    pub checkout_path: Option<String>,
    pub outcome: ReturnOutcome,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum ReturnOutcome {
    Returned {
        bytes: u64,
        #[serde(default)]
        replaced: Option<ReplacedVersion>,
    },
    NotReturned {
        reason: NotReturned,
    },
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReplacedVersion {
    Saved,
    NotSaved,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum NotReturned {
    Runner { cause: String },
    Unverified { code: String },
    ReplayGap { from_seq: u64, before_seq: u64 },
    NoReport,
    OutsideProject,
    LocalWrite { error: String },
    NotRegular,
}

/// Read a report as 0.75.0 does.
pub(crate) fn read(report: &[super::ReturnedPath]) -> Vec<ReturnedPath> {
    let saved = serde_json::to_string(report).unwrap();
    serde_json::from_str(&saved).unwrap_or_else(|error| panic!("{error}: {saved}"))
}
