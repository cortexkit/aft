use super::*;

const HELD_HEAD: u16 = 4;
const KEY: &str = "approved-after-card";

async fn bind_held_head(module: &mut Module) {
    let mut stamp = scope("head", "door-held-head");
    stamp["workdir"] = json!(module.fixture.path().join("project"));
    module
        .send(
            0,
            0,
            u64::from(HELD_HEAD),
            json!({
                "op":"route.bind", "route_channel":HELD_HEAD, "epoch":1,
                "target":{"kind":"tool_provider","module_id":"aft"},
                "identity":{"harness":"runner", "session":"door-held-head"},
                "principal":{"kind":"reserved", "module_id":"broca"},
                "scope":stamp, "call_mode":"classic",
                "role_versions":{"tool-provider":"v1"},
                "consumer_capabilities":["held-reply/v1", "tool-result/v1"],
            }),
        )
        .await;
    response(module.result(0, u64::from(HELD_HEAD)).await);
    tokio::time::timeout(Duration::from_secs(15), async {
        for corr in 100.. {
            if late_results(module, corr).await.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the held head's call ledger did not open");
}

fn response(frame: Frame) -> Value {
    assert_eq!(
        frame.header.ty,
        FrameType::Response,
        "{}",
        wire::frame_body(&frame)
    );
    serde_json::from_slice(&frame.body).unwrap()
}

async fn late_results(module: &mut Module, corr: u64) -> Option<Value> {
    module
        .send(
            HELD_HEAD,
            1,
            corr,
            json!({"name":"late_results", "arguments":{}}),
        )
        .await;
    let frame = module.result(HELD_HEAD, corr).await;
    if frame.header.ty == FrameType::Response {
        Some(response(frame))
    } else {
        let error: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(error["code"], "database_initializing", "{error}");
        None
    }
}

#[tokio::test]
async fn consent_held_approved_head_shell_restart_keeps_started_result() {
    let binary = PathBuf::from(crate::test_helpers::aft_binary::aft_binary())
        .canonicalize()
        .unwrap();
    let approvals = Arc::new(Mutex::new(daemon::Approvals::default()));
    let mut before = Module::launch(&binary, Some(approvals.clone())).await;
    bind_held_head(&mut before).await;
    let project = before.fixture.path().join("project");
    before.send(HELD_HEAD, 1, 10, json!({
        "name":"bash", "preset":"head", "call_key":KEY,
        "arguments":{"command":"touch approved-started; while [ ! -e approved-release ]; do [ \"$SECONDS\" -lt 60 ] || exit 93; sleep .02; done; printf approved-output",
            "escape_sandbox":"Run the restart fixture once.", "description":"Wait across an AFT restart", "wait":true,"timeout":60000},
    })).await;
    let held = response(before.result(HELD_HEAD, 10).await);
    assert_eq!(held["held"]["reason"], "consent", "{held}");
    tokio::time::timeout(Duration::from_secs(15), async {
        while !project.join("approved-started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approved command did not start");

    // Kill the service, not the command. A graceful disconnect could save
    // the command's final status and hide what restart would conclude while
    // the ledger still records it as running.
    before.process.kill().unwrap();
    assert!(!before.process.wait().unwrap().success());
    fs::write(project.join("approved-release"), "").unwrap();
    let fixture = std::mem::replace(&mut before.fixture, tempfile::tempdir().unwrap());
    drop(before);
    let mut after = Module::attach(&binary, Some(approvals), fixture).await;
    bind_held_head(&mut after).await;
    let entry = tokio::time::timeout(Duration::from_secs(30), async {
        for corr in 20.. {
            if let Some(page) = late_results(&mut after, corr).await {
                if let Some(entry) = page["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|entry| entry["call_key"] == KEY)
                {
                    return entry.clone();
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        unreachable!()
    })
    .await
    .expect("no late result for the approved command after restart");
    assert_eq!(entry["kind"], "result", "{entry}");
    let result = &entry["result"];
    assert!(
        result["errorCode"] == "outcome_unknown"
            || (result["isError"] != true
                && result["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("approved-output"))),
        "{entry}"
    );
    after.stop().await;
}
