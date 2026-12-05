use super::*;

fn row(id: usize) -> Row {
    Row {
        task_id: format!("bash-{id:016x}"),
        revision: 1,
        holder: Holder {
            kind: "agent".into(),
            agent_id: Some("alf".into()),
            scope_ref: None,
            execution_id: None,
            harness: None,
        },
        session: None,
        call_id: None,
        title: None,
        command: "true".into(),
        command_truncated: None,
        cwd: "/work".into(),
        kind: "background".into(),
        remote: None,
        state: "running".into(),
        started_at_ms: id as u64,
        last_output_at_ms: None,
        ended_at_ms: None,
        output_bytes: Offsets::default(),
        exit: None,
        end_reason: None,
    }
}

#[test]
fn shells_v1_filter_holder_and_retention_contract() {
    let mut agent = row(1);
    let mut worker = row(2);
    worker.holder.kind = "worker".into();
    let mut unknown = row(3);
    unknown.holder.kind = "unattributed".into();
    unknown.holder.agent_id = None;
    let filter = Filter {
        agent_ids: Some(vec!["alf".into()]),
        ..Default::default()
    };
    assert_eq!(
        matching_rows([&agent, &worker, &unknown].into_iter(), &filter, None).len(),
        1
    );
    let with_workers = Filter {
        include_workers: Some(true),
        ..filter.clone()
    };
    assert_eq!(
        matching_rows([&agent, &worker, &unknown].into_iter(), &with_workers, None).len(),
        2
    );
    assert_eq!(
        matching_rows(
            [&agent, &worker, &unknown].into_iter(),
            &Filter::default(),
            None
        )
        .len(),
        3
    );
    agent.state = "ended".into();
    agent.ended_at_ms = Some(100);
    assert!(retained(&agent, 100 + RETENTION_MS - 1));
    assert!(!retained(&agent, 100 + RETENTION_MS));
}

#[test]
fn shells_v1_watch_split_resync_upsert_end_remove_and_cursor_resume() {
    let mut state = State::new("epoch".into());
    let status = state.status.clone();
    state.replace((0..51).map(row).collect(), status.clone());
    let filter = Filter::default();
    let frames = state.resync(&filter, false, "initial");
    assert_eq!(frames.len(), 2);
    assert!(
        matches!(&frames[0], WatchFrame::Resync { part:0, final_part:false, rows, cursor:None, .. } if rows.len()==50)
    );
    assert!(
        matches!(&frames[1], WatchFrame::Resync { part:1, final_part:true, rows, cursor:Some(_), .. } if rows.len()==1)
    );
    let cursor = state.cursor(&filter, false, state.sequence);
    let position = state.position(&filter, false, &cursor).unwrap();
    let mut rows: Vec<_> = state.rows.values().cloned().collect();
    rows.push(row(51));
    state.replace(rows.clone(), status.clone());
    let new = rows.last_mut().unwrap();
    new.revision = 2;
    new.state = "ended".into();
    new.ended_at_ms = Some(100);
    new.end_reason = Some("exited".into());
    state.replace(rows, status);
    state.expire(100 + RETENTION_MS);
    let events = state.replay(&filter, false, position).unwrap();
    assert!(matches!(&events[0], WatchFrame::Upsert { row, .. } if row.revision==1));
    assert!(matches!(&events[1], WatchFrame::Upsert { row, .. } if row.state=="ended"));
    assert!(
        matches!(&events[2], WatchFrame::Remove { task_id, .. } if task_id=="bash-0000000000000033")
    );
    assert!(state
        .replay(&filter, false, state.sequence)
        .unwrap()
        .is_empty());
}

#[test]
fn shells_v1_watch_lagged_resync_and_expired_or_wrong_filter_cursor_gap() {
    let mut state = State::new("epoch".into());
    let filter = Filter::default();
    let old = state.cursor(&filter, false, 0);
    for i in 0..HISTORY + 1 {
        state.push(Change::Remove(row(i)));
    }
    assert!(state.position(&filter, false, &old).is_none());
    assert!(state.replay(&filter, false, 0).is_none());
    assert!(
        matches!(&state.resync(&filter, false, "lagged")[0], WatchFrame::Resync { reason, .. } if reason=="lagged")
    );
    let current = state.cursor(&filter, false, state.sequence);
    assert!(state
        .position(
            &Filter {
                agent_ids: Some(vec!["alf".into()]),
                ..Default::default()
            },
            false,
            &current
        )
        .is_none());
}
