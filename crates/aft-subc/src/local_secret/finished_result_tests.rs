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
        DECLINED => Refusal::SecretNotApproved { program },
        TIMED_OUT => Refusal::SecretApprovalExpired {
            program,
            minutes: 10,
        },
        _ => Refusal::SecretCardLost,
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

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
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

fn preview(ctx: &AppContext, task: &str) -> String {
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
fn finished_git_command(ending: Ending) {
    use super::bash_ssh_tests::spawn_test_request;
    use crate::bash_background::secrets::test_sources::{with_sources, TestHttps, TestSources};
    use aft_engine::local_secret::approval;
    use std::sync::Arc;

    struct NoLogin;
    impl approval::CredentialHelper for NoLogin {
        fn configured(&self) -> bool {
            true
        }
        fn fill<'a>(
            &'a self,
            _: &'a super::statement::ProxyTarget,
            _: &'a str,
        ) -> approval::ApprovalFuture<'a, Option<approval::Credential>> {
            panic!("a refused approval must not reach the credential helper")
        }
    }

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
    let cards = Arc::new(Cards::default());
    cards_that_end(&cards, ending);
    let (_connected, lost) = tokio::sync::watch::channel(false);
    let sources = TestSources {
        consent: cards.clone(),
        vault: Arc::new(super::statement::fake::StrictVault::default()),
        helper: Arc::new(NoLogin),
        lost,
        https: Some(TestHttps {
            host: "localhost".into(),
            address: server.address,
            tls: server.client_tls.clone(),
        }),
    };
    let command = format!(
        "git ls-remote https://localhost:{}/org/repo.git{}",
        server.address.port(),
        hold()
    );
    let request = spawn_test_request("git-result", &command, true);
    let stamp = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":aft_base::prefrontal::MODULE_ID},
        "ref":root.path().to_str().unwrap(),"scope_epoch":1,"kind":"head","owner_authorized":true
    }))
    .unwrap();
    crate::subc::with_secret_identity_for_test(root.path(), stamp, || {
        let response = with_sources(sources, || {
            aft_tools::commands::bash::handle(&request, &ctx)
        });
        assert!(response.success, "{:?}", response.data);
        let task = response.data["task_id"].as_str().unwrap();
        assert_every_result(
            &ctx,
            root.path(),
            &crate::bash_background::task_storage_dir(&ctx),
            task,
            &sentence(Program::Git, ending),
        );
    });
    assert_eq!(cards.0.lock().unwrap().len(), 1);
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
