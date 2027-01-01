use super::{closed_login, BgBuffer, PersistedTask, StreamKind};

const NOTICE: &str =
    "The sandbox doesn't let a command create its own user namespace, which container builds need.";

/// A command hit a namespace limit while running inside bubblewrap.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct LinuxNamespaceRefusal {
    can_ask: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_by_name: Option<String>,
}

impl LinuxNamespaceRefusal {
    pub(super) fn find(
        buffer: &BgBuffer,
        metadata: &PersistedTask,
        can_ask: bool,
        max_bytes: usize,
    ) -> Option<Self> {
        let matches = |stream| {
            let read = buffer.read_stream_bounded(stream, max_bytes);
            // A cut can make part of a longer message look like a diagnostic.
            !read.truncated
                && crate::compress::generic::strip_ansi(&read.text)
                    .lines()
                    .any(is_namespace_limit)
        };
        if !matches(StreamKind::Stdout)
            && !(buffer.stderr_path().is_some() && matches(StreamKind::Stderr))
        {
            return None;
        }
        Some(Self {
            can_ask,
            start_by_name: can_ask
                .then(|| closed_login::leading_program_to_start_by_name(metadata))
                .flatten()
                .map(str::to_owned),
        })
    }

    pub(super) fn notice(&self) -> String {
        match (self.can_ask, self.start_by_name.as_deref()) {
            (true, Some(program)) => format!("{NOTICE} {}", closed_login::start_by_name(program)),
            (true, None) => format!("{NOTICE} Ask to run this command outside the sandbox."),
            (false, _) => NOTICE.to_owned(),
        }
    }
}

fn is_namespace_limit(line: &str) -> bool {
    const BWRAP: &str = "Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (ENOSPC)";
    const CHROMIUM: &str = "Failed to move to new namespace: PID namespaces supported,";
    const CHROMIUM_ERRNO: &str = " but failed: errno = No space left on device";
    matches!(
        line,
        "unshare: unshare failed: No space left on device"
            | "unshare: No space left on device"
            | "cannot clone: No space left on device"
            | "Error during unshare(CLONE_NEWUSER): No space left on device"
            | "user namespaces are not enabled in /proc/sys/user/max_user_namespaces"
            | "User namespaces are not enabled in /proc/sys/user/max_user_namespaces."
    ) || line.strip_prefix("bwrap: ").unwrap_or(line) == BWRAP
        || line.strip_prefix(CHROMIUM).is_some_and(|rest| {
            rest.strip_prefix(" Network namespace supported,")
                .unwrap_or(rest)
                == CHROMIUM_ERRNO
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_namespace_refusal_matches_complete_upstream_diagnostics() {
        for line in [
            // util-linux sys-utils/unshare.c calls err(EXIT_FAILURE, _("unshare failed"))
            // when the unshare syscall fails. Also accept the shorter diagnostic form.
            // https://github.com/util-linux/util-linux/blob/master/sys-utils/unshare.c
            "unshare: unshare failed: No space left on device",
            "unshare: No space left on device",
            // Podman's clone(CLONE_NEWUSER|CLONE_NEWNS|SIGCHLD) and its sysctl check.
            // https://github.com/podman-container-tools/podman/blob/main/pkg/rootless/rootless_linux.c
            "cannot clone: No space left on device",
            "user namespaces are not enabled in /proc/sys/user/max_user_namespaces",
            // Buildah's containers/storage dependency: unshare(CLONE_NEWUSER) and its sysctl check.
            // https://github.com/podman-container-tools/buildah/blob/main/vendor/go.podman.io/storage/pkg/unshare/unshare.c
            "Error during unshare(CLONE_NEWUSER): No space left on device",
            "User namespaces are not enabled in /proc/sys/user/max_user_namespaces.",
            // https://github.com/containers/bubblewrap/blob/main/bubblewrap.c (pid == -1, errno == ENOSPC)
            "bwrap: Creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (ENOSPC)",
            // https://chromium.googlesource.com/chromium/src/+/main/sandbox/linux/suid/sandbox.c (MoveToNewNamespaces)
            "Failed to move to new namespace: PID namespaces supported, Network namespace supported, but failed: errno = No space left on device",
            "Failed to move to new namespace: PID namespaces supported, but failed: errno = No space left on device",
        ] {
            assert!(is_namespace_limit(line), "{line}");
        }
    }

    #[test]
    fn linux_namespace_refusal_does_not_explain_disk_errors() {
        for line in [
            "git clone: No space left on device",
            "cp: error writing 'x': No space left on device",
            "tar: image: Cannot write: No space left on device",
            "write /var/lib/containers/storage/image: no space left on device",
            "cannot clone: error writing blob: No space left on device",
            "unshare: write failed: No space left on device",
            "unshare: unshare failed: Operation not permitted",
            "Error during unshare(CLONE_NEWUSER): Permission denied",
            "Failed to move to new namespace: PID namespaces supported, but failed: errno = Operation not permitted",
        ] {
            assert!(!is_namespace_limit(line), "{line}");
        }
    }
}
