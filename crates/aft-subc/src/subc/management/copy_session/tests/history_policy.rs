use super::*;
use crate::backup::boundary::{
    with_history_boundary_write_failure_for_test, BoundarySetting, HistoryBoundary,
};
use crate::config_resolve::ConfigTier;
use crate::subc_config::UserViewProvenance;

fn tier(doc: Value) -> ConfigTier {
    ConfigTier {
        tier: "user".into(),
        source: "synthetic settings".into(),
        doc: doc.to_string(),
    }
}

impl Fixture {
    fn settings(&self, doc: Value) -> std::io::Result<()> {
        crate::config_live::replace_daemon_history(
            &self.ctx,
            &self.user,
            tier(doc),
            UserViewProvenance::VERIFIED,
            false,
        )
    }

    fn rejected(&self, doc: Value) {
        let mut rejected = self.user.user_snapshot_with_provenance();
        rejected.tier = tier(doc);
        crate::config_live::commit_rejected_daemon_history(&self.ctx, &self.user, rejected)
            .unwrap();
    }

    fn computer_switch(&self, enabled: bool) -> std::io::Result<()> {
        self.settings(json!({"backup":{"enabled":enabled}}))
    }

    fn current_undo(&self, harness: Harness) -> BackupStore {
        let boundary = Arc::new(HistoryBoundary::default());
        boundary
            .commit(&self.storage, || Some(BoundarySetting::Keep))
            .unwrap();
        let mut undo = self.undo(harness);
        undo.use_history_boundary(boundary);
        undo
    }

    fn receipt(&self) -> PathBuf {
        let paths: Vec<_> = fs::read_dir(self.storage.join("copy-session-receipts"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert_eq!(paths.len(), 1, "{paths:?}");
        paths[0].clone()
    }

    fn call(&self, key: &str, from: &str, to: &str) -> Result<Value, ErrorBody> {
        self.send(Some(&prefrontal()), request(key, from, to))
    }
}

fn omission(replay: bool) -> Value {
    json!({"done":{"undo_files":0,"undo_entries":0,"checkpoints":0,"dropped":{},
        "already_done":replay,"omitted":"history_off"}})
}

fn strict_pi(backup: Value) -> Value {
    json!({"harnesses":{"pi":{"backup":backup,
        "sandbox":{"profile":{"head":"strict"}}, "inspect":false}}})
}

#[test]
fn transfer_reads_the_latest_user_observation_without_seeding_a_host_decision() {
    let f = Fixture::new();
    // A transfer with no host block must not save a policy decision for Pi.
    assert_eq!(
        f.call("no-block", "pi", "opencode").unwrap()["done"]["omitted"],
        Value::Null
    );
    f.rejected(strict_pi(json!({"enabled":true})));
    assert_eq!(
        f.call("rejected-unseen", "pi", "opencode").unwrap(),
        omission(false)
    );
    assert_eq!(
        f.call("unaffected", "opencode", "broca").unwrap()["done"]["omitted"],
        Value::Null
    );

    // No Pi session is connected, but an ordinary admission records its policy
    // decision. A rejected update only changes that decision if it carries off.
    f.settings(json!({})).unwrap();
    f.ctx
        .admit_local_history(Some(&Harness::Pi))
        .require_generation()
        .unwrap();
    f.rejected(strict_pi(json!({"enabled":true})));
    assert_eq!(
        f.call("rejected-seen", "opencode", "pi").unwrap()["done"]["omitted"],
        Value::Null
    );
    f.rejected(strict_pi(json!({"enabled":false})));
    assert_eq!(
        f.call("seen-readable-off", "opencode", "pi").unwrap(),
        omission(false)
    );

    f.settings(json!({"harnesses":{"pi":{"backup":{"enabled":true}}}}))
        .unwrap();
    assert_eq!(
        f.call("valid", "pi", "opencode").unwrap()["done"]["omitted"],
        Value::Null
    );
    for (i, backup) in [
        json!({"enabled":"yes"}),
        json!({"enabled":false,"max_depth":"bad"}),
    ]
    .into_iter()
    .enumerate()
    {
        f.settings(json!({"harnesses":{"pi":{"backup":backup}}}))
            .unwrap();
        assert_eq!(
            f.call(&format!("off-source-{i}"), "pi", "opencode")
                .unwrap(),
            omission(false)
        );
        assert_eq!(
            f.call(&format!("off-target-{i}"), "opencode", "pi")
                .unwrap(),
            omission(false)
        );
    }
}

#[test]
fn transfer_off_omits_before_target_inspection_and_replays_its_receipt() {
    let f = Fixture::new();
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    let source_before = session_bytes(&f.storage, "pi", "old-chat");
    f.edit(Harness::Runner, "new-chat", &file);
    let target_before = session_bytes(&f.storage, "runner", "new-chat");
    f.settings(json!({"harnesses":{"pi":{"backup":{"enabled":false}}}}))
        .unwrap();
    assert_eq!(f.call("copy", "pi", "broca").unwrap(), omission(false));
    assert_eq!(session_bytes(&f.storage, "pi", "old-chat"), source_before);
    assert_eq!(
        session_bytes(&f.storage, "runner", "new-chat"),
        target_before
    );
    let receipt_path = f.receipt();
    let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    let expected: Value = serde_json::from_str(include_str!("history-off-replay.json")).unwrap();
    assert_eq!(receipt["done"], expected["stored_done"]);
    assert_eq!(f.call("copy", "pi", "broca").unwrap(), expected["replay"]);
    assert_eq!(
        f.call("copy", "pi", "pi").unwrap_err().code,
        "request_key_conflict"
    );
    assert_eq!(
        f.send(
            Some(&prefrontal()),
            json!({"params":{"request_key":"copy"}})
        )
        .unwrap_err()
        .code,
        "invalid_params"
    );
    assert_eq!(
        f.send(Some(&Principal::Direct), request("copy", "pi", "broca"))
            .unwrap_err()
            .code,
        "not_allowed"
    );

    f.settings(json!({})).unwrap();
    assert_eq!(f.call("copy", "pi", "broca").unwrap(), omission(true));
    assert_eq!(
        f.call("copy", "pi", "pi").unwrap_err().code,
        "request_key_conflict"
    );
    assert_eq!(
        f.call("new", "pi", "broca").unwrap_err().code,
        "target_not_empty"
    );
    fs::remove_dir_all(
        f.storage
            .join("runner/backups")
            .join(hash_session("new-chat")),
    )
    .unwrap();
    assert_eq!(
        f.call("new", "pi", "broca").unwrap()["done"]["undo_entries"],
        1
    );
    f.computer_switch(false).unwrap();
    assert_eq!(
        f.call("new", "pi", "broca").unwrap()["done"],
        json!({"undo_files":1,"undo_entries":1,"checkpoints":0,"dropped":{},"already_done":true})
    );

    let expired = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 60 * 60);
    fs::OpenOptions::new()
        .write(true)
        .open(receipt_path)
        .unwrap()
        .set_modified(expired)
        .unwrap();
    assert_eq!(f.call("copy", "pi", "pi").unwrap(), omission(false));
}

#[test]
fn transfer_refuses_an_unreadable_boundary_only_when_both_hosts_are_on() {
    let f = Fixture::new();
    let bad_record = f.storage.join("history-boundary.json");
    fs::create_dir_all(&bad_record).unwrap();
    assert!(f.computer_switch(true).is_err());
    assert_eq!(
        f.call("copy", "pi", "broca").unwrap_err().code,
        "unavailable"
    );
    assert!(!f.storage.join("runner").exists());
    assert!(fs::read_dir(f.storage.join("copy-session-receipts"))
        .unwrap()
        .all(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|ext| ext != "json")));
    assert!(f
        .settings(json!({"harnesses":{"pi":{"backup":{"enabled":false}}}}))
        .is_err());
    assert_eq!(f.call("copy", "pi", "broca").unwrap(), omission(false));
    assert!(!f.storage.join("runner").exists());
}

#[test]
fn transfer_recovery_omits_when_a_host_is_off_or_the_generation_changed() {
    for (bound, change) in [
        (false, "host-off"),
        (true, "host-off"),
        (false, "off-on"),
        (true, "off-on"),
        (false, "failed-off-write"),
    ] {
        let f = Fixture::new();
        if bound {
            let mut config = f.ctx.config().as_ref().clone();
            config.project_root = Some(f.registry.project.clone());
            f.ctx.set_config(config);
        }
        let file = f.registry.project.join("inside.txt");
        f.edit(Harness::Pi, "old-chat", &file);
        f.checkpoints(Harness::Pi)
            .create_for_files("old-chat", "save", vec![file.clone()])
            .unwrap();
        let blocker = f.block_target_checkpoint();
        assert_eq!(
            f.call("pending", "pi", "broca").unwrap_err().code,
            "unavailable"
        );
        let published = f
            .undo(Harness::Runner)
            .try_history("new-chat", &file)
            .unwrap();
        assert_eq!(published.len(), 1);
        let receipt: Value = serde_json::from_slice(&fs::read(f.receipt()).unwrap()).unwrap();
        assert!(receipt["plan"].is_object());
        assert!(receipt["plan"].get("history_generation").is_none());
        fs::remove_file(&blocker).unwrap();
        let target_before = session_bytes(&f.storage, "runner", "new-chat");
        match change {
            "host-off" => f
                .settings(json!({"harnesses":{"pi":{"backup":{"enabled":false}}}}))
                .unwrap(),
            "off-on" => {
                f.computer_switch(false).unwrap();
                f.computer_switch(true).unwrap();
            }
            "failed-off-write" => {
                let error =
                    with_history_boundary_write_failure_for_test(|| f.computer_switch(false))
                        .unwrap_err();
                assert!(error
                    .to_string()
                    .contains("injected local history boundary write failure"));
                assert!(!f.storage.join("history-boundary.json").exists());
            }
            _ => unreachable!(),
        }
        assert_eq!(
            f.call("pending", "pi", "broca").unwrap(),
            omission(false),
            "{change}"
        );
        assert_eq!(
            session_bytes(&f.storage, "runner", "new-chat"),
            target_before
        );
        assert!(!blocker.exists());
        f.computer_switch(true).unwrap();
        assert_eq!(f.call("pending", "pi", "broca").unwrap(), omission(true));
        assert_eq!(
            f.call("new", "pi", "broca").unwrap_err().code,
            "target_not_empty"
        );
        let reopened = f.current_undo(Harness::Runner);
        assert_eq!(
            reopened.try_history("new-chat", &file).unwrap().len(),
            usize::from(change == "host-off")
        );
    }
}

#[test]
fn transfer_after_detached_enable_copies_current_undo_and_older_checkpoints() {
    let f = Fixture::new();
    let mut config = f.ctx.config().as_ref().clone();
    config.project_root = Some(f.registry.project.clone());
    f.ctx.set_config(config.clone());
    let file = f.registry.project.join("inside.txt");
    f.edit(Harness::Pi, "old-chat", &file);
    f.checkpoints(Harness::Pi)
        .create_for_files("old-chat", "older", vec![file.clone()])
        .unwrap();
    f.computer_switch(false).unwrap();
    assert_eq!(f.call("off", "pi", "broca").unwrap(), omission(false));
    config.project_root = None;
    f.ctx.set_config(config);
    f.computer_switch(true).unwrap();

    let mut source = f.current_undo(Harness::Pi);
    fs::write(&file, b"new undo baseline").unwrap();
    assert!(source
        .snapshot_with_op("old-chat", &file, "edit", Some("new-edit"))
        .unwrap()
        .is_some());
    fs::write(&file, b"new current").unwrap();
    source.record_post_mutation_states();
    assert_eq!(
        f.call("new", "pi", "broca").unwrap()["done"],
        json!({"undo_files":1,"undo_entries":1,"checkpoints":1,"dropped":{},"already_done":false})
    );
    let mut reopened = f.current_undo(Harness::Runner);
    assert_eq!(reopened.try_history("new-chat", &file).unwrap().len(), 1);
    reopened.restore_latest("new-chat", &file).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new undo baseline");
    fs::write(&file, b"new current").unwrap();
    f.checkpoints(Harness::Runner)
        .restore("new-chat", "older")
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"current");
}
