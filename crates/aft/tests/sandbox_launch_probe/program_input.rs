use super::*;
use aft::local_secret::sudo_approval::test_support;
use aft::protocol::{RawRequest, Response};
use aft::secret::vault::SecretUseTransport;
use aft_net::secret::transport::fake::ReplyBytes;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const PASSWORD: &str = "invented-program-input-test";
const SESSION: &str = "program-input-probe";
const CARD_ID: &str = "0123456789ABCDEFGHJKMNPQRS";
static SESSION_LOCK: Mutex<()> = Mutex::new(());

const SOURCE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 2 || getenv("DO_NOT_FORWARD")) return 8;
    // The account's home, not the one that the command named.
    const char *home = getenv("HOME");
    if (!home || strcmp(home, "/named-by-the-command") == 0) return 7;
    FILE *entered = fopen("entered-reader", "w");
    if (!entered) return 13;
    fclose(entered);
    if (strcmp(argv[1], "close") == 0) {
        close(0);
        FILE *marker = fopen("closed-stdin", "w");
        if (!marker) return 12;
        fclose(marker);
        usleep(1000000);
        return 0;
    }
    if (strcmp(argv[1], "never") == 0) {
        puts("waiting-without-reading");
        fflush(stdout);
        sleep(8);
        return 9;
    }
    char password[1026];
    if (!fgets(password, sizeof(password), stdin)) return 10;
    if (strcmp(password, "invented-program-input-test\n") != 0) return 11;
    printf("stdout received <%s>\n", password);
    fprintf(stderr, "stderr received <%s>\n", password);
    if (strcmp(argv[1], "restart") == 0) {
        printf("%512s\n", "waiting for restart");
        fflush(stdout);
        for (int i = 0; access("restart-release", F_OK) != 0; ++i) {
            if (i == 300) return 14;
            usleep(20000);
        }
        puts("after-restart");
    }
    return 0;
}
"#;

enum ReplyMode {
    Yes,
    No,
    Replace(PathBuf),
}

struct Vault {
    mode: ReplyMode,
    seen: Mutex<Vec<Value>>,
    program: PathBuf,
    written: PathBuf,
    workdir: PathBuf,
    sha256: String,
}

impl SecretUseTransport for Vault {
    fn secret_use(&self, _: Value) -> Result<ReplyBytes, String> {
        panic!("the password request must stay in the typed local route")
    }

    fn secret_local_use(
        &self,
        request: &aft::local_secret::statement::Request,
    ) -> Result<ReplyBytes, String> {
        let body = request.to_params();
        let target = &body["target"];
        assert_eq!(body["name"], "backup");
        assert_eq!(target["use"], "program_input");
        assert_eq!(target["program"], self.program.to_str().unwrap());
        assert_eq!(target["written"], self.written.to_str().unwrap());
        assert_eq!(target["workdir"], self.workdir.to_str().unwrap());
        assert_eq!(target["purpose"], "Read a test password");
        assert_eq!(target["start_id"].as_str().unwrap().len(), 32);
        assert_eq!(target["sha256"], self.sha256);
        let mut seen = self.seen.lock().unwrap();
        let count = seen.len();
        if count == 1 {
            assert_eq!(seen[0], body);
        }
        seen.push(body);
        let result = if count == 0 {
            json!({"status":"approval_required","request_id":CARD_ID,"expires_at_ms":aft::secret::vault::now_ms() + 20_000})
        } else {
            match &self.mode {
                ReplyMode::No => return Ok(ReplyBytes::new(json!({"result":{"error":{"code":"pending_limit","class":"transient","reason":"declined"}}}).to_string().into_bytes())),
                ReplyMode::Replace(replacement) => fs::rename(replacement, &self.program).unwrap(),
                ReplyMode::Yes => {}
            }
            json!({"status":"released","kind":"agent_api_key","use":"program_input","value":PASSWORD})
        };
        Ok(ReplyBytes::new(
            json!({"result":result}).to_string().into_bytes(),
        ))
    }
}

fn install_binary(fixture: &Fixture, name: &str, code: &str) -> PathBuf {
    let c = fixture.project.join(format!("{name}.c"));
    let bin = fixture.path.join(name);
    fs::write(&c, code).unwrap();
    let compiler = std::process::Command::new("cc")
        .arg(&c)
        .arg("-o")
        .arg(&bin)
        .output()
        .unwrap();
    assert!(compiler.status.success(), "{compiler:?}");
    bin.canonicalize().unwrap()
}

fn request(
    fixture: &Fixture,
    vault: Arc<Vault>,
    command: String,
    timeout: u64,
    background: bool,
    grants: &[String],
) -> Response {
    sudo_door::password_provider();
    fixture.ctx.set_db(Arc::new(aft::db::DbMutex::new(
        aft::db::open(&fixture.storage.join("program-input.db")).unwrap(),
    )));
    fixture
        .ctx
        .update_config(|config| config.experimental_bash_background = true);
    let (mut fake, _lost) =
        test_support::FakeSudo::without_approval_sources(fixture.binary.clone());
    fake.vault = vault;
    let _vault = test_support::install(SESSION, fake);
    let _launcher = install_sandbox_launcher_for_test(&fixture.project, fixture.binary.clone());
    let stamp = serde_json::from_value(json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": SESSION, "scope_epoch": 1, "kind": "head", "owner_authorized": true,
    }))
    .unwrap();
    let scope = SecretScope::from_stamp(&stamp);
    aft::local_secret::authorization::isolate_from_runtime_end(&stamp);
    let _scope = SecretScopeGuard::install(Some(Ok((
        CallScopes {
            authorization: scope.clone(),
            lifetime: scope,
        },
        EligibilityForm::DirectHead,
    ))));
    let shims = fixture.project.join("startup-image/shims");
    fs::create_dir_all(&shims).unwrap();
    fs::write(shims.join("reader"), "#!/bin/sh\nexit 99\n").unwrap();
    fs::set_permissions(shims.join("reader"), fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths([&shims, &fixture.path]).unwrap();
    use aft::local_secret::password_approval::{Grant, Plan};
    let mut request = RawRequest {
        id: "program-input-test".into(),
        command: "bash".into(),
        session_id: Some(SESSION.into()),
        lsp_hints: None,
        params: json!({"command":command,"timeout":timeout,"background":background,"description":"Read a test password",
            "permissions_granted":grants,
            "env":{"DO_NOT_FORWARD":"test-only", "HOME":"/named-by-the-command", "PATH":path.to_str().unwrap()}}),
    };
    let checked = aft::commands::bash::handle(&request, &fixture.ctx);
    let Some(plan) = Plan::from_response(&checked) else {
        return checked;
    };
    let approval =
        aft::local_secret::sudo::run_async(async { plan.ask(fixture.ctx.db().unwrap())?.await });
    let grant = match approval.and_then(|approval| Grant::new(plan.clone(), approval, || true)) {
        Ok(grant) => grant,
        Err(reason) => return plan.refused(&request.id, reason),
    };
    request.params["permissions_granted"]
        .as_array_mut()
        .unwrap()
        .push(json!(grant.id()));
    aft::commands::bash::handle(&request, &fixture.ctx)
}

#[test]
fn native_program_input_uses_vault_and_verifies_before_writing() {
    skip_if_landlock_absent!();
    #[cfg(target_os = "linux")]
    if !shows_hardened_peer_birth() {
        assert_ne!(
            std::env::var("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
            Ok("1"),
            "/proc hides hardened processes; the native program-input proof cannot run"
        );
        eprintln!("SKIP native program-input sandbox proof: /proc hides hardened processes");
        return;
    }
    check_program_input(SandboxMode::Standard);
}

#[test]
fn native_program_input_uses_the_same_handoff_without_a_sandbox_in_open_mode() {
    check_program_input(SandboxMode::Off);
}

fn check_program_input(mode: SandboxMode) {
    // Both sandbox levels use the same test vault session.
    let _session = SESSION_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let fixture = Fixture::new();
    fixture
        .ctx
        .update_config(|config| config.sandbox.profile.head = mode);
    let workdir = fixture.project.canonicalize().unwrap();
    let program = install_binary(&fixture, "reader", SOURCE);
    let sha256 = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    let vault = |mode| {
        Arc::new(Vault {
            mode,
            seen: Mutex::default(),
            program: program.clone(),
            written: fixture.path.join("reader"),
            workdir: workdir.clone(),
            sha256: sha256.clone(),
        })
    };
    let invoke = |mode, argument, timeout, background| {
        request(
            &fixture,
            vault(mode),
            format!("reader {argument} <<< '{{{{ck-secret:backup}}}}' 2>&1"),
            timeout,
            background,
            &[],
        )
    };
    let started = invoke(ReplyMode::Yes, "read", 5000, true);
    assert!(
        started.success,
        "{started:?}\nentered reader: {}\n{}",
        fixture.project.join("entered-reader").exists(),
        fixture
            .ctx
            .bash_background()
            .list(8096)
            .iter()
            .map(|task| task.output_preview.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let id = started.data["task_id"].as_str().unwrap();
    let finished = fixture.finish_for_session(id, SESSION);
    assert!(finished.contains("stdout received"), "{finished}");
    assert!(finished.contains("stderr received"), "{finished}");
    assert!(
        !finished.contains(PASSWORD),
        "the masked password appeared in the output"
    );
    assert!(finished.contains("{{ck-secret:local-"), "{finished}");
    let entered = fixture.project.join("entered-reader");
    fs::remove_file(&entered).unwrap();

    let no = invoke(ReplyMode::No, "read", 5000, false);
    assert!(!no.success, "{no:?}");
    assert_eq!(no.data["code"], "secret_not_approved");
    assert!(!entered.exists(), "a decline still started the reader");

    let never = invoke(ReplyMode::Yes, "never", 1200, false);
    assert!(never.success, "{never:?}");
    let status = fixture.wait_finished_snapshot(
        never.data["task_id"].as_str().unwrap(),
        SESSION,
        Duration::from_secs(5),
    );
    assert!(
        status.output_preview.contains("waiting-without-reading"),
        "{}",
        status.output_preview
    );
    assert_eq!(status.info.status, bash_background::BgTaskStatus::TimedOut);

    let closed = fixture.project.join("closed-stdin");
    aft::local_secret::program_input::before_write_for_test(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !closed.exists() {
            assert!(Instant::now() < deadline, "the fixture did not close stdin");
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let close = invoke(ReplyMode::Yes, "close", 5000, false);
    assert!(close.success, "{close:?}");
    let output = fixture.finish_for_session(close.data["task_id"].as_str().unwrap(), SESSION);
    assert!(
        output.contains("`reader` ended without reading the password."),
        "{output}"
    );

    let replacement = install_binary(
        &fixture,
        "replacement",
        r#"
        #include <stdio.h>
        int main(void) { FILE *f = fopen("entered-replacement", "w"); if (f) fclose(f); return 77; }
    "#,
    );
    let swapped = invoke(ReplyMode::Replace(replacement), "read", 5000, false);
    assert!(!swapped.success, "{swapped:?}");
    assert_eq!(swapped.data["code"], "program_input_unverified");
    assert!(
        !fixture.project.join("entered-replacement").exists(),
        "the replacement ran"
    );

    check_permission_order(&fixture, &workdir);
}

#[test]
fn native_restart_preview_keeps_saved_program_input_masked() {
    skip_if_landlock_absent!();
    #[cfg(target_os = "linux")]
    if !shows_hardened_peer_birth() {
        assert_ne!(
            std::env::var("AFT_TEST_REQUIRE_PEER_BIRTH").as_deref(),
            Ok("1")
        );
        eprintln!("SKIP native program-input restart: /proc hides hardened processes");
        return;
    }
    let _session = SESSION_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let f = Fixture::new();
    let program = install_binary(&f, "reader", SOURCE);
    let started = request(
        &f,
        Arc::new(Vault {
            mode: ReplyMode::Yes,
            seen: Mutex::default(),
            sha256: format!("{:x}", Sha256::digest(fs::read(&program).unwrap())),
            written: f.path.join("reader"),
            workdir: f.project.canonicalize().unwrap(),
            program,
        }),
        "reader restart <<< '{{ck-secret:backup}}' 2>&1".into(),
        8000,
        true,
        &[],
    );
    assert!(started.success, "{started:?}");
    let id = started.data["task_id"].as_str().unwrap();
    let layout = aft::bash_background::persistence::resolve_task(&f.storage, SESSION, id).unwrap();
    assert!(layout.paths.control_dir.join("output-reader").is_file());
    restart_preview::wait_for("masked input in capture", || {
        let out = fs::read_to_string(&layout.paths.stdout).unwrap();
        assert!(!out.contains(PASSWORD));
        out.contains("stdout received <{{ck-secret:local-")
    });
    f.ctx.bash_background().detach();
    let replacement = restart_preview::replay(&f, SESSION);
    fs::write(f.project.join("restart-release"), "").unwrap();
    // The direct program leaves no shell exit marker. Its replayed output
    // must still be masked when the replacement cannot recover its exit code.
    let status = restart_preview::check_previews(&f, &replacement, SESSION, id, true);
    assert!(!status.output_preview.contains(PASSWORD));
    for (stream, path) in [
        ("stdout", &layout.paths.stdout),
        ("stderr", &layout.paths.stderr),
    ] {
        let output = fs::read_to_string(path).unwrap();
        let masked = format!("{stream} received <{{{{ck-secret:local-");
        assert!(
            !output.contains(PASSWORD),
            "the {stream} capture contains the password"
        );
        assert!(output.contains(&masked), "{stream}: {output}");
        assert!(
            status.output_preview.contains(&masked),
            "{}",
            status.output_preview
        );
    }
    replacement.shutdown();
}

#[cfg(target_os = "linux")]
fn shows_hardened_peer_birth() -> bool {
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    let (mut parent, child) = UnixStream::pair().unwrap();
    parent
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (parent_fd, child_fd) = (parent.as_raw_fd(), child.as_raw_fd());
    // The forked child uses only syscalls and exits without Rust destructors.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
    if pid == 0 {
        unsafe {
            libc::close(parent_fd);
            let ready = u8::from(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) == 0);
            libc::write(child_fd, std::ptr::addr_of!(ready).cast(), 1);
            let mut release = 0u8;
            libc::read(child_fd, std::ptr::addr_of_mut!(release).cast(), 1);
            libc::_exit(0);
        }
    }
    drop(child);
    let mut ready = [0];
    let received = parent.read_exact(&mut ready);
    // A non-dumpable child's executable is protected even on a normal proc
    // mount. The descendant walk needs its thread directory, not that link.
    let threads = fs::read_dir(format!("/proc/{pid}/task"));
    drop(parent);
    while unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } < 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            panic!("waitpid: {}", io::Error::last_os_error());
        }
    }
    received.unwrap();
    assert_eq!(ready, [1], "could not harden the test child");
    match threads {
        Ok(_) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            false
        }
        Err(error) => panic!("could not check /proc visibility: {error}"),
    }
}

fn check_permission_order(fixture: &Fixture, workdir: &Path) {
    use aft::config::OutsideProject;

    // The test runner can put the checkout under the OS temp exemption. Ask
    // about a path outside it; the stand-in never accesses this operand.
    let file = Path::new("/usr")
        .canonicalize()
        .unwrap()
        .join("aft-program-input-policy-probe");
    let program = install_binary(fixture, "touch", SOURCE);
    let sha256 = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    let vault = Arc::new(Vault {
        mode: ReplyMode::Yes,
        seen: Mutex::default(),
        program,
        written: fixture.path.join("touch"),
        workdir: workdir.to_path_buf(),
        sha256,
    });
    let command = format!("touch '{}' <<< '{{{{ck-secret:backup}}}}'", file.display());
    let invoke =
        |grants: &[String]| request(fixture, vault.clone(), command.clone(), 5000, false, grants);

    fixture
        .ctx
        .update_config(|config| config.file_access.outside_project = OutsideProject::Refuse);
    let denied = invoke(&[]);
    assert_eq!(denied.data["code"], "path_outside_root", "{denied:?}");
    assert!(
        vault.seen.lock().unwrap().is_empty(),
        "a denied command contacted the vault"
    );

    fixture
        .ctx
        .update_config(|config| config.file_access.outside_project = OutsideProject::Ask);
    let asked = invoke(&[]);
    assert_eq!(
        asked.data["code"],
        aft::protocol::ERROR_PERMISSION_REQUIRED,
        "{asked:?}"
    );
    assert!(
        vault.seen.lock().unwrap().is_empty(),
        "the vault was asked before the file permission"
    );

    let accepted = invoke(&[file.to_str().unwrap().to_owned()]);
    assert!(accepted.success, "{accepted:?}");
    let out = fixture.finish_for_session(accepted.data["task_id"].as_str().unwrap(), SESSION);
    assert!(out.contains("stdout received"), "{out}");
    assert_eq!(
        vault.seen.lock().unwrap().len(),
        2,
        "one filed card and its release poll"
    );
}
