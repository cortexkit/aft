use super::*;
#[cfg(unix)]
use crate::local_secret::{caller::ProcessIdentity, refusal::Program};
use rustls::pki_types::pem::PemObject;
use std::io::{BufRead, Read, Write};
use std::process::{Child, Command, Stdio};

const FIXTURE: &str = "secret_proxy::local_tests::local_proxy_client_fixture";

fn assert_peer_refusal(proxy: &SecretProxy, previous_count: usize) {
    // Peer admission can drop the socket before its task logs the refusal.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while proxy.state.test_refusals.lock().len() == previous_count
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    let refusals = proxy.state.test_refusals.lock();
    assert_eq!(refusals.len(), previous_count + 1, "{refusals:?}");
    assert!(refusals[previous_count].contains("reason=connect_caller_unverified "));
}

fn config() -> ProxyConfig {
    let scope = crate::secret::SecretScope::from_stamp(
        &serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "owner_authorized":true,"kind":"head","ref":"local-proxy","scope_epoch":1
        }))
        .unwrap(),
    );
    ProxyConfig {
        vault: Arc::new(crate::secret::UnavailableVault),
        authorization_scope: scope.clone(),
        lifetime_scope: scope,
        scanned_labels: Vec::new(),
        consent_context: None,
        forbidden_loopback_ports: Vec::new(),
        test_https_port: None,
        approval_clock: None,
        origin: "local-proxy-test".into(),
    }
}

struct Client(Child, std::io::BufReader<std::process::ChildStdout>);
impl Client {
    fn new() -> Self {
        let mut command = Command::new(
            crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image().path(),
        );
        command
            .args(["--exact", FIXTURE, "--nocapture", "--test-threads=1"])
            .env("AFT_LOCAL_PROXY_CLIENT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
        }
        let child = command.spawn().unwrap();
        Self::from_child(child)
    }
    fn from_child(mut child: Child) -> Self {
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        Self(child, stdout)
    }
    fn ready(&mut self) {
        assert_eq!(self.line("S19_READY"), "S19_READY");
    }
    fn line(&mut self, prefix: &str) -> String {
        loop {
            let mut line = String::new();
            assert!(
                self.1.read_line(&mut line).unwrap() > 0,
                "fixture exited before {prefix}"
            );
            if let Some(index) = line.find(prefix) {
                return line[index..].trim().to_owned();
            }
        }
    }
    fn request(
        &mut self,
        proxy: &SecretProxy,
        port: u16,
        bundle: &std::path::Path,
        dropped: bool,
    ) -> String {
        self.request_to(proxy, port, "localhost", bundle, dropped, 0)
    }
    fn request_to(
        &mut self,
        proxy: &SecretProxy,
        port: u16,
        host: &str,
        bundle: &std::path::Path,
        dropped: bool,
        shared: u8,
    ) -> String {
        #[cfg(unix)]
        let admission = (shared == 1).then(|| {
            // TCP connect can finish before the fixture forks its socket-sharing
            // child. Hold admission until that child reports ready so this case
            // tests an already-shared socket, rather than late sharing.
            let gate = Arc::new(tokio::sync::Notify::new());
            *proxy.state.test_accept_gate.lock() = Some(gate.clone());
            gate
        });
        let input = serde_json::json!({"proxy":proxy.address().to_string(),"auth":String::from_utf8(proxy.state.expected_auth.to_vec()).unwrap(),"port":port,"host":host,"bundle":bundle,"dropped":dropped,"shared":shared == 1,"late_shared":shared == 2});
        writeln!(self.0.stdin.as_mut().unwrap(), "{input}").unwrap();
        #[cfg(unix)]
        if let Some(gate) = admission {
            assert_eq!(self.line("S19_SHARED"), "S19_SHARED");
            gate.notify_one();
        }
        self.line("S19_RESULT=")
    }
}

#[cfg(unix)]
struct SharedSocketChild(libc::pid_t);
#[cfg(unix)]
impl SharedSocketChild {
    fn fork() -> Self {
        let mut ready = [0; 2];
        assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0);
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // Only async-signal-safe calls run after fork in this test process.
            unsafe {
                libc::write(ready[1], b"x".as_ptr().cast(), 1);
                libc::pause();
                libc::_exit(0);
            }
        }
        let mut byte = 0u8;
        assert_eq!(
            unsafe { libc::read(ready[0], (&mut byte as *mut u8).cast(), 1) },
            1
        );
        unsafe {
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        Self(pid)
    }
}
#[cfg(unix)]
impl Drop for SharedSocketChild {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn local_proxy_client_fixture() {
    if std::env::var_os("AFT_LOCAL_PROXY_CLIENT").is_none() {
        return;
    }
    println!("S19_READY");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    let input: serde_json::Value = serde_json::from_str(&line).unwrap();
    let mut socket = std::net::TcpStream::connect(input["proxy"].as_str().unwrap()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    #[cfg(unix)]
    let _shared = (input["shared"] == true).then(SharedSocketChild::fork);
    #[cfg(unix)]
    if _shared.is_some() {
        println!("S19_SHARED");
    }
    let host = input["host"].as_str().unwrap_or("localhost");
    let request = format!(
        "CONNECT {host}:{} HTTP/1.1\r\nHost: {host}:{}\r\nProxy-Authorization: {}\r\n\r\n",
        input["port"],
        input["port"],
        input["auth"].as_str().unwrap()
    );
    let written = socket.write_all(request.as_bytes());
    if input["dropped"] == true {
        let mut bytes = [0; 1];
        let dropped = written.is_err()
            || match socket.read(&mut bytes) {
                Ok(0) => true,
                Err(error) => matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ),
                _ => false,
            };
        assert!(
            dropped,
            "denied peer was not dropped at accept (shared={})",
            input["shared"]
        );
        println!("S19_RESULT=dropped");
        #[cfg(unix)]
        drop(_shared);
        line.clear();
        let _ = std::io::stdin().read_line(&mut line);
        return;
    }
    written.unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    assert!(header.starts_with(b"HTTP/1.1 200"), "{header:?}");
    let pem = std::fs::read(input["bundle"].as_str().unwrap()).unwrap();
    assert!(!String::from_utf8_lossy(&pem).contains("PRIVATE KEY"));
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls::pki_types::CertificateDer::pem_slice_iter(&pem) {
        roots.add(certificate.unwrap()).unwrap();
    }
    aft_base::platform_tls::install_default_provider();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let session =
        rustls::ClientConnection::new(Arc::new(tls), "localhost".try_into().unwrap()).unwrap();
    let mut tls = rustls::StreamOwned::new(session, socket);
    #[cfg(unix)]
    let late_shared = (input["late_shared"] == true).then(SharedSocketChild::fork);
    let sent = write!(
        tls,
        "GET /public HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
        input["port"]
    )
    .and_then(|_| tls.flush());
    if input["late_shared"] != true {
        sent.unwrap();
    }
    let mut response = Vec::new();
    let received = tls.read_to_end(&mut response);
    if input["late_shared"] == true {
        assert!(
            !received.as_ref().is_err_and(|error| matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )),
            "a refused request left the connection open"
        );
        assert!(
            response.is_empty(),
            "a shared socket received an HTTP response: {response:?}"
        );
        #[cfg(unix)]
        drop(late_shared);
        println!("S19_RESULT=request-dropped");
        line.clear();
        let _ = std::io::stdin().read_line(&mut line);
        return;
    }
    assert!(
        response.windows(6).any(|window| window == b"public"),
        "{response:?}"
    );
    let peer = tls.conn.peer_certificates().unwrap()[0].as_ref();
    println!(
        "S19_RESULT={}",
        base64::engine::general_purpose::STANDARD.encode(peer)
    );
    // Keep the process live so CONNECT's recorded identity can be rechecked.
    line.clear();
    let _ = std::io::stdin().read_line(&mut line);
}

/// What CortexKit's service does to AFT before it starts: other programs of the
/// same user can query, wait for and end this process, and nothing else. An
/// administrator's debug privilege would pass over that, so it goes as well.
#[cfg(windows)]
fn close_this_process_to_its_own_user() {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree, LUID},
        Security::{
            AdjustTokenPrivileges,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            LookupPrivilegeValueW, SetKernelObjectSecurity, DACL_SECURITY_INFORMATION,
            LUID_AND_ATTRIBUTES, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_ADJUST_PRIVILEGES,
            TOKEN_PRIVILEGES,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE | PROCESS_TERMINATE.
    let rules: Vec<u16> = "D:P(A;;0x101001;;;OW)(A;;0x101001;;;WD)\0"
        .encode_utf16()
        .collect();
    let mut descriptor = std::ptr::null_mut();
    let mut token = std::ptr::null_mut();
    unsafe {
        assert_ne!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            ),
            0
        );
        assert_ne!(
            SetKernelObjectSecurity(
                GetCurrentProcess(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            ),
            0
        );
        LocalFree(descriptor);
        assert_ne!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token),
            0
        );
        // Only this one: without the right to pass through folders, which every
        // Windows program has, the test couldn't even open its own image.
        let debug: Vec<u16> = "SeDebugPrivilege\0".encode_utf16().collect();
        let mut luid = LUID::default();
        assert_ne!(
            LookupPrivilegeValueW(std::ptr::null(), debug.as_ptr(), &mut luid),
            0
        );
        let off = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: 0,
            }],
        };
        assert_ne!(
            AdjustTokenPrivileges(
                token,
                0,
                &off,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            0
        );
        CloseHandle(token);
    }
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener
        .try_clone()
        .expect_err("a process closed like AFT's can't copy a socket");
}

#[test]
fn local_proxy_public_forwarding_and_peer_fences() {
    const TEST: &str = "secret_proxy::local_tests::local_proxy_public_forwarding_and_peer_fences";
    if std::env::var_os("AFT_LOCAL_PROXY_ISOLATED").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env("AFT_LOCAL_PROXY_ISOLATED", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
            "{output:?}"
        );
        return;
    }
    #[cfg(windows)]
    close_this_process_to_its_own_user();
    aft_base::platform_tls::install_default_provider();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let scratch = tempfile::tempdir().unwrap();
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let key = KeyPair::generate().unwrap();
    let root = params.self_signed(&key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&leaf_key, &root, &key)
        .unwrap();
    let real_leaf = base64::engine::general_purpose::STANDARD.encode(leaf.der());
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        )
        .unwrap();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener = TcpListener::from_std(listener).unwrap();
    let server = runtime.spawn(async move {
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut tls = acceptor.accept(socket).await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    tls.read_exact(&mut byte).await.unwrap();
                    request.push(byte[0]);
                }
                assert!(!String::from_utf8_lossy(&request)
                    .to_ascii_lowercase()
                    .contains("authorization:"));
                tls.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\npublic",
                )
                .await
                .unwrap();
                tls.shutdown().await.unwrap();
            });
        }
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root.der().clone()).unwrap();
    let upstream = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    for (intercepted, verified, shared) in [
        (true, true, 0),
        (false, true, 0),
        (true, false, 0),
        (true, true, 1),
        (true, true, 2),
    ] {
        #[cfg(windows)]
        if shared != 0 {
            continue;
        }
        let mut cfg = config();
        cfg.test_https_port = intercepted.then_some(port);
        let trusted =
            verified.then(crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image);
        let mut proxy =
            SecretProxy::start_mode(cfg, upstream.clone(), Some(LocalDelivery::new(trusted)))
                .unwrap();
        proxy.state.test_upstream.lock().insert(
            "localhost".into(),
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        );
        let mut client = Client::new();
        #[cfg(windows)]
        let job = Arc::new(crate::local_secret::windows_job::WindowsJob::new().unwrap());
        #[cfg(windows)]
        job.assign_and_resume(&mut client.0).unwrap();
        client.ready();
        #[cfg(unix)]
        proxy.arm_command(client.0.id()).unwrap();
        #[cfg(windows)]
        proxy.arm_job(client.0.id(), job).unwrap();
        assert!(proxy.state.generation_valid());
        let bundle = scratch.path().join(format!("bundle-{intercepted}.pem"));
        // The test client needs both the upstream's root for tunneled TLS and
        // the proxy root for intercepted TLS. The shell assembles the real bundle.
        std::fs::write(&bundle, format!("{}\n{}", root.pem(), proxy.ca_pem())).unwrap();
        let denied = shared != 0;
        let response = client.request_to(
            &proxy,
            port,
            "localhost",
            &bundle,
            denied && shared != 2,
            shared,
        );
        if !denied {
            let encoded = response
                .strip_prefix("S19_RESULT=")
                .expect("allowed peer must return its TLS certificate");
            let certificate = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("allowed peer was dropped instead of receiving TLS");
            rustls::RootCertStore::empty()
                .add(rustls::pki_types::CertificateDer::from(certificate))
                .expect("allowed response is not a certificate");
            if intercepted {
                assert_ne!(response, format!("S19_RESULT={real_leaf}"));
            } else {
                assert_eq!(response, format!("S19_RESULT={real_leaf}"));
            }
        } else {
            assert_eq!(
                response,
                if shared == 2 {
                    "S19_RESULT=request-dropped"
                } else {
                    "S19_RESULT=dropped"
                },
                "shared-socket peers must be closed without a body"
            );
            assert_peer_refusal(&proxy, 0);
        }
        #[cfg(unix)]
        if !denied && verified {
            let peers = proxy.state.test_git_peers.lock();
            assert_eq!(peers.len(), 1);
            let peer = &peers[0];
            assert_eq!(
                peer.caller.identity(),
                ProcessIdentity::of_pid(client.0.id(), Program::Git).unwrap()
            );
            assert!(peer.argv.iter().any(|arg| arg == FIXTURE));
            assert_eq!(peer.workdir, std::env::current_dir().unwrap());
            peer.close();
            assert!(
                !proxy.state.local.as_ref().unwrap().recheck(peer),
                "a closed TLS connection must not authorize another request"
            );
        }
        if !denied {
            assert!(proxy.state.test_refusals.lock().is_empty());
        }
        // A peer from another session/Job is dropped before parsing CONNECT,
        // without answering the peer or adding anything to the agent's bash
        // result. The operator still needs a diagnostic for the refused admission.
        let before_outsider = proxy.state.test_refusals.lock().len();
        let mut outsider = Client::new();
        #[cfg(windows)]
        {
            let other_job = crate::local_secret::windows_job::WindowsJob::new().unwrap();
            other_job.assign_and_resume(&mut outsider.0).unwrap();
        }
        outsider.ready();
        assert_eq!(
            outsider.request(&proxy, port, &bundle, true),
            "S19_RESULT=dropped"
        );
        if !denied {
            assert!(proxy.approval_status().is_empty());
        }
        assert_peer_refusal(&proxy, before_outsider);
        proxy.stop();
    }
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 2);
    for path in std::fs::read_dir(scratch.path()).unwrap() {
        let bytes = std::fs::read(path.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("PRIVATE KEY"));
    }
    server.abort();
}

#[test]
fn local_proxy_masks_basic_payload_for_the_largest_token_and_rejects_one_more_byte() {
    let proxy = SecretProxy::start_local(config(), LocalDelivery::new(None)).unwrap();
    assert!(proxy.state.install("git", &vec![b'x'; 4097]).is_err());

    for (username, encoded_len) in [(b"git".as_slice(), 5468), (&[b'a'; 128], 5636)] {
        let token = vec![b'x'; 4096];
        let credential = crate::local_secret::custody::Credential {
            username: Zeroizing::new(username.to_vec()),
            password: crate::secret::vault::Material::new(token.clone()),
        };
        let header = crate::local_secret::git_proxy::basic(&credential);
        let payload = &header[6..];
        assert_eq!(payload.len(), encoded_len);
        let mut live_scrubber = proxy.state.scrubber().unwrap();
        proxy.state.install("git", &token).unwrap();
        proxy
            .state
            .install_basic_payload("git", payload)
            .expect("Basic payload must be maskable");
        proxy.state.refresh(&mut live_scrubber).unwrap();
        let mut output = live_scrubber.push(&header[..2000]);
        output.extend(live_scrubber.push(&header[2000..]));
        output.extend(live_scrubber.finish());
        assert_eq!(output, b"Basic {{ck-secret:git}}");
    }
    assert!(proxy
        .state
        .install_basic_payload("git", &vec![b'x'; 5637])
        .is_err());
}

#[test]
fn only_windows_guards_the_other_ports_of_gits_proxy() {
    assert_eq!(LocalDelivery::new(None).guards_other_ports, cfg!(windows));
}

#[test]
fn local_proxy_mode_does_not_relax_placeholder_rules() {
    let mut cfg = config();
    assert!(matches!(
        SecretProxy::start(cfg),
        Err(ProxyError::InvalidRules | ProxyError::UnsupportedPlatform)
    ));
    cfg = config();
    cfg.scanned_labels.push("placeholder".into());
    assert!(matches!(
        SecretProxy::start_local(cfg, LocalDelivery::new(None)),
        Err(ProxyError::InvalidRules)
    ));
}

#[test]
fn local_proxy_refuses_loopback_link_local_and_mapped_authorities_without_a_body() {
    for host in [
        "localhost",
        "127.0.0.1",
        "169.254.169.254",
        "[::1]",
        "[fe80::1]",
        "[::ffff:127.0.0.1]",
        "[::ffff:169.254.1.2]",
    ] {
        let mut proxy = SecretProxy::start_local(
            config(),
            LocalDelivery::new(Some(
                crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image(),
            )),
        )
        .unwrap();
        let mut client = Client::new();
        #[cfg(windows)]
        let job = Arc::new(crate::local_secret::windows_job::WindowsJob::new().unwrap());
        #[cfg(windows)]
        job.assign_and_resume(&mut client.0).unwrap();
        client.ready();
        #[cfg(unix)]
        proxy.arm_command(client.0.id()).unwrap();
        #[cfg(windows)]
        proxy.arm_job(client.0.id(), job).unwrap();
        assert_eq!(
            client.request_to(
                &proxy,
                443,
                host,
                std::path::Path::new("must-not-be-read"),
                true,
                0
            ),
            "S19_RESULT=dropped",
            "{host}"
        );
        proxy.stop();
    }
    for address in [
        "127.0.0.1",
        "0.0.0.0",
        "169.254.1.1",
        "::1",
        "fe80::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(!local_target_allowed(address.parse().unwrap()), "{address}");
    }
    assert!(local_target_allowed("192.0.2.1".parse().unwrap()));
}
