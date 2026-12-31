//! Run the actual module binary, built separately without test hooks. The
//! stand-ins are the daemon's wire peer, Approvals, and the listed executable.

mod daemon;
#[cfg(target_os = "linux")]
mod held_restart;

use crate::subc_detach_test as wire;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subc_protocol::scope::ScopeStatus;
use subc_protocol::session::{ModuleControlRequestFromModule, ModuleControlResponseToModule};
use subc_protocol::{Frame, FrameType};
use tokio::net::TcpStream;

const HEAD: u16 = 1;
const WORKER: u16 = 2;
const RUN: u16 = 3;
const SECRET: &str = "fixture-readable-only-outside";

#[tokio::test]
async fn program_door_real_binary() {
    let Some(binary) = std::env::var_os("AFT_PROGRAM_DOOR_PRODUCTION_BIN") else {
        eprintln!(
            "skipped: set AFT_PROGRAM_DOOR_PRODUCTION_BIN to aft built without test features"
        );
        return;
    };
    let binary = PathBuf::from(binary).canonicalize().unwrap();
    let approvals = Arc::new(Mutex::new(daemon::Approvals::default()));
    let mut module = Module::launch(&binary, Some(approvals.clone())).await;

    let allowed = module.bash(HEAD, 10, "bash launch.sh allow").await;
    assert!(
        allowed.contains(SECRET),
        "real program never read the file: {allowed}"
    );
    assert!(
        allowed.contains("shell=blocked"),
        "parent shell escaped too: {allowed}"
    );
    assert!(allowed.contains("program-status=0"), "{allowed}");

    let declined = module.bash(HEAD, 11, "bash launch.sh decline").await;
    assert!(declined.contains("The person declined"), "{declined}");
    assert!(
        declined.contains("program-status=126") && !declined.contains(SECRET),
        "{declined}"
    );

    let expired = module.bash(HEAD, 12, "bash launch.sh expire").await;
    assert!(expired.contains("in time. It didn't start."), "{expired}");
    assert!(
        expired.contains("program-status=126") && !expired.contains(SECRET),
        "{expired}"
    );

    let repeated = module
        .bash(HEAD, 13, "bash launch.sh twice; bash launch.sh twice")
        .await;
    assert_eq!(repeated.matches(SECRET).count(), 2, "{repeated}");
    {
        let cards = approvals.lock().unwrap();
        assert_eq!(cards.requests.len(), 5);
        let fields = |index: usize| &cards.requests[index]["sandbox_escape"];
        assert_eq!(fields(0)["command"], "vercel allow");
        assert_eq!(fields(0)["reason"], "Check the fixture program");
        assert_eq!(fields(0)["escapes_level"], "credentials");
        assert_eq!(fields(3)["command"], fields(4)["command"]);
        assert_ne!(fields(3)["call_key"], fields(4)["call_key"]);
        assert!(cards.awaits >= 6, "expiry should first be observed pending");
    }

    let worker = module.bash(WORKER, 14, "bash launch.sh worker").await;
    assert!(
        worker.contains("program-status=44") && !worker.contains(SECRET),
        "{worker}"
    );
    assert_eq!(
        approvals.lock().unwrap().requests.len(),
        5,
        "worker filed a card"
    );

    let run = module.bash(RUN, 15, "bash launch.sh codemode").await;
    assert!(
        run.contains(SECRET) && run.contains("shell=blocked"),
        "{run}"
    );
    assert_eq!(
        approvals.lock().unwrap().requests[5]["sandbox_escape"]["command"],
        "vercel codemode"
    );

    if trusted_noninteractive_sudo() {
        let sudo = module.bash(HEAD, 16, "bash sudo.sh").await;
        assert!(
            sudo.contains("The person declined") && sudo.contains("sudo-status=126"),
            "{sudo}"
        );
        let cards = approvals.lock().unwrap();
        let card = &cards.requests[6];
        assert_eq!(card["kind"], "consent");
        assert!(
            card["facts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|fact| fact["value"] == "sudo /usr/bin/true"),
            "{card}"
        );
    } else {
        assert!(
            std::env::var_os("AFT_TEST_REQUIRE_DOOR_SUDO").is_none(),
            "trusted passwordless sudo is required"
        );
        eprintln!(
            "skipped sudo card case: trusted sudo does not advertise passwordless /usr/bin/true"
        );
    }
    module.stop().await;

    let mut without = Module::launch(&binary, None).await;
    let inside = without.bash(HEAD, 10, "bash launch.sh missing").await;
    assert!(
        inside.contains("program-status=44")
            && inside.contains("shell=blocked")
            && !inside.contains(SECRET),
        "{inside}"
    );
    without.stop().await;
}

fn trusted_noninteractive_sudo() -> bool {
    let listing = |arguments: &[&str]| {
        Command::new("/usr/bin/sudo")
            .args(["-k", "-n"])
            .args(arguments)
            .env("LC_ALL", "C")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default()
    };
    // sudo-rs (Ubuntu 26.04) names no rule for a single command, so AFT reads
    // its plain listing there.
    aft::local_secret::sudo_approval::verify_binary("program-door-fixture").is_ok()
        && (listing(&["-ll", "/usr/bin/true"]).contains("!authenticate")
            || listing(&["-l"]).trim_end().ends_with("NOPASSWD: ALL"))
}

fn scope(kind: &str, reference: &str) -> Value {
    json!({
        "owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":reference,
        "scope_epoch":1, "kind":kind, "owner_authorized":true,
        "attributes":{"agent_id":"door-agent"},
    })
}

fn run_scope() -> Value {
    let mut stamp = scope("ephemeral", "door-run");
    stamp["attributes"]["run_id"] = json!("door-test-run");
    stamp["parent"] = json!({"owner":stamp["owner"], "ref":"door-head", "scope_epoch":1});
    stamp["parent_state"] = json!("linked");
    stamp["expires_at_ms"] = json!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 120_000
    );
    stamp
}

fn worker_scope() -> Value {
    let mut stamp = scope("worker", "door-worker");
    stamp["attributes"]["on_behalf_of_agent"] = json!("door-agent");
    stamp
}

struct Module {
    process: Child,
    daemon: tokio::task::JoinHandle<()>,
    stream: TcpStream,
    fixture: tempfile::TempDir,
}

impl Module {
    async fn launch(binary: &Path, approvals: Option<Arc<Mutex<daemon::Approvals>>>) -> Self {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        for dir in [
            "bin",
            "config/cortexkit",
            "data",
            "home",
            "project",
            "runtime",
            "tmp",
        ] {
            let path = root.join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let login = if cfg!(target_os = "macos") {
            root.join("home/Library/Application Support/com.vercel.cli/auth.json")
        } else {
            root.join("home/.local/share/com.vercel.cli/auth.json")
        };
        fs::create_dir_all(login.parent().unwrap()).unwrap();
        fs::write(&login, format!("{SECRET}\n")).unwrap();
        let login = crate::test_helpers::shell_path(&login);
        let vercel = root.join("bin/vercel");
        fs::write(
            &vercel,
            // Bubblewrap puts an empty file over a closed login, so read a line.
            format!("#!/bin/sh\n{{ IFS= read -r line < \"{login}\"; }} 2>/dev/null && echo \"$line\" || exit 44\n"),
        )
        .unwrap();
        fs::set_permissions(&vercel, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("project/launch.sh"), format!(
            "vercel \"$1\"\nprintf 'program-status=%s\\n' \"$?\"\nif (read -r ignored < \"{login}\") 2>/dev/null; then echo shell=opened; else echo shell=blocked; fi\n"
        )).unwrap();
        fs::write(
            root.join("project/sudo.sh"),
            "sudo /usr/bin/true\nprintf 'sudo-status=%s\\n' \"$?\"\n",
        )
        .unwrap();
        fs::write(root.join("config/cortexkit/aft.jsonc"), json!({
            "sandbox":{"profile":{"head":"credentials", "worker":"credentials"}, "escape":"ask"},
            "indexes":{"trigram":false,"semantic":false,"callgraph":false},
        }).to_string()).unwrap();
        Self::attach(binary, approvals, fixture).await
    }

    async fn attach(
        binary: &Path,
        approvals: Option<Arc<Mutex<daemon::Approvals>>>,
        fixture: tempfile::TempDir,
    ) -> Self {
        let root = fixture.path();
        let listener =
            wire::write_raw_connection_file_with_version(&root.join("runtime"), "0.39.0").await;
        let (send_module, receive_module) = tokio::sync::oneshot::channel();
        let daemon = tokio::spawn(daemon::serve(listener, approvals, send_module));
        let mut process = Command::new(binary)
            .arg("--subc")
            .arg(root.join("runtime/subc-connection.json"))
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CACHE_HOME", root.join("data/cache"))
            .env("TMPDIR", root.join("tmp"))
            .env(
                "PATH",
                std::env::join_paths([root.join("bin"), "/usr/bin".into(), "/bin".into()]).unwrap(),
            )
            .env("AFT_STORAGE_DIR", root.join("data/aft"))
            .env("SUBC_MODULE_ID", "aft")
            .env("SUBC_LAUNCH_NONCE", "program-door-fixture")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(root.join("aft.stderr")).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let (mut stream, hello) =
            match tokio::time::timeout(Duration::from_secs(90), receive_module).await {
                Ok(Ok(slot)) => slot,
                failed => {
                    let _ = process.kill();
                    let _ = process.wait();
                    panic!(
                        "AFT module did not attach: {failed:?}\n{}",
                        fs::read_to_string(root.join("aft.stderr")).unwrap_or_default()
                    );
                }
            };
        daemon::reply(
            &mut stream,
            &hello,
            FrameType::HelloAck,
            json!(aft_subc::testing::supported_service_ack()),
        )
        .await;
        aft_subc::testing::finish_service_startup(&mut stream, &hello).await;
        let mut module = Self {
            process,
            daemon,
            stream,
            fixture,
        };
        module
            .bind(
                HEAD,
                "door-head-session",
                "classic",
                scope("head", "door-head"),
            )
            .await;
        module
            .bind(WORKER, "door-worker-session", "classic", worker_scope())
            .await;
        module
            .bind(RUN, "door-run-session", "codemode", run_scope())
            .await;
        module
    }

    async fn bind(&mut self, channel: u16, session: &str, mode: &str, mut stamp: Value) {
        stamp["workdir"] = json!(self.fixture.path().join("project"));
        self.send(
            0,
            0,
            u64::from(channel),
            json!({
                "op":"route.bind", "route_channel":channel, "epoch":1,
                "target":{"kind":"tool_provider","module_id":"aft"},
                "identity":{"harness":"runner", "session":session},
                "principal":{"kind":"direct"}, "scope":stamp, "call_mode":mode,
            }),
        )
        .await;
        let frame = self.result(0, u64::from(channel)).await;
        assert_eq!(
            frame.header.ty,
            FrameType::Response,
            "{}",
            wire::frame_body(&frame)
        );
    }

    async fn send(&mut self, channel: u16, epoch: u32, corr: u64, body: Value) {
        wire::send_frame(
            &mut self.stream,
            Frame::build(
                FrameType::Request,
                wire::control_flags(),
                channel,
                epoch,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
        )
        .await;
    }

    async fn bash(&mut self, channel: u16, corr: u64, command: &str) -> String {
        self.send(channel, 1, corr, json!({"name":"bash", "preset":if channel == WORKER {"worker"} else {"head"},
            "arguments":{"command":command, "description":"Check the fixture program", "timeout":8000},
        })).await;
        let reply = self.result(channel, corr).await;
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            wire::frame_body(&reply)
        );
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        body["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn result(&mut self, channel: u16, corr: u64) -> Frame {
        loop {
            let request =
                wire::read_any_frame_timeout(&mut self.stream, "program door fixture").await;
            if request.header.ty == FrameType::Request && request.header.channel == 0 {
                let (ty, response) = if let Ok(ModuleControlRequestFromModule::ScopeDescribe {
                    scope_ref,
                    ..
                }) = serde_json::from_slice(&request.body)
                {
                    let stamp = match scope_ref.as_str() {
                        "door-run" => run_scope(),
                        "door-head" => scope("head", "door-head"),
                        "door-held-head" => scope("head", "door-held-head"),
                        "door-worker" => worker_scope(),
                        other => panic!("unexpected described scope: {other}"),
                    };
                    (
                        FrameType::Response,
                        json!(ModuleControlResponseToModule::ScopeDescribe {
                            status: ScopeStatus::Live,
                            scope_epoch: Some(1),
                            daemon_incarnation: "program-door-fixture".into(),
                            owner_synced: true,
                            owner_configured: true,
                            scope: Some(serde_json::from_value(stamp).unwrap()),
                        }),
                    )
                } else {
                    (
                        FrameType::Error,
                        json!({"code":"unknown_op", "message":"fixture does not serve this request"}),
                    )
                };
                daemon::reply(&mut self.stream, &request, ty, response).await;
            } else if request.header.channel == channel
                && request.header.corr == corr
                && matches!(request.header.ty, FrameType::Response | FrameType::Error)
            {
                return request;
            }
        }
    }

    async fn stop(&mut self) {
        wire::send_connection_goodbye(&mut self.stream).await;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(result) = self.process.try_wait().unwrap() {
                    assert!(result.success(), "{result}");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("AFT module stops after Goodbye");
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(-(self.process.id() as i32), libc::SIGKILL) };
            let _ = self.process.wait();
        }
        self.daemon.abort();
        if std::thread::panicking() {
            eprintln!(
                "AFT module stderr:\n{}",
                fs::read_to_string(self.fixture.path().join("aft.stderr")).unwrap_or_default()
            );
        }
    }
}
