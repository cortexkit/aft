#![cfg(windows)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn task_child_reports_spawn_failure_but_not_shell_exit_78() {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let scratch =
        Scratch(std::env::temp_dir().join(format!("aft-mxc-test-{}", std::process::id())));
    fs::create_dir(&scratch.0).unwrap();
    let report = scratch.0.join("report");
    fs::write(&report, b"").unwrap();
    let run_child = |line: &str| {
        Command::new(env!("CARGO_BIN_EXE_aft-mxc-launch"))
            .arg("--task-child")
            .arg(&scratch.0)
            .arg(line)
            .arg(&report)
            .status()
            .unwrap()
            .code()
    };

    let missing = scratch.0.join("missing.exe");
    assert_eq!(run_child(&format!("\"{}\"", missing.display())), Some(78));
    assert_eq!(fs::read(&report).unwrap(), [1, 2, 0, 0, 0]);

    fs::write(&report, b"").unwrap();
    let cmd = std::env::var("ComSpec").unwrap();
    assert_eq!(run_child(&format!("\"{cmd}\" /D /C exit 78")), Some(78));
    assert!(fs::read(&report).unwrap().is_empty());
}
