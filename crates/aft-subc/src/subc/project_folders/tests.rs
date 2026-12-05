use super::*;

fn record(root: &Path, state: &str) -> Value {
    json!({"root": root, "remotes": [], "identity": "bound", "incarnation": null,
        "registrationEpoch": null, "approval": {"state": state, "journalSeq": null},
        "rootKey": {"kind": "label", "rootKey": "source"}})
}

fn catalog(roots: &[&Path], records: &[Value], generation: u64) -> EnumerateReply {
    serde_json::from_value(json!({"workspaces": [], "generation": generation,
        "incarnation": "fixture", "projects": [{"projectId": "project-one", "name": "Project",
        "roots": roots, "implicit": false, "refKind": "local", "rootRecords": records}]}))
    .unwrap()
}

#[test]
fn approved_records_only_and_no_home_or_volume_root() {
    let tmp = tempfile::tempdir().unwrap();
    let make = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap().into_path_buf()
    };
    let approved = make("approved");
    let unapproved = make("unapproved");
    let missing_record = make("missing-record");
    let home = make("home");
    let volume = ProjectRootId::from_path(approved.ancestors().last().unwrap())
        .unwrap()
        .into_path_buf();
    let roots = [&*approved, &*unapproved, &*missing_record, &*home, &*volume];
    let reply = catalog(
        &roots,
        &[
            record(&approved, "approved"),
            record(&unapproved, "unapproved"),
            record(&home, "approved"),
            record(&volume, "approved"),
        ],
        1,
    );
    assert_eq!(
        approved_paths(&reply, "project-one", Some(&home), Some(&home)),
        HashSet::from([ProjectRootId::from_path(&approved).unwrap()])
    );
    assert!(approved_paths(&reply, "someone-else", Some(&home), Some(&home)).is_empty());
}

#[test]
fn worker_stamp_is_not_a_project_index_holder() {
    let make = |kind| {
        let mut stamp = subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Direct,
            "scope",
            1,
            kind,
        );
        stamp.project_id = Some("project-one".into());
        stamp
    };
    assert_eq!(project_id(&make(ScopeKind::Head)), Some("project-one"));
    assert_eq!(project_id(&make(ScopeKind::Worker)), None);
}
