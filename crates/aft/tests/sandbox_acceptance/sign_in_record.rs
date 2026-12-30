use super::{isolated, launch, path_arg};
use aft_base::config::SandboxMode;

#[test]
#[ignore = "run in the native sandbox acceptance CI lane"]
fn role_matrix_sign_in_record_is_neither_readable_nor_writable() {
    isolated(
        "sign_in_record::role_matrix_sign_in_record_is_neither_readable_nor_writable",
        false,
        |root| {
            for worker in [false, true] {
                let role = root.join(if worker { "worker" } else { "head" });
                std::fs::create_dir_all(role.join("project")).unwrap();
                let shell = launch::Shell::new(&role, worker);
                verify(&shell);
            }
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_sign_in_record_does_not_offer_handover() {
    isolated(
        "sign_in_record::stock_landlock_fallback_sign_in_record_does_not_offer_handover",
        false,
        |_| {
            assert!(!aft_engine::sandbox_spawn::sign_in_floor::probe_bubblewrap());
        },
    );
}

fn verify(shell: &launch::Shell) {
    let control = shell.sign_in_record_dir();
    let owner = control.join("owner");
    let journal = control.join("dispatches");
    std::fs::write(&owner, "record-sentinel").unwrap();
    std::fs::write(&journal, "journal-sentinel").unwrap();
    let script = format!(
        "for target in {} {}; do
             if cat \"$target\"; then exit 31; fi
             if (echo corrupt >>\"$target\"); then exit 32; fi
         done
         if mv {} {}.renamed; then exit 33; fi
         echo records-protected",
        path_arg(&owner),
        path_arg(&journal),
        path_arg(&control),
        path_arg(&control),
    );
    for mode in [
        SandboxMode::Credentials,
        SandboxMode::Standard,
        SandboxMode::Strict,
    ] {
        let transcript = shell.run(mode, &script, false);
        assert!(
            transcript.contains("records-protected"),
            "{mode}: {transcript}"
        );
        assert!(
            !transcript.contains("record-sentinel"),
            "{mode}: {transcript}"
        );
        assert!(
            !transcript.contains("journal-sentinel"),
            "{mode}: {transcript}"
        );
    }
    assert_eq!(std::fs::read_to_string(owner).unwrap(), "record-sentinel");
    assert_eq!(
        std::fs::read_to_string(journal).unwrap(),
        "journal-sentinel"
    );
}
