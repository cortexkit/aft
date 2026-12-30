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

const SOURCE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 2 || getenv("DO_NOT_FORWARD")) return 8;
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
    aft::commands::bash::handle(
        &RawRequest {
            id: "program-input-test".into(),
            command: "bash".into(),
            session_id: Some(SESSION.into()),
            lsp_hints: None,
            params: json!({"command":command,"timeout":timeout,"background":background,"description":"Read a test password",
            "permissions_granted":grants,
            "env":{"DO_NOT_FORWARD":"test-only", "PATH":path.to_str().unwrap()}}),
        },
        &fixture.ctx,
    )
}

#[test]
fn native_program_input_uses_vault_and_verifies_before_writing() {
    skip_if_landlock_absent!();
    let fixture = Fixture::new();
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
    fixture
        .ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Off);
    let open = invoke(ReplyMode::Yes, "read", 5000, false);
    assert!(open.success, "{open:?}");
    assert!(fixture
        .finish_for_session(open.data["task_id"].as_str().unwrap(), SESSION)
        .contains("stdout received"));
    fixture
        .ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Standard);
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

fn check_permission_order(fixture: &Fixture, workdir: &Path) {
    use aft::config::OutsideProject;

    // Files in the OS temp directory are exempt from the usual outside policy.
    let outside = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    let file = outside.path().join("outside.txt");
    fs::write(&file, "not a password").unwrap();
    let file = file.canonicalize().unwrap();
    let program = install_binary(fixture, "ls", SOURCE);
    let sha256 = format!("{:x}", Sha256::digest(fs::read(&program).unwrap()));
    let vault = Arc::new(Vault {
        mode: ReplyMode::Yes,
        seen: Mutex::default(),
        program,
        written: fixture.path.join("ls"),
        workdir: workdir.to_path_buf(),
        sha256,
    });
    let command = format!("ls '{}' <<< '{{{{ck-secret:backup}}}}'", file.display());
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
