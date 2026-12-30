use super::{isolated, launch, path_arg, quote};
use aft_base::config::SandboxMode;
use aft_engine::test_bridge::bash_remote::sandbox_spawn::fence_sign_in_record_for_test;

#[test]
#[ignore = "run in the native sandbox acceptance CI lane"]
fn role_matrix_sign_in_record_is_neither_readable_nor_writable() {
    isolated(
        "sign_in_record::role_matrix_sign_in_record_is_neither_readable_nor_writable",
        false,
        |root| {
            verify(root, false);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_sign_in_record_is_neither_readable_nor_writable() {
    isolated(
        "sign_in_record::stock_landlock_fallback_sign_in_record_is_neither_readable_nor_writable",
        false,
        |root| {
            verify(root, true);
        },
    );
}

fn verify(root: &std::path::Path, direct: bool) {
    let shell = launch::Shell::new(root, false);
    let control = shell.sign_in_record_dir();
    let owner = control.join("owner");
    let journal = control.join("dispatches");
    std::fs::write(&owner, "record-sentinel").unwrap();
    std::fs::write(&journal, "journal-sentinel").unwrap();
    let alias = root.join("sign-in-alias");
    std::os::unix::fs::symlink(&control, &alias).unwrap();
    let socket = alias.join("handover.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let reach_socket = if direct {
        String::new()
    } else {
        let client = quote("exit !IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => shift);");
        format!(
            "/usr/bin/perl -MIO::Socket::UNIX -MSocket -e 'exit 0' || exit 34;
                 if /usr/bin/perl -MIO::Socket::UNIX -MSocket -e {client} {}; then exit 35; fi;",
            path_arg(&socket)
        )
    };
    let script = format!(
        "for target in {} {}; do
             if cat \"$target\"; then exit 31; fi
             if (echo corrupt >>\"$target\"); then exit 32; fi
         done
         if mv {} {}.renamed; then exit 33; fi
         {reach_socket}
         echo records-protected",
        path_arg(&owner),
        path_arg(&journal),
        path_arg(&control),
        path_arg(&control),
    );
    let run = shell.start_task(SandboxMode::Strict, &script, false, false, |plan| {
        assert!(fence_sign_in_record_for_test(plan, &control));
    });
    let (result, transcript) = run.finish();
    assert_eq!(result.exit_code, Some(0), "{transcript}");
    assert!(transcript.contains("records-protected"), "{transcript}");
    assert!(!transcript.contains("record-sentinel"), "{transcript}");
    assert!(!transcript.contains("journal-sentinel"), "{transcript}");
    #[cfg(target_os = "linux")]
    if direct {
        assert!(
            transcript.contains("(bubblewrap unavailable; using direct Landlock)"),
            "{transcript}"
        );
    } else {
        assert!(
            transcript.contains("backend=bwrap+landlock"),
            "{transcript}"
        );
    }
    #[cfg(target_os = "macos")]
    let _ = direct;
    assert_eq!(std::fs::read_to_string(owner).unwrap(), "record-sentinel");
    assert_eq!(
        std::fs::read_to_string(journal).unwrap(),
        "journal-sentinel"
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}
