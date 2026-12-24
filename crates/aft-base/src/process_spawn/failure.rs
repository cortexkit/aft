/// The agent's line about a command that didn't start because AFT, or the whole
/// computer, had no file handle left for it.
pub const NO_FILE_HANDLES: &str = "The command didn't start, because AFT has too many files open. The command isn't at fault. Try it again in a minute.";
/// The code of a reply with that line.
pub const NO_FILE_HANDLES_CODE: &str = "spawn_no_file_handles";

/// Whether the text of a failed start names a missing file handle: `EMFILE`,
/// `ENFILE`, or the `EBADF` that macOS gives when a new process gets none.
///
/// The steps of a start hand their errors on as text, each with its own words
/// around the system's error, so this looks for the number that Rust writes
/// into every such error.
pub fn names_no_file_handles(error: &str) -> bool {
    #[cfg(unix)]
    if [libc::EBADF, libc::EMFILE, libc::ENFILE]
        .iter()
        .any(|code| {
            error.contains(&format!("(os error {code})"))
                || error.contains(&format!("Os {{ code: {code},"))
        })
    {
        return true;
    }
    error == NO_FILE_HANDLES
}

/// Add path context only after an operating-system process spawn has failed.
///
/// Spawn errors can mean that the child working directory is missing, or that
/// the executable itself cannot be found. Checking here keeps filesystem
/// probes off the successful process-launch path.
pub fn format_spawn_failure(
    context: &str,
    program: &std::path::Path,
    workdir: &std::path::Path,
    error: impl std::fmt::Display,
) -> String {
    let workdir_problem = match std::fs::metadata(workdir) {
        Ok(metadata) if !metadata.is_dir() => Some("is not a directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some("does not exist"),
        _ => None,
    };
    let program_exists = if program.is_absolute() {
        program.exists()
    } else if program.components().count() > 1 {
        workdir.join(program).exists()
    } else {
        crate::effective_path::which(program).is_ok()
    };

    if let Some(problem) = workdir_problem {
        format!(
            "{context}: working directory {problem}: {}: {error}",
            workdir.display()
        )
    } else if !program_exists {
        format!(
            "{context}: program not found: {}: {error}",
            program.display()
        )
    } else {
        format!("{context}: {error}")
    }
}

#[cfg(test)]
mod spawn_failure_tests {
    #[cfg(unix)]
    #[test]
    fn only_a_missing_file_handle_counts_as_one() {
        for errno in [libc::EBADF, libc::EMFILE, libc::ENFILE] {
            let error = std::io::Error::from_raw_os_error(errno);
            assert!(super::names_no_file_handles(&format!("context: {error}")));
            // `portable-pty` reports a failed `openpty` this way.
            assert!(super::names_no_file_handles(&format!("context: {error:?}")));
        }
        for errno in [libc::ENOENT, libc::EACCES, libc::EAGAIN, libc::ENOMEM] {
            let error = std::io::Error::from_raw_os_error(errno);
            assert!(!super::names_no_file_handles(&format!("context: {error}")));
            assert!(!super::names_no_file_handles(&format!(
                "context: {error:?}"
            )));
        }
        assert!(super::names_no_file_handles(super::NO_FILE_HANDLES));
    }

    #[test]
    fn bash_background_spawn_error_names_missing_program() {
        let workdir = tempfile::tempdir().unwrap();
        let missing_program = workdir.path().join("missing-shell");
        let error = std::process::Command::new(&missing_program)
            .current_dir(workdir.path())
            .spawn()
            .unwrap_err();

        let message = super::format_spawn_failure(
            "failed to spawn background bash command",
            &missing_program,
            workdir.path(),
            error,
        );
        assert!(
            message.contains(&format!(
                "program not found: {}: ",
                missing_program.display()
            )),
            "spawn error did not identify the missing program: {message}"
        );
    }
}
