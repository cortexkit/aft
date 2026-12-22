use super::*;
use aft_subc::testing::{
    current_edit_view_schema_pin, test_record_pin, with_test_resolver, RoutedTestSink,
};
use cortexkit_role_tool_display::DisplayKind;
use subc_protocol::tool_call::{CallOrigin, ToolCallRequest};

#[tokio::test]
async fn held_read_record_and_completion_follow_the_consent_lifecycle() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:held-read-records");
    let path = f.dir.path().join("elsewhere.txt");
    for (index, (decision, start, error)) in [
        ("allow_once", 1, None),
        ("deny", 1, Some(("access_declined", "consent"))),
        // The retained reply names the bad range. The display publisher
        // receives no typed reason and falls back to "failed", not "consent".
        ("allow_once", 2, Some(("invalid_range", "failed"))),
    ]
    .into_iter()
    .enumerate()
    {
        let corr = 9080 + index as u64;
        let arguments = json!({"path":path, "startLine":start, "endLine":start});
        let call_key = format!("program-{corr}");
        let key = tool_provider::LedgerEdge::key(&run, &call_key);
        let mut call = ToolCallRequest::new("read", arguments.clone());
        call.call_key = Some(call_key);
        call.origin = Some(
            CallOrigin::new(
                subc_protocol::Principal::Reserved {
                    module_id: "thalamus-harness".into(),
                },
                format!("held-read-record-{corr}"),
            )
            .with_schema_pin(test_record_pin("read")),
        );
        let mut display = with_test_resolver(|| RoutedTestSink::capture(&key, &run, &call));

        let mut replies = f
            .send_tool(&run, "read", arguments, corr, read_dispatch)
            .await;
        held(&mut replies).await;
        let record = display.next_write(DisplayKind::Record).await;
        assert_eq!(
            record,
            json!({"durationMs":record["durationMs"], "outcome":"held", "reason":"consent"})
        );
        assert!(record["durationMs"].is_u64());
        display.assert_empty();
        controlled.answer(&controlled.request(index).await, decision);

        let result = late(&f, &run, corr).await;
        let completion = display.next_write(DisplayKind::Completion).await;
        assert!(completion.get("path").is_none());
        if let Some((code, reason)) = error {
            assert_eq!(result["isError"], true);
            assert_eq!(result["errorCode"], code);
            assert_eq!(completion["outcome"], "error");
            assert_eq!(completion["reason"], reason);
            assert!(completion.get("readKind").is_none());
        } else {
            assert_ne!(result["isError"], true);
            assert_eq!(completion["outcome"], "success");
            assert_eq!(completion["readKind"], "text");
            for field in [
                "askedStart",
                "askedEnd",
                "shownStart",
                "shownEnd",
                "totalLines",
            ] {
                assert_eq!(completion[field], 1, "{field}");
            }
            let detail = display.next_write(DisplayKind::Detail).await;
            assert_eq!(
                detail,
                json!({"lines":[{"line":1, "text":"unheld contents"}]})
            );
        }
        display.assert_empty();
    }
}

#[tokio::test]
async fn consent_denial_changes_test_records_not_shipped_edit() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let controlled = Controlled::install(f.fake.clone());
    let run = program(&f, false, "run:denied-records");
    let path = f.dir.path().join("elsewhere.txt");
    let edit_pin = current_edit_view_schema_pin();
    let edit_dispatch = |request: RawRequest, ctx: &AppContext| {
        assert_eq!(request.command, "batch");
        aft_tools::commands::batch::handle_batch(&request, ctx)
    };

    for (index, (tool, arguments, dispatch, pin, expected_reason)) in [
        (
            "read",
            json!({"filePath":path}),
            read_dispatch as DispatchFn,
            test_record_pin("read"),
            "consent",
        ),
        (
            "edit",
            json!({"path":path,"edits":[{"oldString":"unheld","newString":"edited"}]}),
            edit_dispatch as DispatchFn,
            edit_pin,
            // The shipped completion uses the existing display fallback,
            // independently of the retained reply's access_declined code.
            "failed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let corr = 9070 + index as u64;
        let call_key = format!("program-{corr}");
        let key = tool_provider::LedgerEdge::key(&run, &call_key);
        let mut call = ToolCallRequest::new(tool, arguments.clone());
        call.call_key = Some(call_key);
        call.origin = Some(
            CallOrigin::new(
                subc_protocol::Principal::Reserved {
                    module_id: "thalamus-harness".into(),
                },
                format!("denied-display-{corr}"),
            )
            .with_schema_pin(pin),
        );
        let mut display = if tool == "read" {
            with_test_resolver(|| RoutedTestSink::capture(&key, &run, &call))
        } else {
            RoutedTestSink::capture(&key, &run, &call)
        };
        let mut replies = f.send_tool(&run, tool, arguments, corr, dispatch).await;
        let reply = tokio::time::timeout(Duration::from_secs(10), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{tool}: {body}");
        assert_eq!(body["held"]["reason"], "consent", "{tool}: {body}");
        let record = display.next_summary(DisplayKind::Record).await;
        assert_eq!(record["outcome"], "held");
        assert_eq!(record["reason"], "consent");
        controlled.answer(&controlled.request(index).await, "deny");
        let result = late(&f, &run, corr).await;
        assert_eq!(result["errorCode"], "access_declined");
        let completion = display.next_summary(DisplayKind::Completion).await;
        assert_eq!(completion["outcome"], "error");
        assert_eq!(completion["reason"], expected_reason);
    }
}
