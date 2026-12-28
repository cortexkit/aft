use super::*;

fn remote_grant(mode: remote_grant_rows::Mode, label: &str) -> remote_grant_rows::Row {
    remote_grant_rows::Row {
        id: format!("aftrg_example_{}", mode.as_str()),
        caller_id: "agent-a".into(),
        folder: "/Users/example/garden".into(),
        mode,
        label: label.into(),
        granted_at_ms: 1_000_000,
        card_ref: "acc_remote".into(),
    }
}

fn scope() -> ScopeKey {
    ScopeKey {
        owner: r#"{"kind":"reserved","module_id":"prefrontal"}"#.into(),
        scope_ref: "scope:head-example".into(),
        epoch: 1,
    }
}

fn program_grant(programs: Vec<PathBuf>, worktrees: Vec<PathBuf>) -> program_grants::Row {
    program_grants::Row {
        id: if worktrees.is_empty() {
            "aftg_programs"
        } else {
            "aftg_programs_and_checkouts"
        }
        .into(),
        project_root: "/Users/example/garden".into(),
        project_id: None,
        worktrees,
        programs,
        granted_at_ms: 1_000_000,
        card_ref: "acc_programs".into(),
        scope: scope(),
        holder: GrantHolder::Agent {
            agent_id: Some("agent-a".into()),
        },
    }
}

#[test]
fn permissions_words_keep_unknown_remote_names_intact_and_show_the_saved_mode() {
    use remote_grant_rows::Mode;
    for label in [
        "Remote folder access",
        "Cedar on on Studio",
        "Cedar on ",
        " on Studio",
    ] {
        for (mode, suffix) in [
            (Mode::Read, "read only"),
            (Mode::ReadWrite, "read and change"),
        ] {
            let row = remote_row_json(remote_grant(mode, label), &[]);
            assert_eq!(row["scope_label"], format!("{label}, {suffix}"));
            assert_eq!(row["scope"], mode.as_str());
            assert!(row.get("words").is_none());
        }
    }
}

#[test]
fn permissions_words_never_shorten_programs_or_checkouts_to_fit() {
    let short: Vec<_> = (0..=cortexkit_causes::MAX_NAMES)
        .map(|i| PathBuf::from(format!("/example/path-{i}")))
        .collect();
    let long: Vec<_> = (0..3)
        .map(|i| PathBuf::from(format!("/example/{}-{i}", "é".repeat(180))))
        .collect();
    let tool = vec![PathBuf::from("/example/tool")];
    for (programs, checkouts, english) in [
        (&short, &vec![], "Can run outside the sandbox: "),
        (
            &tool,
            &short,
            "Can run outside the sandbox: /example/tool. Also in these checkouts: ",
        ),
        (&long, &vec![], "Can run outside the sandbox: "),
    ] {
        let row = program_row_json(program_grant(programs.clone(), checkouts.clone()));
        let paths = if checkouts.is_empty() {
            programs
        } else {
            checkouts
        };
        let (last, first) = paths.split_last().unwrap();
        let mut expected = english.to_owned();
        for (i, path) in first.iter().enumerate() {
            if i > 0 {
                expected.push_str(", ");
            }
            expected.push_str(path.to_str().unwrap());
        }
        expected.push_str(" and ");
        expected.push_str(last.to_str().unwrap());
        assert_eq!(row["scope_label"], expected);
        assert!(row.get("words").is_none());
    }
}

#[test]
fn permissions_words_list_budget_omits_all_words_without_changing_rows() {
    use remote_grant_rows::{save, Key, Mode};
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let key = |project: &str| Key {
        pairing_id: "pair-a".into(),
        caller_id: "agent-a".into(),
        project_id: project.into(),
        root_kind: "label",
        root_key: "example".into(),
    };
    let folder = "/Users/example/garden";
    let id = save(
        &conn,
        &key("garden"),
        folder,
        Mode::Read,
        "Cedar on Studio",
        "card",
    )
    .unwrap();
    save(
        &conn,
        &key("orchard"),
        folder,
        Mode::ReadWrite,
        "Cedar on Studio",
        "card",
    )
    .unwrap();

    let mut expected = list(&conn, None, &[]).unwrap();
    assert!(remote_grant_rows::list(&conn, None)
        .unwrap()
        .iter()
        .all(|row| row.label == "Cedar on Studio"));
    let size = serde_json::to_vec(&expected).unwrap().len();
    let rows = expected["grants"].as_array_mut().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.get("words").is_some()));
    let mut card = format!("card{}", "x".repeat(1024 * 1024 - size));
    let set_card = |card: &str| {
        conn.execute(
            "UPDATE remote_folder_grants SET card_ref=?1 WHERE id=?2",
            rusqlite::params![card, id],
        )
        .unwrap();
    };
    set_card(&card);
    rows.iter_mut().find(|row| row["id"] == id).unwrap()["card_ref"] = json!(card);
    assert_eq!(list(&conn, None, &[]).unwrap(), expected);

    card.push('x');
    set_card(&card);
    for row in expected["grants"].as_array_mut().unwrap() {
        if row["id"] == id {
            row["card_ref"] = json!(card);
        }
        row.as_object_mut().unwrap().remove("words").unwrap();
    }
    assert_eq!(list(&conn, None, &[]).unwrap(), expected);
}

#[cfg(unix)]
mod samples {
    use super::*;
    use crate::db::access_grant_rows::GrantSource;
    use std::collections::BTreeSet;

    const ENGLISH: &str = include_str!("../../../../test-vectors/aft-permission-words-v1/en.ftl");

    fn sample_rows() -> Vec<Value> {
        let mut rows = Vec::new();
        for (id, path, kind, operation, worker) in [
            (
                "aftg_read_tree",
                "/Users/example/garden",
                GrantKind::Subtree,
                AccessOperation::Read,
                false,
            ),
            (
                "aftg_write_tree",
                "/Users/example/garden",
                GrantKind::Subtree,
                AccessOperation::Write,
                false,
            ),
            (
                "aftg_read_file",
                "/Users/example/garden/seed.txt",
                GrantKind::File,
                AccessOperation::Read,
                true,
            ),
            (
                "aftg_write_file",
                "/Users/example/garden/seed.txt",
                GrantKind::File,
                AccessOperation::Write,
                true,
            ),
        ] {
            let mut scope = scope();
            let agent_id = Some("agent-a".into());
            let holder = if worker {
                scope.scope_ref = "scope:worker-example".into();
                GrantHolder::Worker {
                    agent_id,
                    scope_ref: scope.scope_ref.clone(),
                }
            } else {
                GrantHolder::Agent { agent_id }
            };
            rows.push(row_json(
                &GrantRow {
                    grant_id: id.into(),
                    scope,
                    holder,
                    path: path.into(),
                    kind,
                    operation,
                    granted_at_ms: 1_000_000,
                    card_ref: Some("acc_files".into()),
                    source: Some(GrantSource::Person),
                },
                &[],
            ));
        }
        for (mode, label) in [
            (remote_grant_rows::Mode::Read, "agent-a on Studio"),
            (remote_grant_rows::Mode::ReadWrite, "Cedar on Studio"),
        ] {
            rows.push(remote_row_json(remote_grant(mode, label), &[]));
        }
        for (programs, checkouts) in [
            (
                vec!["/opt/bin/plant".into(), "/opt/bin/water".into()],
                vec![],
            ),
            (
                vec![
                    "/opt/bin/plant".into(),
                    "/opt/bin/water".into(),
                    "/opt/bin/prune".into(),
                ],
                vec![
                    "/Users/example/garden-spring".into(),
                    "/Users/example/garden-summer".into(),
                ],
            ),
        ] {
            rows.push(program_row_json(program_grant(programs, checkouts)));
        }
        rows
    }

    fn fixture() -> PathBuf {
        crate::test_support::manifest_dir()
            .join("../../test-vectors/aft-permission-words-v1/rows.json")
    }

    fn sample_json(rows: &[Value]) -> String {
        let mut sample = json!({"grants": rows});
        sample.sort_all_objects();
        serde_json::to_string_pretty(&sample).unwrap() + "\n"
    }

    #[test]
    #[ignore = "regenerates the committed permission row samples"]
    fn permissions_words_regenerate_samples() {
        std::fs::write(fixture(), sample_json(&sample_rows())).unwrap();
    }

    #[test]
    fn permissions_words_round_trip_in_english_and_match_samples() {
        let rows = sample_rows();
        let expected_codes: BTreeSet<_> = card_words::definitions()
            .map(|definition| definition.code)
            .filter(|code| code.starts_with("permission_row_"))
            .collect();
        let mut covered = BTreeSet::new();
        for row in &rows {
            let words = row["words"].as_object().expect("row has complete words");
            assert_eq!(words.len(), 2);
            assert_eq!(words["subject_label"], "as_written");
            for field in ["subject_label", "scope_label"] {
                card_words::tests::check_text_with_english(&row[field], &words[field], ENGLISH);
            }
            assert!(covered.insert(words["scope_label"]["code"].as_str().unwrap().to_owned()));
            if row["holder"]["kind"] == "agent" && row["card_ref"] == "acc_remote" {
                assert_eq!(
                    words["scope_label"]["values"]["agent"]["id"],
                    row["agent_id"]
                );
            }
        }
        assert_eq!(covered, expected_codes);
        assert_eq!(
            std::fs::read_to_string(fixture()).unwrap(),
            sample_json(&rows)
        );
    }
}
