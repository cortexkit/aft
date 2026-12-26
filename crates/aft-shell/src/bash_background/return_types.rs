use super::*;
pub(crate) use crate::bash_background::registry::local_edits::ReplacedVersion;

/// What happened to one requested path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnedPath {
    /// The path as the caller wrote it, relative to the command's workdir.
    pub path: String,
    /// The same path relative to the checkout, with `/` separators, as the
    /// runner names the files it reports as changed. `None` when the workdir
    /// is not in a checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_path: Option<String>,
    pub outcome: ReturnOutcome,
    /// Set when the local file is newer than the one in the job's copy. That
    /// file stayed, so the outcome is `NotReturned`, and the returned file is
    /// here. An older AFT doesn't know this field and shows the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beside: Option<ReturnedBeside>,
}

/// A returned file that was written beside the local one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnedBeside {
    /// Relative to the command's workdir, like the requested path.
    pub path: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReturnOutcome {
    /// The verified file now sits at the requested local path.
    Returned {
        bytes: u64,
        /// Set by AFT 0.75.0 and earlier when it replaced a local version
        /// newer than the submitted one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced: Option<ReplacedVersion>,
    },
    /// Nothing was written for this path.
    NotReturned { reason: NotReturned },
}

#[cfg(any(test, feature = "test-support"))]
impl ReturnOutcome {
    /// The verified file was placed without replacing a newer local version.
    #[doc(hidden)]
    pub fn returned(bytes: u64) -> Self {
        Self::Returned {
            bytes,
            replaced: None,
        }
    }
}
