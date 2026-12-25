use super::*;

#[cfg(unix)]
#[test]
fn a_missing_file_handle_gets_its_line_in_every_kind_of_call() {
    for errno in [libc::EBADF, libc::EMFILE, libc::ENFILE] {
        let error = std::io::Error::from_raw_os_error(errno);
        let error = format!("failed to spawn background bash command: {error}");
        for foreground in [true, false] {
            assert_eq!(
                text(error.clone(), foreground),
                "The command didn't start, because AFT has too many files open. The command isn't at fault. Try it again in a minute."
            );
        }
        let reply = reply("start", "execution_failed", error);
        assert_eq!(reply.data["code"], "spawn_no_file_handles");
        assert_eq!(reply.data["message"], NO_FILE_HANDLES);
        assert_eq!(reply.data["retryable"], true);
    }
}

#[test]
fn another_cause_only_loses_the_word_background_in_a_foreground_call() {
    let missing = "failed to spawn background bash command: working directory does not exist: /work/background jobs: gone";
    assert_eq!(
        text(missing.into(), true),
        "failed to spawn bash command: working directory does not exist: /work/background jobs: gone"
    );
    assert_eq!(text(missing.into(), false), missing);
    assert_eq!(
        text("no tools: background noise".into(), true),
        "no tools: background noise"
    );
    let reply = reply("start", "execution_failed", missing);
    assert_eq!(reply.data["code"], "execution_failed");
    assert_eq!(reply.data["message"], missing);
    assert!(reply.data.get("retryable").is_none());
}
