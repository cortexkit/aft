//! Which callers start a server, and what a worker's start may run.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::startup_fixture::{fixture, Fixture, WAIT};
use super::*;
use crate::lsp::server_start::{
    enter, ConfinedLaunch, ServerLaunch, NOT_FOR_THIS_CALLER_REASON, UNKNOWN_CALLER_REASON,
};

/// Stands in for a worker's sandbox.
#[derive(Default)]
struct FakeSandbox {
    refusal: Option<&'static str>,
    excluded: Option<PathBuf>,
    /// Where the confined program's input is copied to.
    input: Option<PathBuf>,
    launched: AtomicUsize,
    leases: Arc<()>,
}

impl ServerSandbox for FakeSandbox {
    fn excluded_programs(&self) -> Option<PathBuf> {
        self.excluded.clone()
    }

    fn confine(&self, launch: &ServerLaunch<'_>) -> Result<Option<ConfinedLaunch>, String> {
        if let Some(refusal) = self.refusal {
            return Err(refusal.into());
        }
        if self.excluded.is_some() {
            return Ok(None);
        }
        self.launched.fetch_add(1, Ordering::SeqCst);
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "tee \"$1\" | \"$0\""])
            .arg(launch.program)
            .arg(self.input.as_ref().expect("the test names an input copy"))
            .envs(launch.env);
        Ok(Some(ConfinedLaunch {
            command,
            lease: Box::new(Arc::clone(&self.leases)),
        }))
    }
}

fn start(f: &Fixture, caller: Option<ServerStart>) -> ServerAttemptResult {
    let _caller = enter(caller);
    ensure_server_for_file_detailed_unlocked(|| f.manager.lock(), &f.file, &f.config)
        .attempts
        .remove(0)
        .result
}

fn processes(f: &Fixture) -> usize {
    f.manager.lock().child_registry.pids().len()
}

#[test]
fn a_refused_caller_never_starts_a_server_and_gets_no_running_one() {
    let f = fixture();
    let refused = |result: ServerAttemptResult| {
        assert_eq!(result.failure_reason(), NOT_FOR_THIS_CALLER_REASON);
    };
    refused(start(&f, Some(ServerStart::Refused)));
    assert_eq!(processes(&f), 0, "a refused caller started a process");
    // The refusal is about the caller, so it does not hold back the person.
    f.assert_no_cached_failure();
    let person = start(&f, Some(ServerStart::Person));
    assert!(
        matches!(person, ServerAttemptResult::Ok { .. }),
        "{person:?}"
    );
    refused(start(&f, Some(ServerStart::Refused)));
    // A server that ended is not started again for this caller either.
    f.manager.lock().shutdown_all();
    refused(start(&f, Some(ServerStart::Refused)));
    assert_eq!(f.manager.lock().active_client_count(), 0);
}

#[test]
fn a_change_queued_by_a_refused_caller_starts_no_server() {
    let f = fixture();
    let slot = f.manager.lock().pending_change_slot();
    let queue = |caller| {
        let _caller = enter(Some(caller));
        crate::lsp::pending_changes::queue_lsp_change(
            &f.manager,
            &slot,
            Arc::new(f.config.clone()),
            |pending| pending.queue_document(&f.file, true),
        );
        let deadline = Instant::now() + WAIT;
        while slot.has_worker() {
            assert!(Instant::now() < deadline, "the queued change was not sent");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    queue(ServerStart::Refused);
    assert_eq!(processes(&f), 0);
    queue(ServerStart::Person);
    assert_eq!(processes(&f), 1, "the queue lost the person as its caller");
}

#[test]
fn a_thread_without_a_caller_starts_nothing_where_callers_are_required() {
    let f = fixture();
    f.manager.lock().require_named_callers();
    assert_eq!(start(&f, None).failure_reason(), UNKNOWN_CALLER_REASON);
    assert_eq!(processes(&f), 0);
    assert!(matches!(
        start(&f, Some(ServerStart::Person)),
        ServerAttemptResult::Ok { .. }
    ));
}

#[test]
fn a_workers_server_runs_as_the_command_that_the_sandbox_made() {
    let f = fixture();
    let input = f.file.with_file_name("input.log");
    let sandbox = Arc::new(FakeSandbox {
        input: Some(input.clone()),
        ..FakeSandbox::default()
    });
    let worker = start(&f, Some(ServerStart::Confined(sandbox.clone())));
    assert!(
        matches!(worker, ServerAttemptResult::Ok { .. }),
        "{worker:?}"
    );
    assert_eq!(sandbox.launched.load(Ordering::SeqCst), 1);
    // Whoever joins later uses the same process.
    let instance = f.manager.lock().clients[&f.key].instance;
    assert!(matches!(
        start(&f, Some(ServerStart::Person)),
        ServerAttemptResult::Ok { .. }
    ));
    assert_eq!(f.manager.lock().clients[&f.key].instance, instance);
    assert_eq!(processes(&f), 1);

    let sent = std::fs::read_to_string(&input).unwrap();
    assert_eq!(
        sent.contains("\"processId\":null"),
        cfg!(target_os = "linux"),
        "{sent}"
    );
    // The private folders stay until the server has ended.
    assert_eq!(Arc::strong_count(&sandbox.leases), 2);
    f.manager.lock().shutdown_all();
    let deadline = Instant::now() + WAIT;
    while Arc::strong_count(&sandbox.leases) > 1 {
        assert!(Instant::now() < deadline, "the private folders were kept");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_sandbox_that_fails_leaves_a_named_gap_and_no_process() {
    let f = fixture();
    let sandbox = Arc::new(FakeSandbox {
        refusal: Some("no room"),
        ..FakeSandbox::default()
    });
    let worker = || Some(ServerStart::Confined(sandbox.clone()));
    for _ in 0..2 {
        let reason = start(&f, worker()).failure_reason();
        assert!(
            reason.contains("AFT couldn't start reserved inside the worker's sandbox: no room"),
            "{reason}"
        );
        assert_eq!(processes(&f), 0, "started without the sandbox");
    }
    // The worker's failure says nothing about a start as the person.
    let person = start(&f, Some(ServerStart::Person));
    assert!(
        matches!(person, ServerAttemptResult::Ok { .. }),
        "{person:?}"
    );
}

#[test]
fn a_program_from_the_checkout_is_skipped_or_named_where_it_must_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let checkout = f.config.project_root.clone().unwrap();
    let script = f
        .manager
        .lock()
        .binary_overrides
        .remove(&f.key.kind)
        .unwrap();
    let install = |folder: &Path| {
        std::fs::create_dir_all(folder).unwrap();
        let program = folder.join("reserved");
        std::fs::copy(&script, &program).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    };
    let local = install(&checkout.join("node_modules/.bin"));
    let sandbox: Arc<dyn ServerSandbox> = Arc::new(FakeSandbox {
        excluded: Some(checkout),
        ..FakeSandbox::default()
    });
    let reason = start(&f, Some(ServerStart::Confined(sandbox.clone()))).failure_reason();
    assert!(
        reason.contains(&crate::lsp::server_start::program_in_checkout_reason(
            "reserved", &local
        )),
        "{reason}"
    );
    assert_eq!(processes(&f), 0);

    let outside = tempfile::tempdir().unwrap();
    let installed = install(outside.path());
    let excluded = sandbox
        .excluded_programs()
        .map(|folder| crate::path_identity::canonicalize_normalized(&folder));
    let definition = servers_for_file(&f.file, &f.config).remove(0);
    let folders = [outside.path().to_path_buf()];
    let resolve = |excluded: Option<&Path>| {
        let manager = f.manager.lock();
        manager
            .resolve_binary(&definition, &f.key.root, &f.config, &folders, excluded)
            .unwrap()
    };
    assert_eq!(resolve(None), local);
    assert_eq!(resolve(excluded.as_deref()), installed);
}
