use super::*;
use cortexkit_role_harness::{KillMechanism, KillPoint};
use cortexkit_role_tool_provider_conformance::{
    ReplyCustodyControl, ReplyCustodyFixture, ReplyCustodyScenario as Scenario,
};

const CARRIER: &str = "reserved:broca";
const CONTENT: &str = "custody fixture\n";
const TARGET: &str = "custody-probe-write.txt";
const READ_PATH: &str = ".cortexkit/no-such-file.txt";
const HELD_COMMAND: &str = "printf 'start\\n' >> custody-start; while [ ! -f custody-release ]; do sleep 0.1; done; printf '%02000d\\n' 0; printf ran > custody-done";

pub(super) const CAPABILITIES: [Capability; 5] = [
    Capability::ReplyCustody,
    Capability::ReplyCustodyHeld,
    Capability::ReplyCustodyRefusal,
    Capability::ReplyCustodyPure,
    Capability::ReplyCustodyCatalogChange,
];

fn write_probe() -> CallSpec {
    ("write".into(), json!({"path":TARGET,"content":CONTENT}))
}

pub(super) fn configure(command: &mut Command, root: &Path) {
    if !root.join("custody-fixture").is_file() {
        return;
    }
    command
        .env("AFT_TEST_CONFORMANCE_CUSTODY_ROOT", root)
        .env(
            "AFT_TEST_LEDGER_ADMISSION_GATE",
            root.join("admission-gate"),
        )
        .env(
            "AFT_TEST_CONFORMANCE_CUSTODY_PURE",
            root.join("catalog-pure"),
        );
    if root.join("reduced-feed").is_file() {
        // Shell replies contain task IDs and timing. Lower the page budget to
        // exercise late_results retaining only the outcome of an oversized reply.
        command.env("AFT_TEST_CONFORMANCE_CUSTODY_LATE_BODY_LIMIT", "500");
    }
}

async fn bind(process: &Process, held: bool, worker: bool) -> Result<Route, HarnessError> {
    use subc_protocol::scope::ScopeKind;
    let mut caps = vec!["reply_custody", "late_results", "call_key"];
    if held {
        caps.extend(["tool-result/v1", "held-reply/v1", "call-yield/v1"]);
    }
    let mut route = bind_route_stamped_with_kind(
        process,
        Some(&process.root.join("project")),
        "runner",
        "custody-session",
        Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
        &scoped_stamp("broca", "prefrontal", "custody-scope"),
        Some(caps.into_iter().map(str::to_owned).collect()),
        None,
        if worker {
            ScopeKind::Worker
        } else {
            ScopeKind::Head
        },
    )
    .await?;
    if worker {
        route.scoped_preset = Some("worker");
    }
    Ok(route)
}

fn legacy_probe_reply(tool: &str, body: &Value, project: &Path) -> Value {
    let frozen = legacy_fixtures();
    let rows = legacy_rows_for_catalog(&frozen, "head", &BTreeSet::new());
    let row = legacy_row_for_probe(&rows, "head", tool, body);
    let mut reply = expected_legacy_reply(tool, body, &row["reply"], project);
    // Broca's classic route gets the model-facing projection, on both paths.
    reply.as_object_mut().unwrap().remove("structuredContent");
    reply
}

fn unchanged_write_reply() -> Value {
    let message = "No change: the replacement is identical to the existing text.";
    json!({
        "content":[{"type":"text","text":message}],"isError":true
    })
}

pub(super) async fn fixture(
    suite_subject: &Subject,
    root: &Path,
    scenario: Scenario,
) -> Result<ReplyCustodyFixture<Route>, HarnessError> {
    use Scenario::*;
    // Custody is a session capability. Use a head for the execution probes
    // even in the reader suite, whose tools have no mutation case to probe.
    let subject = Subject::head();
    std::fs::write(root.join("custody-fixture"), "").map_err(harness_error)?;
    if matches!(scenario, Held | PureHeld | RouteClose | FrozenCatalog) {
        std::fs::write(root.join("reduced-feed"), "").map_err(harness_error)?;
    }
    let process = subject.spawn(root).await?;
    let project = subject.project.lock().unwrap().clone().unwrap();
    let held = matches!(scenario, Held | PureHeld);
    let shell_release = held.then(|| ShellRelease(project.join("custody-release")));
    // The unfiltered head catalog does not offer a watch tool. The worker
    // preset offers it without needing a model-specific catalog or call.
    let worker = matches!(scenario, PureHeld | RefusalAfterDispatch);
    let mut route = bind(&process, held, worker).await?;
    let reader = bind(&process, held, false).await?;
    wait_for_route_ready(&reader, subject.quick_call()).await;
    let (call, result, outcome) = match scenario {
        PureDirect | PureRouteClose => {
            let args = json!({"path":READ_PATH});
            let expected = legacy_probe_reply("read", &args, &project);
            (("read".into(), args), expected, "not_found")
        }
        RefusalAfterDispatch => (
            write_probe(),
            json!({"code":"tool_not_offered_confined","message":"tool \"write\" is not offered in a confined session"}),
            "tool_not_offered_confined",
        ),
        Held => (shell_probe(), Value::Null, "ok"),
        PureHeld => {
            let mut start = shell_probe();
            start.1.as_object_mut().unwrap().remove("wait");
            start.1["background"] = json!(true);
            let result = reader
                .request(json!({"name":start.0,"arguments":start.1}))
                .await
                .map_err(|error| harness_error(error.message))?;
            let task = task_id(&result)?;
            (
                (
                    "bash_watch".into(),
                    json!({"taskId":task,"timeoutMs":30000}),
                ),
                Value::Null,
                "ok",
            )
        }
        RouteClose | FrozenCatalog => {
            let mut call = write_probe();
            // Make the reply exceed the test's page budget so it retains a
            // stable outcome instead of a potentially variable write payload.
            call.1["path"] = json!(long_write_path());
            (call, Value::Null, "ok")
        }
        Restart => (write_probe(), Value::Null, "unknown"),
        _ => {
            std::fs::write(project.join(TARGET), CONTENT).map_err(harness_error)?;
            (write_probe(), unchanged_write_reply(), "no_change")
        }
    };
    if matches!(scenario, RouteClose | RefusalAfterDispatch) {
        std::fs::write(root.join("admission-gate"), "").map_err(harness_error)?;
    } else if matches!(scenario, FrozenCatalog | PureRouteClose | Restart) {
        std::fs::write(root.join("native-gate"), "").map_err(harness_error)?;
    }
    close_call_route(&reader).await?;
    if !result.is_null() && !worker {
        route.legacy_diagnostics = Some(Arc::new(Mutex::new(HashMap::from([(
            legacy_probe_key(&call.0, &call.1),
            result.clone(),
        )]))));
    }
    Ok(ReplyCustodyFixture::new(
        route.clone(),
        if scenario == Dependencies {
            suite_subject.catalog_arguments()
        } else if worker {
            json!({"preset":"worker"})
        } else {
            json!({"preset":"head"})
        },
        call,
        CARRIER.into(),
        result,
        outcome.into(),
        Box::new(Control {
            subject,
            process: AsyncMutex::new(process),
            route,
            scenario,
            key: Mutex::default(),
            kill: Mutex::default(),
            _shell_release: shell_release,
        }),
    ))
}

fn shell_probe() -> CallSpec {
    (
        "bash".into(),
        json!({"command":HELD_COMMAND,"description":"Exercise held custody","wait":true,"timeout":30000}),
    )
}

fn long_write_path() -> String {
    format!("{0}/{0}/{0}/{TARGET}", "long-directory-".repeat(10))
}

fn task_id(exchange: &Exchange) -> Result<String, HarnessError> {
    let task_id = regex::Regex::new(r"bash-[0-9a-f]{16}").unwrap();
    for frame in &exchange.frames {
        if let ObservedFrame::Response(value) = frame {
            if let Some(task) = value
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .and_then(|text| task_id.find(text))
            {
                return Ok(task.as_str().to_owned());
            }
        }
    }
    Err(harness_error(format!(
        "shell probe did not start: {exchange:?}"
    )))
}

struct Control {
    subject: Subject,
    process: AsyncMutex<Process>,
    route: Route,
    scenario: Scenario,
    key: Mutex<Option<String>>,
    kill: Mutex<Option<KillReport>>,
    _shell_release: Option<ShellRelease>,
}

struct ShellRelease(PathBuf);

impl Drop for ShellRelease {
    fn drop(&mut self) {
        // Release the command even if the provider or an assertion fails.
        let _ = std::fs::write(&self.0, "");
    }
}

fn dispatch_lines(root: &Path) -> u64 {
    std::fs::read_to_string(root.join("dispatches"))
        .unwrap_or_default()
        .lines()
        .count() as u64
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) -> Result<(), HarnessError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| HarnessError::new(format!("custody probe timed out waiting for {what}")))
}

fn ledger_matches(db: &Path, key: &str, predicate: &str) -> bool {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|conn| {
            conn.query_row(
                &format!(
                    "SELECT {predicate} FROM call_ledger WHERE carrier = ?1 AND call_key = ?2"
                ),
                [CARRIER, key],
                |row| row.get::<_, bool>(0),
            )
        })
        .unwrap_or(false)
}

async fn close_call_route(route: &Route) -> Result<(), HarnessError> {
    route
        .wire
        .send(
            &Frame::build(FrameType::Goodbye, flags(), route.channel, 1, 0, vec![])
                .map_err(harness_error)?,
        )
        .await?;
    // The Pong fences the module's route teardown without rebinding or ending
    // the scope. Only then stop awaiting frames on the discarded route.
    let corr = route.wire.corr();
    let mut pong = route.wire.expect(0, corr);
    route
        .wire
        .send(&Frame::build(FrameType::Ping, flags(), 0, 0, corr, vec![]).map_err(harness_error)?)
        .await?;
    let answer = tokio::time::timeout(Duration::from_secs(10), pong.rx.recv())
        .await
        .map_err(harness_error)?;
    if answer.is_none_or(|frame| frame.header.ty != FrameType::Pong) {
        return Err(HarnessError::new("no Pong after closing the custody route"));
    }
    route
        .wire
        .waiters
        .lock()
        .unwrap()
        .retain(|(channel, _), _| *channel != route.channel);
    Ok(())
}

async fn yield_held(route: &Route, db: &Path, key: &str) -> Result<(), HarnessError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let reply = route
                .request(json!({"name":"tool.yield", "arguments":{
                    "call_key":key,"reason":"runner_restart"
                }}))
                .await
                .map_err(|error| harness_error(error.message))?;
            if reply.frames.iter().any(|frame| {
                matches!(frame, ObservedFrame::Response(value) if value["answer"] == "accepted")
            }) {
                return Ok::<(), HarnessError>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| HarnessError::new("custody probe could not yield its call"))??;
    until("the held first reply", || {
        ledger_matches(db, key, "first_reply_held = 1")
    })
    .await
}

#[async_trait]
impl ReplyCustodyControl<Route> for Control {
    async fn finish(&self, key: &str) -> Result<Route, HarnessError> {
        use Scenario::*;
        *self.key.lock().unwrap() = Some(key.into());
        let mut process = self.process.lock().await;
        let root = process.root.clone();
        let db = ledger_database(&root).await;
        match self.scenario {
            Held | PureHeld => {
                yield_held(&self.route, &db, key).await?;
                std::fs::write(root.join("project/custody-release"), "").map_err(harness_error)?;
            }
            RefusalAfterDispatch => {
                until("DispatchStarted", || {
                    root.join("admission-gate.held").is_file()
                        && ledger_matches(&db, key, "state = 'DispatchStarted'")
                })
                .await?;
                // Change real worker policy after the write has its ledger row.
                // The resumed dispatch, not initial admission, must refuse it.
                let frozen = catalog_reply(
                    &self.route,
                    json!({"preset":"worker","params":{"confine":"root"}}),
                )
                .await;
                assert!(frozen["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|tool| tool["name"] != "write"));
                std::fs::remove_file(root.join("admission-gate")).map_err(harness_error)?;
            }
            RouteClose | FrozenCatalog | PureRouteClose => {
                if self.scenario == RouteClose {
                    until("durable admission", || {
                        root.join("admission-gate.held").is_file()
                    })
                    .await?;
                } else {
                    until("native dispatch", || dispatch_lines(&root) > 0).await?;
                }
                if self.scenario == FrozenCatalog {
                    std::fs::write(root.join("catalog-pure"), "").map_err(harness_error)?;
                }
                close_call_route(&self.route).await?;
                std::fs::remove_file(root.join(if self.scenario == RouteClose {
                    "admission-gate"
                } else {
                    "native-gate"
                }))
                .map_err(harness_error)?;
                if self.scenario != PureRouteClose {
                    let target = root.join("project").join(long_write_path());
                    until("write after route close", || {
                        std::fs::read_to_string(&target).is_ok_and(|text| text == CONTENT)
                    })
                    .await?;
                }
            }
            Restart => {
                until("DispatchStarted without a terminal", || {
                    dispatch_lines(&root) == 1
                        && ledger_matches(&db, key, "state = 'DispatchStarted'")
                })
                .await?;
                {
                    let mut child = process.child.lock().unwrap();
                    child.kill().map_err(harness_error)?;
                    child.wait().map_err(harness_error)?;
                }
                *self.kill.lock().unwrap() = Some(KillReport {
                    point: KillPoint::new(cortexkit_role_tool_provider::points::DISPATCH_STARTED),
                    mechanism: KillMechanism::FaultHookThenProcessKill,
                });
                std::fs::remove_file(root.join("native-gate")).map_err(harness_error)?;
                *process = self.subject.restart(&root).await?;
                let reader = bind(&process, false, false).await?;
                wait_for_route_ready(&reader, self.subject.quick_call()).await;
                if root.join("project").join(TARGET).exists() {
                    return Err(HarnessError::new(
                        "restarted provider re-ran the interrupted write",
                    ));
                }
                until("recovered result", || {
                    ledger_matches(&db, key, "state = 'Settled'")
                })
                .await?;
                return Ok(reader);
            }
            _ => {}
        }
        until("terminal settlement", || {
            ledger_matches(&db, key, "state = 'Settled'")
        })
        .await
        .map_err(|error| {
            let observed = self.route.wire.last_exchange_outcome.lock().unwrap();
            harness_error(format!("{error}; last exchange: {observed:?}"))
        })?;
        bind(&process, matches!(self.scenario, Held | PureHeld), false).await
    }

    async fn dispatch_count(&self) -> Result<u64, HarnessError> {
        let process = self.process.lock().await;
        let root = &process.root;
        let key = self
            .key
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| HarnessError::new("custody call did not start"))?;
        match self.scenario {
            Scenario::Held => {
                if !root.join("project/custody-done").is_file() {
                    return Err(HarnessError::new("held command did not finish"));
                }
                Ok(std::fs::read_to_string(root.join("project/custody-start"))
                    .map_err(harness_error)?
                    .lines()
                    .count() as u64)
            }
            Scenario::PureHeld => Ok(u64::from(ledger_matches(
                &ledger_database(root).await,
                &key,
                "first_reply_held = 1",
            ))),
            Scenario::RefusalAfterDispatch => Ok(u64::from(ledger_matches(
                &ledger_database(root).await,
                &key,
                "state = 'Settled' AND late_entry IS NOT NULL",
            ))),
            _ => Ok(dispatch_lines(root)),
        }
    }

    fn restart_kill_report(&self) -> Option<KillReport> {
        self.kill.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn scopeless_bind_refuses_opt_in_but_still_serves_discovery() {
    let root = tempfile::tempdir().unwrap();
    let subject = Subject::head();
    let process = subject.spawn(root.path()).await.unwrap();
    let stamp = subject.plain_stamp();
    let caps = ["reply_custody", "late_results", "call_key"].map(str::to_owned);
    let bind = |caps| {
        bind_route_stamped_with_kind(
            &process,
            None,
            "runner",
            "scopeless-custody",
            Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
            &stamp,
            caps,
            None,
            subc_protocol::scope::ScopeKind::Head,
        )
    };
    let error = bind(Some(caps.to_vec()))
        .await
        .err()
        .expect("scopeless custody bind must fail")
        .to_string();
    assert!(
        error.contains("reply_custody requires a scoped tool-provider/v1 route"),
        "{error}"
    );
    let route = bind(None).await.unwrap();
    let catalog = catalog_reply(&route, subject.catalog_arguments()).await;
    assert_eq!(catalog["capabilities"]["call_key"], true);
    assert_eq!(catalog["capabilities"]["late_results"], true);
    assert!(catalog["capabilities"].get("reply_custody").is_none());
}

#[tokio::test]
async fn foreground_bash_settles_after_the_last_custody_route_closes() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let _release = ShellRelease(project.join("custody-release"));
    let subject = Subject::head();
    let process = subject.spawn(root.path()).await.unwrap();
    let route = bind(&process, false, false).await.unwrap();
    wait_for_route_ready(&route, subject.quick_call()).await;
    let key = "foreground-close-custody";
    let (tool, arguments) = shell_probe();
    let _call = route
        .start(json!({"name":tool,"arguments":arguments,"call_key":key}))
        .await;
    until("the running command", || {
        project.join("custody-start").is_file()
    })
    .await
    .unwrap();
    close_call_route(&route).await.unwrap();
    std::fs::write(project.join("custody-release"), "").unwrap();
    let db = ledger_database(root.path()).await;
    until("a retained terminal after shell exit", || {
        ledger_matches(&db, key, "state = 'Settled'")
    })
    .await
    .unwrap();
    assert!(project.join("custody-done").exists());
    let rebound = bind(&process, false, false).await.unwrap();
    let page = late_results_page(&rebound).await;
    let entries = entries_for(&page, key);
    assert_eq!(entries.len(), 1, "{page}");
    assert_eq!(entries[0]["kind"], "result");
    let text = entries[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&"0".repeat(128)),
        "settlement lost command output: {page}"
    );
}
