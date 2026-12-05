use super::*;

fn budget(ms: Option<u64>) -> RunBudget {
    let record = serde_json::from_value(json!({
        "ref": "run-scope", "scope_epoch": 1, "kind": "worker",
        "expires_at_ms": ms.map(|ms| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_millis() as u64 + ms
        })
    }))
    .unwrap();
    RunBudget::from_record(&record)
}

#[test]
fn run_pty_is_refused_by_name() {
    let mut args = json!({"pty": true}).as_object().unwrap().clone();
    let error = budget(Some(5000)).constrain_bash(&mut args).unwrap_err();
    assert_eq!(error.code, "run_pty_refused");
    assert!(error.message.contains("codemode runs can't open a PTY"));
}

/// A background command outlives the program that started it, so its
/// completion must reach the owner: the run leaves the caller's wake
/// setting, and its timeout, as they are.
#[test]
fn run_background_keeps_its_completion_wake_and_timeout() {
    let mut args = json!({"background": true, "timeout": 60000})
        .as_object()
        .unwrap()
        .clone();
    budget(Some(5000)).constrain_bash(&mut args).unwrap();
    assert!(args.get("notify_on_completion").is_none());
    assert!(args.get("block_to_completion").is_none());
    assert_eq!(args["timeout"], 60000);
    let mut quiet = json!({"background": true, "notify_on_completion": false})
        .as_object()
        .unwrap()
        .clone();
    budget(Some(5000)).constrain_bash(&mut quiet).unwrap();
    assert_eq!(quiet["notify_on_completion"], false);
}

#[test]
fn run_timeout_is_clamped_to_remaining_time() {
    let mut args = json!({"timeout": 5000}).as_object().unwrap().clone();
    budget(Some(1000)).constrain_bash(&mut args).unwrap();
    let timeout = args["timeout"].as_u64().unwrap();
    assert!(timeout > 0 && timeout <= 1000, "{timeout}");
    assert_eq!(args["block_to_completion"], true);
    let mut shorter = json!({"timeout": 1}).as_object().unwrap().clone();
    budget(Some(1000)).constrain_bash(&mut shorter).unwrap();
    assert_eq!(shorter["timeout"], 1);
}

#[test]
fn run_missing_deadline_falls_back_only_for_timeout() {
    let mut args = json!({"command": "sleep 1"}).as_object().unwrap().clone();
    budget(None).constrain_bash(&mut args).unwrap();
    assert!(args.get("timeout").is_none());
    assert_eq!(args["block_to_completion"], true);
    let mut pty = json!({"pty": true}).as_object().unwrap().clone();
    assert_eq!(
        budget(None).constrain_bash(&mut pty).unwrap_err().code,
        "run_pty_refused"
    );
}
