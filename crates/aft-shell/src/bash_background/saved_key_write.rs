//! Diagnostics that explain a failed command confined for a saved key.

pub(super) const NOTICE: &str = "This command ran in the closed sandbox, because its text names a saved key ({{ck-secret:…}}). There it can't read saved logins, and it can write only in the project, $TMPDIR and other allowed places.";

pub(super) fn shown(lines: &[String]) -> bool {
    lines.iter().any(|line| refused(line))
}

fn refused(line: &str) -> bool {
    if line.contains(": Permission denied (publickey") {
        return true;
    }
    let Some((diagnostic, reason)) = line.rsplit_once(": ") else {
        return false;
    };
    if !matches!(
        reason,
        "Operation not permitted"
            | "Permission denied"
            | "Read-only file system"
            | "Access is denied"
            | "Access is denied."
    ) {
        return false;
    }
    let lower = diagnostic.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("ssh: connect to host ")
        || lower.starts_with("curl: ")
        || lower.starts_with("wget: ")
        || lower.starts_with("http ")
        || lower == "remote"
        || lower.starts_with("remote:")
        || lower.starts_with("remote ")
        || lower == "server"
        || lower.starts_with("server:")
        || lower.starts_with("server ")
        || lower == "api"
        || lower.starts_with("api:")
        || lower.starts_with("api ")
    {
        return false;
    }
    !diagnostic.is_empty()
}

#[cfg(test)]
#[test]
fn saved_key_write_matches_read_and_write_refusals() {
    for line in [
        "touch: /outside/item: Permission denied",
        "cat: /etc/secret: Operation not permitted",
        "cp: cannot open '/etc/source' for reading: Permission denied",
        "bash: /outside/item: Read-only file system",
        "C:\\outside\\item: Access is denied.",
        "git@example.test: Permission denied (publickey).",
    ] {
        assert!(shown(&[line.to_owned()]), "{line}");
    }
    for line in [
        "file not found",
        "HTTP 403: Permission denied",
        "server: Permission denied",
        "remote: Permission denied",
        "remote server: Permission denied",
        "API: Permission denied",
        "curl: (22) server response: Permission denied",
        "fatal: https://example.test: Permission denied",
        "Permission denied, please try again.",
        "ssh: connect to host example.test port 22: Permission denied",
    ] {
        assert!(!shown(&[line.to_owned()]), "{line}");
    }
}
