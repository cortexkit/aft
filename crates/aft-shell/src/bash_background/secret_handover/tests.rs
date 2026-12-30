use super::*;
use crate::bash_background::persistence::{create_task_layout, PersistedTask};
use crate::bash_background::secret_restart::Helpers;

fn scope(name: &str) -> ScopeStamp {
    serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "aft"},
        "ref": name, "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap()
}

fn setup(storage: &Path) -> (ResolvedTask, PersistedTask, Policy) {
    let session = "my-session";
    let task = create_task_layout(storage, session, "bash-1010101010101010").unwrap();
    let mut metadata = PersistedTask::starting(
        task.paths.task_id.clone(),
        session.into(),
        "true".into(),
        storage.to_owned(),
        Some(storage.to_owned()),
        None,
        false,
        false,
    );
    let policy = Policy {
        authorization: scope("my-chat"),
        lifetime: scope("my-worker"),
        labels: vec!["saved-key".into()],
        forbidden_loopback_ports: vec![1234],
        consent_context: Some((storage.to_owned(), session.into())),
        bundle: storage.join("secret-trust.pem"),
        local: None,
    };
    metadata.scope = Some(policy.lifetime.clone());
    metadata.secret_helpers = Some(Helpers::SavedKeys);
    metadata.sandbox_temp_dir = Some(storage.to_owned());
    metadata.secret_continuity = Some(policy.authority());
    (task, metadata, policy)
}

#[test]
fn sign_in_record_does_not_choose_task_authority_or_paths() {
    let storage = tempfile::tempdir().unwrap();
    let (task, metadata, policy) = setup(storage.path());
    assert!(policy.matches_task(&metadata, &task));
    let changes: &[fn(&mut Policy)] = &[
        |policy| policy.authorization = scope("another-chat"),
        |policy| policy.lifetime = scope("another-worker"),
        |policy| policy.labels.push("another-key".into()),
        |policy| policy.forbidden_loopback_ports.clear(),
        |policy| policy.bundle.set_file_name("another-file"),
        |policy| policy.consent_context.as_mut().unwrap().1 = "another-session".into(),
        |policy| {
            policy
                .consent_context
                .as_mut()
                .unwrap()
                .0
                .push("another-project")
        },
    ];
    for (index, change) in changes.iter().enumerate() {
        let mut changed = policy.clone();
        change(&mut changed);
        assert!(
            !changed.matches_task(&metadata, &task),
            "policy edit {index} was accepted"
        );
    }
}

#[test]
fn sign_in_record_rejects_old_new_oversized_and_wrong_generation_records() {
    let storage = tempfile::tempdir().unwrap();
    let (task, _, policy) = setup(storage.path());
    prepare_root(storage.path()).unwrap();
    let dir = private_dir(storage.path(), &task, true).unwrap();
    let leader = ProcessIdentity {
        pid: 37,
        start_time: 41,
    };
    let mut owner = Owner {
        v: VERSION,
        cookie: [42; 32],
        reader_pid: 43,
        reader_start: 47,
        leader_pid: leader.pid,
        leader_start: leader.start_time,
        address_id: None,
        policy,
    };
    for version in [VERSION - 1, VERSION + 1, VERSION] {
        owner.v = version;
        write_new(&dir, OWNER, &serde_json::to_vec(&owner).unwrap()).unwrap();
        assert_eq!(read_owner(&dir, leader).is_ok(), version == VERSION);
        let wrong = ProcessIdentity {
            start_time: leader.start_time + 1,
            ..leader
        };
        assert!(read_owner(&dir, wrong).is_err());
        dir.remove_file(OsStr::new(OWNER)).unwrap();
    }
    dir.open_new_file(OsStr::new(OWNER))
        .unwrap()
        .set_len(MAX_RECORD_BYTES as u64 + 1)
        .unwrap();
    assert_eq!(
        read_owner(&dir, leader).err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
}
