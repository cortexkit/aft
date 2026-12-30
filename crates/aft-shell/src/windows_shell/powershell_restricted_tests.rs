use super::{powershell_payload, powershell_single_quote};
use std::path::Path;
use std::process::{Command, Output};

fn run(engine: &Path, workdir: &Path, restricted: bool, payload: &str) -> Output {
    let script = if restricted {
        // The script must be parsed after the change, not as part of the same block.
        format!(
            "$ExecutionContext.SessionState.LanguageMode = 'ConstrainedLanguage'; Invoke-Expression {}",
            powershell_single_quote(payload)
        )
    } else {
        payload.to_owned()
    };
    Command::new(engine)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .current_dir(workdir)
        .output()
        .unwrap()
}

fn check_payload(engine: &Path) {
    let temp = tempfile::tempdir().unwrap();
    let workdir = temp.path();
    std::fs::write(workdir.join("child.txt"), b"").unwrap();
    let native = if cfg!(windows) {
        "cmd /c exit 3"
    } else {
        "sh -c 'exit 3'"
    };
    let unicode = "Write-Output 'Grüße'";
    for (restricted, mode) in [(false, "FullLanguage"), (true, "ConstrainedLanguage")] {
        // Compare restricted output to the host's own bytes, including on
        // Windows PowerShell when its default console encoding is not UTF-8.
        let host_unicode = run(engine, workdir, restricted, unicode);
        assert!(host_unicode.status.success(), "{host_unicode:?}");
        assert!(host_unicode.stderr.is_empty(), "{host_unicode:?}");
        assert!(!host_unicode.stdout.is_empty(), "{host_unicode:?}");
        for (command, code, stdout, stderr) in [
            ("$ExecutionContext.SessionState.LanguageMode", 0, mode, ""),
            ("Write-Output hello", 0, "hello", ""),
            ("Get-ChildItem", 0, "child.txt", ""),
            (native, 3, "", ""),
            ("throw 'x'", 1, "", "x"),
            // Invoke-Expression surfaces this nonterminating error but succeeds.
            ("Get-Item nothing-here", 0, "", "nothing-here"),
            ("exit 5", 5, "", ""),
            (unicode, 0, "Grüße", ""),
        ] {
            let payload = powershell_payload(command, None);
            let output = run(engine, workdir, restricted, &payload);
            let context = format!("{engine:?} {mode} {command:?}: {output:?}");
            let stderr_text = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(code), "{context}");
            if command == unicode && restricted {
                assert_eq!(output.stdout, host_unicode.stdout, "{context}");
            } else if stdout.is_empty() {
                assert!(output.stdout.is_empty(), "{context}");
            } else {
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains(stdout),
                    "{context}"
                );
            }
            if stderr.is_empty() {
                assert!(output.stderr.is_empty(), "{context}");
            } else {
                assert!(stderr_text.contains(stderr), "{context}");
                for wrapper_error in ["only core types", "null-valued expression"] {
                    assert!(!stderr_text.contains(wrapper_error), "{context}");
                }
            }
            println!(
                "{engine:?} {mode} {command:?}: {code}, stdout={:?}, stderr={stderr_text:?}",
                String::from_utf8_lossy(&output.stdout),
            );
        }
    }
}

#[test]
fn powershell_restricted_and_full_payload_pwsh() {
    let name = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
    let Ok(engine) = which::which(name) else {
        eprintln!("skipping PowerShell payload test: {name} is not installed");
        return;
    };
    check_payload(&engine);
}

#[cfg(windows)]
#[test]
fn powershell_restricted_and_full_payload_51() {
    check_payload(&which::which("powershell.exe").expect("Windows PowerShell installed"));
}

#[cfg(windows)]
#[test]
fn powershell_restricted_and_full_private_wrapper() {
    use crate::windows_shell::{release_memory_file_gate, WindowsShell};
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("owner's [1] !.ps1");
    let marker = temp.path().join("exit");
    release_memory_file_gate(&marker).unwrap();
    for shell in [WindowsShell::Powershell, WindowsShell::Pwsh] {
        let Ok(engine) = which::which(shell.binary().as_ref()) else {
            eprintln!("skipping PowerShell wrapper test: {shell:?} is not installed");
            continue;
        };
        for restricted in [false, true] {
            for (command, code, marker_text) in [
                ("Write-Output hello; cmd /c exit 3", 3, "3"),
                ("Write-Output hello; exit 5", 5, ""),
                // The wrapper is a UTF-8 file without a mark that says so.
                ("if ('ü'.Length -eq 1) { 'hello' }; cmd /c exit 4", 4, "4"),
            ] {
                std::fs::write(&marker, b"").unwrap();
                // Match a reader that allows a rename, but not an in-place write.
                let _reader = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
                    .open(&marker)
                    .unwrap();
                shell
                    .write_direct_wrapper(command, &marker, &wrapper, true)
                    .unwrap();
                let args = shell.wrapper_file_args(&wrapper);
                let output = run(&engine, temp.path(), restricted, args.last().unwrap());
                let context = format!("{shell:?} restricted={restricted} {command:?}: {output:?}");
                assert_eq!(output.status.code(), Some(code), "{context}");
                assert!(output.stderr.is_empty(), "{context}");
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    "hello",
                    "{context}"
                );
                assert_eq!(
                    std::fs::read_to_string(&marker).unwrap(),
                    marker_text,
                    "{context}"
                );
            }
        }
    }
}
