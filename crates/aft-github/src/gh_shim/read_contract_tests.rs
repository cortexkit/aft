use super::*;

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../fixtures/gh_shim/v20-read-vectors.json")).unwrap()
}

fn bulk_vectors() -> Vec<(&'static str, &'static [u8], &'static [u8])> {
    macro_rules! vector {
        ($name:literal) => {
            (
                $name,
                include_bytes!(concat!(
                    "../../fixtures/test-vectors/plexus-read-bulk-v1/read-bulk-requests-contract/",
                    $name,
                    ".json"
                ))
                .as_slice(),
                include_bytes!(concat!(
                    "../../fixtures/test-vectors/plexus-read-bulk-v1/read-bulk-replies-contract/",
                    $name,
                    ".json"
                ))
                .as_slice(),
            )
        };
    }
    vec![
        vector!("repo-get-diff"),
        vector!("search-code"),
        vector!("search-issues"),
        vector!("job-log-range"),
        vector!("refused-response-too-large"),
        vector!("refused-endpoint-not-allowed-path"),
        vector!("refused-denied"),
        vector!("refused-invalid-request"),
        vector!("refused-job-log-download-failed"),
        vector!("refused-job-log-read-limit"),
        vector!("refused-job-log-redirect-refused"),
        vector!("refused-job-log-unavailable"),
        vector!("refused-job-not-finished"),
        vector!("refused-read-dispatch-failed-not-sent"),
        vector!("refused-read-dispatch-failed-unknown"),
        vector!("refused-read-response-invalid"),
        vector!("refused-vendor-error"),
    ]
}

#[test]
fn plexus_read_bulk_requests_encode_each_upstream_vector_byte_for_byte() {
    for (name, request, _) in bulk_vectors() {
        let mut vector: Value = serde_json::from_slice(request).unwrap();
        let parsed = serde_json::from_value::<WireRequest>(vector["request"]["params"].clone());
        if name == "refused-invalid-request" {
            assert!(
                parsed.is_err(),
                "the invalid request must not encode as a typed read"
            );
            continue;
        }
        let parsed = parsed.unwrap();
        vector["request"] = crate::gh_shim_relay::read_call(&parsed, true);
        let mut encoded = serde_json::to_vec_pretty(&vector).unwrap();
        encoded.push(b'\n');
        assert_eq!(encoded, request, "{name}");
    }
}

#[tokio::test]
async fn plexus_read_bulk_replies_use_the_tool_decoder_and_preserve_visible_bytes() {
    use crate::gh_shim_relay::RelayTransport;
    fn visible(request: &WireRequest, reply: &Value) -> (i32, Vec<u8>, String) {
        match executor::decode_reply(request, reply) {
            Ok(reply) => (0, reply.bytes().unwrap(), String::new()),
            Err(error) => (error.status(), Vec::new(), error.message("aft-bot")),
        }
    }
    for (name, request, reply) in bulk_vectors() {
        let request: Value = serde_json::from_slice(request).unwrap();
        let request: WireRequest = serde_json::from_value(request["request"]["params"].clone())
            .unwrap_or_else(|_| {
                assert_eq!(name, "refused-invalid-request");
                // Error replies decode before any request-specific success validation.
                wire(&get())
            });
        let vector: Value = serde_json::from_slice(reply).unwrap();
        let bulk_reply = &vector["reply"];
        let expected = match name {
            "repo-get-diff" => (0, "diff --git a/src/lib.rs b/src/lib.rs\n", ""),
            "search-code" => (0, r#"{"total_count":1,"incomplete_results":false,"items":[{"name":"config.rs","path":"src/config.rs"}],"next_page":null}"#, ""),
            "search-issues" => (0, r#"{"total_count":31,"incomplete_results":false,"items":[{"number":7,"title":"Crash on start"}],"next_page":3}"#, ""),
            "job-log-range" => (0, "test parser::rejects_bad_input ... FAILED\n", ""),
            "refused-response-too-large" => (86, "", "worker read response exceeds 3 MiB; narrow the request: GitHub's reply is larger than 1 MiB and was not returned"),
            "refused-endpoint-not-allowed-path" => (86, "", "worker read endpoint or field path is not allowed; the read was not sent: this argument is not one GitHub bot reads serve"),
            "refused-denied" => (86, "", "grant_action_selector: governance denied the connector operation"),
            "refused-invalid-request" => (86, "", "invalid_request: github_read requires only action, repository (string or string array), and args (object)"),
            "refused-job-log-download-failed" | "refused-job-log-redirect-refused" => (1, "", "the download failed; retry later"),
            "refused-job-log-read-limit" => (1, "", "the log is over the read limit"),
            "refused-job-log-unavailable" => (1, "", "GitHub has no log for this job"),
            "refused-job-not-finished" => (1, "", "the job hasn't finished"),
            "refused-read-dispatch-failed-not-sent" | "refused-read-dispatch-failed-unknown" => (1, "", "read_dispatch_failed: GitHub read dispatch did not complete"),
            "refused-read-response-invalid" => (1, "", "read_response_invalid: GitHub returned an unusable read response"),
            "refused-vendor-error" => (1, "", "HTTP 404: GitHub refused the read"),
            _ => unreachable!(),
        };
        for bulk in [false, true] {
            let daemon =
                crate::gh_shim_relay::tests::fake_daemon_with_read_reply(bulk_reply.clone(), bulk)
                    .await;
            let transport = daemon.transport().await;
            let reply = transport
                .plexus(
                    "/p",
                    name,
                    None,
                    crate::gh_shim_relay::read_call(&request, false),
                )
                .await
                .unwrap();
            assert_eq!(&reply, bulk_reply, "{name}, bulk={bulk}");
            assert_eq!(
                daemon.requests().last(),
                Some(&crate::gh_shim_relay::read_call(&request, bulk)),
                "{name}, bulk={bulk}"
            );
            assert_eq!(
                visible(&request, &reply),
                (
                    expected.0,
                    expected.1.as_bytes().to_vec(),
                    expected.2.into()
                ),
                "{name}, bulk={bulk}"
            );
        }
    }
}

#[test]
fn plexus_read_bulk_refusals_retry_only_the_three_safe_read_vectors() {
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "aft-bot".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: None,
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(5),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    for (name, _, bytes) in bulk_vectors()
        .into_iter()
        .filter(|(name, _, _)| name.starts_with("refused-"))
    {
        let fixture: Value = serde_json::from_slice(bytes).unwrap();
        let clock = std::cell::Cell::new(std::time::Instant::now());
        let mut attempts = 0;
        let mut sleeps = Vec::new();
        let error = executor::execute_read_with_clock(
            &context,
            &get(),
            &mut |_, _| {
                attempts += 1;
                Ok(fixture["reply"].clone())
            },
            &mut || clock.get(),
            &mut |delay| {
                sleeps.push(delay);
                clock.set(clock.get() + delay);
            },
        )
        .unwrap_err();
        let retry = matches!(
            name,
            "refused-read-dispatch-failed-not-sent"
                | "refused-read-dispatch-failed-unknown"
                | "refused-read-response-invalid"
        );
        assert_eq!(attempts, if retry { 3 } else { 1 }, "{name}");
        assert_eq!(
            sleeps,
            if retry {
                vec![Duration::from_millis(100), Duration::from_millis(200)]
            } else {
                vec![]
            },
            "{name}"
        );
        if matches!(name, "refused-denied" | "refused-invalid-request") {
            assert!(matches!(error, ReadError::Refused(_)), "{name}: {error:?}");
            assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
        }
    }
}

#[test]
fn plexus_read_bulk_job_refusals_preserve_run_logs_and_single_job_exits() {
    for (name, _, bytes) in bulk_vectors() {
        let reason = match name {
            "refused-job-not-finished" => "the job hasn't finished",
            "refused-job-log-unavailable" => "GitHub has no log for this job",
            "refused-job-log-read-limit" => "the log is over the read limit",
            "refused-job-log-redirect-refused" | "refused-job-log-download-failed" => {
                "the download failed; retry later"
            }
            _ => continue,
        };
        let fixture: Value = serde_json::from_slice(bytes).unwrap();
        for single in [false, true] {
            let raw = if single {
                vec!["run", "view", "--job", "42", "--log"]
            } else {
                vec!["run", "view", "8", "--log"]
            };
            let plan = plan(
                &raw.into_iter().map(OsString::from).collect::<Vec<_>>(),
                "cortexkit/aft",
            )
            .unwrap();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut ids = Vec::new();
            let refused_job = json!({"id":42,"name":"refused job"});
            let status = render::run_with_io(
                &plan,
                &mut |request| match request {
                    ReadRequest::Get { .. } => Ok(ReadReply::Get(GetReply { status: 200, body: if single { refused_job.clone() } else { json!({"jobs":[{"id":1,"name":"first"},refused_job,{"id":3,"name":"last"}]}) }, next_page: None })),
                    ReadRequest::JobLog { job_id, .. } => {
                        ids.push(*job_id);
                        if *job_id == 42 {
                            executor::decode_reply(&wire(request), &fixture["reply"])
                        } else {
                            Ok(ReadReply::JobLog(LogReply { body: "kept\n".into(), offset: 0, length: 5, total_bytes: 5 }))
                        }
                    }
                    _ => panic!("unexpected request {request:?}"),
                },
                &mut output,
                &mut diagnostics,
                &mut |_| panic!("job-log refusals are terminal"),
            ).unwrap();
            assert_eq!(
                status,
                if !single && name == "refused-job-log-unavailable" {
                    0
                } else {
                    1
                },
                "{name}"
            );
            assert_eq!(
                output,
                if single {
                    b"".as_slice()
                } else {
                    b"first\tUNKNOWN STEP\tkept\nlast\tUNKNOWN STEP\tkept\n".as_slice()
                },
                "{name}"
            );
            assert_eq!(
                String::from_utf8(diagnostics).unwrap(),
                format!("refused job: no log ({reason})\n"),
                "{name}"
            );
            assert_eq!(ids, if single { vec![42] } else { vec![1, 42, 3] });
        }
    }
}

#[tokio::test]
async fn plexus_read_bulk_too_large_vector_keeps_the_legacy_tool_retryable() {
    use crate::gh_shim_relay::RelayTransport;
    let (_, request, reply) = bulk_vectors()
        .into_iter()
        .find(|(name, _, _)| *name == "refused-response-too-large")
        .unwrap();
    let request: Value = serde_json::from_slice(request).unwrap();
    let request: WireRequest =
        serde_json::from_value(request["request"]["params"].clone()).unwrap();
    let reply: Value = serde_json::from_slice(reply).unwrap();
    let daemon =
        crate::gh_shim_relay::tests::fake_daemon_with_read_reply(reply["reply"].clone(), false)
            .await;
    let transport = daemon.transport().await;
    let tool = crate::gh_shim_relay::read_call(&request, false);
    let reply = transport
        .plexus("/p", "size-refusal", None, tool.clone())
        .await
        .unwrap();
    assert_eq!(daemon.requests().last(), Some(&tool));
    for transmission in ["sent", "not_sent"] {
        let mut reply = reply.clone();
        reply["error"]["transmission"] = json!(transmission);
        let error = executor::decode_reply(&request, &reply).unwrap_err();
        assert!(matches!(error, ReadError::ResponseTooLarge(_)), "{error:?}");
        assert_eq!(error.message("aft-bot"), "worker read response exceeds 3 MiB; narrow the request: GitHub's reply is larger than 1 MiB and was not returned");
    }
    let mut invalid = reply;
    invalid["error"]["transmission"] = json!("unknown");
    assert!(executor::decode_reply(&request, &invalid)
        .unwrap_err()
        .message("aft-bot")
        .contains("unexpected transmission"));
}

fn get() -> ReadRequest {
    ReadRequest::Get {
        path: "/repos/cortexkit/aft/pulls/7/files".into(),
        accept: None,
    }
}

#[test]
fn review_encoded_slash_is_limited_to_endpoint_name_segments() {
    for path in [
        "branches/release%2F1.x/protection/required_status_checks",
        "releases/tags/release%2fv1",
        "commits/release%2F1.x/status",
    ] {
        let request = ReadRequest::Get {
            path: format!("/repos/cortexkit/aft/{path}"),
            accept: None,
        };
        assert!(
            executor::wire_request("cortexkit/aft", &request).is_ok(),
            "{path}"
        );
        assert!(
            plan(
                &[
                    OsString::from("api"),
                    OsString::from(format!("repos/cortexkit/aft/{path}"))
                ],
                "cortexkit/aft"
            )
            .is_ok(),
            "{path}"
        );
    }
    for path in [
        "/repos/cortexkit%2Faft/issues",
        "/repos/cortexkit/aft%2Fother/issues",
        "/repos/cortexkit/aft/branches%2Frelease/1.x/protection/required_status_checks",
        "/repos/cortexkit/aft/branches/release%2F1.x/protection%2Frequired_status_checks",
        "/repos/cortexkit/aft/releases%2Ftags/release%2Fv1",
        "/repos/cortexkit/aft/releases/tags/release%252Fv1",
        "/repos/cortexkit/aft/issues/42%2Fcomments",
        "/repos/cortexkit/aft/releases/tags/release%2F..%2Fissues",
        "/repos/cortexkit/aft/branches/%2Frelease/protection/required_status_checks",
    ] {
        let request = ReadRequest::Get {
            path: path.into(),
            accept: None,
        };
        assert!(
            executor::wire_request("cortexkit/aft", &request).is_err(),
            "{path}"
        );
        assert!(
            plan(
                &[OsString::from("api"), OsString::from(path)],
                "cortexkit/aft"
            )
            .is_err(),
            "{path}"
        );
    }
}
fn wire(request: &ReadRequest) -> WireRequest {
    executor::wire_request("cortexkit/aft", request).unwrap()
}
fn decode(value: &Value) -> Result<ReadReply, ReadError> {
    executor::decode_reply(&wire(&get()), value)
}

#[test]
fn read_draft_success_reads_result_not_mcp_presentation_or_structured_content() {
    let mut vector = vectors()["get_success"].clone();
    vector["structuredContent"] = json!({"status":404,"body":"must not be used"});
    let ReadReply::Get(reply) = decode(&vector).unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, json!([{"filename":"src/lib.rs"}]));
    assert_eq!(reply.next_page, Some(2));
    let missing = json!({"content":[{"type":"text","text":serde_json::to_string(&vectors()["get_success"]).unwrap()}],"isError":false});
    assert_eq!(decode(&missing).unwrap_err().status(), 86);
}

macro_rules! refusal_test {
    ($name:ident, $code:literal, $message:literal) => {
        #[test]
        fn $name() {
            let error = decode(&vectors()[$code]).unwrap_err();
            assert_eq!(error.status(), 86);
            assert!(
                error.message("aft-bot").contains($message),
                "{}",
                error.message("aft-bot")
            );
            assert!(!error.message("aft-bot").contains('\n'));
        }
    };
}
refusal_test!(
    read_draft_budget_refusal,
    "read_budget_exhausted",
    "read budget for aft-bot used up; retry in 30 min"
);
refusal_test!(
    read_draft_repository_not_visible_refusal,
    "repository_not_visible",
    "repository is not visible to the scoped bot"
);
refusal_test!(
    read_draft_endpoint_not_allowed_refusal,
    "endpoint_not_allowed",
    "field query.secret is not allowed"
);
refusal_test!(
    read_draft_response_too_large_refusal,
    "response_too_large",
    "exceeds 3 MiB; narrow the request"
);
refusal_test!(
    read_draft_agent_identity_required_refusal,
    "agent_identity_required",
    "requires a bot identity on the stamped route"
);

#[test]
fn read_draft_vendor_error_uses_gh_failure_status_and_http_status_message() {
    let error = decode(&vectors()["vendor_error"]).unwrap_err();
    assert_eq!(error.status(), 1);
    assert_eq!(error.message("ignored"), "HTTP 404: GitHub answered 404");
}

#[test]
fn read_draft_malformed_and_unknown_refusals_fail_closed_by_code() {
    for (value, code) in [
        (
            json!({"isError":true,"error":{"code":"future_code","message":"future","transmission":"not_sent"}}),
            "future_code",
        ),
        (
            json!({"isError":false,"structuredContent":{"status":200,"body":{},"next_page":null}}),
            "missing",
        ),
        (
            json!({"isError":true,"error":{"code":"endpoint_not_allowed","message":"no field","transmission":"not_sent"}}),
            "endpoint_not_allowed",
        ),
        // A lean reply (no `isError`, see `lean_replies_decode_by_their_facade_member`)
        // with neither facade member is still malformed.
        (json!({"structuredContent":{"status":200}}), "missing"),
        (json!({"isError":"no","result":{}}), "missing"),
    ] {
        let error = decode(&value).unwrap_err();
        assert_eq!(error.status(), 86);
        assert!(error.message("bot").contains(&format!("code {code}")));
    }
    let mut vector = vectors()["agent_identity_required"].clone();
    vector["error"]["message"] = json!("one\ntwo\rthree");
    let message = decode(&vector).unwrap_err().message("bot");
    assert!(!message.contains(['\n', '\r']));
}

#[test]
fn read_draft_transmission_guard_rejects_refusal_and_vendor_mismatches() {
    for code in [
        "read_budget_exhausted",
        "repository_not_visible",
        "endpoint_not_allowed",
        "agent_identity_required",
        "vendor_error",
    ] {
        let mut vector = vectors()[code].clone();
        vector["error"]["transmission"] = json!(if code == "vendor_error" {
            "not_sent"
        } else {
            "sent"
        });
        let error = decode(&vector).unwrap_err();
        assert_eq!(error.status(), 86);
        assert!(error.message("bot").contains("unexpected transmission"));
        assert!(error.message("bot").contains(code));
    }
}

#[test]
fn actions_log_refusals_decode_as_readable_job_errors() {
    // Plexus can return lean errors without an MCP presentation wrapper.
    let unavailable = br#"{"error":{"code":"job_log_unavailable","message":"job_log_unavailable","transmission":"sent"}}"#;
    assert_eq!(
        decode(&serde_json::from_slice(unavailable).unwrap())
            .unwrap_err()
            .message("bot"),
        "GitHub has no log for this job"
    );
    for (code, expected) in [
        ("job_not_finished", "the job hasn't finished"),
        ("job_log_unavailable", "GitHub has no log for this job"),
        (
            "job_log_redirect_refused",
            "the download failed; retry later",
        ),
        ("job_log_read_limit", "the log is over the read limit"),
        (
            "job_log_download_failed",
            "the download failed; retry later",
        ),
    ] {
        let value = json!({"error":{"code":code,"message":code,"transmission":"sent"}});
        let error = decode(&value).unwrap_err();
        assert!(matches!(error, ReadError::JobLog { .. }), "{error:?}");
        assert_eq!(error.status(), 1);
        assert_eq!(error.message("bot"), expected);
        let mut readable = value.clone();
        readable["error"]["message"] = json!("Readable upstream reason");
        assert_eq!(decode(&readable).unwrap_err().message("bot"), expected);
        for (transmission, reason) in [
            (json!("not_sent"), "unexpected transmission"),
            (json!("unknown"), "unexpected transmission"),
            (json!(null), "transmission is missing"),
        ] {
            let mut invalid = value.clone();
            invalid["error"]["transmission"] = transmission;
            let error = decode(&invalid).unwrap_err();
            assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
            assert_eq!(
                error.message("bot"),
                format!("malformed Plexus github_read reply (code {code}): {reason}")
            );
        }
    }
}

#[test]
fn actions_log_dispatch_failure_accepts_nested_and_top_level_transmission() {
    let legacy = br#"{"error":{"code":"read_dispatch_failed","outcome":{"transmission":"unknown","code":null,"message":"connection dropped"}}}"#;
    let mut value: Value = serde_json::from_slice(legacy).unwrap();
    for top_level in [false, true] {
        if top_level {
            value["error"]["transmission"] = json!("unknown");
        }
        let error = decode(&value).unwrap_err();
        assert_eq!(error.status(), 1);
        assert_eq!(
            error.message("bot"),
            "read_dispatch_failed: connection dropped"
        );
    }
    value["error"]["transmission"] = json!("not_sent");
    value["error"]["message"] = json!("top-level reason");
    assert_eq!(
        decode(&value).unwrap_err().message("bot"),
        "read_dispatch_failed: top-level reason"
    );
    value["error"]["transmission"] = json!("future");
    assert_eq!(decode(&value).unwrap_err().status(), REFUSAL_EXIT_STATUS);
}

pub(super) const READ_DISPATCH_FAILURE_CASES: &[(&str, &[u8], i32, &str)] = &[
    (
        "permanent Plexus refusal",
        br#"{"error":{"code":"read_dispatch_failed","outcome":{"code":"handle_credential_unresolvable{class: permanent}","message":"GitHub read dispatch did not complete","retryable":false,"transmission":"not_sent"},"retryable":false,"transmission":"not_sent"}}"#,
        REFUSAL_EXIT_STATUS,
        "read_dispatch_failed: the GitHub read was not sent, and trying again won't help (handle_credential_unresolvable{class: permanent})",
    ),
    (
        "explicitly retryable",
        br#"{"error":{"code":"read_dispatch_failed","outcome":{"code":"transport_transient","message":"connection dropped","retryable":true,"transmission":"not_sent"},"retryable":true,"transmission":"not_sent"}}"#,
        1,
        "read_dispatch_failed: connection dropped",
    ),
    (
        "legacy nested reply",
        br#"{"error":{"code":"read_dispatch_failed","outcome":{"transmission":"unknown","code":null,"message":"connection dropped"}}}"#,
        1,
        "read_dispatch_failed: connection dropped",
    ),
    (
        "legacy top-level transmission",
        br#"{"error":{"code":"read_dispatch_failed","transmission":"unknown","outcome":{"transmission":"unknown","code":null,"message":"connection dropped"}}}"#,
        1,
        "read_dispatch_failed: connection dropped",
    ),
    (
        "top-level false with empty reason code",
        br#"{"error":{"code":"read_dispatch_failed","message":"top-level reason","retryable":false,"transmission":"not_sent","outcome":{"code":"","retryable":true}}}"#,
        REFUSAL_EXIT_STATUS,
        "read_dispatch_failed: the GitHub read was not sent, and trying again won't help (top-level reason)",
    ),
    (
        "nested false with non-string reason code",
        br#"{"error":{"code":"read_dispatch_failed","message":"top-level reason","retryable":true,"outcome":{"code":null,"retryable":false,"transmission":"not_sent"}}}"#,
        REFUSAL_EXIT_STATUS,
        "read_dispatch_failed: the GitHub read was not sent, and trying again won't help (top-level reason)",
    ),
    (
        "permanent refusal with unknown transmission",
        br#"{"error":{"code":"read_dispatch_failed","outcome":{"code":"dispatch_failed","message":"connection dropped","retryable":false,"transmission":"unknown"},"retryable":false,"transmission":"unknown"}}"#,
        REFUSAL_EXIT_STATUS,
        "read_dispatch_failed: connection dropped",
    ),
    (
        "non-boolean top-level retryable",
        br#"{"error":{"code":"read_dispatch_failed","message":"connection dropped","transmission":"not_sent","retryable":"false","outcome":{"retryable":false}}}"#,
        REFUSAL_EXIT_STATUS,
        "malformed Plexus github_read reply (code read_dispatch_failed): error.retryable must be a boolean",
    ),
    (
        "non-boolean nested retryable",
        br#"{"error":{"code":"read_dispatch_failed","message":"connection dropped","transmission":"not_sent","retryable":false,"outcome":{"retryable":null}}}"#,
        REFUSAL_EXIT_STATUS,
        "malformed Plexus github_read reply (code read_dispatch_failed): error.outcome.retryable must be a boolean",
    ),
];

#[test]
fn read_dispatch_failure_decodes_retryability_and_reason() {
    for &(case, bytes, status, message) in READ_DISPATCH_FAILURE_CASES {
        let value = serde_json::from_slice(bytes).unwrap();
        let error = decode(&value).unwrap_err();
        assert_eq!(error.status(), status, "{case}");
        assert_eq!(error.message("bot"), message, "{case}");
    }
}

/// As Plexus recorded it: the person has not given the bot this permission.
#[test]
fn a_read_without_the_persons_permission_says_who_gives_it() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../fixtures/gh_shim/bot-permission-not-given-v1/github-read.json"
    ))
    .unwrap();
    let error = decode(&recorded["reply"]).unwrap_err();
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
    assert_eq!(
        error.message("bot"),
        "read_dispatch_failed: Your GitHub bot doesn't have the permission for this yet (github.issue.get on org/repo). The person gives it on an approval card."
    );
}

/// As Plexus recorded it: the bot's App can't use the repository at GitHub.
#[test]
fn a_read_the_bots_app_cannot_make_shows_the_services_own_sentence() {
    let recorded: Value = serde_json::from_str(include_str!(
        "../../fixtures/gh_shim/bot-permission-not-given-v1/scope-unavailable-github-read.json"
    ))
    .unwrap();
    let sentence = recorded["reply"]["error"]["outcome"]["message"]
        .as_str()
        .unwrap();
    let error = decode(&recorded["reply"]).unwrap_err();
    assert_eq!(error.status(), REFUSAL_EXIT_STATUS);
    assert_eq!(
        error.message("bot"),
        format!("read_dispatch_failed: {sentence}")
    );
}

#[test]
fn actions_log_invalid_response_needs_no_transmission() {
    let value = br#"{"error":{"code":"read_response_invalid","message":"invalid response body"}}"#;
    let error = decode(&serde_json::from_slice(value).unwrap()).unwrap_err();
    assert_eq!(error.status(), 1);
    assert_eq!(
        error.message("bot"),
        "read_response_invalid: invalid response body"
    );
}

#[test]
fn read_draft_root_is_empty_and_lone_slash_never_reaches_transport() {
    let argv = [OsString::from("api"), OsString::from("/")];
    assert!(plan(&argv, "cortexkit/aft").is_err());
    let root = wire(&ReadRequest::Get {
        path: "/repos/cortexkit/aft".into(),
        accept: None,
    });
    assert_eq!(
        serde_json::to_value(root).unwrap(),
        json!({"action":"github.repo.get","repository":"cortexkit/aft","args":{"path":"","accept":"application/vnd.github+json"}})
    );
    for path in [
        "/",
        "/repos/cortexkit/aft/",
        "/repos/other/repo/issues",
        "https://api.github.com/repos/cortexkit/aft/issues",
        "/repos/cortexkit/aft/a/../issues",
        "/repos/cortexkit/aft/a%2Fb",
    ] {
        assert!(
            executor::wire_request(
                "cortexkit/aft",
                &ReadRequest::Get {
                    path: path.into(),
                    accept: None
                }
            )
            .is_err(),
            "{path}"
        );
    }
    let mut relative = wire(&get());
    if let WireRequest::Get { args, .. } = &mut relative {
        args.path = "/".into();
    }
    assert!(relative.validate().is_err());
}

#[test]
fn read_draft_queries_are_flat_and_accept_mime_values_are_exact() {
    let request = wire(&ReadRequest::Get {
        path: "/repos/cortexkit/aft/issues?q=a%20b&state=open".into(),
        accept: None,
    });
    assert_eq!(
        serde_json::to_value(request).unwrap()["args"]["query"],
        json!({"q":"a b","state":"open"})
    );
    assert!(executor::wire_request(
        "cortexkit/aft",
        &ReadRequest::Get {
            path: "/repos/cortexkit/aft/issues?a=1&a=2".into(),
            accept: None
        }
    )
    .is_err());
    for (accept, mime) in [
        ("diff", "application/vnd.github.diff"),
        ("patch", "application/vnd.github.patch"),
        ("raw", "application/vnd.github.raw+json"),
    ] {
        let request = wire(&ReadRequest::Get {
            path: "/repos/cortexkit/aft/pulls/7".into(),
            accept: Some(accept.into()),
        });
        assert_eq!(
            serde_json::to_value(&request).unwrap()["args"]["accept"],
            mime
        );
        let result = executor::decode_reply(
            &request,
            &json!({"isError":false,"result":{"status":200,"body":"text\n","next_page":null}}),
        )
        .unwrap();
        assert_eq!(result.bytes().unwrap(), b"text\n");
    }
}

#[test]
fn read_draft_search_and_logs_use_exact_args_and_reply_types() {
    let request = wire(&ReadRequest::Search {
        action: "github.search.issues".into(),
        query: "needle is:issue".into(),
        page: 1,
        per_page: 30,
    });
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"action":"github.search.issues","repository":"cortexkit/aft","args":{"q":"needle is:issue","page":1,"per_page":30}})
    );
    assert!(matches!(
        executor::decode_reply(&request, &vectors()["search_success"]).unwrap(),
        ReadReply::Search(SearchReply {
            total_count: 1,
            incomplete_results: false,
            ..
        })
    ));
    let request = wire(&ReadRequest::JobLog {
        job_id: 42,
        range: Some(ByteRange {
            offset: 0,
            length: 1_048_576,
        }),
    });
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"action":"github.actions.job_log","repository":"cortexkit/aft","args":{"job_id":42,"offset":0,"length":1048576}})
    );
    assert!(matches!(
        executor::decode_reply(&request, &vectors()["log_success"]).unwrap(),
        ReadReply::JobLog(LogReply {
            offset: 0,
            length: 6,
            total_bytes: 6,
            ..
        })
    ));
    let tail = wire(&ReadRequest::JobLog {
        job_id: 42,
        range: None,
    });
    assert_eq!(
        serde_json::to_value(tail).unwrap()["args"],
        json!({"job_id":42})
    );
}

#[test]
fn read_draft_log_metadata_and_next_page_are_not_optional_or_inferred() {
    let request = wire(&ReadRequest::JobLog {
        job_id: 42,
        range: Some(ByteRange {
            offset: 0,
            length: 1_048_576,
        }),
    });
    for result in [
        json!({"body":"x","offset":0,"length":1}),
        json!({"body":"x","offset":1,"length":1,"total_bytes":2}),
        json!({"body":"x","offset":0,"length":3,"total_bytes":2}),
    ] {
        assert_eq!(
            executor::decode_reply(&request, &json!({"isError":false,"result":result}))
                .unwrap_err()
                .status(),
            86
        );
    }
    for next in [
        json!("https://other.example"),
        json!("/repos/other/repo/issues"),
        json!(0),
        json!(-1),
    ] {
        assert_eq!(
            decode(&json!({"isError":false,"result":{"status":200,"body":[],"next_page":next}}))
                .unwrap_err()
                .status(),
            86
        );
    }
    assert_eq!(
        decode(&json!({"isError":false,"result":{"status":200,"body":[]}}))
            .unwrap_err()
            .status(),
        86
    );
}

#[test]
fn read_draft_oversized_success_is_refused_and_error_content_is_never_decoded() {
    let response = json!({"isError":false,"result":{"status":200,"body":"a".repeat(read_contract::MAX_READ_REPLY_BYTES as usize + 1),"next_page":null}});
    assert_eq!(decode(&response).unwrap_err().status(), 86);
    let request = wire(&get());
    let mut value = vectors()["vendor_error"].clone();
    value["content"] =
        json!([{"type":"text","text":serde_json::to_string(&vectors()["get_success"]).unwrap()}]);
    assert_eq!(
        executor::decode_reply(&request, &value)
            .unwrap_err()
            .status(),
        1
    );
}

#[test]
fn read_draft_executor_crosses_real_daemon_framing_without_identity_or_retries() {
    use std::sync::Arc;
    let daemon = relay_client::tests::FakeRelayDaemon::spawn(Arc::new(|body| {
        assert_eq!(body["op"], crate::gh_shim_relay::READ_REQUEST_OPERATION);
        assert_eq!(
            body["params"],
            json!({"ticket":"opaque-command-ticket","request":{"action":"github.repo.get","repository":"cortexkit/aft","args":{"path":"pulls/7/files","accept":"application/vnd.github+json"}}})
        );
        json!({"op":crate::gh_shim_relay::READ_REQUEST_OPERATION,"status":"ok","data":vectors()["get_success"]})
    }));
    let dir = tempfile::tempdir().unwrap();
    let connection = dir.path().join("connection.json");
    daemon.write_connection_file(&connection);
    let binding = AgentBinding {
        repo: "cortexkit/aft".into(),
        agent_id: "must-not-be-transmitted".into(),
    };
    let relay = RelayContext {
        worker_broker: None,
        connection_file: Some(connection),
        ticket: Some("opaque-command-ticket".into()),
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(5),
    };
    let context = ExecutionContext {
        binding: &binding,
        relay: &relay,
    };
    let reply = execute_read(&context, &get()).unwrap();
    assert_eq!(reply.next_page(), Some(2));
    assert_eq!(daemon.requests.lock().unwrap().len(), 1);
}

#[test]
fn audit_encoded_reserved_bytes_are_rejected_by_the_shared_api_contract() {
    for encoded in [
        "%3a", "%3A", "%3f", "%3F", "%23", "%2f", "%2F", "%2e", "%2E",
    ] {
        let request = WireRequest::Get {
            repository: "cortexkit/aft".into(),
            args: GetArgs {
                path: format!("compare/main{encoded}other...topic"),
                query: BTreeMap::new(),
                accept: Accept::Json,
            },
        };
        assert!(request.validate().is_err(), "{encoded}");
    }
    assert!(wire(&ReadRequest::Get {
        path: "/repos/cortexkit/aft/compare/main...topic".into(),
        accept: None
    })
    .validate()
    .is_ok());
}

#[test]
fn a_colon_is_literal_after_the_first_segment_and_never_a_scheme_or_port() {
    let request = |path: &str| WireRequest::Get {
        repository: "cortexkit/aft".into(),
        args: GetArgs {
            path: path.into(),
            query: BTreeMap::new(),
            accept: Accept::Json,
        },
    };
    let tree = "git/trees/0123456789abcdef0123456789abcdef01234567:crates";
    assert!(request(tree).validate().is_ok());
    wire(&ReadRequest::Get {
        path: format!("/repos/cortexkit/aft/{tree}"),
        accept: None,
    });
    for path in [
        "https://api.github.com/repos/other/repo",
        "https:/api.github.com",
        "contents/https://example.com",
        "host:80/issues",
        ":80/issues",
        "git/trees/main%3Acrates",
        "git/trees/main%3acrates",
    ] {
        assert!(request(path).validate().is_err(), "{path}");
        #[cfg(unix)]
        assert!(request(path).canonicalize_worker_path().is_err(), "{path}");
    }
    #[cfg(unix)]
    {
        let mut canonical = request(tree);
        canonical.canonicalize_worker_path().unwrap();
        assert_eq!(canonical, request(tree));
    }
}

#[test]
fn audit_search_boolean_operators_and_parentheses_cannot_escape_appended_repo() {
    for q in [
        "needle OR other",
        "needle AND other",
        "needle NOT other",
        "needle or other",
        "(needle)",
        "needle OR (other)",
        "\"OR\"",
        "\"a (label)\"",
    ] {
        let request = WireRequest::Code {
            repository: "cortexkit/aft".into(),
            args: SearchArgs {
                q: q.into(),
                page: Some(1),
                per_page: Some(30),
            },
        };
        assert!(request.validate().is_err(), "{q}");
    }
    assert!(read_contract::validate_search("needle language:Rust is:open").is_ok());
}

#[test]
fn audit_search_repo_org_user_qualifiers_have_one_shared_guard() {
    for q in [
        "needle repo:other/repo",
        "needle org:other",
        "needle user:other",
        "\"repo:other/repo\"",
        "REPO:other/repo",
        "-repo:other/repo",
    ] {
        assert!(read_contract::validate_search(q).is_err(), "{q}");
    }
    assert!(read_contract::validate_search("needle").is_ok());
}

#[test]
fn audit_search_unclosed_quotes_are_rejected() {
    for q in ["needle \"", "label:\"unfinished"] {
        assert!(read_contract::validate_search(q).is_err(), "{q}");
    }
    assert!(read_contract::validate_search("label:\"two words\" needle").is_ok());
    assert!(read_contract::validate_search(r#"label:"a\"b" needle"#).is_err());
}

#[test]
fn audit_identity_lookup_reports_missing_connection_bad_ticket_and_old_daemon() {
    use std::sync::Arc;
    let missing = RelayContext {
        worker_broker: None,
        connection_file: None,
        ticket: Some("bad-ticket".into()),
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_secs(1),
    };
    assert!(relay_client::worker_session(&missing)
        .unwrap_err()
        .contains("connection"));
    for (code, message) in [
        ("ticket_unknown", "no live command ticket"),
        (
            "operation_unknown",
            "old daemon has no session context operation",
        ),
    ] {
        let daemon = relay_client::tests::FakeRelayDaemon::spawn(Arc::new(move |body| {
            assert_eq!(body["op"], crate::gh_shim_relay::SESSION_CONTEXT_OPERATION);
            assert_eq!(body["params"], json!({"ticket":"bad-ticket"}));
            json!({"op":crate::gh_shim_relay::SESSION_CONTEXT_OPERATION,"status":"error","data":{"refusal_code":code,"message":message}})
        }));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("connection.json");
        daemon.write_connection_file(&file);
        let context = RelayContext {
            worker_broker: None,
            connection_file: Some(file),
            ticket: Some("bad-ticket".into()),
            transient_delays: [Duration::ZERO; 2],
            relay_budget: Duration::from_secs(1),
        };
        assert!(relay_client::worker_session(&context)
            .unwrap_err()
            .contains(message));
        assert_eq!(daemon.requests.lock().unwrap().len(), 1);
    }
}

#[test]
fn audit_search_backslashes_are_refused_without_assuming_github_escape_rules() {
    for q in [
        r"needle\path",
        r"needle\\path",
        r#"label:"a\"b""#,
        r"needle\",
        r"needle\q",
    ] {
        let error = read_contract::validate_search(q).unwrap_err();
        assert!(error.contains("backslashes"), "{q}: {error}");
    }
    assert!(read_contract::validate_search("label:\"two words\" needle").is_ok());
}

#[test]
fn audit_identity_timeout_does_not_claim_the_command_was_not_run() {
    use std::sync::Arc;
    let daemon = relay_client::tests::FakeRelayDaemon::spawn(Arc::new(|_| Value::Null));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connection.json");
    daemon.write_connection_file(&file);
    let relay = RelayContext {
        worker_broker: None,
        connection_file: Some(file),
        ticket: Some("ticket".into()),
        transient_delays: [Duration::ZERO; 2],
        relay_budget: Duration::from_millis(500),
    };
    let error = relay_client::worker_session(&relay).unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    assert!(!error.contains("command was not run"), "{error}");
    assert!(
        error.contains("caller identity was not established"),
        "{error}"
    );
    assert_eq!(daemon.requests.lock().unwrap().len(), 1);
}

#[test]
fn audit_native_permission_combines_canary_and_daemon_worker_evidence() {
    use std::sync::Arc;
    for (data, worker) in [
        (json!({"worker":false,"head":true}), false),
        (json!({"worker":false}), false),
        (json!({"worker":true,"head":false}), true),
    ] {
        let daemon = relay_client::tests::FakeRelayDaemon::spawn(Arc::new(
            move |body| json!({"op":body["op"],"status":"ok","data":data}),
        ));
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("connection.json");
        daemon.write_connection_file(&file);
        let context = RelayContext {
            worker_broker: None,
            connection_file: Some(file),
            ticket: Some("ticket".into()),
            transient_delays: [Duration::ZERO; 2],
            relay_budget: Duration::from_secs(1),
        };
        for sandboxed in [false, true] {
            let permission = super::super::native_guard::permission_with(
                &context,
                super::super::native_guard::ShellSignals {
                    sandboxed,
                    worker_marked: false,
                },
                relay_client::worker_session,
            );
            assert_eq!(permission.is_ok(), !sandboxed && !worker);
        }
    }
}

fn log_request(range: Option<(u64, u64)>) -> WireRequest {
    wire(&ReadRequest::JobLog {
        job_id: 42,
        range: range.map(|(offset, length)| ByteRange { offset, length }),
    })
}

fn decode_log(request: &WireRequest, result: Value) -> Result<ReadReply, ReadError> {
    executor::decode_reply(request, &json!({"isError":false,"result":result}))
}

// Plexus counts offset/length/total_bytes in raw log bytes but returns display
// text: ANSI codes stripped, so the body is shorter than the raw length.
#[test]
fn job_log_reply_with_ansi_stripped_body_shorter_than_raw_length_is_accepted() {
    let raw = b"\x1b[31merror\x1b[0m\n";
    let reply = decode_log(
        &log_request(Some((0, 1_048_576))),
        json!({"body":"error\n","offset":0,"length":raw.len(),"total_bytes":raw.len()}),
    )
    .unwrap();
    assert_eq!(
        reply,
        ReadReply::JobLog(LogReply {
            body: "error\n".into(),
            offset: 0,
            length: 15,
            total_bytes: 15,
        })
    );
}

// A multibyte character split by the range edge decodes to U+FFFD, which can
// make the display body longer than the raw length.
#[test]
fn job_log_reply_with_split_character_body_longer_than_raw_length_is_accepted() {
    let ReadReply::JobLog(reply) = executor::decode_reply(
        &log_request(Some((1, 3))),
        &vectors()["log_split_character_growth"],
    )
    .unwrap() else {
        panic!("job log request must decode to a job log reply");
    };
    assert_eq!(reply.body, "\u{FFFD}x\u{FFFD}");
    assert!(reply.body.len() as u64 > reply.length);
    assert_eq!((reply.offset, reply.length, reply.total_bytes), (1, 3, 5));
}

#[test]
fn job_log_reply_with_ansi_and_split_characters_is_accepted() {
    let ReadReply::JobLog(reply) = executor::decode_reply(
        &log_request(Some((1, 1_048_576))),
        &vectors()["log_ansi_and_split_character"],
    )
    .unwrap() else {
        panic!("job log request must decode to a job log reply");
    };
    assert_eq!(reply.body, "\u{FFFD}ok\n\u{FFFD}");
    assert!((reply.body.len() as u64) < reply.length);
    assert_eq!((reply.offset, reply.length, reply.total_bytes), (1, 14, 16));
}

// Pinned to Plexus's own vector (copied byte for byte; see the fixture
// directory's README for the source commit and path): 18 raw bytes starting
// with a colour code and ending inside a three-byte character, whose display
// body is 10 bytes.
#[test]
fn job_log_reply_matches_plexus_display_text_vector() {
    let request: Value = serde_json::from_str(include_str!(
        "../../fixtures/gh_shim/plexus-github-read-bot/job-log-range-display-text.request.json"
    ))
    .unwrap();
    let reply: Value = serde_json::from_str(include_str!(
        "../../fixtures/gh_shim/plexus-github-read-bot/job-log-range-display-text.reply.json"
    ))
    .unwrap();
    let request: WireRequest =
        serde_json::from_value(request["call"]["arguments"].clone()).unwrap();
    let ReadReply::JobLog(decoded) = executor::decode_reply(&request, &reply).unwrap() else {
        panic!("job log request must decode to a job log reply");
    };
    assert_eq!(decoded.body, "\u{2713} ok\n\u{FFFD}");
    assert_eq!(decoded.body.len(), 10);
    assert_eq!(
        (decoded.offset, decoded.length, decoded.total_bytes),
        (100, 18, 4000)
    );
}

// Plexus's lean replies are the bare facade object without `isError`: an
// `error` member alone is a refusal, and a reply with neither member is still
// malformed rather than an empty success.
#[test]
fn lean_replies_decode_by_their_facade_member() {
    let request = log_request(Some((0, 1_048_576)));
    let error = executor::decode_reply(
        &request,
        &json!({"error":{"code":"repository_not_visible","transmission":"not_sent","message":"hidden"}}),
    )
    .unwrap_err();
    assert!(
        matches!(&error, ReadError::Refused(message) if message.contains("repository is not visible")),
        "{error:?}"
    );
    let error = executor::decode_reply(&request, &json!({})).unwrap_err();
    assert!(
        matches!(&error, ReadError::Refused(message) if message.contains("result member is absent")),
        "{error:?}"
    );
    let error = executor::decode_reply(
        &request,
        &json!({"result":{"body":"ab","offset":0,"length":2,"total_bytes":2},"error":{"code":"vendor_error"}}),
    )
    .unwrap_err();
    assert!(
        matches!(&error, ReadError::Refused(message) if message.contains("ambiguous")),
        "{error:?}"
    );
}

// Every remaining raw-range rule still rejects its own violation. The bodies
// deliberately differ from `length`, so no case passes or fails on body size.
#[test]
fn job_log_reply_raw_range_violations_are_still_rejected() {
    let cases = [
        // Offset differs from the requested offset.
        (
            Some((0, 1_048_576)),
            json!({"body":"ab","offset":1,"length":3,"total_bytes":10}),
        ),
        // Length exceeds the requested length.
        (
            Some((0, 4)),
            json!({"body":"ab","offset":0,"length":5,"total_bytes":10}),
        ),
        // A tail request (no range) still caps length at 1 MiB.
        (
            None,
            json!({"body":"ab","offset":0,"length":1_048_577,"total_bytes":2_000_000}),
        ),
        // The range ends past the total.
        (
            Some((0, 1_048_576)),
            json!({"body":"ab","offset":0,"length":11,"total_bytes":10}),
        ),
        // offset + length overflows.
        (
            None,
            json!({"body":"ab","offset":u64::MAX,"length":1,"total_bytes":u64::MAX}),
        ),
    ];
    for (range, result) in cases {
        let error = decode_log(&log_request(range), result.clone()).unwrap_err();
        assert!(
            matches!(&error, ReadError::Refused(message) if message.contains("job log byte range does not match its request")),
            "{result}: {error:?}"
        );
        assert_eq!(error.status(), 86, "{result}");
    }
}

#[test]
fn read_caps_separate_job_log_window_from_bulk_replies() {
    let bulk_cap = read_contract::MAX_READ_REPLY_BYTES;
    let log_cap = read_contract::MAX_JOB_LOG_BYTES;
    assert_eq!(bulk_cap, 3_145_728);
    assert_eq!(log_cap, 1_048_576);

    assert_eq!(wire(&get()).reply_cap_bytes(), bulk_cap);
    for action in ["github.search.code", "github.search.issues"] {
        let request: WireRequest = serde_json::from_value(json!({
            "action": action,
            "repository": "cortexkit/aft",
            "args": {"q": "needle"}
        }))
        .unwrap();
        assert_eq!(request.reply_cap_bytes(), bulk_cap);
        let error = executor::decode_reply(
            &request,
            &json!({"isError":true,"error":{
                "code":"response_too_large","transmission":"sent",
                "message":"provider refused a large reply"
            }}),
        )
        .unwrap_err();
        assert!(matches!(error, ReadError::ResponseTooLarge(_)), "{error:?}");
        assert_eq!(
            error.message("bot"),
            "worker read response exceeds 3 MiB; narrow the request: provider refused a large reply"
        );
    }
    assert_eq!(log_request(Some((0, 1_048_576))).reply_cap_bytes(), log_cap);

    // Job log request window stays 1 MiB.
    let exact_request = log_request(Some((0, 1_048_576)));
    assert!(exact_request.validate().is_ok());
    let over_request: WireRequest = serde_json::from_value(json!({
        "action":"github.actions.job_log",
        "repository":"cortexkit/aft",
        "args":{"job_id":42,"offset":0,"length":1_048_577}
    }))
    .unwrap();
    assert_eq!(
        over_request.validate().unwrap_err(),
        "job log needs a positive job_id and a byte range of at most 1048576 bytes"
    );

    // Job log reply body of exactly 1 MiB passes; one display byte over is refused.
    let full_body = "l".repeat(log_cap as usize);
    let full = decode_log(
        &exact_request,
        json!({"body":full_body,"offset":0,"length":log_cap,"total_bytes":log_cap}),
    )
    .unwrap();
    assert_eq!(full.bytes().unwrap().len(), log_cap as usize);
    assert_eq!(full.cap_bytes(), log_cap);

    let over_body = "l".repeat(log_cap as usize + 1);
    let error = decode_log(
        &exact_request,
        json!({"body":over_body,"offset":0,"length":log_cap,"total_bytes":log_cap}),
    )
    .unwrap_err();
    assert_eq!(error.status(), 86);
    assert_eq!(
        error.message("bot"),
        "governed read response is 1048577 bytes; cap is 1048576 bytes (1 MiB); narrow the request"
    );

    let log_too_large = executor::decode_reply(
        &exact_request,
        &json!({"isError":true,"error":{
            "code":"response_too_large","transmission":"sent",
            "message":"log window over limit"
        }}),
    )
    .unwrap_err();
    assert!(matches!(log_too_large, ReadError::ResponseTooLarge(_)));
    assert_eq!(
        log_too_large.message("bot"),
        "worker read response exceeds 1 MiB; narrow the request: log window over limit"
    );

    // Bulk REST bodies of 2.5 MiB and 3 MiB pass; 3 MiB + 1 is refused.
    for size in [5 * 1024 * 1024 / 2, bulk_cap as usize] {
        let body = "b".repeat(size);
        let reply = decode(&json!({"isError":false,"result":{
            "status":200,"body":body,"next_page":null
        }}))
        .unwrap();
        assert_eq!(reply.bytes().unwrap().len(), size);
    }
    let error = decode(&json!({"isError":false,"result":{
        "status":200,"body":"b".repeat(bulk_cap as usize + 1),"next_page":null
    }}))
    .unwrap_err();
    assert_eq!(error.status(), 86);
    assert_eq!(
        error.message("bot"),
        "governed read response is 3145729 bytes; cap is 3145728 bytes (3 MiB); narrow the request"
    );
}
