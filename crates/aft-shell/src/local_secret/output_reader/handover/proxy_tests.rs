use super::*;
use aft_net::secret::vault::fake::{granted, FakeVault};
use aft_net::secret_proxy::tests::{scope, Server, K1};
use aft_net::secret_proxy::{Continuity, DispatchJournal, DispatchUse, ProxyConfig, SecretProxy};
use secret_rules::location::{LabelRule, Location};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;

#[derive(Default)]
struct Journal(Mutex<Vec<DispatchUse>>);

impl DispatchJournal for Journal {
    fn record(&self, dispatch: DispatchUse) -> io::Result<()> {
        let mut records = self.0.lock().unwrap();
        if !records
            .iter()
            .any(|entry| entry.same_credential_at_server(&dispatch))
        {
            records.push(dispatch);
        }
        Ok(())
    }

    fn disable(&self) -> io::Result<()> {
        unreachable!("saved keys always have a selector")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_reader_handover_keeps_periodic_https_requests_working_across_two_restarts() {
    let server = Server::new("plain").await;
    let vault = Arc::new(FakeVault::new());
    vault.set_answer(
        "test",
        granted(LabelRule {
            label: "test".into(),
            host: "localhost".into(),
            port: 443,
            path_prefix: "/approved".into(),
            location: Location::Bearer,
        }),
    );
    vault.set_material("test", vec![K1.to_vec()]);
    let config = || {
        ProxyConfig::new(
            vault.clone(),
            scope("head"),
            scope("run"),
            vec!["test".to_owned()],
            None,
            Some(server.address.port()),
            "handover-proxy-test".into(),
        )
    };
    let journal = Arc::new(Journal::default());
    let mut proxy = SecretProxy::start_for_test(config(), server.client_tls.clone()).unwrap();
    proxy
        .set_continuity(Continuity::new(journal.clone(), Vec::new()))
        .unwrap();
    let dir = tempfile::Builder::new()
        .prefix("aft-ho-")
        .tempdir_in(crate::local_secret::helper::socket_parent())
        .unwrap();
    let path = |name| dir.path().join(name);
    let lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(path("lock"))
        .unwrap();
    let mut started = super::super::spawn(
        [
            File::create(path("out")).unwrap(),
            File::create(path("err")).unwrap(),
        ],
        lock,
    )
    .unwrap();
    let socket = path("proxy.sock");
    let cookie = [17; 32];
    let Some(reader) = super::super::peer_birth_for_test(started.child.id()) else {
        let _ = started.child.kill();
        let _ = started.child.wait();
        return;
    };
    std::fs::write(path("ca.pem"), proxy.ca_pem()).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            r#"
        read ready || exit 1
        for n in 1 2 3 4 5 6 7 8 9 10 11 12; do
            if /usr/bin/curl -fSs --proxy "$1" --noproxy '' --cacert "$2" --max-time 4 \
                 -H 'Authorization: Bearer {{ck-secret:test}}' "$3"; then
                printf '\nREQUEST-OK\n'
            else
                printf '\nREQUEST-FAILED\n'
            fi
            sleep .2
        done
    "#,
            "proxy-test",
            &proxy.proxy_url(),
            path("ca.pem").to_str().unwrap(),
            &format!("https://localhost:{}/approved", server.address.port()),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(started.writers[0].try_clone().unwrap())
        .stderr(started.writers[1].try_clone().unwrap());
    // SAFETY: setsid is async-signal-safe and creates the proxy caller's session.
    unsafe {
        command.pre_exec(|| {
            (libc::setsid() >= 0)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        });
    }
    let mut client = command.spawn().unwrap();
    // The command builder still owns copies of both pipe writers after spawn.
    drop(command);
    let leader = ProcessIdentity::from_peer_pid(client.id()).unwrap();
    proxy.arm_command(client.id()).unwrap();
    let (listener, bytes) = proxy.export_setup().unwrap();
    let mut lease = started
        .control
        .install_handover(Bootstrap {
            socket: &socket,
            cookie: &cookie,
            leader,
            agent_directory: None,
            material: Material {
                bytes,
                descriptors: vec![listener.into()],
            },
        })
        .unwrap();
    client.stdin.take().unwrap().write_all(b"go\n").unwrap();
    for wanted in [2, 6] {
        let deadline = Instant::now() + Duration::from_secs(8);
        while server.seen.lock().len() < wanted {
            assert!(
                Instant::now() < deadline,
                "periodic client did not reach the upstream"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        proxy.stop();
        drop(lease);
        // Give the command time to start a connection with no accepting AFT.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (mut material, replacement) = take(&socket, &cookie, reader).unwrap();
        let prior = journal.0.lock().unwrap().clone();
        assert_eq!(prior.len(), 1);
        proxy = SecretProxy::restore_setup_for_test(
            config(),
            None,
            leader,
            material.descriptors.pop().unwrap().into(),
            &material.bytes,
            Continuity::new(journal.clone(), prior),
            server.client_tls.clone(),
        )
        .unwrap();
        lease = replacement;
    }
    assert!(wait_for_exit(&mut client, Duration::from_secs(60)).success());
    drop((proxy, lease, started.control, started.writers));
    let mut child = started.child;
    assert!(wait_for_exit(&mut child, Duration::from_secs(5)).success());
    let output = std::fs::read_to_string(path("out")).unwrap();
    assert!(!output.contains(std::str::from_utf8(K1).unwrap()));
    let ok = output.matches("REQUEST-OK").count();
    let failed = output.matches("REQUEST-FAILED").count();
    assert_eq!(ok + failed, 12, "{output}");
    assert!(failed <= 2, "{output}");
}

fn wait_for_exit(child: &mut std::process::Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "handover fixture child {} did not exit within {limit:?}",
                child.id()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
