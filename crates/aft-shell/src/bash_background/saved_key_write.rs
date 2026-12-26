//! Write diagnostics that explain a failed command confined for a saved key.

pub(super) const NOTICE: &str = "This command names a saved key, so it ran in a closed sandbox that may write in fewer places than other commands: mainly the project's folder and its own temporary folder.";

pub(super) fn shown(lines: &[String]) -> bool {
    lines.iter().any(|line| refused_write(line))
}

fn refused_write(line: &str) -> bool {
    let Some((diagnostic, reason)) = line.rsplit_once(": ") else {
        return false;
    };
    if !matches!(
        reason,
        "Operation not permitted" | "Permission denied" | "Read-only file system"
    ) {
        return false;
    }
    // These tools name what they tried to change. Some print an explicit write
    // action (GNU tools); others print just the affected path (BSD tools).
    const WRITE_TOOLS: &[&str] = &["touch", "mkdir", "rmdir", "rm", "unlink", "tee", "truncate"];
    const WRITE_ACTIONS: &[&str] = &[
        "cp: cannot create regular file ",
        "cp: cannot create directory ",
        "mv: cannot move ",
        "install: cannot create ",
        "chmod: changing permissions of ",
        "sed: couldn't open temporary file ",
    ];
    let names_path = |part: &str| !part.trim().is_empty();
    if WRITE_ACTIONS
        .iter()
        .any(|prefix| diagnostic.strip_prefix(prefix).is_some_and(names_path))
    {
        return true;
    }
    if diagnostic
        .split_once(": ")
        .is_some_and(|(tool, path)| WRITE_TOOLS.contains(&tool) && names_path(path))
    {
        return true;
    }

    // Bash's Permission denied can also mean it couldn't *execute* the path.
    // A read-only filesystem, unlike an execute bit, prevents a redirection.
    reason == "Read-only file system"
        && diagnostic.split_once(": ").is_some_and(|(tool, rest)| {
            matches!(tool, "bash" | "/bin/bash" | "sh" | "/bin/sh")
                && names_path(rest.rsplit_once(": ").map_or(rest, |(_, path)| path))
        })
}

#[cfg(test)]
#[test]
fn saved_key_write_requires_a_write_diagnostic() {
    for line in [
        "touch: cannot touch '/outside/item': Permission denied",
        "mkdir: /outside/folder: Operation not permitted",
        "cp: cannot create regular file '/outside/item': Read-only file system",
        "bash: line 1: /outside/item: Read-only file system",
    ] {
        assert!(refused_write(line), "{line}");
    }
    for line in [
        "git@example.test: Permission denied (publickey).",
        "ssh: connect to host example.test port 22: Permission denied",
        "HTTP 403: Permission denied",
        "cat: /etc/secret: Permission denied",
        "cp: cannot open '/etc/source' for reading: Permission denied",
        "bash: line 1: /usr/bin/script: Permission denied",
        "previous output: touch: /outside/item: Permission denied",
    ] {
        assert!(!refused_write(line), "{line}");
    }
}
