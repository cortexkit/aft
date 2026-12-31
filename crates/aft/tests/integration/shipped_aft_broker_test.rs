use std::process::Command;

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
