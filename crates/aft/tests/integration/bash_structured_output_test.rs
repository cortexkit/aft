//! A finished foreground command's structured result, which host plugins ask
//! for so code-mode scripts receive the command's output as data.
#![cfg(unix)]

use super::helpers::AftProcess;

fn run(aft: &mut AftProcess, id: &str, command: &str, structured: bool) -> serde_json::Value {
    aft.send(
        &serde_json::json!({
            "id": id,
            "method": "bash",
            "params": {
                "command": command,
                "foreground_orchestrate": true,
                "block_to_completion": true,
                "structured_output": structured,
            }
        })
        .to_string(),
    )
}

#[test]
fn finished_bash_reply_carries_the_structured_output_on_request() {
    let mut aft = AftProcess::spawn();

    let ok = run(&mut aft, "ok", "printf ok", true);
    assert_eq!(ok["success"], true, "{ok:?}");
    assert_eq!(ok["exit_code"], 0);
    assert_eq!(
        ok["structured_output"],
        serde_json::json!({"output": "ok", "truncated": false}),
        "{ok:?}"
    );

    // A failing command still finishes with its output and exit code.
    let failed = run(
        &mut aft,
        "failed",
        "printf no; printf err >&2; exit 3",
        true,
    );
    assert_eq!(failed["exit_code"], 3, "{failed:?}");
    assert_eq!(failed["structured_output"]["output"], "no\nerr");

    let plain = run(&mut aft, "plain", "printf ok", false);
    assert!(plain.get("structured_output").is_none(), "{plain:?}");

    assert!(aft.shutdown().success());
}

#[test]
fn long_structured_output_keeps_head_and_tail_and_names_a_readable_full_file() {
    let mut aft = AftProcess::spawn();
    let stdout_bytes = 1_100_000;
    let response = run(
        &mut aft,
        "long",
        &format!("head -c {stdout_bytes} /dev/zero | tr '\\0' a; printf END_OF_STDERR >&2"),
        true,
    );
    assert_eq!(response["success"], true, "{response:?}");
    let structured = &response["structured_output"];
    assert_eq!(structured["truncated"], true, "{structured:?}");
    let output = structured["output"].as_str().unwrap();
    // stdout, the separating newline and stderr, less the kept 1 MiB.
    let omitted = stdout_bytes + 1 + "END_OF_STDERR".len() - 1024 * 1024;
    assert!(output.starts_with(&"a".repeat(1000)));
    assert!(output.ends_with("a\nEND_OF_STDERR"));
    assert!(output.contains(&format!("\n\n[... {omitted} bytes omitted ...]\n\n")));
    assert!(
        structured.get("full_output_error").is_none(),
        "{structured:?}"
    );

    // Both streams have output, so the full file joins them.
    let path = structured["full_output_path"].as_str().unwrap();
    let full = std::fs::read(path).unwrap();
    assert_eq!(full.len(), stdout_bytes + 1 + "END_OF_STDERR".len());
    assert!(full.ends_with(b"a\nEND_OF_STDERR"));

    // AFT's own read opens it as one of the task's files.
    let read = aft.send(
        &serde_json::json!({
            "id": "read-full",
            "command": "read",
            "file": path,
            "start_line": 2,
            "end_line": 2,
            "raw_text": true,
        })
        .to_string(),
    );
    assert_eq!(read["success"], true, "{read:?}");
    assert_eq!(read["raw_text"], "END_OF_STDERR", "{read:?}");

    assert!(aft.shutdown().success());
}

#[test]
fn structured_status_reuses_the_combined_file_instead_of_rewriting_it() {
    use std::os::unix::fs::MetadataExt;

    let mut aft = AftProcess::spawn();
    let response = run(
        &mut aft,
        "first",
        "head -c 1100000 /dev/zero | tr '\\0' a; printf E >&2",
        true,
    );
    assert_eq!(response["success"], true, "{response:?}");
    let path = response["structured_output"]["full_output_path"]
        .as_str()
        .unwrap()
        .to_string();
    // Keep the first file open: a file written again could not reuse its inode.
    let held = std::fs::File::open(&path).unwrap();
    let task_id = response["task_id"].as_str().unwrap();

    for attempt in 0..2 {
        let status = aft.send(
            &serde_json::json!({
                "id": format!("again-{attempt}"),
                "method": "bash_status",
                "params": {"task_id": task_id, "structured_output": true}
            })
            .to_string(),
        );
        assert_eq!(
            status["structured_output"]["full_output_path"],
            path.as_str(),
            "{status:?}"
        );
        let current = std::fs::metadata(&path).unwrap();
        assert_eq!(current.ino(), held.metadata().unwrap().ino());
        assert_eq!(current.len(), 1_100_000 + 1 + 1);
    }

    assert!(aft.shutdown().success());
}
