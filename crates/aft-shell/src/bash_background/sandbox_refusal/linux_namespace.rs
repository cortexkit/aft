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
            // A build prints a lot, so a cut output counts as well. The matches look at
            // the end of a line, which a cut at its beginning doesn't change.
            let read = buffer.read_stream_bounded(stream, max_bytes);
            crate::compress::generic::strip_ansi(&read.text)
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

/// Whether a line says that a namespace could not be created because of a limit. The
/// kernel reports that limit as a full disk, so the line has to name the namespace call.
/// Tools put their own name in front of it ("Error: unshare: …"), and log it in quotes.
fn is_namespace_limit(line: &str) -> bool {
    const ENDINGS: [&str; 8] = [
        "unshare: no space left on device",
        "unshare failed: no space left on device",
        "unshare(clone_newuser): no space left on device",
        "user namespaces are not enabled in /proc/sys/user/max_user_namespaces",
        "user namespaces are not enabled in /proc/sys/user/max_user_namespaces.",
        "creating new namespace failed: nesting depth or /proc/sys/user/max_*_namespaces exceeded (enospc)",
        "failed to move to new namespace: pid namespaces supported, but failed: errno = no space left on device",
        "failed to move to new namespace: pid namespaces supported, network namespace supported, but failed: errno = no space left on device",
    ];
    let line = line.trim().to_ascii_lowercase();
    let line = line.strip_suffix('"').unwrap_or(&line);
    // Rust adds the number of the error.
    let line = line.strip_suffix(" (os error 28)").unwrap_or(line);
    let starts_a_message = |before: &str| {
        before
            .chars()
            .next_back()
            .is_none_or(|last| last.is_whitespace() || matches!(last, '"' | '\'' | '(' | '['))
    };
    // Other tools use these words for copying a repository, so nothing may stand in front.
    line == "cannot clone: no space left on device"
        || ENDINGS
            .iter()
            .any(|ending| line.strip_suffix(ending).is_some_and(starts_a_message))
        || is_go_start_failure(line, starts_a_message)
}

/// Go's message for a program that it could not start. Neither fork nor execve knows
/// this error (see their manual pages), only a clone that asks for a new namespace.
fn is_go_start_failure(line: &str, starts_a_message: impl Fn(&str) -> bool) -> bool {
    line.strip_suffix(": no space left on device")
        .and_then(|line| line.rsplit_once("fork/exec "))
        .is_some_and(|(before, program)| {
            starts_a_message(before) && program.starts_with('/') && !program.contains(": ")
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
            // Go: os/exec_posix.go names the call, and the errno text is in small letters.
            "fork/exec /proc/self/exe: no space left on device",
            "[rootlesskit:parent] error: failed to start the child: fork/exec /proc/self/exe: no space left on device",
            r#"time="2027-01-01T20:27:46Z" level=error msg="unshare: no space left on device""#,
            // Rust's io::Error, and a tool's own name in front.
            "Error: unshare: No space left on device (os error 28)",
            "basil: unshare failed: No space left on device",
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
            "git: cannot clone: No space left on device",
            "fork/exec /tmp/go-build/a.out: write /tmp/x: no space left on device",
            "open /tmp/fork/exec/x: no space left on device",
            "myunshare: No space left on device",
            "unshare: unshare failed: Operation not permitted",
            "Error during unshare(CLONE_NEWUSER): Permission denied",
            "Failed to move to new namespace: PID namespaces supported, but failed: errno = Operation not permitted",
        ] {
            assert!(!is_namespace_limit(line), "{line}");
        }
    }
}
