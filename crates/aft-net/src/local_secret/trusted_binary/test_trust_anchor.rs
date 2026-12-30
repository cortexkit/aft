//! Limit fixture trust checks to a private directory created by the test.

use super::{verify_path_impl, Program, Refusal, TrustedBinary};
use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct TestTrustAnchor(PathBuf);

impl fmt::Debug for TestTrustAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestTrustAnchor")
    }
}

impl TestTrustAnchor {
    #[doc(hidden)]
    pub fn verify_git_caller_installation(
        &self,
        original: &Path,
        uid: u32,
        installations: &super::GitCallerInstallations<'_>,
    ) -> Result<TrustedBinary, Refusal<'static>> {
        verify_path_impl(
            original,
            uid,
            &[],
            Program::Git,
            true,
            None,
            Some(installations),
            Some(self),
        )
    }
}

impl TestTrustAnchor {
    pub fn new(directory: &Path) -> std::io::Result<Self> {
        directory.canonicalize().map(Self)
    }

    pub(super) fn admits(&self, original: &Path, resolved: &Path, invoking_uid: u32) -> bool {
        // Check both paths so a symlink cannot carry fixture trust outside the
        // private directory, nor can a relative traversal leave and reenter it.
        let Ok(relative) = original.strip_prefix(&self.0) else {
            return false;
        };
        if relative.components().any(|c| c == Component::ParentDir)
            || !resolved.starts_with(&self.0)
        {
            return false;
        }
        std::fs::symlink_metadata(&self.0).is_ok_and(|metadata| {
            metadata.is_dir() && metadata.uid() == invoking_uid && metadata.mode() & 0o7777 == 0o700
        })
    }

    pub(super) fn is_above(&self, ancestor: &Path) -> bool {
        ancestor != self.0 && self.0.starts_with(ancestor)
    }
}

#[doc(hidden)]
pub fn verify_path_with_test_trust_anchor(
    original: &Path,
    invoking_uid: u32,
    writable_roots: &[PathBuf],
    program: Program,
    allow_user_owned: bool,
    user_owned_prefix: Option<&Path>,
    anchor: &TestTrustAnchor,
) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_impl(
        original,
        invoking_uid,
        writable_roots,
        program,
        allow_user_owned,
        user_owned_prefix,
        None,
        Some(anchor),
    )
}
