//! Which routes may withdraw a call that still waits for its turn in a step.

use super::*;
use crate::db::call_ledger::{self as ledger, Key, ScopeIdentity, State};
use cortexkit_role_tool_provider::call::{step_body, CallStep};
use subc_protocol::scope::{ScopeKind, ScopeStamp};

const CALL_EPOCH: u64 = 7;

fn scope(scope_ref: &str, epoch: u64) -> ScopeStamp {
    let owner = Principal::Reserved {
        module_id: "prefrontal".into(),
    };
    ScopeStamp::new(owner, scope_ref, epoch, ScopeKind::Head).with_owner_authorized(true)
}

/// A call made on channel 1 under epoch 7 of scope `head-a`, waiting for the
/// first call of its step, and a second route of the same caller on channel 2.
struct Waiting {
    _dir: tempfile::TempDir,
    file: PathBuf,
    ctx: Arc<AppContext>,
    daemon: Daemon,
}

impl Waiting {
    async fn new(name: &str, second_route: ScopeStamp) -> Self {
        let (dir, root) = test_support::test_root(name);
        let ctx = test_support::test_ctx();
        let file = root.as_path().join("file.txt");
        std::fs::write(&file, "before-needle\n").unwrap();
        let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_step_file).await;
        for (channel, stamp) in [(1, scope("head-a", CALL_EPOCH)), (2, second_route)] {
            daemon
                .bind_with_scope(root.as_path(), channel, true, "head", Some(stamp))
                .await;
        }
        ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
            .await;
        let mut waiting = Self {
            _dir: dir,
            file,
            ctx,
            daemon,
        };
        waiting.edit(1, 21).await;
        waiting
    }

    async fn edit(&mut self, channel: u16, corr: u64) {
        let mut edit = custody_step_edit();
        edit["preset"] = json!("head");
        let edit = step_body(edit, &CallStep::new("msg", 1, vec![0], vec![])).unwrap();
        self.daemon
            .send(FrameType::Request, channel, corr, edit)
            .await;
        let order = self.daemon.metrics.step_order.clone();
        tokio::time::timeout(
            Duration::from_secs(1),
            order.wait_for_waiter(route_key(channel, 1), corr),
        )
        .await
        .expect("the call waits for its step");
    }

    /// Withdraw the call on channel 2 and collect these replies.
    async fn withdraw<const N: usize>(&mut self, corr: u64, wanted: [(u16, u64); N]) -> [Frame; N] {
        self.daemon
            .send(
                FrameType::Request,
                2,
                corr,
                json!({"name":"tool.withdraw", "arguments":{"call_key":"step-edit"}}),
            )
            .await;
        let mut found = HashMap::new();
        while found.len() < N {
            let frame = self.daemon.recv().await;
            let request = (frame.header.channel, frame.header.corr);
            if wanted.contains(&request) {
                found.insert(request, frame);
            }
        }
        wanted.map(|request| found.remove(&request).unwrap())
    }

    fn row(&self) -> Option<ledger::Row> {
        let key = Key {
            carrier: "direct".into(),
            call_key: "step-edit".into(),
        };
        let db = self.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        ledger::get(&conn, &key).unwrap()
    }

    /// Shuts down the daemon connection and returns the text of the file the call edits.
    async fn finish(self) -> String {
        self.daemon.finish().await;
        std::fs::read_to_string(&self.file).unwrap()
    }
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

#[tokio::test]
async fn step_order_withdraw_under_a_newer_epoch_ends_the_waiting_call() {
    let mut waiting = Waiting::new("withdraw-newer-epoch", scope("head-a", CALL_EPOCH + 1)).await;
    let [ended, answer] = waiting.withdraw(22, [(1, 21), (2, 22)]).await;
    assert_eq!(answer.header.ty, FrameType::Response, "{}", body(&answer));
    assert_eq!(body(&answer), json!({"answer":"withdrawn"}));
    assert_eq!(ended.header.ty, FrameType::Error);
    assert_eq!(body(&ended)["code"], "not_started");
    assert_eq!(body(&ended)["detail"]["reason"], "withdrawn");

    let row = waiting.row().unwrap();
    assert_eq!(row.state, State::Settled);
    assert_eq!(
        row.scope,
        Some(ScopeIdentity {
            owner: "reserved:prefrontal".into(),
            scope_ref: "head-a".into(),
            scope_epoch: CALL_EPOCH,
        }),
        "the call is recorded under the epoch it was made under"
    );
    let [repeat] = waiting.withdraw(23, [(2, 23)]).await;
    assert_eq!(repeat.body, answer.body);

    // The call it waited for would now let it run.
    let first = step_body(
        json!({"name":"read", "preset":"head", "arguments":{"path":"file.txt"}}),
        &CallStep::new("msg", 0, vec![], vec![]),
    )
    .unwrap();
    waiting.daemon.send(FrameType::Request, 1, 20, first).await;
    let first = waiting.daemon.reply(1, 20).await;
    assert_eq!(first.header.ty, FrameType::Response, "{}", body(&first));
    assert_eq!(waiting.finish().await, "before-needle\n");
}

#[tokio::test]
async fn step_order_withdraw_under_an_earlier_epoch_or_another_ref_leaves_the_call_waiting() {
    for (case, second_route) in [
        ("earlier-epoch", scope("head-a", CALL_EPOCH - 1)),
        ("another-ref", scope("head-b", CALL_EPOCH + 1)),
    ] {
        let mut waiting = Waiting::new(&format!("withdraw-{case}"), second_route).await;
        let [refused] = waiting.withdraw(22, [(2, 22)]).await;
        assert_eq!(refused.header.ty, FrameType::Error, "{case}");
        assert_eq!(body(&refused)["code"], "withdraw_not_permitted", "{case}");

        // Nothing sends the call it waits for, so it runs once the wait is over.
        let ran = waiting.daemon.reply(1, 21).await;
        assert_eq!(ran.header.ty, FrameType::Response, "{case}");
        assert_eq!(body(&ran)["isError"], false, "{case}: {}", body(&ran));
        assert_eq!(waiting.finish().await, "after-needle\n", "{case}");
    }
}

#[tokio::test]
async fn step_order_withdraw_never_runs_a_repeat_of_the_call_under_the_newer_epoch() {
    let mut waiting = Waiting::new("withdraw-both-epochs", scope("head-a", CALL_EPOCH + 1)).await;
    waiting.edit(2, 24).await;
    let [ended, repeated, answer] = waiting.withdraw(22, [(1, 21), (2, 24), (2, 22)]).await;
    assert_eq!(body(&answer), json!({"answer":"withdrawn"}));
    assert_eq!(body(&ended)["code"], "not_started");
    // One key names one call, and this repeat has another scope.
    assert_eq!(repeated.header.ty, FrameType::Error);
    assert_eq!(body(&repeated)["code"], "invalid_request");
    assert_eq!(body(&repeated)["detail"]["field"], "call_key");
    assert_eq!(waiting.finish().await, "before-needle\n");
}
