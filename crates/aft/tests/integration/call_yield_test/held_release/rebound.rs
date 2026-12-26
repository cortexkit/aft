//! A scope that gets a higher epoch while its calls and commands are still
//! open. The daemon then refuses every route under the old epoch, so the
//! caller acts on routes under the new one, and AFT's notices must go there
//! too. Real AFT processes run against a fake daemon with the same rule.

use super::ordering::hold_bash_task;
use super::restart::{
    accept, answer_describes, dirs, reply_answering_describes, run, spawn_aft, start_daemon,
    stop_aft, Daemon,
};
use super::*;

const OLD: u64 = 7;
const NEW: u64 = 8;

fn head_at(epoch: u64) -> subc_protocol::scope::ScopeStamp {
    let mut stamp = head_stamp();
    stamp.scope_epoch = epoch;
    stamp
}

async fn bind_at(
    stream: &mut tokio::net::TcpStream,
    root: &Path,
    channel: u16,
    epoch: u64,
    consumer: &[&str],
) {
    bind_scoped(
        stream,
        root,
        channel,
        BindIdentity::new("opencode", NOTICE_SESSION),
        broca(),
        consumer,
        head_at(epoch),
    )
    .await;
}

/// The scope's owner moves the scope to [`NEW`]: the daemon admits only that
/// epoch, the caller binds route 2 under it, and the old route closes. The
/// bind comes first because AFT asks about the scope once the route closed,
/// and the bind helper expects its acknowledgement as the next frame.
async fn move_scope(daemon: &Daemon, stream: &mut tokio::net::TcpStream, root: &Path) {
    daemon.scope.live_epoch.store(NEW, Ordering::SeqCst);
    bind_at(stream, root, 2, NEW, &RELEASE_CONSUMER).await;
    send_frame(
        stream,
        Frame::build(FrameType::Goodbye, control_flags(), 1, 1, 250, Vec::new()).unwrap(),
    )
    .await;
}

/// The next notice, while `scope.describe` answers that the scope is live
/// under `live`.
async fn next_notice(
    daemon: &mut Daemon,
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    live: u64,
) -> Value {
    let live = head_at(live);
    let until = Instant::now() + Duration::from_secs(25);
    loop {
        answer_describes(stream, inbox, &[&live]).await;
        if let Ok((session, notice)) = daemon.notices.try_recv() {
            assert_eq!(session, NOTICE_SESSION);
            return notice;
        }
        assert!(
            Instant::now() < until,
            "the completion notice never arrived; routes admitted under {:?}",
            daemon.scope.admitted.lock().unwrap()
        );
    }
}

async fn assert_no_more_notices(
    daemon: &mut Daemon,
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    live: u64,
) {
    let live = head_at(live);
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        answer_describes(stream, inbox, &[&live]).await;
        if let Ok((_, notice)) = daemon.notices.try_recv() {
            panic!("an unexpected notice arrived: {notice}");
        }
    }
}

/// Start a background command on route 1 that runs until `<name>.release` exists.
async fn start_background(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    root: &Path,
    corr: u64,
    name: &str,
) -> (std::path::PathBuf, String) {
    let release = root.join(format!("{name}.release"));
    let pid_path = root.join(format!("{name}.pid"));
    call(stream, 1, corr, "bash", &unique(name),
        json!({"description":"Wait across a scope change", "command":held_command(&pid_path, &release), "background":true, "timeout":60000}),
    ).await;
    let started = result_text(
        &inbox
            .reply(stream, 1, corr, Duration::from_secs(15), "background start")
            .await,
    );
    let task = regex::Regex::new(r"bash-[0-9a-f]+")
        .unwrap()
        .find(&started)
        .unwrap_or_else(|| panic!("no task in {started}"))
        .as_str()
        .to_owned();
    read_pid(&pid_path).await;
    (release, task)
}

#[test]
fn held_release_after_the_scope_moved_is_accepted_and_its_notice_arrives() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        daemon.scope.live_epoch.store(OLD, Ordering::SeqCst);
        let aft = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        let mut inbox = Inbox::default();
        bind_at(&mut stream, &root, 1, OLD, &YIELD_CONSUMER).await;
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let (key, release, pid, task) =
            hold_bash_task(&mut stream, &mut inbox, &root, "moved-release").await;
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());

        move_scope(&daemon, &mut stream, &root).await;
        send_yield(&mut stream, 2, 300, &key).await;
        let released =
            reply_answering_describes(&mut stream, &mut inbox, 2, 300, &[&head_at(NEW)]).await;
        assert_eq!(answer(&released), json!({"answer":"accepted"}));
        let result = late_result(&mut stream, &mut inbox, 2, &key).await;
        assert!(
            result["content"].to_string().contains(&task),
            "the released call names its task: {result}"
        );
        assert!(alive(pid), "a release must not stop the command");

        std::fs::write(&release, "").unwrap();
        let notice = next_notice(&mut daemon, &mut stream, &mut inbox, NEW).await;
        assert!(notice.to_string().contains(&task), "{notice}");
        assert_eq!(
            *daemon.scope.admitted.lock().unwrap(),
            [NEW],
            "the daemon admitted the notice under the live epoch only"
        );
        assert_no_more_notices(&mut daemon, &mut stream, &mut inbox, NEW).await;
        stop_aft(&mut stream, aft).await;
    });
}

#[test]
fn withdraw_after_the_scope_moved_stops_the_task() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        daemon.scope.live_epoch.store(OLD, Ordering::SeqCst);
        let aft = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        let mut inbox = Inbox::default();
        bind_at(&mut stream, &root, 1, OLD, &YIELD_CONSUMER).await;
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let (key, release, pid, _) =
            hold_bash_task(&mut stream, &mut inbox, &root, "moved-withdraw").await;
        let _release = crate::helpers::ReleaseOnDrop::new(release);

        move_scope(&daemon, &mut stream, &root).await;
        assert!(alive(pid), "moving the scope must not stop the command");
        request(
            &mut stream,
            2,
            300,
            json!({"name":"tool.withdraw", "arguments":{"call_key":key}}),
        )
        .await;
        let withdrawn =
            reply_answering_describes(&mut stream, &mut inbox, 2, 300, &[&head_at(NEW)]).await;
        assert_eq!(
            answer(&withdrawn)["answer"],
            "already_started",
            "{}",
            body(&withdrawn)
        );
        let until = Instant::now() + Duration::from_secs(15);
        while alive(pid) {
            assert!(Instant::now() < until, "the withdrawn command still runs");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_no_more_notices(&mut daemon, &mut stream, &mut inbox, NEW).await;
        stop_aft(&mut stream, aft).await;
    });
}

#[test]
fn background_completion_arrives_after_the_scope_moved() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        daemon.scope.live_epoch.store(OLD, Ordering::SeqCst);
        let aft = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        let mut inbox = Inbox::default();
        bind_at(&mut stream, &root, 1, OLD, &YIELD_CONSUMER).await;
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let (first, first_task) =
            start_background(&mut stream, &mut inbox, &root, 100, "moved-first").await;
        let _first = crate::helpers::ReleaseOnDrop::new(first.clone());
        let (second, second_task) =
            start_background(&mut stream, &mut inbox, &root, 101, "moved-second").await;
        let _second = crate::helpers::ReleaseOnDrop::new(second.clone());

        move_scope(&daemon, &mut stream, &root).await;
        std::fs::write(&first, "").unwrap();
        let notice = next_notice(&mut daemon, &mut stream, &mut inbox, NEW).await;
        assert!(notice.to_string().contains(&first_task), "{notice}");

        // The scope moves once more right after AFT learned the previous epoch.
        // The second refusal must lead to another try, not to a lost notice.
        daemon.scope.live_epoch.store(NEW + 1, Ordering::SeqCst);
        std::fs::write(&second, "").unwrap();
        answer_describes_until_one(&mut stream, &mut inbox, NEW).await;
        let notice = next_notice(&mut daemon, &mut stream, &mut inbox, NEW + 1).await;
        assert!(notice.to_string().contains(&second_task), "{notice}");
        assert_eq!(*daemon.scope.admitted.lock().unwrap(), [NEW, NEW + 1]);
        assert_no_more_notices(&mut daemon, &mut stream, &mut inbox, NEW + 1).await;
        stop_aft(&mut stream, aft).await;
    });
}

/// Answer describes with `epoch` until one was asked.
async fn answer_describes_until_one(
    stream: &mut tokio::net::TcpStream,
    inbox: &mut Inbox,
    epoch: u64,
) {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        inbox.collect_for(stream, Duration::from_millis(50)).await;
        let asked = inbox
            .frames
            .iter()
            .any(|frame| frame.header.channel == 0 && body(frame)["op"] == "scope.describe");
        answer_describes(stream, inbox, &[&head_at(epoch)]).await;
        if asked {
            return;
        }
        assert!(Instant::now() < until, "AFT never asked for the live epoch");
    }
}

/// The runner took the notice under the old epoch but its reply was lost, so
/// AFT must send again under the new one. The runner recognises the notice by
/// its send id and content, so both sends have to be the same.
#[test]
fn a_notice_sent_again_under_the_new_epoch_is_the_same_notice() {
    run(async {
        let dirs = dirs();
        let root = dirs.project.path().to_path_buf();
        let mut daemon = start_daemon(dirs.conn.path()).await;
        daemon.scope.live_epoch.store(OLD, Ordering::SeqCst);
        let aft = spawn_aft(&dirs);
        let mut stream = accept(&mut daemon, &[subc_protocol::scope::SCOPE_DESCRIBE_OP]).await;
        let mut inbox = Inbox::default();
        bind_at(&mut stream, &root, 1, OLD, &YIELD_CONSUMER).await;
        wait_for_ledger(&mut stream, &mut inbox, 1, 900).await;
        let (release, task) =
            start_background(&mut stream, &mut inbox, &root, 100, "moved-resend").await;
        let _release = crate::helpers::ReleaseOnDrop::new(release.clone());
        daemon
            .scope
            .lose_reply_and_move_to
            .store(NEW, Ordering::SeqCst);

        std::fs::write(&release, "").unwrap();
        let first = next_notice(&mut daemon, &mut stream, &mut inbox, OLD).await;
        assert!(first.to_string().contains(&task), "{first}");
        let again = next_notice(&mut daemon, &mut stream, &mut inbox, NEW).await;
        assert_eq!(again, first);
        assert_eq!(*daemon.scope.admitted.lock().unwrap(), [OLD, NEW]);
        // The second reply arrived, so the notice is done.
        assert_no_more_notices(&mut daemon, &mut stream, &mut inbox, NEW).await;
        stop_aft(&mut stream, aft).await;
    });
}
