//! A finished ssh or Git command says why its approval gave nothing, once, in
//! every place that shows its result.

use super::bash_ssh_tests::{await_terminal, spawn_test_context, Cards, Wiring};
use super::refusal::{Program, Refusal};
use crate::context::AppContext;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const SESSION: &str = "sandbox-spawn-test";

/// How a card ends: the member of its record that says so.
type Ending = (&'static str, &'static str);
const DECLINED: Ending = ("answered_choice_id", "decline");
const TIMED_OUT: Ending = ("state", "expired");
const WITHDRAWN: Ending = ("state", "withdrawn");

/// What the command must say after this ending.
fn sentence(program: Program, ending: Ending) -> String {
    match ending {
        DECLINED => Refusal::SecretDeclined { program },
        TIMED_OUT => Refusal::SecretApprovalExpired {
            program,
            minutes: 10,
        },
        _ => Refusal::nothing(program, super::refusal::NothingGiven::CardWithdrawn),
    }
    .render()
}

fn cards_that_end(cards: &Cards, (member, value): Ending) {
    cards.1.lock().unwrap().insert(member.into(), json!(value));
}

/// Keeps a command running after its login failed, until `finish` exists.
fn hold() -> String {
    format!(
        "; echo after-login; : > ready; {}",
        crate::test_gate::gate("finish", "sleep 0.05")
    )
}

pub(crate) fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A foreground launch returns a pending response until the command ends.
pub(crate) fn foreground_reply(
    ctx: &AppContext,
    request: &crate::protocol::RawRequest,
    launch: crate::protocol::Response,
) -> crate::protocol::Response {
    use crate::response_finalize::DispatchOutcome;
    match crate::commands::bash_orchestrate::build_bash_outcome(request, ctx, launch) {
        DispatchOutcome::Immediate(reply) => reply,
        DispatchOutcome::Deferred(mut pending) => {
            let mut reply = None;
            wait_for("foreground result", || {
                reply = (pending.poll)(ctx);
                reply.is_some()
            });
            reply.unwrap()
        }
    }
}

fn bash_status(ctx: &AppContext, task: &str) -> Value {
    let request = serde_json::from_value(json!({
        "id": "approval-status", "command": "bash_status", "session_id": SESSION,
        "params": {"task_id": task}
    }))
    .unwrap();
    let reply = crate::commands::bash_status::handle(&request, ctx);
    assert!(reply.success, "{reply:?}");
    reply.data
}

pub(crate) fn preview(ctx: &AppContext, task: &str) -> String {
    bash_status(ctx, task)["output_preview"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn assert_once(place: &str, text: &str, sentence: &str) {
    let found = text.lines().filter(|line| *line == sentence).count();
    assert_eq!(found, 1, "{place}: {text}");
    // Only the notice may leave out the command's own output.
    if place != "notice" {
        assert!(
            text.find("after-login") < text.find(sentence),
            "{place}: the sentence must come after the output: {text}"
        );
    }
}

/// The command holds after its failed login. Read its status, let it finish, and
/// check each place that shows its result.
fn assert_every_result(ctx: &AppContext, root: &Path, storage: &Path, task: &str, sentence: &str) {
    wait_for("failed login", || root.join("ready").exists());
    assert_once("running", &preview(ctx, task), sentence);
    std::fs::write(root.join("finish"), b"go").unwrap();
    await_terminal(ctx, root, task);
    let registry = ctx.bash_background();
    let snapshot = registry
        .status(task, SESSION, Some(root), Some(storage), 16384)
        .unwrap();
    let foreground =
        crate::commands::bash_orchestrate::foreground_result_response("foreground", snapshot);
    assert_once(
        "foreground",
        foreground.data["output"].as_str().unwrap(),
        sentence,
    );
    for read in ["ended", "ended, read again"] {
        assert_once(read, &preview(ctx, task), sentence);
    }
    let mut notice = None;
    wait_for("completion notice", || {
        notice = registry
            .drain_completions_for_session(Some(SESSION))
            .into_iter()
            .find(|completion| completion.task_id == task);
        notice.is_some()
    });
    assert_once("notice", &notice.unwrap().output_preview, sentence);
    registry.detach();
    let restarted = spawn_test_context(root, storage);
    restarted.app().open_db(&storage.join("aft.db")).unwrap();
    assert_once("after a restart", &preview(&restarted, task), sentence);
}

fn finished_ssh_command(ending: Ending) {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, ending);
    wiring.admitted(None, || {
        let (task, _) = wiring.start_then("login", &[], &hold());
        assert_every_result(
            &wiring.ctx,
            wiring.root.path(),
            &crate::bash_background::task_storage_dir(&wiring.ctx),
            &task,
            &sentence(Program::Ssh, ending),
        );
    });
}

#[test]
fn finished_ssh_command_says_that_its_card_was_declined() {
    finished_ssh_command(DECLINED);
}

#[test]
fn finished_ssh_command_says_that_its_card_timed_out() {
    finished_ssh_command(TIMED_OUT);
}

#[test]
fn finished_ssh_command_says_that_its_card_was_withdrawn() {
    finished_ssh_command(WITHDRAWN);
}

const TIMEOUT_WAIT_NOTE: &str = "It was still waiting for the person's answer to the card.";

fn assert_card_timeout(data: &Value, surface: &str, program_output: &str) {
    assert_eq!(data["status"], "timed_out", "{data}");
    assert_eq!(data["exit_code"], 124, "{data}");
    let output = data[surface].as_str().unwrap();
    assert!(output.contains(program_output), "{output}");
    assert_eq!(output.matches(TIMEOUT_WAIT_NOTE).count(), 1, "{output}");
}

#[test]
fn open_card_timeout_wins_when_ssh_exits_without_a_signal() {
    use aft_engine::test_bridge::bash_remote::bash_background::registry::install_kill_signal_gate_for_test;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

    let wiring = Wiring::new();
    let root = wiring.root.path();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, ("state", "pending"));
    wiring.admitted(None, || {
        let (request, result) = wiring.login_request("fast-ssh", "", 30_000, true, false);
        std::fs::write(result.with_extension("exit-on-refusal"), []).unwrap();
        let reply = crate::commands::bash::handle(&request, &wiring.ctx);
        assert!(reply.success, "{reply:?}");
        let task = reply.data["task_id"].as_str().unwrap();
        let (reached, release) = install_kill_signal_gate_for_test(task);
        wait_for("SSH card", || !wiring.cards.0.lock().unwrap().is_empty());
        wiring
            .ctx
            .bash_background()
            .set_hard_kill_limit_ms_for_test(task, SESSION, 1_000);
        reached.recv_timeout(Duration::from_secs(10)).unwrap();
        // The helper has closed but no signal can be sent until the gate is
        // released. The status reader must honor the deadline and drain stderr.
        await_terminal(&wiring.ctx, root, task);
        let status = bash_status(&wiring.ctx, task);
        release.send(()).unwrap();
        assert_card_timeout(&status, "output_preview", "Permission denied (publickey).");
    });
}

#[test]
fn open_card_timeout_is_reported_by_foreground_ssh_and_git_over_ssh() {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, ("state", "pending"));
    for (name, via_git, background) in [
        ("ssh", false, false),
        ("git", true, false),
        ("git-bg", true, true),
    ] {
        wiring.admitted(None, || {
            let (request, result) = wiring.login_request(name, "", 6_000, background, via_git);
            std::fs::write(result.with_extension("exit-on-refusal"), []).unwrap();
            let reply = crate::commands::bash::handle(&request, &wiring.ctx);
            let reply = if background {
                reply
            } else {
                foreground_reply(&wiring.ctx, &request, reply)
            };
            assert!(reply.success, "{reply:?}");
            let task = reply.data["task_id"].as_str().unwrap();
            if background {
                await_terminal(&wiring.ctx, wiring.root.path(), task);
                assert_card_timeout(
                    &bash_status(&wiring.ctx, task),
                    "output_preview",
                    "starting-login",
                );
            } else {
                assert_card_timeout(&reply.data, "output", "starting-login");
            }
        });
    }
    assert_eq!(wiring.cards.0.lock().unwrap().len(), 3);
}

#[test]
fn git_over_ssh_says_that_its_card_timed_out_before_the_command_deadline() {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, TIMED_OUT);
    wiring.admitted(None, || {
        let (request, result) = wiring.login_request("git-expired", "", 30_000, false, true);
        std::fs::write(result.with_extension("exit-on-refusal"), []).unwrap();
        let reply = crate::commands::bash::handle(&request, &wiring.ctx);
        let reply = foreground_reply(&wiring.ctx, &request, reply);
        assert!(reply.success, "{reply:?}");
        assert_eq!(reply.data["status"], "failed", "{reply:?}");
        assert_eq!(reply.data["exit_code"], 128, "{reply:?}");
        let output = reply.data["output"].as_str().unwrap();
        assert!(
            output.contains("No answer to the ssh request within 10 minutes; nothing was sent."),
            "{output}"
        );
    });
}

#[test]
fn ssh_disconnect_is_reported_once_on_each_terminal_result_without_editing_stderr() {
    const NOTE: &str = "SSH reported a lost connection after the sign-in question. Check what ran before trying again.";
    const DIAGNOSTIC: &str = "Connection closed by 192.0.2.1 port 22";
    let wiring = Wiring::new();
    let (root, storage) = (wiring.root.path(), wiring.storage.path());
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, DECLINED);
    wiring.admitted(None, || {
        // The fixture plays ssh and files a real question through the local
        // agent. The shell supplies the disconnect line without a live server.
        let rest = format!("; printf '%s\\n' '{DIAGNOSTIC}' >&2{}; exit 17", hold());
        let (task, _) = wiring.start_then("login", &[], &rest);
        wait_for("synthetic disconnect", || root.join("ready").exists());
        assert_eq!(wiring.cards.0.lock().unwrap().len(), 1);
        assert!(!preview(&wiring.ctx, &task).contains(NOTE));
        std::fs::write(root.join("finish"), b"go").unwrap();
        await_terminal(&wiring.ctx, root, &task);

        let registry = wiring.ctx.bash_background();
        let snapshot = registry
            .status(&task, SESSION, Some(root), None, 16384)
            .unwrap();
        assert_eq!(snapshot.exit_code, Some(17));
        let stderr = std::fs::read_to_string(snapshot.stderr_path.as_ref().unwrap()).unwrap();
        assert!(stderr.lines().any(|line| line == DIAGNOSTIC), "{stderr}");
        assert!(!stderr.contains(NOTE), "{stderr}");
        let foreground =
            crate::commands::bash_orchestrate::foreground_result_response("foreground", snapshot);
        assert_once(
            "foreground",
            foreground.data["output"].as_str().unwrap(),
            NOTE,
        );
        assert_once("status", &preview(&wiring.ctx, &task), NOTE);

        let mut notice = None;
        wait_for("completion notice", || {
            notice = registry
                .drain_completions_for_session(Some(SESSION))
                .into_iter()
                .find(|completion| completion.task_id == task);
            notice.is_some()
        });
        assert_once("notice", &notice.unwrap().output_preview, NOTE);
        registry.detach();
        let restarted = spawn_test_context(root, storage);
        restarted.app().open_db(&storage.join("aft.db")).unwrap();
        assert_once("after a restart", &preview(&restarted, &task), NOTE);
    });
}

#[test]
fn command_timeout_while_ssh_card_is_open_reports_wait_once_on_each_surface() {
    let wiring = Wiring::new();
    let (root, storage) = (wiring.root.path(), wiring.storage.path());
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, ("state", "pending"));
    wiring.admitted(None, || {
        let (task, _) = wiring.start_then_with_timeout("login", &[], &hold(), 6_000);
        wait_for("SSH card", || !wiring.cards.0.lock().unwrap().is_empty());
        assert!(!preview(&wiring.ctx, &task).contains(TIMEOUT_WAIT_NOTE));
        await_terminal(&wiring.ctx, root, &task);

        let registry = wiring.ctx.bash_background();
        let snapshot = registry
            .status(&task, SESSION, Some(root), None, 16384)
            .unwrap();
        let reason = "killed by the `timeout` of 6s you passed (exit 124)";
        assert_eq!(snapshot.info.status_reason.as_deref(), Some(reason));
        let foreground =
            crate::commands::bash_orchestrate::foreground_result_response("foreground", snapshot);
        let output = foreground.data["output"].as_str().unwrap();
        assert!(
            output.contains(&format!(
                "[command timed out] {reason}\n{TIMEOUT_WAIT_NOTE}\n"
            )),
            "{output}"
        );
        assert_eq!(output.matches(TIMEOUT_WAIT_NOTE).count(), 1, "{output}");

        let mut notice = None;
        wait_for("completion notice", || {
            notice = registry
                .drain_completions_for_session(Some(SESSION))
                .into_iter()
                .find(|notice| notice.task_id == task);
            notice.is_some()
        });
        for later in [preview(&wiring.ctx, &task), notice.unwrap().output_preview] {
            assert_eq!(later.matches(TIMEOUT_WAIT_NOTE).count(), 1, "{later}");
        }
        registry.detach();
        let restarted = spawn_test_context(root, storage);
        restarted.app().open_db(&storage.join("aft.db")).unwrap();
        let later = preview(&restarted, &task);
        assert_eq!(later.matches(TIMEOUT_WAIT_NOTE).count(), 1, "{later}");
    });
}

#[test]
fn stopping_a_command_with_an_open_ssh_card_without_timeout_does_not_report_wait() {
    let wiring = Wiring::new();
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, ("state", "pending"));
    wiring.admitted(None, || {
        let (task, _) = wiring.start_then("login", &[], &hold());
        wait_for("SSH card", || !wiring.cards.0.lock().unwrap().is_empty());
        let stopped = wiring.ctx.bash_background().kill(&task, SESSION).unwrap();
        assert!(!stopped.timeout_waiting_on_local_approval);
        let status = bash_status(&wiring.ctx, &task);
        assert_eq!(status["status"], "killed");
        assert!(!status["output_preview"]
            .as_str()
            .unwrap()
            .contains(TIMEOUT_WAIT_NOTE));
    });
}

#[test]
fn ssh_command_that_outlives_aft_still_says_why_its_approval_gave_nothing() {
    let wiring = Wiring::new();
    let (root, storage) = (wiring.root.path(), wiring.storage.path());
    std::fs::write(wiring.known_hosts(), wiring.known_hosts_line()).unwrap();
    cards_that_end(&wiring.cards, DECLINED);
    let sentence = sentence(Program::Ssh, DECLINED);
    wiring.admitted(None, || {
        let (task, _) = wiring.start_then("login", &[], &hold());
        wait_for("failed login", || root.join("ready").exists());
        wiring.ctx.bash_background().detach();
        let restarted = spawn_test_context(root, storage);
        restarted.app().open_db(&storage.join("aft.db")).unwrap();
        assert_once("running again", &preview(&restarted, &task), &sentence);
        std::fs::write(root.join("finish"), b"go").unwrap();
        await_terminal(&restarted, root, &task);
        assert_once("ended", &preview(&restarted, &task), &sentence);
    });
}

/// The computer's own Git runs the production path. Only the approval service,
/// the credential helper and the remote server are fakes.
#[cfg(target_os = "linux")]
pub(crate) struct GitCalls {
    pub(crate) root: tempfile::TempDir,
    _storage: tempfile::TempDir,
    pub(crate) ctx: AppContext,
    server: aft_net::secret_proxy::tests::Server,
    _runtime: tokio::runtime::Runtime,
}

#[cfg(target_os = "linux")]
impl GitCalls {
    pub(crate) fn new() -> Self {
        super::approval::install_shell_provider();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(aft_net::secret_proxy::tests::Server::new("git"));
        let root = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = spawn_test_context(root.path(), storage.path());
        ctx.app().open_db(&storage.path().join("aft.db")).unwrap();
        ctx.update_config(|config| crate::local_secret::setting::enable_for_test(config));
        Self {
            root,
            _storage: storage,
            ctx,
            server,
            _runtime: runtime,
        }
    }

    /// Run `calls` as an admitted agent.
    pub(crate) fn admitted(&self, calls: impl FnOnce()) {
        let root = self.root.path();
        crate::subc::with_secret_identity_for_test(root, super::bash_ssh_tests::stamp(root), calls);
    }

    /// Start one command that reads the server's repository and goes on with `rest`.
    pub(crate) fn start(
        &self,
        (consent, lost): aft_engine::local_secret::approval::ConsentRoute,
        helper: std::sync::Arc<dyn aft_engine::local_secret::approval::CredentialHelper>,
        rest: &str,
    ) -> String {
        let response = self.run((consent, lost), helper, rest, 30_000, true);
        response.data["task_id"].as_str().unwrap().to_owned()
    }

    fn run(
        &self,
        (consent, lost): aft_engine::local_secret::approval::ConsentRoute,
        helper: std::sync::Arc<dyn aft_engine::local_secret::approval::CredentialHelper>,
        rest: &str,
        timeout: u64,
        background: bool,
    ) -> crate::protocol::Response {
        use crate::bash_background::secrets::test_sources::{with_sources, TestHttps, TestSources};
        let sources = TestSources {
            consent,
            vault: std::sync::Arc::new(super::statement::fake::StrictVault::default()),
            helper: Some(helper),
            lost,
            https: Some(TestHttps {
                host: "localhost".into(),
                address: self.server.address,
                tls: self.server.client_tls.clone(),
            }),
        };
        let command = format!(
            "echo starting-login; git ls-remote https://localhost:{}/org/repo.git{rest}",
            self.server.address.port()
        );
        let mut request =
            super::bash_ssh_tests::spawn_test_request("git-result", &command, background);
        request.params["params"]["timeout"] = json!(timeout);
        if !background {
            request.params["params"]["wait"] = json!(true);
        }
        let response = with_sources(sources, || {
            aft_tools::commands::bash::handle(&request, &self.ctx)
        });
        let response = if background {
            response
        } else {
            foreground_reply(&self.ctx, &request, response)
        };
        assert!(response.success, "{:?}", response.data);
        response
    }
}

#[cfg(target_os = "linux")]
struct NoLogin;

#[cfg(target_os = "linux")]
impl aft_engine::local_secret::approval::CredentialHelper for NoLogin {
    fn configured(&self) -> bool {
        true
    }
    fn fill<'a>(
        &'a self,
        _: &'a super::statement::ProxyTarget,
        _: &'a str,
    ) -> aft_engine::local_secret::approval::ApprovalFuture<
        'a,
        Option<aft_engine::local_secret::approval::Credential>,
    > {
        panic!("a refused approval must not reach the credential helper")
    }
}

#[cfg(target_os = "linux")]
fn finished_git_command(ending: Ending) {
    use std::sync::Arc;
    let git = GitCalls::new();
    let cards = Arc::new(Cards::default());
    cards_that_end(&cards, ending);
    let (_connected, lost) = tokio::sync::watch::channel(false);
    git.admitted(|| {
        let task = git.start((cards.clone(), lost), Arc::new(NoLogin), &hold());
        assert_every_result(
            &git.ctx,
            git.root.path(),
            &crate::bash_background::task_storage_dir(&git.ctx),
            &task,
            &sentence(Program::Git, ending),
        );
    });
    assert_eq!(cards.0.lock().unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn open_card_timeout_is_reported_by_foreground_and_background_git_https() {
    use std::sync::Arc;
    let git = GitCalls::new();
    let cards = Arc::new(Cards::default());
    cards_that_end(&cards, ("state", "pending"));
    for background in [false, true] {
        let (_connected, lost) = tokio::sync::watch::channel(false);
        git.admitted(|| {
            let reply = git.run(
                (cards.clone(), lost),
                Arc::new(NoLogin),
                "",
                6_000,
                background,
            );
            let task = reply.data["task_id"].as_str().unwrap();
            if background {
                await_terminal(&git.ctx, git.root.path(), task);
                assert_card_timeout(
                    &bash_status(&git.ctx, task),
                    "output_preview",
                    "starting-login",
                );
            } else {
                assert_card_timeout(&reply.data, "output", "starting-login");
            }
        });
    }
    assert_eq!(cards.0.lock().unwrap().len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn finished_git_command_says_that_its_card_was_declined() {
    finished_git_command(DECLINED);
}

#[cfg(target_os = "linux")]
#[test]
fn finished_git_command_says_that_its_card_timed_out() {
    finished_git_command(TIMED_OUT);
}

#[cfg(target_os = "linux")]
#[test]
fn finished_git_command_says_that_its_card_was_withdrawn() {
    finished_git_command(WITHDRAWN);
}
