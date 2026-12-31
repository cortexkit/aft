use super::*;
use aft::bash_background::registry::{with_supervisor_for_test, SavedDoorGrants};
use aft::config::SandboxEscape;
use aft::db::{self, DbMutex};
use aft::local_secret::program_door::decision::{
    BashCardFields, CallKey, Card, CardAnswer, Classification, ClassificationResult, DecisionStep,
    Execution, NegativeAnswer, Resolution,
};
use aft::local_secret::program_door::queue;
use aft::local_secret::program_door::results::{
    read_results, OnceReport, ResultSlot, StartOutcome, StartResult, Visibility,
};
use aft_base::project_permission::ProjectLookup;
use std::collections::HashMap;

struct State {
    db: Arc<DbMutex>,
    seen: Mutex<Vec<String>>,
    revokes: Arc<aft_engine::late_result_bus::grant_revokes::Gate>,
}

/// Saved approvals and the tasks' rows share one database, as in AFT itself.
fn shared_database(fixture: &Fixture, name: &str) -> Arc<DbMutex> {
    let db = Arc::new(DbMutex::new(db::open(&fixture.storage.join(name)).unwrap()));
    fixture.ctx.bash_background().set_db_pool(db.clone());
    db
}

impl State {
    fn new(fixture: &Fixture) -> Arc<Self> {
        Arc::new(Self {
            db: shared_database(fixture, "door-grants.db"),
            seen: Mutex::default(),
            revokes: Arc::default(),
        })
    }

    fn take_seen(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

fn decision(
    f: &Fixture,
    state: Arc<State>,
    escape: SandboxEscape,
    env: HashMap<String, String>,
    answer: impl Fn(&Card) -> CardAnswer + Send + Sync + 'static,
) -> Decision {
    let registry = f.ctx.bash_background().clone();
    let supervisor = f.binary.clone();
    let project_root = f.project.clone();
    let home = f._root.path().join("fake-home");
    let closed = f._root.path().join("closed");
    let policies = f.ctx.config().sandbox.programs.clone();
    let environment = door::EnvironmentSources::from_settings(
        std::ffi::OsStr::new("/usr/bin:/bin"),
        &HashMap::new(),
        env.into_iter()
            .map(|(name, value)| (name.into(), Some(value.into())))
            .collect(),
    );
    let project = ProjectLookup::Resolved {
        id: None,
        worktree_of: None,
        index: Default::default(),
    };
    let floor: Vec<_> = aft_db::login_files::closed_to_escapes(&home, |_| None).collect();
    let command = Arc::new((
        registry,
        supervisor,
        project_root,
        home,
        closed,
        policies,
        environment,
        project,
        floor,
        answer,
    ));
    let remembered = Arc::new(tokio::sync::Mutex::new(
        HashMap::<CallKey, NegativeAnswer>::new(),
    ));
    let omitted = Arc::new(door::OmittedNames::default());
    Arc::new(move |start, mut connection| {
        let command = command.clone();
        let state = state.clone();
        let remembered = remembered.clone();
        let omitted = omitted.clone();
        Box::pin(async move {
            let (registry, supervisor, root, home, closed, policies, env, project, floor, answer) =
                &*command;
            let task_id = start.target.as_ref().unwrap().task_id.clone();
            let classification = Classification {
                environment: env,
                policies,
                home,
                closed_to_escapes: floor,
                sandbox_closes: &|path| path == closed,
            };
            let candidate = match classification.classify(start) {
                ClassificationResult::Reply(reply) => {
                    return door::send_reply(&mut connection, &reply).await
                }
                ClassificationResult::Question(candidate) => candidate,
            };
            let mut queue_front = remembered.lock().await;
            let key = candidate.key().clone();
            let task = registry
                .test_task(&task_id)
                .expect("command task registered");
            let resolution = with_supervisor_for_test(supervisor.clone(), || {
                let execution = Execution {
                    registry,
                    task: &task,
                    grants: Some(SavedDoorGrants {
                        db: &state.db,
                        revoke_gate: &state.revokes,
                        project_root: root,
                        project,
                    }),
                    omitted: &omitted,
                    connection: &connection,
                    escape,
                };
                let fields = BashCardFields {
                    shell: Path::new("/bin/bash"),
                    level: SandboxMode::Strict,
                    background: true,
                    description: None,
                };
                match candidate.decide(&execution, fields, queue_front.get(&key).copied()) {
                    DecisionStep::Resolved(resolution) => resolution,
                    DecisionStep::Card(pending) => {
                        state
                            .seen
                            .lock()
                            .unwrap()
                            .push(pending.card.command.clone());
                        let reply = answer(&pending.card);
                        pending.settle(&execution, reply)
                    }
                }
            });
            match resolution {
                Resolution::Reply {
                    reply, remember, ..
                } => {
                    if let Some(negative) = remember {
                        queue_front.insert(key, negative);
                    }
                    door::send_reply(&mut connection, &reply).await
                }
                Resolution::HandedOff => Ok(()),
            }
        })
    })
}

fn run(f: &Fixture, handler: Decision, script: &str, env: HashMap<String, String>) -> String {
    let (id, _) = f.launch_with_env(script, Some(handler), env);
    f.finish(&id)
}

fn fixture() -> Fixture {
    let f = Fixture::new();
    f.ctx
        .update_config(|cfg| cfg.sandbox.profile.head = SandboxMode::Strict);
    f
}

fn once(_: &Card) -> CardAnswer {
    CardAnswer::RunOnce {
        elicitation_id: "el_once".into(),
        report: None,
    }
}

pub(super) fn approve_once(f: &Fixture) -> Decision {
    decision(f, State::new(f), SandboxEscape::Allow, HashMap::new(), once)
}

type Question = (Card, tokio::sync::oneshot::Sender<CardAnswer>);

pub(super) fn queued_decision(
    f: &Fixture,
    env: &HashMap<String, String>,
) -> (
    Decision,
    std::sync::mpsc::Receiver<Question>,
    std::sync::mpsc::Receiver<()>,
) {
    let (questions, pending) = std::sync::mpsc::channel::<Question>();
    let (received, arrivals) = std::sync::mpsc::channel();
    let revoke_gate = Arc::new(aft_engine::late_result_bus::grant_revokes::Gate::default());
    let reader = revoke_gate.start_for_test();
    revoke_gate.drain_for_test();
    let ask: queue::Ask = Arc::new(move |card, mut slot| {
        let questions = questions.clone();
        Box::pin(async move {
            assert!(slot.filed());
            let (send, receive) = tokio::sync::oneshot::channel();
            questions.send((card, send)).unwrap();
            receive.await.unwrap_or(CardAnswer::Unavailable)
        })
    });
    let closed = f._root.path().join("closed").canonicalize().unwrap();
    let inputs = queue::Inputs {
        environment: door::EnvironmentSources::from_settings(
            std::ffi::OsStr::new("/usr/bin:/bin"),
            &HashMap::new(),
            env.iter()
                .map(|(k, v)| (k.into(), Some(v.into())))
                .collect(),
        ),
        policies: f.ctx.config().sandbox.programs.clone(),
        home: f._root.path().join("fake-home"),
        closed_to_escapes: Vec::new(),
        sandbox_closes: Arc::new(move |path| path.canonicalize().is_ok_and(|path| path == closed)),
        grants: Some(Arc::new(queue::GrantContext {
            db: shared_database(f, "queue-grants.db"),
            revoke_gate,
            project_root: f.project.clone(),
            project: ProjectLookup::Resolved {
                id: None,
                worktree_of: None,
                index: Default::default(),
            },
        })),
        escape: SandboxEscape::Ask,
        shell: "/bin/bash".into(),
        level: SandboxMode::Strict,
        background: true,
        description: None,
        test_supervisor: Some(f.binary.clone()),
    };
    let decision = queue::decision(f.ctx.bash_background(), inputs, ask);
    let observe: Decision = Arc::new(move |start, connection| {
        let _keep_reader = &reader;
        let _ = received.send(());
        decision(start, connection)
    });
    (observe, pending, arrivals)
}

#[test]
fn native_program_door_queue_always_starts_eight_clients_with_one_card() {
    skip_if_landlock_absent!();
    let f = fixture();
    let closed = shell_path(&f._root.path().join("closed"));
    f.executable(
        "added-cli",
        &format!(
            "/bin/cat {closed} && printf ':outside\\n'; while [ ! -e go ]; do /bin/sleep .02; done"
        ),
    );
    let (decision, pending, arrivals) = queued_decision(&f, &HashMap::new());
    let (id, _) = f.launch(
        "for i in 1 2 3 4 5 6 7 8; do added-cli deploy </dev/null & done; wait",
        Some(decision),
    );
    for _ in 0..8 {
        arrivals.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let (card, answer) = pending.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(card.command, "added-cli deploy");
    assert!(card.always.is_some());
    assert_eq!(
        f.ctx
            .bash_background()
            .program_door_wait(&id, SESSION)
            .unwrap()
            .line,
        "Waiting for the person to allow `added-cli deploy`."
    );
    assert!(pending.try_recv().is_err());
    answer
        .send(CardAnswer::Always {
            elicitation_id: "el_eight".into(),
            include_worktrees: false,
        })
        .ok()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_results(&f.storage, &id).len() != 8 {
        assert!(
            Instant::now() < deadline,
            "eight starts did not return launch evidence"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(f.project.join("go"), "").unwrap();
    let output = f.finish(&id);
    assert_eq!(output.matches(":outside").count(), 8, "{output}");
    assert_eq!(output.matches("login fixture").count(), 8, "{output}");
    assert!(pending.try_recv().is_err());
    let recovered = aft::bash_background::BgTaskRegistry::default();
    let task = recovered
        .terminal_status_from_disk(&id, SESSION, Some(&f.project), &f.storage)
        .unwrap()
        .0;
    let reply = aft_tools::commands::bash_orchestrate::foreground_result_response("eight", task);
    assert_eq!(
        reply.data["output"]
            .as_str()
            .unwrap()
            .matches("Ran outside the sandbox: `added-cli deploy`.")
            .count(),
        1,
        "eight equal calls are named once"
    );
}

#[test]
fn native_program_door_queue_reports_each_run_once_before_the_program_exits() {
    skip_if_landlock_absent!();
    let f = fixture();
    f.executable("added-cli", "printf 'outside:%s\\n' \"$1\"; exit 23");
    let (decision, pending, _) = queued_decision(&f, &HashMap::new());
    let (id, _) = f.launch(
        "added-cli one; added-cli two; added-cli three; true",
        Some(decision),
    );
    let (reports, outcomes) = std::sync::mpsc::channel();
    for (argument, replaced) in [("one", false), ("two", true), ("three", false)] {
        let (card, answer) = pending.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(card.command, format!("added-cli {argument}"));
        if replaced {
            f.executable("added-cli", "printf 'new-outside:%s\\n' \"$1\"; while [ ! -e go ]; do /bin/sleep .02; done; exit 31");
        }
        let reports = reports.clone();
        answer
            .send(CardAnswer::RunOnce {
                elicitation_id: format!("el_{argument}"),
                report: Some(OnceReport::new(move |outcome| {
                    reports.send((argument, outcome)).unwrap()
                })),
            })
            .ok()
            .unwrap();
    }
    drop(reports);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut third = loop {
        if let Some(result) = read_results(&f.storage, &id)
            .into_iter()
            .find(|r| r.shown_call == "added-cli three")
        {
            break result;
        }
        assert!(
            Instant::now() < deadline,
            "third supervisor didn't publish a result"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    // The last program is still gated. An altered disk result cannot change
    // the launch receipt that AFT reads from the supervisor's private socket.
    third.outcome = StartOutcome::ApprovedNotExecuted;
    fs::write(
        f.storage
            .join("door-results")
            .join(&id)
            .join(&third.start_id),
        serde_json::to_vec(&third).unwrap(),
    )
    .unwrap();
    let mut seen: Vec<_> = (0..3)
        .map(|_| outcomes.recv_timeout(Duration::from_secs(5)).unwrap())
        .collect();
    seen.sort_unstable_by_key(|(name, _)| *name);
    assert_eq!(
        seen,
        [
            ("one", StartOutcome::Executed),
            ("three", StartOutcome::Executed),
            ("two", StartOutcome::ApprovedNotExecuted),
        ]
    );
    fs::write(f.project.join("go"), "").unwrap();
    let output = f.finish(&id);
    assert!(
        output.contains("outside:one") && output.contains("new-outside:three"),
        "{output}"
    );
    assert!(!output.contains("outside:two"), "{output}");
    assert!(matches!(
        outcomes.recv_timeout(Duration::from_secs(1)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    assert_eq!(read_results(&f.storage, &id).len(), 3);
    let snapshot = f
        .ctx
        .bash_background()
        .status(&id, SESSION, Some(&f.project), Some(&f.storage), 16384)
        .unwrap();
    let note = snapshot.program_door_result_note.unwrap();
    assert!(
        note.contains("Ran outside the sandbox: `added-cli three`."),
        "{note}"
    );
}

#[test]
fn native_program_door_results_follow_the_backend_fence_with_and_without_a_door() {
    skip_if_landlock_absent!();
    let f = fixture();
    f.executable("added-cli", "printf 'outside ran\\n'");
    let task = "bash-0123456789abcdef";
    let start = "0123456789abcdef";
    ResultSlot::new(&f.storage, task, start, Visibility::OutsideSandbox)
        .unwrap()
        .write("added-cli old", StartOutcome::Executed)
        .unwrap();
    let dir = f
        .storage
        .canonicalize()
        .unwrap()
        .join("door-results")
        .join(task);
    let symlink = f.project.join("result-link");
    std::os::unix::fs::symlink(&dir, &symlink).unwrap();
    fs::write(f.project.join("replacement"), "not a result").unwrap();
    let dirs = [shell_path(&dir), shell_path(&symlink)];
    #[cfg(target_os = "linux")]
    let dirs = [
        dirs[0].clone(),
        dirs[1].clone(),
        format!("/proc/self/root{}", dirs[0]),
    ];
    #[cfg(target_os = "linux")]
    let direct_landlock = {
        let output = Command::new(&f.binary)
            .args(["sandbox-launch", "--support"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let support: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        support["backend"] == "landlock"
    };
    #[cfg(not(target_os = "linux"))]
    let direct_landlock = false;
    let original = fs::read(dir.join(start)).unwrap();
    for level in [
        SandboxMode::Credentials,
        SandboxMode::Standard,
        SandboxMode::Strict,
    ] {
        // Without bubblewrap, the two permissive Landlock profiles give broad
        // writes. Both still deny reading these results.
        let writable = usize::from(direct_landlock && level != SandboxMode::Strict);
        let probe = format!(
        "i=0; for dir in {}; do \
          if /bin/cat \"$dir/{start}\" >/dev/null 2>&1; then exit 31; fi; \
          i=$((i + 1)); if [ {writable} -eq 1 ] && [ \"$i\" -ne 1 ]; then continue; fi; \
          r=0; (printf modified >> \"$dir/{start}\") 2>/dev/null && r=1; [ \"$r\" -eq {writable} ] || exit 32; \
          r=0; (printf new > \"$dir/new\") 2>/dev/null && r=1; [ \"$r\" -eq {writable} ] || exit 33; \
          /bin/cp replacement probe-copy || exit 35; \
          r=0; /bin/mv -f probe-copy \"$dir/{start}\" 2>/dev/null && r=1; [ \"$r\" -eq {writable} ] || exit 34; \
          r=0; /bin/rm \"$dir/{start}\" 2>/dev/null && r=1; [ \"$r\" -eq {writable} ] || exit 36; \
        done; printf 'result fence checked\\n'",
        dirs.join(" ")
        );
        f.ctx.update_config(|cfg| cfg.sandbox.profile.head = level);
        let (id, _) = f.launch(&probe, None);
        assert!(f.finish(&id).contains("result fence checked"), "{level:?}");
        fs::write(dir.join(start), &original).unwrap();
        let state = State::new(&f);
        let handler = decision(&f, state, SandboxEscape::Allow, Default::default(), |_| {
            panic!("allow filed a card")
        });
        let (id, _) = f.launch(&format!("added-cli probe && {{ {probe}; }}"), Some(handler));
        assert!(f.finish(&id).contains("result fence checked"), "{level:?}");
        let results = read_results(&f.storage, &id);
        assert_eq!(results.len(), 1, "{level:?}");
        assert_eq!(results[0].outcome, StartOutcome::Executed);
        fs::write(dir.join(start), &original).unwrap();
    }
    assert_eq!(
        read_results(&f.storage, task)[0].shown_call,
        "added-cli old"
    );
    if direct_landlock {
        check_landlock_result_recovery(&f);
    }
}

fn check_landlock_result_recovery(f: &Fixture) {
    use bash_background::persistence::{allocate_task_layout, write_task_at, PersistedTask};
    let task = allocate_task_layout(&f.storage, SESSION).unwrap();
    let id = &task.paths.task_id;
    let mut metadata = PersistedTask::starting(
        id.clone(),
        SESSION.into(),
        "true".into(),
        f.project.clone(),
        Some(f.project.clone()),
        None,
        false,
        false,
    );
    metadata.mark_terminal(bash_background::BgTaskStatus::Completed, Some(0), None);
    let row = |start: &str, shown: &str| StartResult {
        task_id: id.clone(),
        start_id: start.into(),
        shown_call: shown.into(),
        outcome: StartOutcome::Executed,
        visibility: Visibility::OutsideSandbox,
        input_warning: None,
    };
    let keep = row("0000000000000001", "added-cli keep");
    let remove = row("0000000000000002", "added-cli removed");
    let garble = row("0000000000000003", "added-cli garbled");
    let extra = row("0000000000000004", "added-cli forged");
    for record in [&keep, &remove, &garble] {
        ResultSlot::new(&f.storage, id, &record.start_id, record.visibility)
            .unwrap()
            .write(&record.shown_call, record.outcome)
            .unwrap();
    }
    metadata.program_door_results = Some(vec![keep, remove.clone(), garble.clone()]);
    write_task_at(&task, &metadata).unwrap();
    fs::write(
        f.project.join("forged-result"),
        serde_json::to_vec(&extra).unwrap(),
    )
    .unwrap();
    let dir = f.storage.join("door-results").join(id);
    let script = format!(
        "/bin/rm {} && printf '{{' > {} && /bin/cp forged-result {}",
        shell_path(&dir.join(remove.start_id)),
        shell_path(&dir.join(garble.start_id)),
        shell_path(&dir.join(extra.start_id))
    );
    f.ctx
        .update_config(|cfg| cfg.sandbox.profile.head = SandboxMode::Credentials);
    let (writer, _) = f.launch(&script, None);
    f.finish(&writer);
    let recovered = aft::bash_background::BgTaskRegistry::default();
    let snapshot = recovered
        .terminal_status_from_disk(id, SESSION, Some(&f.project), &f.storage)
        .unwrap()
        .0;
    let note = snapshot.program_door_result_note.unwrap();
    assert_eq!(note, concat!(
        "Ran outside the sandbox: `added-cli keep`.\n",
        "AFT lost contact with `added-cli removed`. Its result isn't known, and it may still run.\n",
        "AFT lost contact with `added-cli garbled`. Its result isn't known, and it may still run."
    ));
}

#[test]
fn native_program_door_queue_remembers_only_the_checked_declined_call() {
    skip_if_landlock_absent!();
    let f = fixture();
    f.executable("aws", "printf 'unexpected start\\n'");
    fs::create_dir(f.project.join("other")).unwrap();
    let env = HashMap::from([
        (
            "AWS_CONFIG_FILE".into(),
            f._root.path().join("closed").to_string_lossy().into_owned(),
        ),
        ("AWS_PROFILE".into(), "initial".into()),
    ]);
    let (decision, questions, arrivals) = queued_decision(&f, &env);
    let (id, _) = f.launch_with_env(
        "\
        aws s3 </dev/null & aws s3 </dev/null & wait; aws s3; \
        AWS_PROFILE=other aws s3; (unset AWS_PROFILE; aws s3); (cd other; aws s3); true",
        Some(decision),
        env,
    );
    for _ in 0..2 {
        arrivals.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let mut asked = Vec::new();
    for _ in 0..4 {
        let (card, answer) = questions.recv_timeout(Duration::from_secs(5)).unwrap();
        asked.push((card.command, card.cwd));
        answer
            .send(CardAnswer::Negative(NegativeAnswer::Declined))
            .ok()
            .unwrap();
    }
    let output = f.finish(&id);
    assert_eq!(
        output.matches("The person declined to run").count(),
        6,
        "{output}"
    );
    assert!(!output.contains("unexpected start"), "{output}");
    assert!(asked[0].0.contains("AWS_PROFILE=initial"));
    assert!(asked[1].0.contains("AWS_PROFILE=other"));
    assert!(!asked[2].0.contains("AWS_PROFILE="));
    assert_eq!(asked[0].0, asked[3].0);
    assert!(asked[3].1.ends_with("other"));
    assert!(questions.try_recv().is_err());
}

#[test]
fn native_program_door_queue_refuses_overflow_without_blocking_inside() {
    skip_if_landlock_absent!();
    let f = fixture();
    f.executable("added-cli", "printf 'unexpected start\\n'");
    f.executable("aws", "printf 'inside now\\n'");
    let (decision, questions, arrivals) = queued_decision(&f, &HashMap::new());
    let (id, _) = f.launch(
        "\
        for ((i=0;i<18;i++)); do added-cli deploy </dev/null & done; \
        AWS_ACCESS_KEY_ID=fixture aws s3; wait",
        Some(decision),
    );
    for _ in 0..18 {
        arrivals.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let (_, answer) = questions.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let output = f
            .ctx
            .bash_background()
            .status(&id, SESSION, Some(&f.project), Some(&f.storage), 16384)
            .unwrap()
            .output_preview;
        if output.contains(queue::QUEUE_FULL) && output.contains("inside now") {
            break;
        }
        assert!(Instant::now() < deadline, "{output}");
        std::thread::sleep(Duration::from_millis(10));
    }
    answer
        .send(CardAnswer::Negative(NegativeAnswer::Declined))
        .ok()
        .unwrap();
    let output = f.finish(&id);
    assert_eq!(output.matches(queue::QUEUE_FULL).count(), 1, "{output}");
    assert_eq!(
        output.matches("The person declined to run").count(),
        17,
        "{output}"
    );
    assert!(!output.contains("unexpected start"), "{output}");
    assert!(questions.try_recv().is_err());
}

#[test]
fn native_program_door_queue_discards_a_late_yes_after_client_disappears() {
    skip_if_landlock_absent!();
    let f = fixture();
    f.executable("added-cli", "printf 'unexpected start\\n'");
    let (decision, questions, _) = queued_decision(&f, &HashMap::new());
    let (id, _) = f.launch(
        "\
        added-cli vanished </dev/null & client=$!; \
        while [ ! -e cancel ]; do /bin/sleep .02; done; \
        kill -KILL \"$client\"; wait \"$client\"; added-cli next; true",
        Some(decision),
    );
    let (_, late) = questions.recv_timeout(Duration::from_secs(5)).unwrap();
    fs::write(f.project.join("cancel"), "").unwrap();
    let (card, next) = questions.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(card.command, "added-cli next");
    assert!(late
        .send(CardAnswer::RunOnce {
            elicitation_id: "late".into(),
            report: None,
        })
        .is_err());
    next.send(CardAnswer::Negative(NegativeAnswer::Declined))
        .ok()
        .unwrap();
    assert!(!f.finish(&id).contains("unexpected start"));
}

#[test]
fn native_program_closing_docker_ps_asks_without_a_login_file() {
    skip_if_landlock_absent!();
    let f = Fixture::new();
    let home = f._root.path().join("empty-home");
    fs::create_dir(&home).unwrap();
    f.executable("docker", "printf 'approved docker %s\\n' \"$*\"");
    let state = State::new(&f);
    let env = HashMap::from([("HOME".to_owned(), home.display().to_string())]);
    let handler = decision(&f, state.clone(), SandboxEscape::Ask, env.clone(), once);
    let output = run(&f, handler, "docker ps", env);
    assert!(
        output.lines().any(|line| line == "approved docker ps"),
        "{output}"
    );
    assert_eq!(state.take_seen(), ["docker ps"]);
    assert!(!home.join(".docker/config.json").exists());
}

#[test]
fn native_program_door_decision_hands_only_the_approved_call_to_the_supervisor() {
    skip_if_landlock_absent!();
    let f = fixture();
    let state = State::new(&f);
    let closed = shell_path(&f._root.path().join("closed"));
    f.executable(
        "vercel",
        &format!("/bin/cat {closed} || exit 80; printf '\\narg=%s\\n' \"$1\"; /bin/cat; exit 23"),
    );
    fs::write(f.project.join("Makefile"), "all: t1 t2 t3 t4\n.PHONY: t1 t2 t3 t4\nt1 t2 t3 t4:\n\t@vercel $@ </dev/null; test $$? -eq 23\n").unwrap();
    let output = run(
        &f,
        decision(
            &f,
            state.clone(),
            SandboxEscape::Ask,
            Default::default(),
            |card| {
                assert!(card.always.is_some());
                if card.command == "vercel no" {
                    CardAnswer::Negative(NegativeAnswer::Declined)
                } else {
                    once(card)
                }
            },
        ),
        &format!(
            "set -o pipefail; /bin/cat {closed} 2>/dev/null || printf 'shell stayed inside\\n'; \
        printf 'through stdin\\n' | vercel $'one\\ntwo' | /bin/cat; printf 'pipe=%s\\n' \"$?\"; \
        for i in loop1 loop2; do vercel \"$i\" </dev/null; done; \
         TMPDIR=\"$PWD\" /usr/bin/make -j4; printf 'make=%s\\n' \"$?\"; \
        vercel no; printf 'first=%s\\n' \"$?\"; vercel no; printf 'second=%s\\n' \"$?\"; \
        {} absolute </dev/null; printf 'absolute=%s\\n' \"$?\"",
            shell_path(&f.path.join("vercel")),
        ),
        Default::default(),
    );
    for wanted in [
        "shell stayed inside",
        "arg=one\ntwo",
        "through stdin",
        "pipe=23",
        "arg=loop1",
        "arg=loop2",
        "make=0",
        "first=126",
        "second=126",
        "absolute=80",
    ] {
        assert!(output.contains(wanted), "missing {wanted:?}: {output}");
    }
    assert_eq!(output.matches("login fixture").count(), 7, "{output}");
    let seen = state.take_seen();
    assert_eq!(seen.len(), 8, "{seen:?}");
    assert_eq!(seen[0], "vercel $'one\\ntwo'");
    assert_eq!(seen.iter().filter(|call| *call == "vercel no").count(), 1);
}

#[test]
fn native_program_door_decision_keeps_carrying_or_open_pointers_inside() {
    skip_if_landlock_absent!();
    let f = fixture();
    let state = State::new(&f);
    let closed = shell_path(&f._root.path().join("closed"));
    let home = f._root.path().join("fake-home");
    fs::create_dir_all(home.join(".aws")).unwrap();
    fs::write(home.join(".aws/credentials"), "not a real login").unwrap();
    fs::create_dir_all(home.join(".now")).unwrap();
    fs::write(home.join(".now/auth.json"), "not a real login").unwrap();
    fs::write(f.project.join("open"), "project file").unwrap();
    f.executable(
        "kubectl",
        "printf 'kubectl %s %s\\n' \"$1\" \"${KUBECONFIG-unset}\"",
    );
    f.executable(
        "aws",
        "printf 'aws %s %s\\n' \"$AWS_CONFIG_FILE\" \"$AWS_SHARED_CREDENTIALS_FILE\"",
    );
    f.executable(
        "terraform",
        "printf 'terraform %s %s\\n' \"$1\" \"${TF_VAR_env-unset}\"",
    );
    f.executable(
        "vercel",
        "case ${VERCEL_TOKEN-unset} in carrying) printf 'vercel marker present\\n';; unset) printf 'vercel marker absent\\n';; *) exit 47;; esac",
    );
    f.executable("docker", "printf 'docker endpoint=%s\\n' \"$DOCKER_HOST\"");
    f.executable("added-cli", "printf 'custom outside\\n'");
    let env = HashMap::from([("VERCEL_TOKEN".into(), "carrying".into())]);
    let output = run(&f, decision(&f, state.clone(), SandboxEscape::Ask, env.clone(), once), &format!(
        "kubectl version; kubectl get; KUBECONFIG=open kubectl get; KUBECONFIG=missing kubectl get; \
        KUBECONFIG={closed}:open kubectl get; KUBECONFIG={closed} kubectl --help; KUBECONFIG={closed} kubectl get; \
        AWS_CONFIG_FILE=open AWS_SHARED_CREDENTIALS_FILE={closed} aws whoami; \
        AWS_CONFIG_FILE={closed} AWS_SHARED_CREDENTIALS_FILE=open aws whoami; \
        AWS_CONFIG_FILE={closed} AWS_SHARED_CREDENTIALS_FILE={closed} aws whoami; \
        TF_VAR_env=staging terraform apply; terraform plan; \
        DOCKER_HOST=ssh://build-host docker ps; DOCKER_HOST=unix:///missing.sock docker ps; \
        added-cli; vercel deploy; unset VERCEL_TOKEN; vercel deploy; vercel --file={} && exit 40; printf 'closed argument=%s\\n' \"$?\"",
        shell_path(&home.join(".aws/credentials")),
    ), env);
    for wanted in [
        "kubectl get open",
        "kubectl get unset",
        "kubectl get missing",
        "terraform apply staging",
        "terraform plan unset",
        "docker endpoint=ssh://build-host",
        "docker endpoint=unix:///missing.sock",
        "vercel marker present",
        "vercel marker absent",
        "closed argument=126",
    ] {
        assert!(output.contains(wanted), "missing {wanted:?}: {output}");
    }
    let seen = state.take_seen();
    assert_eq!(
        seen,
        [
            format!(
                "KUBECONFIG={} kubectl get",
                f._root.path().join("closed").display()
            ),
            format!(
                "AWS_CONFIG_FILE={0} AWS_SHARED_CREDENTIALS_FILE={0} aws whoami",
                f._root.path().join("closed").display()
            ),
            "terraform plan".into(),
            "DOCKER_HOST=ssh://build-host docker ps".into(),
            "added-cli".into(),
            "vercel deploy".into(),
        ]
    );
}

#[test]
fn native_program_door_decision_pins_before_asking_and_never_saves_publishing() {
    skip_if_landlock_absent!();
    let f = fixture();
    let state = State::new(&f);
    let _reader = state.revokes.start_for_test();
    state.revokes.drain_for_test();
    let home = f._root.path().join("fake-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".npmrc"), "not a real login").unwrap();
    f.executable("vercel", "printf 'original vercel\\n'");
    f.executable("npm", "printf 'published\\n'");
    let handler = decision(
        &f,
        state.clone(),
        SandboxEscape::Ask,
        Default::default(),
        |card| {
            if card.program == "npm" {
                assert!(card.always.is_none());
                once(card)
            } else {
                let offer = card.always.as_ref().unwrap();
                assert!(offer.programs[0].ends_with("/bin/vercel"));
                CardAnswer::Always {
                    elicitation_id: "el_always".into(),
                    include_worktrees: false,
                }
            }
        },
    );
    let output = run(
        &f,
        handler,
        "vercel deploy; vercel deploy; npm publish; npm publish",
        Default::default(),
    );
    assert_eq!(output.matches("original vercel").count(), 2, "{output}");
    assert_eq!(output.matches("published").count(), 2, "{output}");
    assert_eq!(
        state.take_seen(),
        ["vercel deploy", "npm publish", "npm publish"]
    );
    f.executable("vercel", "printf 'updated vercel\\n'");
    let path = f.path.join("vercel");
    let output = run(
        &f,
        decision(
            &f,
            state.clone(),
            SandboxEscape::Ask,
            Default::default(),
            move |card| {
                assert!(card.pin_changed);
                fs::write(&path, "#!/bin/sh\nprintf 'unexpected replacement\\n'\n").unwrap();
                once(card)
            },
        ),
        "vercel deploy; printf 'updated between ask and start=%s\\n' \"$?\"",
        Default::default(),
    );
    assert!(
        output.contains("changed after the person was asked"),
        "{output}"
    );
    assert!(
        output.contains("updated between ask and start=126"),
        "{output}"
    );
    assert!(!output.contains("unexpected replacement"), "{output}");
    assert_eq!(state.take_seen(), ["vercel deploy"]);
    let output = run(
        &f,
        decision(
            &f,
            state.clone(),
            SandboxEscape::Allow,
            Default::default(),
            |_| panic!("allow filed a card"),
        ),
        "vercel deploy; npm publish",
        Default::default(),
    );
    assert!(
        output.contains("unexpected replacement") && output.contains("published"),
        "{output}"
    );
    assert!(state.take_seen().is_empty());

    let answer_state = state.clone();
    let run = decision(
        &f,
        state.clone(),
        SandboxEscape::Ask,
        Default::default(),
        move |card| {
            if card.always.is_some() {
                // The store is writable when the card is built but rejects its save.
                answer_state
                    .db
                    .lock()
                    .unwrap()
                    .execute_batch("DROP TABLE door_grants")
                    .unwrap();
                CardAnswer::Always {
                    elicitation_id: "el_write_failure".into(),
                    include_worktrees: false,
                }
            } else {
                once(card)
            }
        },
    );
    let output = self::run(&f, run, "vercel deploy; vercel deploy", Default::default());
    assert_eq!(
        output.matches("unexpected replacement").count(),
        2,
        "{output}"
    );
    assert_eq!(state.take_seen(), ["vercel deploy", "vercel deploy"]);
}

#[test]
fn native_program_door_decision_hides_values_in_refusals_and_remembers_expiry() {
    skip_if_landlock_absent!();
    let f = fixture();
    let state = State::new(&f);
    f.executable("vercel", "test \"$VERCEL_SCOPE\" = https://user:pass-three@example.org && printf 'got real value\\n'");
    let answers = Mutex::new(
        [
            CardAnswer::Negative(NegativeAnswer::Expired),
            CardAnswer::Unavailable,
            CardAnswer::RunOnce {
                elicitation_id: "el_good".into(),
                report: None,
            },
        ]
        .into_iter(),
    );
    let (id, _) = f.launch("for key in one one two three; do \
        VERCEL_SCOPE=\"https://user:pass-$key@example.org\" vercel deploy; printf 'status=%s\\n' \"$?\"; \
     done", Some(decision(&f, state.clone(), SandboxEscape::Ask, Default::default(), move |card| {
        assert_eq!(card.command, "VERCEL_SCOPE=(hidden) vercel deploy");
        answers.lock().unwrap().next().expect("only three questions")
    })));
    let output = f.finish(&id);
    assert_eq!(
        output.matches("Nobody answered the question").count(),
        2,
        "{output}"
    );
    assert_eq!(
        output.matches("AFT couldn't ask the person").count(),
        1,
        "{output}"
    );
    assert_eq!(output.matches("status=126").count(), 3, "{output}");
    assert!(
        output.contains("got real value") && output.contains("status=0"),
        "{output}"
    );
    assert!(
        !output.contains("pass-") && !output.contains("declined"),
        "{output}"
    );
    assert_eq!(
        state.take_seen(),
        ["VERCEL_SCOPE=(hidden) vercel deploy"; 3]
    );
    let results = read_results(&f.storage, &id);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].shown_call, "VERCEL_SCOPE=(hidden) vercel deploy");
}

#[cfg(target_os = "macos")]
#[test]
fn native_program_door_decision_seatbelt_client_is_executable_but_not_writable() {
    let f = fixture();
    let state = State::new(&f);
    let home = f._root.path().join("fake-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".npmrc"), "not a real login").unwrap();
    f.executable("npm", "printf 'stand-in ran\\n'");
    f.executable(
        "vercel",
        "printf 'argc=%s\\n' \"$#\"; printf '[%s]\\n' \"$@\"",
    );
    let output = run(
        &f,
        decision(
            &f,
            state.clone(),
            SandboxEscape::Ask,
            Default::default(),
            once,
        ),
        r#"shim=$(command -v npm)
           client="$(command -v vercel)"
           npm publish || exit 47
           vercel 'with spaces' "it's" $'line\nbreak' '' --version || exit 52
           if (printf modified >> "$client") 2>/dev/null; then exit 48; fi
           if /bin/mv "$client" "$client.moved" 2>/dev/null; then exit 49; fi
           if /bin/rm "$client" 2>/dev/null; then exit 50; fi
           if (printf created > "$client.new") 2>/dev/null; then exit 51; fi
           if [ -e "${shim%/shims/npm}/door-clients" ]; then exit 53; fi
           printf 'client and directory unmodified\n'"#,
        Default::default(),
    );
    assert!(
        output.contains("stand-in ran") && output.contains("client and directory unmodified"),
        "{output}"
    );
    assert!(
        output.contains("argc=5\n[with spaces]\n[it's]\n[line\nbreak]\n[]\n[--version]"),
        "{output}"
    );
    for name in ["_", "SHLVL", "PWD", "OLDPWD"] {
        assert!(
            !output.contains(&format!("`{name}` wasn't passed")),
            "{output}"
        );
    }
    assert_eq!(
        state.take_seen(),
        [
            "npm publish",
            "vercel 'with spaces' 'it'\\''s' $'line\\nbreak' '' --version"
        ]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn native_program_door_decision_hand_typed_client_cannot_reach_another_task() {
    let f = fixture();
    let state = State::new(&f);
    f.executable("vercel", "printf 'stand-in ran\\n'");
    let handler = decision(
        &f,
        state.clone(),
        SandboxEscape::Ask,
        Default::default(),
        once,
    );
    let (id, _) = f.launch(
        "vercel deploy || exit 47; : > ready; while [ ! -f release ]; do /bin/sleep 0.02; done",
        Some(handler),
    );
    let until = Instant::now() + Duration::from_secs(5);
    while !f.project.join("ready").is_file() {
        assert!(
            Instant::now() < until,
            "owner's approved program did not run"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    use bash_background::persistence::{resolve_task_layout, session_tasks_dir};
    let task = resolve_task_layout(&session_tasks_dir(&f.storage, SESSION), &id).unwrap();
    let manifest = task.paths.io_dir.join("startup-image/program-door.json");
    assert!(manifest.is_file());
    let output = Command::new(&f.binary)
        .arg("__program-door")
        .arg("vercel")
        .arg(manifest)
        .arg("deploy")
        .current_dir(&f.project)
        .output()
        .unwrap();
    fs::write(f.project.join("release"), "").unwrap();
    assert_eq!(output.status.code(), Some(126), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(f.finish(&id).contains("stand-in ran"));
    assert_eq!(state.take_seen(), ["vercel deploy"]);
}
