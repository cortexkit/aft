use super::*;

#[tokio::test]
async fn stop_session_rejects_body_addressing() {
    let subject = Subject::head();
    let dir = tempfile::tempdir().unwrap();
    let process = subject.spawn(dir.path()).await.unwrap();
    let route = subject.route(&process, &subject.plain_stamp()).await.unwrap();
    let frame = route
        .terminal(json!({"name":"tool.stop_session", "arguments":{
            "request_id":"invalid-stop", "session":"another-session"
        }}))
        .await;
    assert_eq!(frame.header.ty, FrameType::Error, "{}", response_json(&frame));
    let body = response_json(&frame);
    assert_eq!(body["code"], "invalid_request", "{body}");
    assert_eq!(body["detail"]["field"], "arguments.session", "{body}");
}
