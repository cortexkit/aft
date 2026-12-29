//! The partly-read mark on sandbox-escape cards: Approvals' recorded samples,
//! closed wire shape, live capability gate, and the card's lifetime (retries,
//! replacements, head routing and restarts).

use super::*;
use sha2::Digest as _;

macro_rules! fixture_path {
    ($name:literal) => {
        concat!(
            "../../../../../src/subc/fixtures/sandbox-escape-v1.6/",
            $name
        )
    };
}
#[cfg(unix)]
const REASON_TEXT: &str = "Run this command outside the sandbox.";
const PARTLY: &str = "partly_read";

fn sample(file: &str) -> Value {
    match file {
        "partly-read.json" => {
            serde_json::from_str(include_str!(fixture_path!("partly-read.json"))).unwrap()
        }
        "cases.json" => serde_json::from_str(include_str!(fixture_path!("cases.json"))).unwrap(),
        "development.json" => {
            serde_json::from_str(include_str!(fixture_path!("development.json"))).unwrap()
        }
        "always.json" => serde_json::from_str(include_str!(fixture_path!("always.json"))).unwrap(),
        other => panic!("unknown sample {other}"),
    }
}

fn validate_card_fields(fields: escape::CardFields) -> Result<(), &'static str> {
    // Paths in the vectors are POSIX spellings; `validate` wants native
    // absolute paths.
    #[cfg(windows)]
    let fields = {
        let mut fields = fields;
        for path in [&mut fields.cwd, &mut fields.shell] {
            if path.starts_with('/') {
                *path = format!("C:{}", path.replace('/', "\\"));
            }
        }
        fields
    };
    fields.validate()
}

#[test]
fn partly_read_samples_keep_approvals_bytes_and_checksums() {
    let sums = include_str!(fixture_path!("SHA256SUMS"));
    let files: [(&str, &[u8]); 5] = [
        ("README.md", include_bytes!(fixture_path!("README.md"))),
        ("always.json", include_bytes!(fixture_path!("always.json"))),
        ("cases.json", include_bytes!(fixture_path!("cases.json"))),
        (
            "development.json",
            include_bytes!(fixture_path!("development.json")),
        ),
        (
            "partly-read.json",
            include_bytes!(fixture_path!("partly-read.json")),
        ),
    ];
    assert_eq!(
        sums.lines().filter(|line| !line.trim().is_empty()).count(),
        files.len()
    );
    for (name, bytes) in files {
        let digest = format!("{:x}", sha2::Sha256::digest(bytes));
        let line = format!("{digest}  {name}");
        assert!(sums.lines().any(|own| own == line), "{line}");
    }
}

#[test]
fn partly_read_sample_roundtrips_and_our_readers_accept_both_booleans() {
    let cases = sample("partly-read.json");
    assert_eq!(cases.as_object().unwrap().len(), 5);

    let file = &cases["file"];
    assert_eq!(file["method"], "consent.request");
    let request: escape::CardRequest = serde_json::from_value(file["params"].clone()).unwrap();
    assert_eq!(request.sandbox_escape.partly_read, Some(true));
    validate_card_fields(request.sandbox_escape.clone()).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), file["params"]);
    assert_eq!(
        escape::decode_elicitation_id(&file["params"], &file["reply"]["result"]).unwrap(),
        "el_1"
    );

    let refused = &cases["with-always-programs-refused"];
    assert_eq!(refused["method"], "consent.request");
    assert_eq!(
        refused["reply"]["error"]["code"],
        "elicitation_invalid_request"
    );
    let decoded = serde_json::from_value::<escape::CardRequest>(refused["params"].clone());
    match decoded {
        Ok(request) => assert!(validate_card_fields(request.sandbox_escape).is_err()),
        Err(_) => {}
    }

    for name in ["requester-get", "phone-get", "desktop-get"] {
        let result = &cases[name]["reply"]["result"];
        assert_eq!(result["state"], "pending", "{name}");
        assert_roundtrip::<escape::AnswerRecord>(result);
        let decoded = serde_json::from_value::<escape::AnswerRecord>(result.clone()).unwrap();
        if name == "requester-get" {
            assert!(matches!(decoded, escape::AnswerRecord::Requester(_)));
            assert_eq!(
                escape::decode_record(result).unwrap(),
                Settlement::Pending,
                "{name}"
            );
            assert_eq!(result["sandbox_escape"][PARTLY], json!(true));
        } else {
            assert!(matches!(decoded, escape::AnswerRecord::Phone(_)), "{name}");
            // Approvals renders its own sentence to the apps instead of the flag.
            assert!(result["sandboxEscape"].get(PARTLY).is_none(), "{name}");
            assert!(
                result["commandNote"]
                    .as_str()
                    .is_some_and(|note| !note.is_empty()),
                "{name}"
            );
        }
    }

    // The requester shape is also decoded by `decode_answer` in either state.
    let mut record = cases["requester-get"]["reply"]["result"].clone();
    for value in [json!(true), json!(false)] {
        record["sandbox_escape"][PARTLY] = value.clone();
        assert_eq!(
            escape::decode_record(&record).unwrap(),
            Settlement::Pending,
            "{value}"
        );
        assert_roundtrip::<escape::AnswerRecord>(&record);
    }
    let fields: escape::CardFields =
        serde_json::from_value(record["sandbox_escape"].clone()).unwrap();
    assert_eq!(fields.partly_read, Some(false));
    assert_eq!(
        serde_json::to_value(&fields).unwrap()[PARTLY],
        json!(false),
        "reader keeps an explicit false when re-encoding"
    );

    // Null and non-boolean values are refused, and unknown members still are.
    for bad in [json!(null), json!("true"), json!(1)] {
        record["sandbox_escape"][PARTLY] = bad.clone();
        assert!(escape::decode_record(&record).is_err(), "{bad}");
        let mut params = file["params"].clone();
        params["sandbox_escape"][PARTLY] = bad;
        assert!(
            serde_json::from_value::<escape::CardRequest>(params).is_err(),
            "null or non-boolean must not decode"
        );
    }
    record["sandbox_escape"][PARTLY] = json!(true);
    record["sandbox_escape"]["another_member"] = json!(1);
    assert!(escape::decode_record(&record).is_err());

    let mut params = file["params"].clone();
    params["sandbox_escape"][PARTLY] = json!(false);
    assert!(validate_card_fields(
        serde_json::from_value(params["sandbox_escape"].clone()).unwrap()
    )
    .is_ok());
}

#[test]
fn v14_cases_and_development_and_always_vectors_roundtrip() {
    let cases = sample("cases.json");
    let valid = [
        "file-worker",
        "replay",
        "wrong-filer",
        "missing-agent-stamp",
    ];
    let invalid = [
        "unknown-key",
        "long-command",
        "control-character",
        "text-direction",
        "relative-cwd",
        "long-expiry",
    ];
    let mut requests = 0;
    let mut answers = 0;
    for (name, case) in cases.as_object().unwrap() {
        if case["method"] == "consent.request" {
            requests += 1;
            let params = &case["params"];
            let decoded = serde_json::from_value::<escape::CardRequest>(params.clone());
            if valid.contains(&name.as_str()) {
                let decoded = decoded.unwrap();
                validate_card_fields(decoded.sandbox_escape).unwrap();
                assert_roundtrip::<escape::CardRequest>(params);
            } else if invalid.contains(&name.as_str()) {
                let invalid_request = match decoded {
                    Err(_) => true,
                    Ok(request) => validate_card_fields(request.sandbox_escape).is_err(),
                };
                assert!(invalid_request, "{name} must be invalid");
            } else {
                panic!("unreviewed sandbox escape request vector: {name}");
            }
        }
        let result = &case["reply"]["result"];
        let record = if result["kind"] == "sandbox_escape" {
            Some(result)
        } else if result["elicitation"]["kind"] == "sandbox_escape" {
            Some(&result["elicitation"])
        } else {
            None
        };
        if let Some(record) = record {
            answers += 1;
            assert_roundtrip::<escape::AnswerRecord>(record);
        }
    }
    assert_eq!(requests, 10);
    assert_eq!(answers, 7);
    assert_eq!(
        cases["unverified-run-once-refused"]["reply"]["error"]["code"],
        "peer_build_not_production"
    );

    let development = sample("development.json");
    assert_eq!(development.as_object().unwrap().len(), 2);
    for case in development.as_object().unwrap().values() {
        let result = &case["reply"]["result"];
        let record = if result["kind"] == "sandbox_escape" {
            result
        } else {
            &result["elicitation"]
        };
        assert_roundtrip::<escape::AnswerRecord>(record);
    }

    #[cfg(unix)]
    {
        let always = sample("always.json");
        for (name, sample_case) in always.as_object().unwrap() {
            if sample_case["method"] != "consent.request" {
                continue;
            }
            let params = &sample_case["params"];
            let decoded = serde_json::from_value::<escape::CardRequest>(params.clone())
                .ok()
                .filter(|card| card.sandbox_escape.validate().is_ok());
            if sample_case["reply"].get("error").is_some() {
                assert!(decoded.is_none(), "{name}");
            } else {
                assert_eq!(
                    serde_json::to_value(decoded.unwrap()).unwrap(),
                    *params,
                    "{name}"
                );
            }
        }
    }
}

fn planned_with_grant(
    grant_id: &str,
    command: &str,
    partly_read: bool,
    cwd: &Path,
) -> (Response, Value, Permission) {
    let (mut first, arguments) = request_plan("partly-read", command, cwd);
    first.data["sandbox_escape"]["grant_id"] = json!(grant_id);
    if partly_read {
        first.data["sandbox_escape"]["partly_read"] = json!(true);
    }
    let permission = escape::requested_permission(&first).unwrap();
    let Permission::SandboxEscape { partly_read: p, .. } = &permission else {
        panic!("sandbox escape permission expected")
    };
    assert_eq!(*p, partly_read);
    (first, arguments, permission)
}

/// File the card through `run_with_consent`, answer it with `choice` and return
/// the params Approvals received, the echoed record and the settled reply.
pub(super) async fn file_and_answer(
    f: &Fixture,
    identity: &RouteIdentity,
    arguments: Value,
    first: Response,
    choice: &str,
) -> (Value, Value, Response) {
    let call = held_call(f, identity, arguments);
    let request_id = call.request_id.clone();
    let before = f.fake.calls("consent.request").len();
    let mut running = tokio::spawn(run_with_consent(
        call,
        (first, String::new()),
        move |_route, _grants| {
            let id = request_id.clone();
            async move {
                Some((
                    Response::success(&id, json!({"status": "completed", "exit_code": 0})),
                    String::new(),
                ))
            }
        },
    ));
    let card = tokio::select! {
        card = wait_for_request_at(&f.fake, before) => card,
        done = &mut running => panic!("ended before its card: {done:?}"),
    };
    let call_key = card["sandbox_escape"]["call_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let record = answer(&card, "answered", Some(choice));
    f.fake.answer(&call_key, record.clone());
    let settled = tokio::time::timeout(Duration::from_secs(30), &mut running)
        .await
        .expect("settled sandbox escape")
        .unwrap()
        .expect("a settled reply")
        .0;
    (card, record, settled)
}

#[tokio::test]
async fn sandbox_escape_partly_read_mark_follows_capability_on_wire_and_record() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (capability, partly_read) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = fixture(FakeCingulate::up());
        let identity = head(&f);
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = capability;
        let (first, arguments, _) = planned_with_grant(
            "esc_mark",
            "cat \"$FILE\"",
            partly_read,
            &identity.project_root,
        );
        let (card, record, settled) =
            file_and_answer(&f, &identity, arguments, first, "run_once").await;
        if capability && partly_read {
            assert_eq!(card["sandbox_escape"][PARTLY], json!(true));
            assert_eq!(record["sandbox_escape"][PARTLY], json!(true));
        } else {
            // Never `false` and never `null`.
            assert!(card["sandbox_escape"].get(PARTLY).is_none(), "{card}");
            assert!(record["sandbox_escape"].get(PARTLY).is_none(), "{record}");
        }
        // A `run_once` approval only reaches the rerun after its record decoded.
        assert!(settled.success, "{card}: {settled:?}");
        assert_eq!(f.fake.calls("consent.request").len(), 1);
    }
}

#[tokio::test]
async fn sandbox_escape_partly_read_reader_accepts_false_on_a_returned_record() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    f.fake.state.lock().unwrap().sandbox_escape_partly_read = true;
    let (first, arguments, _) = planned_with_grant(
        "esc_mark_false",
        "cat \"$FILE\"",
        true,
        &identity.project_root,
    );
    let call = held_call(&f, &identity, arguments);
    let request_id = call.request_id.clone();
    let mut running = tokio::spawn(run_with_consent(
        call,
        (first, String::new()),
        move |_route, _grants| {
            let id = request_id.clone();
            async move {
                Some((
                    Response::success(&id, json!({"status": "completed", "exit_code": 0})),
                    String::new(),
                ))
            }
        },
    ));
    let card = wait_for_request(&f.fake).await;
    assert_eq!(card["sandbox_escape"][PARTLY], json!(true));
    let call_key = card["sandbox_escape"]["call_key"]
        .as_str()
        .unwrap()
        .to_owned();
    // Approvals may hand `false` back; our closed reader must still accept it.
    let mut record = answer(&card, "answered", Some("run_once"));
    record["sandbox_escape"][PARTLY] = json!(false);
    f.fake.answer(&call_key, record);
    let settled = tokio::time::timeout(Duration::from_secs(30), &mut running)
        .await
        .expect("settled sandbox escape")
        .unwrap()
        .expect("a settled reply")
        .0;
    assert!(settled.success, "{settled:?}");
}

#[test]
fn permission_rows_without_partly_read_still_decode_as_escape_grants() {
    let (_first, _args, permission) =
        planned_with_grant("esc_old_row", "cat \"$FILE\"", true, Path::new("/example"));
    let mut value = serde_json::to_value(&permission).unwrap();
    assert_eq!(value["partly_read"], json!(true));
    value.as_object_mut().unwrap().remove("partly_read");
    let old: Permission = serde_json::from_value(value).unwrap();
    assert!(
        matches!(
            old,
            Permission::SandboxEscape {
                partly_read: false,
                ..
            }
        ),
        "an older row keeps decoding as SandboxEscape: {old:?}"
    );
    assert_eq!(
        serde_json::to_value(&old).unwrap().get("partly_read"),
        None,
        "false is omitted from stored permissions too"
    );
}

#[tokio::test]
async fn sandbox_escape_partly_read_belongs_to_first_filed_card_across_retries_and_restart() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (capability, initial_partly, expect_mark) in [
        // Command partly read, filed with capability: mark stays on retry.
        (true, true, true),
        // Filed without capability: card goes out unmarked and stays that way.
        (false, true, false),
        // Command read completely: never marked even with capability.
        (true, false, false),
    ] {
        let f = fixture(FakeCingulate::up());
        let identity = head(&f);
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = capability;
        let (_first1, args1, perm1) = planned_with_grant(
            "esc_first_proc",
            "cat \"$FILE\"",
            initial_partly,
            &identity.project_root,
        );
        let db = f.ctx.db().unwrap();
        let prepare = |perm: &Permission, cap: bool| {
            escape::prepare(
                &db,
                &identity,
                "bash",
                &args1,
                perm,
                None,
                false,
                Some((&f.ctx, false)),
                cap,
                false,
            )
            .unwrap()
        };
        let Prep::Ask(p1) = prepare(&perm1, capability) else {
            panic!("first card prepared")
        };
        assert_eq!(
            p1.request["sandbox_escape"].get(PARTLY),
            if expect_mark {
                Some(&json!(true))
            } else {
                None
            },
            "first request {capability} {initial_partly}: {}",
            p1.request
        );

        // Read back from the database after a simulated restart, with a fresh
        // token minted by the retrying process.
        let row = aft_engine::db::access_asks::get(&db.lock().unwrap(), &p1.key)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.request.as_ref().unwrap()["sandbox_escape"].get(PARTLY),
            if expect_mark {
                Some(&json!(true))
            } else {
                None
            },
            "stored request keeps the mark as filed"
        );
        let (prep_ro, _) = aft_subc::testing::consent::open_prepared(row).unwrap();
        assert_eq!(prep_ro.call_key, p1.call_key);
        assert_eq!(
            prep_ro.request["sandbox_escape"].get(PARTLY),
            if expect_mark {
                Some(&json!(true))
            } else {
                None
            }
        );

        let (_first2, _args2, perm2) = planned_with_grant(
            "esc_second_proc",
            "cat \"$FILE\"",
            initial_partly,
            &identity.project_root,
        );
        let Prep::Ask(p2) = prepare(&perm2, capability) else {
            panic!("retry reuses open card")
        };
        assert_eq!(p2.call_key, p1.call_key);
        assert_eq!(
            p2.request["sandbox_escape"].get(PARTLY),
            if expect_mark {
                Some(&json!(true))
            } else {
                None
            }
        );
        assert!(
            matches!(&p2.grant, Permission::SandboxEscape { permissions, .. } if permissions == &["esc_second_proc".to_string()]),
            "saved card takes the retry's fresh grant: {:?}",
            p2.grant
        );

        // A marked card retried while capability is gone goes out without the
        // mark (Approvals would refuse it otherwise) and is accepted by fake.
        if expect_mark {
            f.fake.state.lock().unwrap().sandbox_escape_partly_read = false;
            let (first_wire, _args_wire, _perm_wire) = planned_with_grant(
                "esc_third_proc",
                "cat \"$FILE\"",
                initial_partly,
                &identity.project_root,
            );
            let (card, _record, settled) =
                file_and_answer(&f, &identity, args1.clone(), first_wire, "run_once").await;
            assert!(card["sandbox_escape"].get(PARTLY).is_none(), "{card}");
            assert!(settled.success, "{settled:?}");
            let Prep::Ask(unmarked_prep) = prepare(&perm2, false) else {
                panic!("reuse")
            };
            assert!(unmarked_prep.request["sandbox_escape"]
                .get(PARTLY)
                .is_none());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_partly_read_offer_wins_when_card_has_program_offer() {
    use aft_engine::sandbox_spawn::sandbox_escape as host;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (advertised_always, force_partly, expect_offer, expect_mark) in [
        (true, false, true, false),
        (true, true, true, false),
        (false, true, false, true),
    ] {
        let f = fixture(FakeCingulate::up());
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = true;
        f.fake.state.lock().unwrap().sandbox_escape_always = advertised_always;
        let identity = head(&f);
        let gate = f.ctx.app().grant_revoke_gate().clone();
        let _running = gate.start_for_test();
        gate.drain_for_test();

        // A provable command's real grant carries an offer basis. With
        // `force_partly`, its permission also asks for the partly-read mark
        // to prove an existing offer still wins.
        let (mut first, args, token) = always::analyzed_plan(&f, &identity);
        assert!(host::draft_program_offer(f.ctx.as_ref(), &token).is_some());
        if force_partly {
            first.data["sandbox_escape"][PARTLY] = json!(true);
        }
        let permission = escape::requested_permission(&first).unwrap();
        let db = f.ctx.db().unwrap();
        let Prep::Ask(prep) = escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            &permission,
            None,
            false,
            Some((&f.ctx, advertised_always)),
            true,
            false,
        )
        .unwrap() else {
            panic!("card should prepare")
        };
        assert_eq!(
            prep.request["sandbox_escape"]
                .get("always_programs")
                .is_some(),
            expect_offer,
            "{}",
            prep.request
        );
        assert_eq!(
            prep.request["sandbox_escape"].get(PARTLY) == Some(&json!(true)),
            expect_mark,
            "{}",
            prep.request
        );
        assert!(!(expect_offer && expect_mark));
        f.fake.reply("consent.request", &prep.request).unwrap();
    }
}

#[cfg(unix)]
fn unix_preflight_to_card(
    f: &Fixture,
    identity: &RouteIdentity,
    no_responder: bool,
    command: &str,
) -> (Value, Response) {
    let mut arguments = json!({
        "command": command,
        "escape_sandbox": REASON_TEXT,
    });
    for _ in 0..6 {
        let _route = crate::access_policy::ask_route_guard(Some(
            access_grants::ask_route_for_call(identity, "bash", &arguments),
        ));
        let id = CORR.fetch_add(1, Ordering::Relaxed);
        let response =
            crate::bash_permissions::with_no_shell_permission_responder(no_responder, || {
                actual_bash(
                    bash_request(
                        identity,
                        &format!("partly-preflight-{id}"),
                        arguments.clone(),
                    ),
                    identity,
                    &f.ctx,
                )
            });
        if response.data["code"] == aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE {
            return (arguments, response);
        }
        assert_eq!(
            response.data["code"],
            aft_base::protocol::ERROR_PERMISSION_REQUIRED,
            "{command}: {response:?}"
        );
        let asks: Vec<aft_engine::bash_permissions::PermissionAsk> =
            serde_json::from_value(response.data["asks"].clone()).unwrap_or_default();
        assert!(!asks.is_empty(), "{command}: empty asks: {response:?}");
        let mut granted: Vec<String> = arguments["permissions_granted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        granted.extend(bash::permission_grants_for_retry(&asks));
        granted.sort();
        granted.dedup();
        arguments["permissions_granted"] = json!(granted);
    }
    panic!("{command}: never reached its card");
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_partly_read_preflight_marks_only_unread_commands() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (capability, no_responder) in [(true, false), (true, true), (false, false), (false, true)] {
        let f = fixture(FakeCingulate::up());
        let identity = if no_responder {
            broca_head(&f)
        } else {
            head_with_host(&f)
        };
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = capability;
        f.fake.state.lock().unwrap().sandbox_escape_always = false;
        f.ctx.update_config(|cfg| {
            cfg.sandbox.profile.head = SandboxMode::Credentials;
            cfg.bash_permissions = false;
        });
        std::fs::write(identity.project_root.join("build.sh"), "echo hi\n").unwrap();

        let cases = [
            ("git commit -m 'fix: x'", false),
            ("cargo test mod::test", false),
            ("curl -o out https://example.com/x", false),
            ("git push origin HEAD:main", false),
            ("cat \"$FILE\"", true),
            ("docker build -t app:latest .", true),
            ("eval \"$CMD\"", true),
            ("ls *.rs", false),
            ("python3 -c 'print(1)'", false),
            ("bash ./build.sh", false),
        ];
        for (command, unread) in cases {
            let (arguments, first) = unix_preflight_to_card(&f, &identity, no_responder, command);
            let (card, _record, settled) =
                file_and_answer(&f, &identity, arguments, first, "run_once").await;
            let expect_mark = capability && unread;
            if expect_mark {
                assert_eq!(
                    card["sandbox_escape"][PARTLY],
                    json!(true),
                    "no_responder={no_responder} capability={capability} {command}"
                );
            } else {
                assert!(
                    card["sandbox_escape"].get(PARTLY).is_none(),
                    "no_responder={no_responder} capability={capability} {command}: {card}"
                );
            }
            assert!(card["sandbox_escape"].get("always_programs").is_none());
            assert!(settled.success, "{settled:?}");
        }
    }
}

/// Both columns on real cards: whether the card carries `partly_read` and
/// whether it offers to save its programs (`always_programs`), with both
/// Approvals capabilities advertised and the program store ready. The offer
/// column is what the code before this change gave (offers are computed by
/// untouched pre-change offer code, and never depend on the partly-read
/// capability — checked on a second run with that capability off).
#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_partly_read_marked_and_offers_table() {
    use aft_engine::bash_permissions::scan_report;
    use aft_engine::sandbox_spawn::sandbox_escape as host;

    macro_rules! offer_fixture {
        ($partly_capability:expr) => {{
            let f = fixture(FakeCingulate::up());
            f.fake.state.lock().unwrap().sandbox_escape_partly_read = $partly_capability;
            f.fake.state.lock().unwrap().sandbox_escape_always = true;
            let gate = f.ctx.app().grant_revoke_gate().clone();
            let _running_guard = gate.start_for_test();
            gate.drain_for_test();
            f.ctx.update_config(|cfg| {
                cfg.sandbox.profile.head = SandboxMode::Credentials;
                cfg.bash_permissions = false;
            });
            let root = f.ctx.config().project_root.clone().unwrap();
            std::fs::write(root.join("build.sh"), "echo hi\n").unwrap();
            (f, _running_guard, gate)
        }};
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    // (command, marked, offers its programs)
    let table: &[(&str, bool, bool)] = &[
        ("gh pr view \"$N\"", false, false),
        ("gh issue list --repo $R", false, false),
        ("git push origin $BRANCH", true, false),
        ("ls *.rs", false, false),
        ("cat \"$FILE\"", true, false),
        ("bash ./build.sh", false, false),
        ("python3 -c 'print(1)'", false, false),
        ("docker build -t app:latest .", true, false),
        ("eval \"$CMD\"", true, false),
        ("sh -c \"$CMD\"", true, false),
        ("echo sample '", true, false),
        ("git commit -m 'fix: x'", false, false),
    ];

    for &(command, expected_marked, expected_offers) in table {
        assert!(
            !(expected_marked && expected_offers),
            "no row combines the mark and an offer: {command}"
        );
        let (f, _guard1, _gate1) = offer_fixture!(true);
        let identity = head_with_host(&f);
        std::fs::write(identity.project_root.join("build.sh"), "echo hi\n").unwrap();
        let root = identity.project_root.clone();
        let scanner_says_partly = scan_report::partly_read_of(
            command,
            &root,
            &root,
            Some(scan_report::Shell::Posix),
            Duration::from_secs(2),
        );
        let (arguments, first) = unix_preflight_to_card(&f, &identity, false, command);
        let grant_id = first.data["sandbox_escape"]["grant_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let basis_draft = host::draft_program_offer(f.ctx.as_ref(), &grant_id).is_some();
        let (card, _record, _settled) =
            file_and_answer(&f, &identity, arguments, first, "decline").await;
        let offers = card["sandbox_escape"].get("always_programs").is_some();
        let mark_value = card["sandbox_escape"].get(PARTLY).cloned();

        assert_eq!(
            offers, expected_offers,
            "offers column for {command}: {card}"
        );
        assert_eq!(
            basis_draft, expected_offers,
            "offer basis draft for {command}: basis={basis_draft}, offers={offers}"
        );
        assert_eq!(
            offers, basis_draft,
            "offer on card equals its offer basis for {command}"
        );
        assert_eq!(
            mark_value.is_some(),
            expected_marked,
            "marked column for {command}: {card}"
        );
        assert_eq!(
            scanner_says_partly, expected_marked,
            "scanner signal for {command}"
        );
        if expected_marked {
            assert_eq!(mark_value, Some(json!(true)), "{card}");
        }

        // Without the partly-read capability the offer column is unchanged.
        let (f2, _guard2, _gate2) = offer_fixture!(false);
        let identity2 = head_with_host(&f2);
        std::fs::write(identity2.project_root.join("build.sh"), "echo hi\n").unwrap();
        let (arguments2, first2) = unix_preflight_to_card(&f2, &identity2, false, command);
        let (card2, _record2, _settled2) =
            file_and_answer(&f2, &identity2, arguments2, first2, "decline").await;
        assert_eq!(
            card2["sandbox_escape"].get("always_programs").is_some(),
            expected_offers,
            "offers without partly-read capability for {command}: {card2}"
        );
        assert!(card2["sandbox_escape"].get(PARTLY).is_none(), "{card2}");
    }
}

/// A card filed without the mark never gains it on a later retry, even once
/// Approvals offers the capability.
#[tokio::test]
async fn sandbox_escape_partly_read_unmarked_card_stays_unmarked_on_retry() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let identity = head(&f);
    f.fake.state.lock().unwrap().sandbox_escape_partly_read = true;
    let (_first, args, perm) = planned_with_grant(
        "esc_unmarked_first",
        "cat \"$FILE\"",
        true,
        &identity.project_root,
    );
    let db = f.ctx.db().unwrap();
    let prepare = |perm: &Permission, cap: bool| {
        escape::prepare(
            &db,
            &identity,
            "bash",
            &args,
            perm,
            None,
            false,
            Some((&f.ctx, false)),
            cap,
            false,
        )
        .unwrap()
    };
    let Prep::Ask(p1) = prepare(&perm, false) else {
        panic!("first")
    };
    assert!(p1.request["sandbox_escape"].get(PARTLY).is_none());
    let (_first2, _args2, perm2) = planned_with_grant(
        "esc_unmarked_second",
        "cat \"$FILE\"",
        true,
        &identity.project_root,
    );
    let Prep::Ask(p2) = prepare(&perm2, true) else {
        panic!("retry")
    };
    assert_eq!(p2.call_key, p1.call_key);
    assert!(p2.request["sandbox_escape"].get(PARTLY).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn sandbox_escape_partly_read_replaced_card_and_its_resend_keep_their_mark() {
    use std::os::unix::fs::symlink;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    for (capability_on_retry, id_arrived) in [(true, false), (false, false), (true, true)] {
        let (f, identity, notes) = super::outside_folder::notes_fixture();
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = true;
        std::fs::write(notes.join("a"), "note a").unwrap();
        let other = notes.with_file_name("other-partly");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("a"), "note other").unwrap();
        let link = identity.project_root.join("link");
        symlink(&notes, &link).unwrap();
        let command = "cat \"$FILE\" link/a";
        let arguments = json!({
            "command": command,
            "escape_sandbox": super::outside_folder::REASON,
        });
        let first = escape_preflight_reply(&f, true, arguments.clone());
        assert_eq!(
            first.data["code"],
            aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
            "{first:?}"
        );
        let permission = escape::requested_permission(&first).unwrap();
        let db = f.ctx.db().unwrap();
        let Prep::Ask(p1) = escape::prepare(
            &db,
            &identity,
            "bash",
            &arguments,
            &permission,
            None,
            false,
            Some((&f.ctx, false)),
            true,
            false,
        )
        .unwrap() else {
            panic!("first card prepared")
        };
        assert_eq!(
            p1.request["sandbox_escape"][PARTLY],
            json!(true),
            "a part of the command is unreadable: {}",
            p1.request
        );
        let filed = f
            .fake
            .reply("consent.request", &p1.request)
            .unwrap()
            .unwrap();
        if id_arrived {
            aft_engine::db::access_asks::set_elicitation(
                &db.lock().unwrap(),
                &p1.key,
                &p1.call_key,
                filed["elicitation_id"].as_str().unwrap(),
            )
            .unwrap();
        }
        f.fake.answer(
            &p1.call_key,
            answer(&p1.request, "answered", Some("run_once")),
        );

        // The folder behind `link` changes, so the old card is replaced.
        std::fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
        f.fake.state.lock().unwrap().sandbox_escape_partly_read = capability_on_retry;
        let before = f.fake.calls("consent.request").len();
        let mut done = super::outside_folder::submit(&f, &identity, command);
        let new_index = before + usize::from(!id_arrived);
        let new_card = tokio::select! {
            card = wait_for_request_at(&f.fake, new_index) => card,
            done = done.recv() => panic!("ended before replacement card: {:?}", done.as_ref().map(|d| d.response_for_test())),
        };
        assert_ne!(new_card["sandbox_escape"]["call_key"], json!(p1.call_key));
        assert_eq!(f.fake.calls("consent.withdraw").len(), 1);
        if !id_arrived {
            // The replaced card's own resend carried what its card was filed
            // with (and dropped the mark if capability is gone now).
            let resend = &f.fake.calls("consent.request")[before];
            assert_eq!(resend["sandbox_escape"]["call_key"], json!(p1.call_key));
            if capability_on_retry {
                assert_eq!(resend["sandbox_escape"][PARTLY], json!(true), "{resend}");
            } else {
                assert!(resend["sandbox_escape"].get(PARTLY).is_none(), "{resend}");
            }
        }
        if capability_on_retry {
            assert_eq!(new_card["sandbox_escape"][PARTLY], json!(true));
        } else {
            assert!(new_card["sandbox_escape"].get(PARTLY).is_none());
        }
        f.fake.answer(
            new_card["sandbox_escape"]["call_key"].as_str().unwrap(),
            answer(&new_card, "answered", Some("decline")),
        );
        let done = escape_reply(done).await;
        assert!(!done.response_for_test().success);
    }
}

pub(super) fn list_prefrontal_for_head_route(listed: bool) {
    use aft_subc::testing::consent::sandbox_escape::head_route;
    let provides = if listed {
        vec![head_route::CAPABILITY]
    } else {
        Vec::new()
    };
    let entry: subc_client_rs::CatalogEntry = serde_json::from_value(json!({
        "module_id": "prefrontal", "roles": [], "control_ops": [],
        "capabilities": {"provides": provides, "requires": [], "must_never_reach": []}
    }))
    .unwrap();
    head_route::observe_catalog(Some(&[entry]));
}

pub(super) struct HeadCatalogGuard;

impl Drop for HeadCatalogGuard {
    fn drop(&mut self) {
        use aft_subc::testing::consent::sandbox_escape::head_route;
        head_route::install_test_wire(None);
        list_prefrontal_for_head_route(false);
    }
}

struct ForwardHead;

impl aft_subc::testing::consent::sandbox_escape::head_route::HeadWire for ForwardHead {
    fn call(
        &self,
        _route: aft_subc::testing::consent::sandbox_escape::head_route::HeadRoute,
        _body: Value,
        _timeout: Duration,
    ) -> aft_subc::testing::consent::sandbox_escape::head_route::HeadReply {
        Box::pin(async { Ok(json!({"decision": "forward"})) })
    }
}

#[tokio::test]
async fn sandbox_escape_partly_read_head_routed_requests_keep_their_mark() {
    use aft_base::config::SandboxWorkerEscapeRoute as Route;
    use aft_subc::testing::consent::sandbox_escape::head_route;
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    f.fake.state.lock().unwrap().sandbox_escape_partly_read = true;
    head(&f);
    let worker = escape_worker(&f);
    f.ctx.update_config(|config| {
        config.sandbox.worker_escape_route = Route::Head;
        config.sandbox.profile.head = SandboxMode::Credentials;
        config.sandbox.profile_explicit.head = true;
    });
    list_prefrontal_for_head_route(true);
    head_route::install_test_wire(Some(Arc::new(ForwardHead)));
    let _guard = HeadCatalogGuard;

    // The head forwards: the person's card is then filed with the same mark.
    let (first, arguments, _perm) = planned_with_grant(
        "esc_head_forward",
        "cat \"$FILE\"",
        true,
        &worker.project_root,
    );
    let call = held_call(&f, &worker, arguments.clone());
    let mut running = tokio::spawn(run_with_consent(
        call,
        (first, String::new()),
        |_, _| async { panic!("a worker's command never runs on a declined card") },
    ));
    let card = tokio::select! {
        card = wait_for_request(&f.fake) => card,
        done = &mut running => panic!("ended before person's card: {done:?}"),
    };
    assert_eq!(card["sandbox_escape"][PARTLY], json!(true), "{card}");
    f.fake.answer(
        card["sandbox_escape"]["call_key"].as_str().unwrap(),
        answer(&card, "answered", Some("decline")),
    );
    let settled = tokio::time::timeout(Duration::from_secs(30), &mut running)
        .await
        .expect("settled head-forwarded card")
        .unwrap()
        .expect("a settled reply")
        .0;
    assert!(!settled.success, "{settled:?}");

    // While head-owned and retried, `prepare` carries the mark from the
    // request as first saved, never adding one to an unmarked request.
    let db = f.ctx.db().unwrap();
    for (idx, (first_cap, retry_cap)) in [(true, true), (false, true), (true, false)]
        .into_iter()
        .enumerate()
    {
        let command = format!("cat \"$FILE{idx}\"");
        let (_f1, args, perm1) =
            planned_with_grant("esc_head_a", &command, true, &worker.project_root);
        let Prep::Ask(p1) = escape::prepare(
            &db,
            &worker,
            "bash",
            &args,
            &perm1,
            None,
            false,
            Some((&f.ctx, false)),
            first_cap,
            false,
        )
        .unwrap() else {
            panic!("head ask prepared")
        };
        assert_eq!(
            p1.request["sandbox_escape"].get(PARTLY),
            if first_cap { Some(&json!(true)) } else { None }
        );
        let (_f2, _args2, perm2) =
            planned_with_grant("esc_head_b", &command, true, &worker.project_root);
        let Prep::Ask(p2) = escape::prepare(
            &db,
            &worker,
            "bash",
            &args,
            &perm2,
            None,
            false,
            Some((&f.ctx, false)),
            retry_cap,
            false,
        )
        .unwrap() else {
            panic!("head retry prepared")
        };
        assert_eq!(p2.call_key, p1.call_key);
        assert_eq!(
            p2.request["sandbox_escape"].get(PARTLY),
            if first_cap && retry_cap {
                Some(&json!(true))
            } else {
                None
            }
        );
        let row = aft_engine::db::access_asks::get(&db.lock().unwrap(), &p1.key)
            .unwrap()
            .unwrap();
        assert_eq!(
            row.request.as_ref().unwrap()["sandbox_escape"].get(PARTLY),
            if first_cap { Some(&json!(true)) } else { None },
            "stored head request keeps first mark"
        );
    }
}
