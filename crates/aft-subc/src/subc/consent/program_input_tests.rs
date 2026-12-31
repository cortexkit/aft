use super::*;
use aft_db::local_secret::program_inputs::{self, PendingStart};
use aft_engine::local_secret::statement::{
    program_input::{Cancel, CancelAnswer},
    Request,
};
use aft_engine::secret::vault::{now_ms, SecretUseTransport};
use std::path::PathBuf;
use zeroize::Zeroizing;

const CARD_ID: &str = "0123456789ABCDEFGHJKMNPQRS";
const STATEMENT: &str = "eA";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reply {
    Open,
    Release,
    Decline,
    Expire,
}

struct Vault {
    reply: StdMutex<Reply>,
    cancel_answer: StdMutex<CancelAnswer>,
    uses: StdMutex<Vec<Value>>,
    cancels: StdMutex<Vec<Value>>,
    seen: tokio::sync::Notify,
    cancelled: tokio::sync::Notify,
    finish_cancel: (StdMutex<bool>, std::sync::Condvar),
    finish_use: (StdMutex<bool>, std::sync::Condvar),
    aft_files: bool,
    expires: u64,
}

impl Vault {
    fn new(aft_files: bool, slow_cancel: bool) -> Self {
        Self {
            reply: StdMutex::new(Reply::Open),
            cancel_answer: StdMutex::new(CancelAnswer::Cancelled),
            uses: StdMutex::default(),
            cancels: StdMutex::default(),
            seen: Default::default(),
            cancelled: Default::default(),
            finish_cancel: (StdMutex::new(!slow_cancel), Default::default()),
            finish_use: (StdMutex::new(true), Default::default()),
            aft_files,
            expires: now_ms() + 60_000,
        }
    }

    async fn wait_open(&self) {
        within(async {
            while self.uses.lock().unwrap().is_empty() {
                self.seen.notified().await;
            }
        })
        .await;
    }

    async fn wait_cancel(&self) {
        within(async {
            while self.cancels.lock().unwrap().is_empty() {
                self.cancelled.notified().await;
            }
        })
        .await;
    }
}

fn bytes(result: Value) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(json!({"result": result}).to_string().into_bytes())
}

impl SecretUseTransport for Vault {
    fn secret_use(&self, _: Value) -> Result<Zeroizing<Vec<u8>>, String> {
        panic!("expected a scoped program input request")
    }

    fn secret_local_use(&self, request: &Request) -> Result<Zeroizing<Vec<u8>>, String> {
        let body = request.to_params();
        assert_eq!(body["target"]["use"], "program_input");
        self.uses.lock().unwrap().push(body);
        self.seen.notify_one();
        let (ready, wake) = &self.finish_use;
        let _done = wake
            .wait_timeout_while(ready.lock().unwrap(), Duration::from_secs(8), |ready| {
                !*ready
            })
            .unwrap();
        let result = match *self.reply.lock().unwrap() {
            Reply::Release => {
                json!({"status":"released","kind":"agent_api_key","use":"program_input","value":PASSWORD})
            }
            Reply::Decline => {
                json!({"error":{"code":"pending_limit","class":"transient","reason":"declined"}})
            }
            Reply::Expire => {
                json!({"error":{"code":"pending_limit","class":"transient","reason":"expired"}})
            }
            Reply::Open if self.aft_files => {
                json!({"status":"approval_required","request_id":CARD_ID,"expires_at_ms":self.expires,"statement_b64url":STATEMENT})
            }
            Reply::Open => {
                json!({"status":"approval_required","request_id":CARD_ID,"expires_at_ms":self.expires})
            }
        };
        Ok(bytes(result))
    }

    fn secret_cancel(&self, request: &Cancel) -> CancelAnswer {
        self.cancels.lock().unwrap().push(json!(request));
        self.cancelled.notify_one();
        let (ready, wake) = &self.finish_cancel;
        let _done = wake
            .wait_timeout_while(ready.lock().unwrap(), Duration::from_secs(8), |ready| {
                !*ready
            })
            .unwrap();
        *self.cancel_answer.lock().unwrap()
    }
}

struct ProgramInputConsent(Arc<Person>);

impl Consent for ProgramInputConsent {
    fn request<'a>(
        &'a self,
        params: Value,
        _: Option<&'a SealedText>,
    ) -> ApprovalFuture<'a, String> {
        Box::pin(async move {
            // AFT forwards the vault's opaque statement; this fixture checks the
            // filing and withdrawal, not the consent service's decoding of it.
            assert_eq!(params["kind"], "secret_use");
            let item = &params["secret_use"]["items"][0];
            assert_eq!(item["request_id"], CARD_ID);
            assert_eq!(item["statement_b64url"], STATEMENT);
            Ok(self.0.file(params))
        })
    }

    fn read<'a>(&'a self, id: &'a str, take: bool) -> ApprovalFuture<'a, Value> {
        self.0.read(id, take)
    }

    fn withdraw<'a>(
        &'a self,
        card: &'a PendingCard,
    ) -> Pin<Box<dyn Future<Output = Withdrawal> + Send + 'a>> {
        self.0.withdraw(card)
    }
}

fn install(f: &Fixture, vault: Arc<Vault>) -> fakes::Installed {
    fakes::install(
        &f.identity.session,
        FakeSudo {
            executable: f.dir.path().join("fake-sudo"),
            trusted: f.trusted.clone(),
            consent: Arc::new(ProgramInputConsent(f.person.clone())),
            vault,
            lost: f.lost.subscribe(),
        },
    )
}

fn compile(f: &Fixture, name: &str) -> PathBuf {
    compile_in(&f.identity.project_root, name)
}

fn compile_in(root: &std::path::Path, name: &str) -> PathBuf {
    let c = root.join("reader.c");
    let program = root.join(name);
    std::fs::write(
        &c,
        format!(
            r#"
        #include <stdio.h>
        #include <string.h>
        int main(void) {{
            FILE *started = fopen("entered", "w");
            if (!started) return 1;
            fclose(started);
            char text[1026];
            if (!fgets(text, sizeof(text), stdin) || strcmp(text, "{PASSWORD}\n") != 0) return 2;
            puts("the reader got its input");
            return 0;
        }}
    "#
        ),
    )
    .unwrap();
    let cc = std::process::Command::new("cc")
        .arg(c)
        .arg("-o")
        .arg(&program)
        .output()
        .unwrap();
    assert!(cc.status.success(), "{cc:?}");
    program
}

fn args(program: &std::path::Path) -> Value {
    json!({"command":format!("'{}' <<< '{{{{ck-secret:backup}}}}'", program.display()), "wait":true})
}

fn starts(f: &Fixture) -> Vec<PendingStart> {
    let db = f
        .ctx
        .app()
        .open_db(&f.dir.path().join("storage/aft.db"))
        .unwrap();
    let conn = db.lock().unwrap();
    program_inputs::pending(&conn).unwrap()
}

fn assert_start_is_recorded(f: &Fixture, vault: &Vault) {
    let rows = starts(f);
    assert_eq!(rows.len(), 1);
    let asked = &vault.uses.lock().unwrap()[0];
    assert_eq!(
        rows[0].start_id.as_str(),
        asked["target"]["start_id"].as_str().unwrap()
    );
    assert_eq!(json!(rows[0].stamp), asked["stamp"]);
    assert_eq!(rows[0].owner.as_ref().unwrap().pid, std::process::id());
}

async fn opened(f: &Fixture, vault: &Vault, call: &mut Call) {
    tokio::select! {
        () = vault.wait_open() => {},
        reply = call.reply() => panic!("the password card didn't open: {reply:?}")
    }
    if vault.aft_files {
        tokio::select! {
            () = f.person.wait_filed(1) => {},
            reply = call.reply() => panic!("AFT didn't file the password card: {reply:?}")
        }
    }
}

#[tokio::test]
async fn consent_withdraw_held_program_input_cancels_the_vault_start_and_drops_the_wait() {
    use crate::subc::consent_withdraw_wire_tests::Fixture as Wire;

    crate::local_secret::approval::install_shell_provider();
    let mut f = Wire::start("program-input", "off").await;
    let ctx = f.executor.actor_context(&f.root).unwrap();
    ctx.update_config(crate::local_secret::setting::enable_for_test);
    let person = Arc::new(Person::default());
    let vault = Arc::new(Vault::new(true, false));
    let (_lost, lost_seen) = tokio::sync::watch::channel(false);
    let _vault = fakes::install(
        &f.session,
        FakeSudo {
            executable: f.root.as_path().join("unused-sudo"),
            trusted: Arc::new(AtomicBool::new(true)),
            consent: Arc::new(ProgramInputConsent(person.clone())),
            vault: vault.clone(),
            lost: lost_seen,
        },
    );
    let reader = compile_in(f.root.as_path(), "reader");
    let mut params = args(&reader);
    params["description"] = json!("Read a fixture password");
    f.bash(10, "program-input", params).await;
    f.held(10, "program-input").await;
    person.wait_filed(1).await;

    let answer = f.withdraw(11, "program-input").await;
    assert_eq!(answer["answer"], "withdrawn", "{answer}");
    tokio::time::timeout(Duration::from_secs(2), async {
        vault.wait_cancel().await;
        person.wait_withdrawn().await;
    })
    .await
    .expect("tool.withdraw did not cancel this program's password card");
    f.assert_withdrawn_without_result(10, "program-input").await;
    {
        let asked = &vault.uses.lock().unwrap()[0];
        assert_eq!(
            *vault.cancels.lock().unwrap(),
            [json!({"start_id":asked["target"]["start_id"], "stamp":asked["stamp"]})]
        );
    }
    assert!(!person.approve());
    assert!(!f.root.as_path().join("entered").exists());
    f.stop().await;
}

#[tokio::test]
async fn program_input_stop_withdraws_without_waiting_for_the_vault() {
    for aft_files in [false, true] {
        let f = Fixture::new("input-stop");
        let vault = Arc::new(Vault::new(aft_files, true));
        let _vault = install(&f, vault.clone());
        let mut call = f.submit(args(&compile(&f, "reader")));
        opened(&f, &vault, &mut call).await;
        check_project_progress(&f, &mut call).await;
        assert_start_is_recorded(&f, &vault);

        let session = crate::subc::stop_session::key_for_route(&f.identity).unwrap();
        assert_eq!(f.metrics.held_bash_calls.stop_approvals(&session).len(), 1);
        tokio::time::timeout(Duration::from_secs(2), call.ended_silently())
            .await
            .unwrap();
        vault.wait_cancel().await;
        let before = vault.uses.lock().unwrap().len();
        if aft_files {
            f.person.wait_withdrawn().await;
        }
        tokio::time::sleep(Duration::from_millis(450)).await;
        assert_eq!(
            vault.uses.lock().unwrap().len(),
            before,
            "a stopped call polled again"
        );
        {
            let asked = &vault.uses.lock().unwrap()[0];
            assert_eq!(
                *vault.cancels.lock().unwrap(),
                [json!({"start_id":asked["target"]["start_id"],"stamp":asked["stamp"]})]
            );
        }
        assert!(!f.identity.project_root.join("entered").exists());
        assert_eq!(starts(&f).len(), 1, "no answer yet to the cancel");
        *vault.finish_cancel.0.lock().unwrap() = true;
        vault.finish_cancel.1.notify_one();
        within(async {
            while !starts(&f).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn program_input_refuses_before_sending_when_the_start_cannot_be_recorded() {
    let f = Fixture::new("input-no-record");
    let vault = Arc::new(Vault::new(false, false));
    let _vault = install(&f, vault.clone());
    let db = f
        .ctx
        .app()
        .open_db(&f.dir.path().join("storage/aft.db"))
        .unwrap();
    db.lock()
        .unwrap()
        .execute("DROP TABLE local_secret_pending_program_inputs", [])
        .unwrap();
    let reply = f.submit(args(&compile(&f, "reader"))).reply().await;
    assert_eq!(
        reply.data["code"], "secret_approval_unavailable",
        "{reply:?}"
    );
    assert!(reply.data["message"]
        .as_str()
        .unwrap()
        .contains("The approval service is not reachable"));
    assert!(vault.uses.lock().unwrap().is_empty());
    assert!(vault.cancels.lock().unwrap().is_empty());
}

#[tokio::test]
async fn program_input_stop_cancels_even_the_first_in_flight_vault_request() {
    let f = Fixture::new("input-overtake");
    let vault = Arc::new(Vault::new(false, false));
    *vault.finish_use.0.lock().unwrap() = false;
    let _vault = install(&f, vault.clone());
    let mut call = f.submit(args(&compile(&f, "reader")));
    opened(&f, &vault, &mut call).await;
    assert_start_is_recorded(&f, &vault);
    assert!(f
        .metrics
        .held_bash_calls
        .request_cancel(call.route, call.corr));
    tokio::time::timeout(Duration::from_secs(2), call.ended_silently())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), vault.wait_cancel())
        .await
        .unwrap();
    let first = &vault.uses.lock().unwrap()[0];
    assert_eq!(
        *vault.cancels.lock().unwrap(),
        [json!({"start_id":first["target"]["start_id"],"stamp":first["stamp"]})]
    );
    assert!(!f.identity.project_root.join("entered").exists());
    *vault.finish_use.0.lock().unwrap() = true;
    vault.finish_use.1.notify_one();
}

#[tokio::test]
async fn program_input_stop_without_a_vault_answer_leaves_the_row_for_restart() {
    let f = Fixture::new("input-cancel-retry");
    let vault = Arc::new(Vault::new(false, false));
    *vault.cancel_answer.lock().unwrap() = CancelAnswer::Unavailable;
    let _vault = install(&f, vault.clone());
    let mut call = f.submit(args(&compile(&f, "reader")));
    opened(&f, &vault, &mut call).await;
    check_project_progress(&f, &mut call).await;
    let session = crate::subc::stop_session::key_for_route(&f.identity).unwrap();
    assert_eq!(f.metrics.held_bash_calls.stop_approvals(&session).len(), 1);
    call.ended_silently().await;
    vault.wait_cancel().await;
    within(async {
        loop {
            let rows = starts(&f);
            assert_eq!(rows.len(), 1);
            if rows[0].owner.is_none() {
                assert_eq!(rows[0].expires_at_ms, vault.expires as i64);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn program_input_decline_and_expiry_do_not_send_cancel() {
    for outcome in [Reply::Decline, Reply::Expire] {
        let f = Fixture::new("input-terminal");
        let vault = Arc::new(Vault::new(false, false));
        let _vault = install(&f, vault.clone());
        let mut call = f.submit(args(&compile(&f, "reader")));
        opened(&f, &vault, &mut call).await;
        assert_start_is_recorded(&f, &vault);
        *vault.reply.lock().unwrap() = outcome;
        let reply = call.reply().await;
        assert!(!reply.success, "{reply:?}");
        assert!(
            reply.data["message"]
                .as_str()
                .unwrap()
                .contains(if outcome == Reply::Decline {
                    "declined"
                } else {
                    "in time"
                }),
            "{reply:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(vault.cancels.lock().unwrap().is_empty());
        assert!(starts(&f).is_empty());
        assert!(!f.identity.project_root.join("entered").exists());
    }
}

#[tokio::test]
async fn program_input_refuses_the_replaced_image_on_the_approved_dispatch() {
    let f = Fixture::new("input-swap");
    let vault = Arc::new(Vault::new(false, false));
    let _vault = install(&f, vault.clone());
    let program = compile(&f, "reader");
    let replacement = compile(&f, "replacement");
    let mut call = f.submit(args(&program));
    opened(&f, &vault, &mut call).await;
    assert_start_is_recorded(&f, &vault);
    std::fs::rename(replacement, program).unwrap();
    *vault.reply.lock().unwrap() = Reply::Release;
    let reply = call.reply().await;
    assert_eq!(reply.data["code"], "program_input_unverified", "{reply:?}");
    assert!(f.ctx.bash_background().list(0).is_empty());
    assert!(!f.identity.project_root.join("entered").exists());
    assert!(
        starts(&f).is_empty(),
        "the vault has already released the value"
    );
    assert!(
        vault.cancels.lock().unwrap().is_empty(),
        "the vault already released the value"
    );
}

#[cfg(feature = "test-hooks")]
#[derive(Default)]
struct OrdinaryCard {
    filed: AtomicU64,
    ready: tokio::sync::Notify,
    approved: Arc<AtomicBool>,
}

#[cfg(feature = "test-hooks")]
impl ConsentTransport for OrdinaryCard {
    fn call(&self, call: ConsentCall) -> ConsentFuture {
        if call.method == "consent.await" {
            // Approvals holds this call until there is an answer. A stand-in
            // that says "pending" at once keeps AFT's wait from ever pausing,
            // and the test on the same thread doesn't get its turn.
            let approved = self.approved.clone();
            let wait = Duration::from_millis(call.params["timeout_ms"].as_u64().unwrap());
            return Box::pin(async move {
                let end = tokio::time::Instant::now() + wait;
                while !approved.load(Ordering::SeqCst) {
                    if tokio::time::Instant::now() >= end {
                        return Ok(json!({"state":"pending:user"}));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(json!({"state":"settled","outcome":"allow_once","answered_by":"user"}))
            });
        }
        let response = match call.method {
            "consent.request" => {
                assert!(call.params["command"]
                    .as_str()
                    .unwrap()
                    .starts_with("touch "));
                self.filed.fetch_add(1, Ordering::SeqCst);
                self.ready.notify_one();
                json!({"elicitation_id":"acc_ordinary_shell_card"})
            }
            "consent.get" => {
                if self.approved.load(Ordering::SeqCst) {
                    json!({"state":"settled","outcome":"allow_once","answered_by":"user"})
                } else {
                    json!({"state":"pending:user"})
                }
            }
            "consent.withdraw" => json!({"state":"withdrawn"}),
            other => panic!("unexpected method {other}"),
        };
        Box::pin(async move { Ok(response) })
    }
}

#[cfg(feature = "test-hooks")]
#[tokio::test]
async fn program_input_ordinary_approval_precedes_the_vault_and_background_start() {
    let f = Fixture::new("input-ordinary");
    let vault = Arc::new(Vault::new(false, false));
    let _vault = install(&f, vault.clone());
    let binary = crate::subc::straddling_tests::secret_bash::native_binary();
    aft_engine::local_secret::output_reader::use_program_for_test(binary.clone());
    let _launcher =
        aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
            &f.identity.project_root,
            binary,
        );
    let ordinary = Arc::new(OrdinaryCard::default());
    let _transport = TestTransportGuard::lock().await;
    _transport.install(ordinary.clone());
    f.ctx.update_config(|config| {
        config.experimental_bash_background = true;
        // A consent-capable head otherwise gets the daemon's Credentials
        // default, not the standalone Open default used by the fixture.
        config.sandbox.profile_explicit.head = true;
        config.file_access.outside_project = crate::config::OutsideProject::Refuse;
    });
    let program = compile(&f, "touch");
    let arguments = json!({
        "command":"touch /usr/aft-input-permission-test <<< '{{ck-secret:backup}}'",
        "env":{"PATH":program.parent().unwrap()},
        "background":true,
        "permissions_granted":["/usr/aft-input-permission-test"],
    });
    let denied = f.submit(arguments.clone()).reply().await;
    assert_eq!(denied.data["code"], "path_outside_root", "{denied:?}");
    assert!(vault.uses.lock().unwrap().is_empty());

    f.ctx.update_config(|config| {
        config.file_access.outside_project = crate::config::OutsideProject::Ask
    });
    let mut call = f.submit(arguments);
    tokio::select! {
        () = within(ordinary.ready.notified()) => {},
        reply = call.reply() => panic!("ordinary card wasn't filed: {reply:?}")
    }
    assert!(
        vault.uses.lock().unwrap().is_empty(),
        "the caller-supplied grant must not count"
    );
    ordinary.approved.store(true, Ordering::SeqCst);
    opened(&f, &vault, &mut call).await;
    *vault.reply.lock().unwrap() = Reply::Release;
    let reply = call.reply().await;
    assert!(
        reply.success && reply.data["task_id"].is_string(),
        "{reply:?}; entered={}; task output: {:?}",
        f.identity.project_root.join("entered").exists(),
        f.ctx
            .bash_background()
            .list(4096)
            .iter()
            .map(|task| task.output_preview.as_str())
            .collect::<Vec<_>>(),
    );
    wait_all_finished(&f).await;
    assert!(f.identity.project_root.join("entered").exists());
    assert!(f
        .ctx
        .bash_background()
        .list(4096)
        .iter()
        .any(|task| task.output_preview.contains("the reader got its input")));
    assert_eq!(ordinary.filed.load(Ordering::SeqCst), 1);
    assert!(vault.cancels.lock().unwrap().is_empty());
}
