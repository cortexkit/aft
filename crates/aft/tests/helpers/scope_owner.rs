//! A daemon-launched scope owner for the opt-in real-daemon transport tests.
//! This binary is built only with the `test-scope-owner` feature.

use subc_client_rs::{async_trait, HandlerOutcome, ModuleHandler, RequestCtx};
use subc_protocol::manifest::ModuleManifest;
use subc_protocol::scope::{ScopeCarrier, ScopeKind, ScopeRecord, ScopeRecordOutcome};
use subc_protocol::Principal;

struct ScopeOwner;

/// Publish a JSON result file atomically so readers never see a partial write.
///
/// The bytes go to a sibling temporary file in the same directory, then the
/// temporary file is renamed over the target. A reader polling for the target
/// sees either the old file or the complete new file, never a half-written one.
pub(super) fn publish_json_atomic(dir: &std::path::Path, file_name: &str, bytes: &[u8]) {
    let target = dir.join(file_name);
    let temp = dir.join(format!(".{file_name}.tmp-{}", std::process::id()));
    std::fs::write(&temp, bytes).expect("write fixture temp file");
    std::fs::rename(&temp, &target).expect("publish fixture result");
}

#[cfg(all(target_os = "linux", feature = "test-hooks"))]
mod basal_flow_read_fixture;
#[cfg(feature = "test-hooks")]
mod consumer_identity_fixture;
mod runner_notice_fixture;

#[async_trait]
impl ModuleHandler for ScopeOwner {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(b"{}".to_vec())
    }
}

fn main() {
    if std::env::var_os("AFT_TEST_RUNNER_NOTICE").is_some()
        || std::env::var_os("AFT_TEST_CONSUMER_IDENTITY").is_some()
    {
        aft::launch_nonce::capture_at_startup();
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}

async fn run() {
    #[cfg(all(target_os = "linux", feature = "test-hooks"))]
    if std::env::var_os("AFT_TEST_BASAL_FLOW_READ").is_some() {
        basal_flow_read_fixture::run().await;
        return;
    }
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("AFT_TEST_CONSUMER_IDENTITY").is_some() {
        consumer_identity_fixture::run().await;
        return;
    }
    if std::env::var_os("AFT_TEST_RUNNER_NOTICE").is_some() {
        runner_notice_fixture::run().await;
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("isolated test home"));
    let fixture = home.parent().expect("fixture directory");
    let project = fixture.join("project");
    let manifest = ModuleManifest::builder("aft-test-scope-owner", "0.0.0").build();
    let (handle, serve) = subc_client_rs::serve_from_env_with_handle(manifest, ScopeOwner)
        .await
        .expect("connect test scope owner");
    let serving = tokio::spawn(serve);
    let kind = if std::env::var_os("AFT_TEST_SCOPE_WORKER").is_some() {
        ScopeKind::Worker
    } else {
        ScopeKind::Head
    };
    let scope = ScopeRecord::new("e2e-project", 1, kind)
        .with_workdir(Some(project.to_string_lossy().into_owned()))
        .with_carriers(vec![ScopeCarrier::new(Principal::Direct)]);
    let legacy_scope = ScopeRecord::new("e2e-no-workdir", 1, ScopeKind::Head)
        .with_carriers(vec![ScopeCarrier::new(Principal::Direct)]);
    let mut scopes = vec![scope, legacy_scope];
    if std::env::var_os("AFT_TEST_SCOPE_STATUS_OBSERVER").is_some() {
        scopes.push(
            ScopeRecord::new("e2e-status-observer", 1, ScopeKind::Worker)
                .with_workdir(Some(project.to_string_lossy().into_owned()))
                .with_carriers(vec![ScopeCarrier::new(Principal::Direct)]),
        );
    }
    let scope_count = scopes.len();
    let reply = handle
        .scope_sync(1, scopes)
        .await
        .expect("register test scope");
    assert_eq!(reply.results.len(), scope_count, "{reply:?}");
    for result in &reply.results {
        assert_ne!(result.outcome, ScopeRecordOutcome::Refused, "{reply:?}");
    }
    std::fs::write(fixture.join("scope-owner.ready"), b"ready").expect("publish scope readiness");
    if std::env::var_os("AFT_TEST_SCOPE_WATCH_END").is_some() {
        let handle = handle.clone();
        let fixture = fixture.to_path_buf();
        tokio::spawn(async move {
            while !fixture.join("scope-owner.end").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            handle
                .scope_sync(2, vec![])
                .await
                .expect("end fixture scopes");
            std::fs::write(fixture.join("scope-owner.ended"), b"ended").unwrap();
        });
    }
    serving
        .await
        .expect("serve task")
        .expect("serve scope owner");
}
