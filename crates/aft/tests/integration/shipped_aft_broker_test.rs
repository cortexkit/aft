use std::process::Command;

#[test]
fn shipped_aft_broker_service_contract() {
    let repo = crate::test_helpers::manifest_dir().join("../..");
    let output = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .current_dir(repo)
        .args([
            "-m",
            "unittest",
            "discover",
            "-s",
            "scripts/lib",
            "-p",
            "test_shipped_aft.py",
        ])
        .output()
        .expect("run the shipped AFT broker contract tests with Python");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains("Ran ") && !stderr.contains("Ran 0 tests"),
        "broker tests exited {}\n{}\n{stderr}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn shipped_aft_broker_hello_bind_read_and_goodbye() {
    let repo = crate::test_helpers::manifest_dir().join("../..");
    let work = tempfile::tempdir().expect("broker scratch directory");
    let output = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg(repo.join("scripts/lib/shipped_aft_smoke.py"))
        .arg("read")
        .arg(crate::test_helpers::aft_binary::source_binary())
        .arg(work.path().join("run"))
        .output()
        .expect("run the shipped AFT broker with Python");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("hello, runner bind, read, orderly shutdown"),
        "broker exited {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
