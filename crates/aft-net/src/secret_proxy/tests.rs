use super::*;
use rustls::pki_types::pem::PemObject as _;
use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use std::process::Child;
use std::process::ChildStdin;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::AtomicUsize;

use hyper::header::HeaderValue;

use secret_rules::location::Location;
use serde_json::json;
use serde_json::Value;

use crate::secret::vault::AuditError;
use crate::secret::vault::Material;
use crate::secret::vault::UseAnswer;
use crate::secret::ApiKeyTarget;
use crate::secret::ReleasedApiKey;
use secret_rules::location::LabelRule;

pub const K1: &[u8] = b"test-key-12345678";
const K2: &[u8] = b"rotated-key-987654321";
pub const MARKER: &str = "{{ck-secret:test}}";
const SPECIAL: &[u8] = b"alpha&percent%quote\"slash\\\r\nkey";

struct Vault {
    rules: Mutex<HashMap<String, LabelRule>>,
    calls: AtomicUsize,
    denied: AtomicBool,
    rotate: AtomicBool,
    refused_label: Mutex<Option<String>>,
    not_found: Mutex<Option<crate::secret::NotFoundReason>>,
    port_targets: Mutex<Result<crate::secret::PortTargets, crate::secret::VaultFault>>,
    port_asks: Mutex<Vec<Vec<String>>>,
    special: AtomicBool,
    audits: Mutex<Vec<secret_rules::audit::AuditRecordV1>>,
    block_material: AtomicBool,
    material_entered: tokio::sync::Notify,
    material_released: std::sync::Mutex<bool>,
    release_material: std::sync::Condvar,
}

impl Vault {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            rules: Mutex::default(),
            calls: AtomicUsize::new(0),
            denied: AtomicBool::new(false),
            rotate: AtomicBool::new(false),
            refused_label: Mutex::new(None),
            not_found: Mutex::new(None),
            port_targets: Mutex::new(Ok(Default::default())),
            port_asks: Mutex::default(),
            special: AtomicBool::new(false),
            audits: Mutex::new(Vec::new()),
            block_material: AtomicBool::new(false),
            material_entered: tokio::sync::Notify::new(),
            material_released: std::sync::Mutex::new(false),
            release_material: std::sync::Condvar::new(),
        })
    }
}

impl SecretVault for Vault {
    fn use_secret(&self, scope: &SecretScope, label: &str, target: &ApiKeyTarget) -> UseAnswer {
        assert_eq!(scope.reference(), "head");
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        let Some(rule) = self.rules.lock().get(label).cloned() else {
            return UseAnswer::NotFound(*self.not_found.lock());
        };
        if rule.host != target.host
            || Some(rule.port) != target.port
            || !(target.path == rule.path_prefix
                || target.path.starts_with(&format!("{}/", rule.path_prefix)))
        {
            return UseAnswer::NotFound(*self.not_found.lock());
        }
        let location = crate::secret::vault::fake::location_text(&rule.location);
        if self.block_material.load(Ordering::Acquire) {
            self.material_entered.notify_one();
            let mut released = self.material_released.lock().unwrap();
            while !*released {
                released = self.release_material.wait(released).unwrap();
            }
        }
        if self.denied.load(Ordering::SeqCst) || self.refused_label.lock().as_deref() == Some(label)
        {
            return UseAnswer::Unavailable;
        }
        if self.special.load(Ordering::SeqCst) {
            return UseAnswer::Released(ReleasedApiKey::new(
                location,
                Material::new(SPECIAL.to_vec()),
            ));
        }
        UseAnswer::Released(ReleasedApiKey::new(
            location,
            Material::new(
                if self.rotate.load(Ordering::SeqCst) && count > 0 {
                    K2
                } else {
                    K1
                }
                .to_vec(),
            ),
        ))
    }
    fn port_targets(
        &self,
        scope: &SecretScope,
        names: &[String],
    ) -> Result<crate::secret::PortTargets, crate::secret::VaultFault> {
        assert_eq!(scope.reference(), "head");
        self.port_asks.lock().push(names.to_vec());
        // Long enough for tunnels that open at the same time to overlap.
        std::thread::sleep(Duration::from_millis(50));
        self.port_targets.lock().clone()
    }
    fn audit(&self, record: &secret_rules::audit::AuditRecordV1) -> Result<(), AuditError> {
        self.audits.lock().push(record.clone());
        Ok(())
    }
}

pub fn scope(reference: &str) -> SecretScope {
    SecretScope::from_stamp(
        &serde_json::from_value(json!({
            "owner": {"kind":"reserved", "module_id":"prefrontal"},
        "owner_authorized":true, "kind":if reference == "run" {"ephemeral"} else {"head"}, "ref":reference, "scope_epoch":1
        }))
        .unwrap(),
    )
}

fn config(vault: Arc<Vault>, port: u16, locations: &[(&str, Location)]) -> ProxyConfig {
    *vault.rules.lock() = locations
        .iter()
        .map(|(label, location)| {
            (
                (*label).to_owned(),
                LabelRule {
                    label: (*label).to_owned(),
                    host: "localhost".into(),
                    port: 443,
                    path_prefix: "/approved".into(),
                    location: location.clone(),
                },
            )
        })
        .collect();
    ProxyConfig {
        vault,
        authorization_scope: scope("head"),
        lifetime_scope: scope("run"),
        scanned_labels: locations.iter().map(|(l, _)| (*l).to_owned()).collect(),
        consent_context: None,
        forbidden_loopback_ports: Vec::new(),
        test_https_port: Some(port),
        approval_clock: None,
        origin: "test-task".into(),
    }
}

pub struct Server {
    pub address: SocketAddr,
    root_pem: String,
    pub client_tls: rustls::ClientConfig,
    pub seen: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
    handshake_seen: Arc<tokio::sync::Notify>,
    tls_release: Arc<tokio::sync::Notify>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub fn root_pem(&self) -> &str {
        &self.root_pem
    }
}

pub type TestUpstream = Arc<
    dyn Fn(
            Request<Incoming>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response<Body>> + Send>>
        + Send
        + Sync,
>;

impl Server {
    pub async fn new(mode: &'static str) -> Self {
        Self::with_upstream(mode, None).await
    }

    pub async fn with_upstream(mode: &'static str, upstream: Option<TestUpstream>) -> Self {
        aft_base::platform_tls::install_default_provider();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca_key = KeyPair::generate().unwrap();
        let ca = params.self_signed(&ca_key).unwrap();
        let names = if mode == "wrong-name" {
            vec!["wrong.invalid".into()]
        } else {
            vec![
                "localhost".into(),
                "127.0.0.1".into(),
                "::1".into(),
                "other.test".into(),
                "api.hetzner.cloud".into(),
                "nas.home.example".into(),
                "192.0.2.10".into(),
                "2001:db8::1".into(),
            ]
        };
        let mut params = CertificateParams::new(names).unwrap();
        if mode == "expired" {
            params.not_before = rcgen::date_time_ymd(2000, 1, 1);
            params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        }
        let key = KeyPair::generate().unwrap();
        let leaf = params.signed_by(&key, &ca, &ca_key).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let client_tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        tls.alpn_protocols = if mode.ends_with("-h1") {
            vec![b"http/1.1".to_vec()]
        } else {
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        };
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let listener = if mode == "ipv6-h1" {
            TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0))
                .await
                .unwrap()
        } else {
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
        };
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let overlap = Arc::new(tokio::sync::Barrier::new(if mode == "hold" {
            32
        } else {
            2
        }));
        let handshake_seen = Arc::new(tokio::sync::Notify::new());
        let tls_release = Arc::new(tokio::sync::Notify::new());
        let seen_tls = handshake_seen.clone();
        let release_tls = tls_release.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let recorded = recorded.clone();
                let overlap = overlap.clone();
                let seen_tls = seen_tls.clone();
                let release_tls = release_tls.clone();
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    if mode == "delay-h1" {
                        seen_tls.notify_one();
                        release_tls.notified().await;
                    }
                    let Ok(tls) = acceptor.accept(socket).await else {
                        return;
                    };
                    if mode == "raw-transfer-h1" {
                        let mut tls = tls;
                        let mut request = Vec::new();
                        while !request.ends_with(b"\r\n\r\n") {
                            let Ok(byte) = tls.read_u8().await else {
                                return;
                            };
                            request.push(byte);
                        }
                        recorded
                            .lock()
                            .push(json!({"raw":String::from_utf8_lossy(&request)}));
                        let mut encoder = async_compression::tokio::bufread::GzipEncoder::new(K1);
                        let mut gzip = Vec::new();
                        encoder.read_to_end(&mut gzip).await.unwrap();
                        let wire = [b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n".to_vec(),
                            format!("{:x}\r\n",gzip.len()).into_bytes(),gzip,b"\r\n0\r\n\r\n".to_vec()].concat();
                        let _ = tls.write_all(&wire).await;
                        let _ = tls.shutdown().await;
                        return;
                    }
                    let service = service_fn(move |mut request: Request<Incoming>| {
                        let recorded = recorded.clone();
                        let overlap = overlap.clone();
                        let upstream = upstream.clone();
                        async move {
                            if let Some(upstream) = upstream {
                                return Ok::<_, std::convert::Infallible>(upstream(request).await);
                            }
                            let upgrade = if mode.starts_with("ws") {
                                Some(hyper::upgrade::on(&mut request))
                            } else {
                                None
                            };
                            let (parts, incoming) = request.into_parts();
                            let data = incoming.collect().await.unwrap().to_bytes();
                            let fields: HashMap<_, _> = parts
                                .headers
                                .iter()
                                .map(|(k, v)| {
                                    (
                                        k.to_string(),
                                        String::from_utf8_lossy(v.as_bytes()).to_string(),
                                    )
                                })
                                .collect();
                            let mut received =
                                json!({"target":parts.uri.to_string(),"headers":fields});
                            if mode == "binary-request" {
                                received["body_base64"] =
                                    json!(base64::engine::general_purpose::STANDARD.encode(&data));
                            } else {
                                received["body"] = json!(String::from_utf8_lossy(&data));
                            }
                            recorded.lock().push(received);
                            if mode == "no-content" || mode == "binary-request" {
                                let mut response = Response::new(full(Bytes::new()));
                                *response.status_mut() = StatusCode::NO_CONTENT;
                                response
                                    .headers_mut()
                                    .insert("x-echo", HeaderValue::from_bytes(K1).unwrap());
                                return Ok::<_, std::convert::Infallible>(response);
                            }
                            if mode.starts_with("git") {
                                let applied = parts.headers.contains_key("authorization");
                                let mut response = Response::new(full(Bytes::from(if applied {
                                    let header = parts.headers["authorization"].as_bytes();
                                    [K1, b"|", &header[6..]].concat()
                                } else {
                                    b"original challenge".to_vec()
                                })));
                                *response.status_mut() = if mode == "git-public" {
                                    StatusCode::OK
                                } else if !applied || mode == "git-reject401" {
                                    StatusCode::UNAUTHORIZED
                                } else if mode == "git-reject403" {
                                    StatusCode::FORBIDDEN
                                } else {
                                    StatusCode::OK
                                };
                                response.headers_mut().insert(
                                    "www-authenticate",
                                    HeaderValue::from_static("Basic realm=git"),
                                );
                                return Ok::<_, std::convert::Infallible>(response);
                            }
                            if mode == "redirect"
                                && parts
                                    .headers
                                    .get("host")
                                    .is_some_and(|v| v.as_bytes().starts_with(b"localhost:"))
                            {
                                let host = parts.headers["host"].to_str().unwrap();
                                let port = host.rsplit_once(':').unwrap().1;
                                let mut response = Response::new(full(Bytes::new()));
                                *response.status_mut() = StatusCode::FOUND;
                                response.headers_mut().insert(
                                    "location",
                                    HeaderValue::from_str(&format!(
                                        "https://other.test:{port}/approved"
                                    ))
                                    .unwrap(),
                                );
                                return Ok::<_, std::convert::Infallible>(response);
                            }
                            if let Some(upgrade) = upgrade {
                                let mut response = Response::new(full(Bytes::new()));
                                *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                                response
                                    .headers_mut()
                                    .insert("connection", HeaderValue::from_static("upgrade"));
                                response
                                    .headers_mut()
                                    .insert("upgrade", HeaderValue::from_static("websocket"));
                                response.headers_mut().insert(
                                    "sec-websocket-accept",
                                    HeaderValue::from_static("fixture"),
                                );
                                if mode == "ws-extension" {
                                    response.headers_mut().insert(
                                        "sec-websocket-extensions",
                                        HeaderValue::from_static("permessage-deflate"),
                                    );
                                }
                                tokio::spawn(async move {
                                    if let Ok(upgraded) = upgrade.await {
                                        let mut io = TokioIo::new(upgraded);
                                        let frames = if mode == "ws-encodings" {
                                            let payload = [
                                                b"prefix|".repeat(2000),
                                                representations(K1),
                                                b"|tail".to_vec(),
                                            ]
                                            .concat();
                                            let chunks = payload.chunks(7).collect::<Vec<_>>();
                                            let mut frames = Vec::new();
                                            for (index, chunk) in chunks.iter().enumerate() {
                                                frames.push(
                                                    (if index + 1 == chunks.len() {
                                                        0x80
                                                    } else {
                                                        0
                                                    }) | if index == 0 { 1 } else { 0 },
                                                );
                                                frames.push(chunk.len() as u8);
                                                frames.extend_from_slice(chunk);
                                            }
                                            frames
                                        } else if mode.starts_with("ws-rsv") {
                                            let bit = match mode {
                                                "ws-rsv2" => 0x20,
                                                "ws-rsv3" => 0x10,
                                                _ => 0x40,
                                            };
                                            [vec![0x81 | bit, K1.len() as u8], K1.to_vec()].concat()
                                        } else {
                                            [
                                                vec![0x01, 8],
                                                K1[..8].to_vec(),
                                                vec![0x80, (K1.len() - 8) as u8],
                                                K1[8..].to_vec(),
                                            ]
                                            .concat()
                                        };
                                        let _ = io.write_all(&frames).await;
                                        let _ = io.shutdown().await;
                                    }
                                });
                                return Ok::<_, std::convert::Infallible>(response);
                            }
                            if mode == "overlap" || mode == "hold" {
                                overlap.wait().await;
                            }
                            let mut payload = if mode.starts_with("echo-request") {
                                [
                                    parts.uri.to_string().as_bytes(),
                                    b"|",
                                    &data,
                                    b"|",
                                    parts
                                        .headers
                                        .get("authorization")
                                        .map(|v| v.as_bytes())
                                        .unwrap_or(b""),
                                ]
                                .concat()
                            } else {
                                representations(K1)
                            };
                            if mode == "overlap" {
                                payload.extend_from_slice(K2);
                            }
                            let payload = match mode {
                                "gzip" => {
                                    let mut encoder =
                                        async_compression::tokio::bufread::GzipEncoder::new(
                                            payload.as_slice(),
                                        );
                                    let mut out = Vec::new();
                                    encoder.read_to_end(&mut out).await.unwrap();
                                    out
                                }
                                "deflate" => {
                                    let mut encoder =
                                        async_compression::tokio::bufread::ZlibEncoder::new(
                                            payload.as_slice(),
                                        );
                                    let mut out = Vec::new();
                                    encoder.read_to_end(&mut out).await.unwrap();
                                    out
                                }
                                "br" => {
                                    let mut encoder =
                                        async_compression::tokio::bufread::BrotliEncoder::new(
                                            payload.as_slice(),
                                        );
                                    let mut out = Vec::new();
                                    encoder.read_to_end(&mut out).await.unwrap();
                                    out
                                }
                                _ => payload,
                            };
                            let mut trailers = hyper::HeaderMap::new();
                            trailers.insert("x-trailer", HeaderValue::from_bytes(K1).unwrap());
                            let mut frames: Vec<Result<_, std::io::Error>> = payload
                                .chunks(3)
                                .map(|chunk| {
                                    Ok(hyper::body::Frame::data(Bytes::copy_from_slice(chunk)))
                                })
                                .collect();
                            frames.push(Ok(hyper::body::Frame::trailers(trailers)));
                            let mut response = Response::new(
                                http_body_util::StreamBody::new(futures_util::stream::iter(frames))
                                    .boxed_unsync(),
                            );
                            response
                                .headers_mut()
                                .insert("x-echo", HeaderValue::from_bytes(K1).unwrap());
                            response
                                .headers_mut()
                                .insert("trailer", HeaderValue::from_static("x-trailer"));
                            if ["gzip", "deflate", "br", "unknown"].contains(&mode) {
                                response
                                    .headers_mut()
                                    .insert("content-encoding", HeaderValue::from_static(mode));
                            }
                            Ok::<_, std::convert::Infallible>(response)
                        }
                    });
                    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                        .serve_connection_with_upgrades(TokioIo::new(tls), service)
                        .await;
                });
            }
        });
        Self {
            address,
            root_pem: ca.pem(),
            client_tls,
            seen,
            task,
            handshake_seen,
            tls_release,
        }
    }
}

fn representations(key: &[u8]) -> Vec<u8> {
    let mut payload = key.to_vec();
    for offset in 0..3 {
        let mut data = vec![0x9a; offset];
        data.extend_from_slice(key);
        data.extend_from_slice(b"suffix");
        for alphabet in [
            &base64::engine::general_purpose::STANDARD,
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ] {
            payload.push(b'|');
            payload.extend_from_slice(alphabet.encode(&data).as_bytes());
        }
    }
    payload.push(b'|');
    payload.extend_from_slice(
        key.iter()
            .map(|b| format!("%{b:02x}"))
            .collect::<String>()
            .as_bytes(),
    );
    payload.push(b'|');
    payload.extend_from_slice(
        key.iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>()
            .as_bytes(),
    );
    payload.push(b'|');
    payload.extend_from_slice(
        key.iter()
            .map(|b| format!("\\u{b:04x}"))
            .collect::<String>()
            .as_bytes(),
    );
    payload
}

pub struct Client {
    pub process: Child,
    input: ChildStdin,
    output: std::io::BufReader<ChildStdout>,
}

impl Client {
    pub fn spawn(proxy: &SecretProxy, server: &Server) -> Self {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(
            crate::local_secret::trusted_binary::TrustedBinary::test_fixture_image().path(),
        );
        command
            .args([
                "--exact",
                "secret_proxy::tests::client_child",
                "--nocapture",
            ])
            .env("AFT_SECRET_PROXY_CHILD", "1")
            .env("AFT_PROXY", proxy.proxy_url().as_str())
            .env("AFT_PROXY_CA", proxy.ca_pem())
            .env("AFT_UPSTREAM_CA", &server.root_pem)
            .env(
                "AFT_UPSTREAM",
                format!("localhost:{}", server.address.port()),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut process = command.spawn().unwrap();
        Self {
            input: process.stdin.take().unwrap(),
            output: std::io::BufReader::new(process.stdout.take().unwrap()),
            process,
        }
    }

    pub fn command(&mut self, value: Value) -> Value {
        writeln!(self.input, "{value}").unwrap();
        self.input.flush().unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                self.output.read_line(&mut line).unwrap(),
                0,
                "client exited: {:?}",
                self.process.try_wait()
            );
            if let Some(value) = child_reply(&line) {
                return value;
            }
        }
    }

    pub fn connect(&mut self, h2: bool) {
        let reply = self.command(json!({"op":"connect","h2":h2}));
        assert_eq!(reply["ok"], true, "client connect reply: {reply}");
    }
    pub fn request(&mut self, path: &str, headers: Value, body: &str) -> Value {
        self.command(json!({"op":"request","path":path,"headers":headers,"body":body}))
    }

    #[cfg(test)]
    fn put_gzip_json(&mut self, body: &[u8]) -> Value {
        self.command(json!({
            "op": "request", "method": "PUT", "path": "/approved",
            "headers": {
                "authorization": format!("Bearer {MARKER}"),
                "content-type": "application/json",
                "content-encoding": "gzip",
            },
            "body_base64": base64::engine::general_purpose::STANDARD.encode(body),
        }))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn child_connect_error<E: std::fmt::Display>(stage: &str) -> impl FnOnce(E) -> Value + '_ {
    move |error| json!({"error": true, "stage": stage, "detail": error.to_string()})
}

#[rustfmt::skip]
aft_base::test_support_visibility! {
#[cfg_attr(test, test)]
fn client_child() {
    if std::env::var_os("AFT_SECRET_PROXY_CHILD").is_none() {
        return;
    }
    aft_base::platform_tls::install_default_provider();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        enum Sender {
            H1(hyper::client::conn::http1::SendRequest<http_body_util::Full<Bytes>>),
            H2(hyper::client::conn::http2::SendRequest<http_body_util::Full<Bytes>>, tokio::task::JoinHandle<()>),
        }
        let mut senders: Vec<Sender> = Vec::new();
        let mut raw_sockets = Vec::new();
        #[cfg(target_os = "macos")]
        let curl = "/usr/bin/curl";
        #[cfg(not(target_os = "macos"))]
        let curl = "curl";
        for line in std::io::stdin().lock().lines() {
            let value: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                if value["op"] == "curl_available" {
                    let available = Command::new(curl).arg("--version").output().ok().is_some_and(|output| {
                        output.status.success() && String::from_utf8_lossy(&output.stdout).lines().any(|line| line.starts_with("Features:") && line.split_whitespace().any(|feature| feature == "HTTP2"))
                    });
                    return Ok(json!({"available":available}));
                }
                if value["op"] == "curl" {
                    let mut ca = tempfile::NamedTempFile::new().map_err(|_| ())?;
                    ca.write_all(std::env::var("AFT_PROXY_CA").unwrap().as_bytes()).map_err(|_| ())?;
                    let output = Command::new(curl)
                        .args(["--silent", "--show-error", "--max-time", "8", "--noproxy", "", "--proxy"])
                        .arg(std::env::var("AFT_PROXY").unwrap())
                        .arg("--cacert").arg(ca.path())
                        .args(["--request", "DELETE", "--header", &format!("Authorization: Bearer {MARKER}"), "--dump-header", "-", "--write-out", "\nAFT_CURL_RESULT %{http_version} %{http_code}"])
                        .arg(format!("https://{}/approved", std::env::var("AFT_UPSTREAM").unwrap()))
                        .output().map_err(|_| ())?;
                    return Ok(json!({"ok":output.status.success(), "wire":String::from_utf8_lossy(&output.stdout), "stderr":String::from_utf8_lossy(&output.stderr)}));
                }
                if value["op"] == "git" {
                    let mut ca = tempfile::NamedTempFile::new().map_err(|_| ())?;
                    ca.write_all(std::env::var("AFT_PROXY_CA").unwrap().as_bytes()).map_err(|_| ())?;
                    let output = Command::new("git")
                        .args(["-c", &format!("http.extraHeader=Authorization: Bearer {MARKER}"), "ls-remote"])
                        .arg(format!("https://{}{}", std::env::var("AFT_UPSTREAM").unwrap(), value["path"].as_str().ok_or(())?))
                        .env("HTTPS_PROXY", std::env::var("AFT_PROXY").unwrap())
                        .env("GIT_SSL_CAINFO", ca.path())
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_TERMINAL_PROMPT", "0")
                        .env_remove("https_proxy").env_remove("NO_PROXY").env_remove("no_proxy")
                        .env_remove("GIT_HTTP_PROXY_AUTHMETHOD")
                        .output().map_err(|_| ())?;
                    return Ok(json!({"stderr":String::from_utf8_lossy(&output.stderr)}));
                }
                if value["op"] == "raw" {
                    let socket: &mut tokio_rustls::client::TlsStream<TcpStream> = raw_sockets.last_mut().ok_or(())?;
                    socket.write_all(value["wire"].as_str().ok_or(())?.as_bytes()).await.map_err(|_| ())?;
                    // The peer can wait for the last byte before responding. Reading
                    // does not flush the ciphertext still buffered by rustls.
                    socket.flush().await.map_err(|_| ())?;
                    let mut response = Vec::new(); socket.read_to_end(&mut response).await.map_err(|_| ())?;
                    if let Some(length) = value["tail_bytes"].as_u64() {
                        if length < 2 { return Err(()); }
                        let mut tail = vec![b'x'; length as usize];
                        let end = tail.len();
                        tail[end - 2..].copy_from_slice(b"\"}");
                        let tail_error = async {
                            socket.write_all(&tail).await?;
                            socket.shutdown().await
                        }.await.err().map(|error| error.to_string());
                        return Ok(json!({"wire":String::from_utf8_lossy(&response), "tail_error":tail_error}));
                    }
                    return Ok(json!({"wire":String::from_utf8_lossy(&response)}));
                }
                if value["op"] == "plain" {
                    let proxy = url::Url::parse(&std::env::var("AFT_PROXY").unwrap()).unwrap();
                    let mut socket = TcpStream::connect((proxy.host_str().unwrap(), proxy.port().unwrap())).await.map_err(|_| ())?;
                    let login = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password().unwrap()));
                    let wire = value["wire"].as_str().ok_or(())?.replace("<login>", &login);
                    socket.write_all(wire.as_bytes()).await.map_err(|_| ())?;
                    let mut response = Vec::new();
                    socket.read_to_end(&mut response).await.map_err(|_| ())?;
                    return Ok(json!({"wire":String::from_utf8_lossy(&response)}));
                }
                if value["op"] == "idle" {
                    let socket = raw_sockets.last_mut().ok_or(())?;
                    let closed = matches!(tokio::time::timeout(Duration::from_secs(30), socket.read_u8()).await, Ok(Err(_)));
                    return Ok(json!({"closed":closed}));
                }
                if value["op"] == "cap_connections" {
                    let proxy = url::Url::parse(&std::env::var("AFT_PROXY").unwrap()).unwrap();
                    let authority = std::env::var("AFT_UPSTREAM").unwrap();
                    let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", proxy.username(), proxy.password().unwrap()));
                    let mut held = Vec::new();
                    for _ in 0..18 {
                        let mut socket = TcpStream::connect((proxy.host_str().unwrap(),proxy.port().unwrap())).await.map_err(|_| ())?;
                        if socket.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Authorization: Basic {credentials}\r\n\r\n").as_bytes()).await.is_err() { continue; }
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") { match socket.read_u8().await {Ok(b)=>header.push(b),Err(_)=>break} }
                        if header.starts_with(b"HTTP/1.1 200") { held.push(socket); }
                    }
                    return Ok(json!({"accepted":held.len()}));
                }
                if value["op"] == "escaped" {
                    use std::os::unix::process::CommandExt;
                    let mut command = Command::new(std::env::current_exe().unwrap());
                    command.args(["--exact", "secret_proxy::tests::client_child", "--nocapture"])
                        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
                    unsafe { command.pre_exec(|| { if libc::setsid() < 0 { return Err(std::io::Error::last_os_error()); } Ok(()) }); }
                    let mut process = command.spawn().map_err(|_| ())?;
                    writeln!(process.stdin.take().unwrap(), "{{\"op\":\"connect\"}}").map_err(|_| ())?;
                    let output = process.wait_with_output().map_err(|_| ())?;
                    return Ok(String::from_utf8_lossy(&output.stdout).lines().find_map(child_reply).ok_or(())?);
                }
                if value["op"] == "connect" {
                    let reply = async {
                        let proxy = url::Url::parse(&std::env::var("AFT_PROXY").unwrap()).unwrap();
                        let authority = value["authority"].as_str().map(str::to_owned).unwrap_or_else(|| std::env::var("AFT_UPSTREAM").unwrap());
                        let mut socket = TcpStream::connect((proxy.host_str().unwrap(), proxy.port().unwrap())).await.map_err(child_connect_error("TCP connect"))?;
                        let token = if value["wrong_token"] == true { "wrong-token" } else { proxy.username() };
                        let host = value["connect_host"].as_str().unwrap_or(&authority);
                        let credentials = base64::engine::general_purpose::STANDARD.encode(format!("{token}:{}", proxy.password().unwrap()));
                        socket.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {host}\r\nProxy-Authorization: Basic {credentials}\r\n\r\n").as_bytes()).await.map_err(child_connect_error("write CONNECT"))?;
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") { header.push(socket.read_u8().await.map_err(child_connect_error("read CONNECT response"))?); }
                        if !header.starts_with(b"HTTP/1.1 200") {
                            return Err(child_connect_error("CONNECT status")(String::from_utf8_lossy(&header).lines().next().unwrap_or_default()));
                        }
                        let mut roots = rustls::RootCertStore::empty();
                        for name in ["AFT_PROXY_CA", "AFT_UPSTREAM_CA"] {
                            if value["trust_upstream_only"] == true && name == "AFT_PROXY_CA" { continue; }
                            for cert in rustls::pki_types::CertificateDer::pem_slice_iter(std::env::var(name).unwrap().as_bytes()) { roots.add(cert.unwrap()).unwrap(); }
                        }
                        let mut config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
                        let h2 = value["h2"] == true;
                        config.alpn_protocols = if value["negotiate"] == true { vec![b"h2".to_vec(), b"http/1.1".to_vec()] } else { vec![if h2 { b"h2".to_vec() } else { b"http/1.1".to_vec() }] };
                        let host = authority.rsplit_once(':').unwrap().0.trim_start_matches('[').trim_end_matches(']').to_owned();
                        let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(rustls::pki_types::ServerName::try_from(host).unwrap(), socket).await.map_err(child_connect_error("TLS handshake"))?;
                        if value["raw"] == true { raw_sockets.push(tls); return Ok(json!({"ok":true})); }
                        let alpn = tls.get_ref().1.alpn_protocol().map(|protocol| String::from_utf8_lossy(protocol).into_owned());
                        let h2 = alpn.as_deref() == Some("h2");
                        if h2 {
                            let (sender, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls)).await.map_err(child_connect_error("HTTP/2 handshake"))?;
                            let task = tokio::spawn(async move { let _ = connection.await; });
                            senders.push(Sender::H2(sender, task));
                        } else {
                            let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await.map_err(child_connect_error("HTTP/1 handshake"))?;
                            tokio::spawn(async move { let _ = connection.with_upgrades().await; }); senders.push(Sender::H1(sender));
                        }
                        Ok(json!({"ok":true,"alpn":alpn}))
                    }.await;
                    return Ok(reply.unwrap_or_else(|error| error));
                }
                let index = value["connection"].as_u64().map(|v| v as usize).unwrap_or(senders.len().saturating_sub(1));
                if value["op"] == "new-peer" {
                    let mut child = Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", "secret_proxy::tests::client_child", "--nocapture"])
                        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|_| ())?;
                    let mut input = child.stdin.take().ok_or(())?;
                    writeln!(input, "{}", json!({"op":"connect","h2":true})).map_err(|_| ())?;
                    let mut request = value.clone();
                    request["op"] = json!("request");
                    writeln!(input, "{request}").map_err(|_| ())?;
                    drop(input);
                    let output = child.wait_with_output().map_err(|_| ())?;
                    return String::from_utf8_lossy(&output.stdout).lines().filter_map(child_reply).last().ok_or(());
                }
                let sender = senders.get_mut(index).ok_or(())?;
                if value["op"] == "many" {
                    let Sender::H2(sender, _) = sender else { return Err(()); };
                    let uri = format!("https://{}/approved",std::env::var("AFT_UPSTREAM").unwrap());
                    let futures = (0..36).map(|_| {
                        let mut sender = sender.clone(); let uri = uri.clone();
                        async move { let request = Request::builder().uri(uri).header("authorization",format!("Bearer {MARKER}")).body(Full::new(Bytes::new())).unwrap();
                            let response = sender.send_request(request).await.map_err(|_| ())?; let status = response.status().as_u16(); response.into_body().collect().await.map_err(|_| ())?; Ok::<_,()>(status) }
                    });
                    return Ok(json!({"statuses":futures_util::future::join_all(futures).await.into_iter().collect::<Result<Vec<_>,_>>()?}));
                }
                if value["op"] == "overlap" {
                    let Sender::H2(sender, _) = sender else { return Err(()); };
                    let mut second = sender.clone();
                    let uri = format!("https://{}/approved", std::env::var("AFT_UPSTREAM").unwrap());
                    let make = || Request::builder().uri(&uri).header("authorization",format!("Bearer {MARKER}"))
                        .body(Full::new(Bytes::new())).unwrap();
                    let (a, b) = tokio::join!(sender.send_request(make()), second.send_request(make()));
                    let (a, b) = tokio::join!(a.map_err(|_| ())?.into_body().collect(), b.map_err(|_| ())?.into_body().collect());
                    return Ok(json!({"a":String::from_utf8_lossy(&a.map_err(|_| ())?.to_bytes()),"b":String::from_utf8_lossy(&b.map_err(|_| ())?.to_bytes())}));
                }
                let authority = value["authority"].as_str().map(str::to_owned).unwrap_or_else(|| std::env::var("AFT_UPSTREAM").unwrap());
                let path = value["path"].as_str().unwrap_or("/approved");
                let uri = if matches!(sender, Sender::H2(..)) { format!("https://{authority}{path}") } else { path.to_owned() };
                let mut request = Request::builder().uri(uri).method(value["method"].as_str().unwrap_or("POST")).header("te", "trailers");
                if value["omit_host"] != true { request = request.header("host", value["host_override"].as_str().unwrap_or(&authority)); }
                if let Some(headers) = value["headers"].as_object() {
                    for (key, val) in headers { request = request.header(key, val.as_str().unwrap()); }
                }
                let body = if let Some(encoded) = value["body_base64"].as_str() {
                    Bytes::from(base64::engine::general_purpose::STANDARD.decode(encoded).map_err(|_| ())?)
                } else {
                    Bytes::copy_from_slice(value["body"].as_str().unwrap_or("").as_bytes())
                };
                let request = request.body(Full::new(body)).unwrap();
                let sent = async {
                    match sender {
                        Sender::H1(sender) => sender.send_request(request).await,
                        Sender::H2(sender, _) => sender.send_request(request).await,
                    }
                };
                let mut response = if let Some(ms) = value["client_timeout_ms"].as_u64() {
                    match tokio::time::timeout(Duration::from_millis(ms), sent).await {
                        Ok(result) => result.map_err(|_| ())?,
                        Err(_) => {
                            if let Sender::H2(_, task) = senders.remove(index) {
                                task.abort();
                                let _ = task.await;
                            }
                            return Ok(json!({"client_timed_out":true}));
                        }
                    }
                } else {
                    sent.await.map_err(|_| ())?
                };
                let status = response.status().as_u16();
                let headers: HashMap<_, _> = response.headers().iter().map(|(n,v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).to_string())).collect();
                if status == 101 {
                    let upgraded = hyper::upgrade::on(&mut response).await.map_err(|_| ())?;
                    let mut io = TokioIo::new(upgraded); let mut frames = Vec::new();
                    let _ = io.read_to_end(&mut frames).await;
                    return Ok(json!({"status":status,"frames":base64::engine::general_purpose::STANDARD.encode(frames)}));
                }
                let collected = response.into_body().collect().await.map_err(|_| ())?;
                let trailers: HashMap<_,_> = collected.trailers().map(|h| h.iter().map(|(n,v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).to_string())).collect()).unwrap_or_default();
                let bytes = collected.to_bytes();
                Ok(json!({"status":status,"headers":headers,"body":String::from_utf8_lossy(&bytes),"bytes":base64::engine::general_purpose::STANDARD.encode(&bytes),"trailers":trailers}))
            }).await;
            let reply = match result {
                Ok(Ok(reply)) => reply,
                Err(error) if value["op"] == "connect" => child_connect_error("connect command timeout")(error),
                _ => json!({"error":true}),
            };
            println!("{reply}");
            std::io::stdout().flush().unwrap();
        }
    });
}
}

#[path = "audit_tests.rs"]
mod audit_tests;

#[cfg(test)]
#[path = "guard_tests.rs"]
mod guard_tests;

#[cfg(test)]
#[path = "placement_tests.rs"]
mod placement_tests;

#[cfg(test)]
#[path = "ports_tests.rs"]
mod ports_tests;

#[path = "vault_tests.rs"]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod vault_tests;

#[cfg(test)]
#[path = "vault_card_tests.rs"]
mod vault_card_tests;

#[path = "diagnostic_tests.rs"]
mod diagnostic_tests;

#[cfg(test)]
#[path = "upstream_tests.rs"]
mod upstream_tests;

#[cfg(test)]
#[path = "unfilled_tests.rs"]
mod unfilled_tests;

fn child_reply(line: &str) -> Option<Value> {
    // With a single test thread, libtest prefixes uncaptured output with the
    // test name on the same line. Only the following JSON is our IPC reply.
    serde_json::from_str(line.get(line.find('{')?..)?.trim()).ok()
}

#[test]
fn child_reply_accepts_libtest_single_thread_prefix() {
    assert_eq!(
        child_reply("test client_child ... {\"ok\":true}\n"),
        Some(json!({"ok":true}))
    );
    assert_eq!(
        child_reply("{\"status\":403}\n"),
        Some(json!({"status":403}))
    );
    assert_eq!(child_reply("running 1 test\n"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_h1_h2_locations_keepalive_authority_and_scanned_set() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let cfg = config(
        vault.clone(),
        server.address.port(),
        &[
            ("test", Location::Bearer),
            ("query", Location::Query("key".into())),
            ("json", Location::Json("/a~1b/~0".into())),
            ("header", Location::Header("x-api-key".into())),
        ],
    );
    let mut proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    for h2 in [false, true] {
        client.connect(h2);
        let response = client.request("/approved/./one?key=%7B%7Bck-secret%3Aquery%7D%7D", json!({
            "authorization":format!("Bearer {MARKER}"), "x-api-key":"{{ck-secret:header}}", "content-type":"application/json"
        }), r#"{"a/b":{"~":"{{ck-secret:json}}"},"literal":"{{ck-secret:unscanned}}"}"#);
        assert_eq!(response["status"], 200, "{response}");
        let seen = server.seen.lock().last().unwrap().clone();
        assert!(seen["target"]
            .as_str()
            .unwrap()
            .contains("/approved/one?key=test-key-12345678"));
        assert_eq!(seen["headers"]["authorization"], "Bearer test-key-12345678");
        assert_eq!(seen["headers"]["x-api-key"], "test-key-12345678");
        assert_eq!(seen["headers"]["accept-encoding"], "identity");
        assert_eq!(
            seen["body"],
            r#"{"a/b":{"~":"test-key-12345678"},"literal":"{{ck-secret:unscanned}}"}"#
        );
        // The receiving HPACK decoder does not preserve the never-indexed bit
        // as HeaderValue sensitivity. Check the actual outbound annotations.
        assert!(proxy.state.headers_sensitive.load(Ordering::Acquire));
        assert!(!response
            .to_string()
            .contains(std::str::from_utf8(K1).unwrap()));
        // Reuse the connection: approval belongs to each request, not a socket.
        // A name in a header would refuse this target, one in the body goes out.
        let body = format!(r#"{{"note":"{MARKER}"}}"#);
        let response = client.request(
            "/outside",
            json!({"content-type":"application/json"}),
            &body,
        );
        assert_eq!(response["status"], 200, "{response}");
        assert_eq!(server.seen.lock().last().unwrap()["body"], body);
        assert!(
            !proxy.state.headers_sensitive.load(Ordering::Acquire),
            "an empty edit list must not report a sensitive-header substitution"
        );
        assert_eq!(client.request("/approved/two", json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}), "{}")["status"], 200);
        let response = client.command(json!({"op":"request", "authority":"other.invalid", "path":"/approved", "headers":{"authorization":format!("Bearer {MARKER}")}}));
        assert_eq!(response["status"], 403, "{response}");
    }
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        12,
        "every present label is asked, including the two NotFound targets"
    );
    proxy.stop();
    assert!(proxy.state.patterns.lock().is_empty());
}

#[cfg(test)]
fn gzip_json(padding: usize) -> Vec<u8> {
    // Stored blocks keep the placeholders visible to any accidental scan of
    // the wire bytes, and keep the large fixture above the JSON buffer limit.
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
    encoder
        .write_all(
            br#"{"key":"{{ck-secret:test}}","body-only":"{{ck-secret:body-only}}","padding":""#,
        )
        .unwrap();
    encoder.write_all(&vec![b'x'; padding]).unwrap();
    encoder.write_all(br#""}"#).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_streams_small_and_large_gzip_json_with_a_bearer_secret() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[
                ("test", Location::Bearer),
                ("body-only", Location::Json("/body-only".into())),
            ],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let large = 2 * 1024 * 1024;
    let bodies = [gzip_json(0), gzip_json(large)];
    assert!(bodies[1].len() >= large);
    for body in &bodies {
        let reply = client.put_gzip_json(body);
        assert_eq!(reply["status"], 204, "{} bytes: {reply}", body.len());
    }
    let seen = server.seen.lock();
    assert_eq!(seen.len(), bodies.len());
    let target = format!("https://localhost:{}/approved", server.address.port());
    for (request, expected) in seen.iter().zip(&bodies) {
        assert_eq!(request["target"], target);
        assert_eq!(
            request["headers"]["authorization"],
            "Bearer test-key-12345678"
        );
        assert_eq!(request["headers"]["content-encoding"], "gzip");
        assert_eq!(request["headers"]["content-type"], "application/json");
        let received = base64::engine::general_purpose::STANDARD
            .decode(request["body_base64"].as_str().unwrap())
            .unwrap();
        assert!(
            received == *expected,
            "gzip body changed in transit (sent {}, received {} bytes)",
            expected.len(),
            received.len()
        );
    }
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        2,
        "only the header label should reach the vault"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_refuses_a_json_body_location_for_gzip_without_sending_upstream() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Json("/key".into()))],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    // The header discovers the label without reading the opaque body. The
    // vault then reveals that the secret may only be placed in the body.
    let reply = client.put_gzip_json(&gzip_json(0));
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(reply["body"], "AFT's secret proxy refused the request: test (localhost). The placeholder is not in a place where this secret may go.");
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
    let lines = proxy.state.test_refusals.lock();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("reason=location_mismatch "), "{lines:?}");
    assert!(server.seen.lock().is_empty());
}

fn padded_json(size: usize, start: &str, end: &str) -> String {
    let mut body = String::with_capacity(size);
    body.push_str(start);
    body.extend(std::iter::repeat_n('x', size - start.len() - end.len()));
    body.push_str(end);
    body
}

fn assert_received_body(request: &Value, expected: &str) {
    let received = base64::engine::general_purpose::STANDARD
        .decode(request["body_base64"].as_str().unwrap())
        .unwrap();
    assert!(
        received == expected.as_bytes(),
        "request body changed in transit (sent {}, received {} bytes)",
        expected.len(),
        received.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_streams_large_json_with_bearer_and_leaves_placeholders_after_first_mib_literal() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[
                ("test", Location::Bearer),
                ("query", Location::Query("q".into())),
                ("json", Location::Json("/key".into())),
            ],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let size = 3 * 1024 * 1024;
    let plain = padded_json(size, r#"{"padding":""#, r#""}"#);
    let tail = padded_json(size, r#"{"padding":""#, r#"","key":"{{ck-secret:json}}"}"#);
    let auth = format!("Bearer {MARKER}");
    for (path, authorization, body) in [
        ("/approved", Some(&auth), &plain),
        ("/approved?q=%7B%7Bck-secret%3Aquery%7D%7D", None, &tail),
        ("/approved", None, &plain),
    ] {
        let mut headers = json!({"content-type":"application/json"});
        if let Some(authorization) = authorization {
            headers["authorization"] = json!(authorization);
        }
        let reply = client.command(json!({
            "op":"request", "method":"PUT", "path":path, "headers":headers, "body":body,
        }));
        assert_eq!(reply["status"], 204, "{path}: {reply}");
    }
    let seen = server.seen.lock();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[0]["headers"]["authorization"],
        "Bearer test-key-12345678"
    );
    assert!(seen[1]["target"]
        .as_str()
        .unwrap()
        .ends_with("/approved?q=test-key-12345678"));
    for (request, expected) in seen.iter().zip([&plain, &tail, &plain]) {
        assert_received_body(request, expected);
    }
    assert_eq!(vault.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_refuses_a_json_only_placeholder_in_the_first_mib_before_sending_large_body() {
    let server = Server::new("raw-transfer-h1").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("json", Location::Json("/key".into()))],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let body = padded_json(
        3 * 1024 * 1024,
        r#"{"key":"{{ck-secret:json}}","padding":""#,
        r#""}"#,
    );
    let reply = client.request(
        "/approved",
        json!({"content-type":"application/json"}),
        &body,
    );
    assert_eq!(reply["status"], 403, "{reply}");
    assert_eq!(reply["body"], "AFT's secret proxy refused the request: json (localhost). The placeholder is not in a place where this secret may go.");
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        0,
        "nobody is asked about a key that AFT can't fill into so large a body"
    );
    let lines = proxy.state.test_refusals.lock();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("reason=location_mismatch "), "{lines:?}");
    // This origin records request headers without waiting for the body.
    assert!(server.seen.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_refuses_a_json_only_placeholder_and_half_closes_before_draining_upload() {
    let server = Server::new("raw-transfer-h1").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault,
            server.address.port(),
            &[("json", Location::Json("/key".into()))],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    assert_eq!(
        client.command(json!({"op":"connect", "raw":true}))["ok"],
        true
    );
    let total = 3 * 1024 * 1024;
    let prefix = padded_json(
        1024 * 1024 + 1,
        r#"{"key":"{{ck-secret:json}}","padding":""#,
        "",
    );
    let authority = format!("localhost:{}", server.address.port());
    // The client holds the tail until it can read the refusal and the server's
    // TLS close-notify. A full socket close would reset the remaining writes.
    let reply = client.command(json!({
        "op":"raw",
        "wire":format!("PUT /approved HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: {total}\r\n\r\n{prefix}"),
        "tail_bytes":total - prefix.len(),
    }));
    let wire = reply["wire"].as_str().unwrap_or_default();
    assert!(wire.starts_with("HTTP/1.1 403 "), "{reply}");
    assert!(reply["tail_error"].is_null(), "{reply}");
    assert!(wire.contains("AFT's secret proxy refused the request: json (localhost). The placeholder is not in a place where this secret may go."), "{reply}");
    assert!(wire.contains("\r\nconnection: close\r\n"), "{reply}");
    assert!(server.seen.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_substitutes_json_body_locations_up_to_and_including_one_mib() {
    let server = Server::new("binary-request").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("json", Location::Json("/key".into()))],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    for size in [1024, 1024 * 1024] {
        let body = padded_json(
            size,
            r#"{ "padding": ""#,
            r#"", "key": "{{ck-secret:json}}" }"#,
        );
        let reply = client.request(
            "/approved",
            json!({"content-type":"application/json"}),
            &body,
        );
        assert_eq!(reply["status"], 204, "{size} bytes: {reply}");
        let expected = body.replace("{{ck-secret:json}}", "test-key-12345678");
        assert_received_body(server.seen.lock().last().unwrap(), &expected);
    }
    assert_eq!(vault.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_scrubs_encodings_headers_trailers_and_unexpected_compression() {
    for mode in ["plain", "gzip", "deflate", "br", "unknown"] {
        let server = Server::new(mode).await;
        let vault = Vault::new();
        let proxy = SecretProxy::start_with_tls(
            config(
                vault.clone(),
                server.address.port(),
                &[("test", Location::Bearer)],
            ),
            server.client_tls.clone(),
        )
        .unwrap();
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        for h2 in [false, true] {
            client.connect(h2);
            let response = client.request(
                "/approved",
                json!({"authorization":format!("Bearer {MARKER}")}),
                "",
            );
            if mode == "unknown" {
                assert_eq!(response["status"], 403);
                continue;
            }
            assert_eq!(response["status"], 200, "{mode}: {response}");
            assert_eq!(response["headers"]["x-echo"], MARKER);
            assert_eq!(response["headers"]["content-encoding"], Value::Null);
            assert_eq!(response["headers"]["content-length"], Value::Null);
            assert_eq!(
                response["trailers"]["x-trailer"], MARKER,
                "{mode}: {response}"
            );
            let body = response["body"].as_str().unwrap();
            assert_eq!(body.matches(MARKER).count(), 10, "{mode}: {body}");
            for encoding in [
                String::from_utf8(K1.to_vec()).unwrap(),
                base64::engine::general_purpose::STANDARD.encode(K1),
                K1.iter().map(|b| format!("{b:02X}")).collect(),
            ] {
                assert!(!response.to_string().contains(&encoding));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_literal_responses_only_gain_matchers_after_material() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let before = client.request("/outside", json!({}), "");
    assert!(before["body"]
        .as_str()
        .unwrap()
        .contains(std::str::from_utf8(K1).unwrap()));
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        200
    );
    let after = client.request(
        "/outside",
        json!({"authorization":"Bearer {{ck-secret:from-file}}"}),
        "",
    );
    assert!(!after.to_string().contains(std::str::from_utf8(K1).unwrap()));
    assert_eq!(
        after["status"], 403,
        "an unscanned header label is refused before dispatch"
    );
    assert_eq!(server.seen.lock().len(), 2);
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
}

#[derive(Default)]
struct RecordedDispatches(Mutex<Vec<DispatchUse>>);

impl DispatchJournal for RecordedDispatches {
    fn record(&self, dispatch: DispatchUse) -> std::io::Result<()> {
        self.0.lock().push(dispatch);
        Ok(())
    }

    fn disable(&self) -> std::io::Result<()> {
        unreachable!("saved keys always have a selector")
    }
}

struct StopAfterNote(Arc<RecordedDispatches>);

impl DispatchJournal for StopAfterNote {
    fn record(&self, dispatch: DispatchUse) -> std::io::Result<()> {
        self.0.record(dispatch)?;
        Err(std::io::ErrorKind::Interrupted.into())
    }

    fn disable(&self) -> std::io::Result<()> {
        self.0.disable()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_handover_interrupted_after_the_note_does_not_dispatch() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let noted = Arc::new(RecordedDispatches::default());
    let proxy = SecretProxy::start_with_tls(
        config(vault, server.address.port(), &[("test", Location::Bearer)]),
        server.client_tls.clone(),
    )
    .unwrap();
    proxy
        .set_continuity(Continuity::new(
            Arc::new(StopAfterNote(noted.clone())),
            Vec::new(),
        ))
        .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let response = client.request(
        "/approved",
        json!({"authorization":format!("Bearer {MARKER}")}),
        "",
    );
    assert_eq!(response["status"], 403);
    assert!(server.seen.lock().is_empty());
    let records = noted.0.lock();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].host, "localhost");
    assert!(
        matches!(&records[0].credential, CredentialSelector::Saved { label, target } if label == "test" && target.path == "/approved")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_handover_releases_each_prior_key_before_a_literal_request() {
    use crate::local_secret::caller::ProcessIdentity;
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let journal = Arc::new(RecordedDispatches::default());
    let make_config = || {
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer), ("other", Location::Bearer)],
        )
    };
    let mut proxy = SecretProxy::start_with_tls(make_config(), server.client_tls.clone()).unwrap();
    proxy
        .set_continuity(Continuity::new(journal.clone(), Vec::new()))
        .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    for label in ["test", "other"] {
        let value = format!("Bearer {{{{ck-secret:{label}}}}}");
        assert_eq!(
            client.request("/approved", json!({"authorization": value}), "")["status"],
            200
        );
    }
    let old = journal.0.lock().clone();
    assert_eq!(old.len(), 2);
    assert!(!serde_json::to_string(&old)
        .unwrap()
        .contains(std::str::from_utf8(K1).unwrap()));
    let leader = ProcessIdentity::from_peer_pid(client.process.id()).unwrap();
    let (listener, setup) = proxy.export_setup().unwrap();
    let mut keep_open = listener;
    proxy.stop();
    for denied in [true, false] {
        let mut bound = handover::decode(leader, keep_open, &setup).unwrap();
        bound.continuity = Some(Continuity::new(journal.clone(), old.clone()));
        let mut replacement =
            SecretProxy::start_bound(make_config(), server.client_tls.clone(), None, Some(bound))
                .unwrap();
        *vault.refused_label.lock() = denied.then(|| "other".to_owned());
        let previous = vault.calls.load(Ordering::SeqCst);
        client.connect(false);
        let result = client.request("/outside", json!({}), "");
        assert_eq!(result["status"], if denied { 403 } else { 200 });
        assert_eq!(server.seen.lock().len(), if denied { 2 } else { 3 });
        assert_eq!(vault.calls.load(Ordering::SeqCst) - previous, 2);
        assert!(!result
            .to_string()
            .contains(std::str::from_utf8(K1).unwrap()));
        keep_open = replacement.export_setup().unwrap().0;
        replacement.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_atomic_json_and_material_refusals_send_nothing_upstream() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[
                ("test", Location::Bearer),
                ("json", Location::Json("/key".into())),
            ],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    for body in [
        r#"{"key":4,"other":"{{ck-secret:json}}"}"#,
        r#"{"key":"{{ck-secret:json}}","key":"{{ck-secret:json}}"}"#,
    ] {
        assert_eq!(client.request("/approved", json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}), body)["status"], 403);
    }
    assert_eq!(
        vault.calls.load(Ordering::SeqCst),
        2,
        "duplicate JSON structure refuses before asking; the valid JSON request reveals each location with its release"
    );
    assert!(server.seen.lock().is_empty());
    *vault.refused_label.lock() = Some("json".into());
    let refused = client.request(
        "/approved",
        json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}),
        r#"{"key":"{{ck-secret:json}}"}"#,
    );
    assert_eq!(refused["status"], 403);
    assert_eq!(
        refused["body"],
        "AFT's secret proxy refused the request: json (localhost). The vault did not release the secret."
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 4);
    assert!(server.seen.lock().is_empty());
    *vault.refused_label.lock() = None;
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}),
            r#"{"key":"{{ck-secret:json}}"}"#
        )["status"],
        200
    );
    vault.denied.store(true, Ordering::SeqCst);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}"),"content-type":"application/json"}),
            r#"{"key":"{{ck-secret:json}}"}"#
        )["status"],
        403
    );
    assert_eq!(server.seen.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_upstream_tls_refuses_wrong_name_expiry_and_untrusted_root() {
    for mode in ["wrong-name", "expired", "untrusted"] {
        let server = Server::new(mode).await;
        let vault = Vault::new();
        let cfg = config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        );
        let proxy = if mode == "untrusted" {
            SecretProxy::start(cfg).unwrap()
        } else {
            SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap()
        };
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        client.connect(false);
        let response = client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            "",
        );
        assert_eq!(response["status"], 403, "{mode}: {response}");
        assert!(server.seen.lock().is_empty());
    }
}

/// The file in `SSL_CERT_FILE` stands in for the computer's certificate list,
/// which a process reads once. So each case runs in a process of its own.
#[test]
fn proxy_upstream_accepts_an_authority_only_if_the_computer_lists_it() {
    const CHILD: &str = "AFT_TEST_PROXY_UPSTREAM_LIST_CHILD";
    if let Some(case) = std::env::var_os(CHILD) {
        let list = std::env::var_os("SSL_CERT_FILE").unwrap();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(request_through_proxy_with_list(
                std::path::Path::new(&list),
                case == "listed",
            ));
        return;
    }
    for case in ["listed", "not listed"] {
        let folder = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "secret_proxy::tests::proxy_upstream_accepts_an_authority_only_if_the_computer_lists_it",
            ])
            .env(CHILD, case)
            .env("SSL_CERT_FILE", folder.path().join("authorities.pem"))
            .env_remove("SSL_CERT_DIR")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{case}\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

async fn request_through_proxy_with_list(list: &std::path::Path, listed: bool) {
    let server = Server::new("echo-request").await;
    // `start` takes the settings that commands get, not the test's own.
    let proxy = SecretProxy::start(config(
        Vault::new(),
        server.address.port(),
        &[("test", Location::Bearer)],
    ))
    .unwrap();
    // The proxy's own authority is one that didn't sign the server's certificate.
    let authority = if listed {
        &server.root_pem
    } else {
        proxy.ca_pem()
    };
    std::fs::write(list, authority).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let response = client.request(
        "/approved",
        json!({"authorization":format!("Bearer {MARKER}")}),
        "",
    );
    assert_eq!(
        response["status"],
        if listed { 200 } else { 403 },
        "{response}"
    );
    assert_eq!(server.seen.lock().len(), usize::from(listed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_websocket_scrubs_fragments_and_refuses_extensions_and_rsv() {
    for mode in [
        "ws",
        "ws-extension",
        "ws-rsv",
        "ws-rsv2",
        "ws-rsv3",
        "ws-encodings",
    ] {
        let server = Server::new(mode).await;
        let vault = Vault::new();
        let proxy = SecretProxy::start_with_tls(
            config(vault, server.address.port(), &[("test", Location::Bearer)]),
            server.client_tls.clone(),
        )
        .unwrap();
        let mut client = Client::spawn(&proxy, &server);
        proxy.arm_command(client.process.id()).unwrap();
        client.connect(false);
        let response = client.request("/approved", json!({"authorization":format!("Bearer {MARKER}"),"connection":"upgrade","upgrade":"websocket","sec-websocket-extensions":"permessage-deflate"}), "");
        assert!(server.seen.lock()[0]["headers"]
            .get("sec-websocket-extensions")
            .is_none());
        if mode == "ws-extension" {
            assert_eq!(response["status"], 403);
            assert_eq!(client.request("/approved", json!({}), "")["error"], true);
        } else {
            assert_eq!(response["status"], 101, "{response}");
            let frames = base64::engine::general_purpose::STANDARD
                .decode(response["frames"].as_str().unwrap())
                .unwrap();
            if mode == "ws-encodings" {
                let message = ws_message(&frames);
                let text = std::str::from_utf8(&message).unwrap();
                assert!(text.starts_with("prefix|prefix|"));
                assert!(text.ends_with("|tail"));
                assert_eq!(text.matches(MARKER).count(), 10);
                assert!(!text.contains(std::str::from_utf8(K1).unwrap()));
            } else if mode.starts_with("ws-rsv") {
                assert!(frames.is_empty());
            } else {
                assert_eq!(
                    frames,
                    [vec![0x81, MARKER.len() as u8], MARKER.as_bytes().to_vec()].concat()
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_non_https443_connect_is_tunnelled_without_interception() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let mut cfg = config(
        vault.clone(),
        server.address.port(),
        &[("test", Location::Bearer)],
    );
    cfg.test_https_port = None;
    let proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    assert_eq!(
        client.command(json!({"op":"connect","authority":server.address.to_string(),"trust_upstream_only":true}))["ok"],
        true
    );
    let response = client.request(
        "/approved",
        json!({"authorization":"Bearer {{ck-secret:from-file}}"}),
        "",
    );
    assert_eq!(response["status"], 200);
    assert_eq!(
        server.seen.lock()[0]["headers"]["authorization"],
        "Bearer {{ck-secret:from-file}}"
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 0);
    assert!(proxy.state.patterns.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_scope_stop_closes_listener_and_open_connections() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let mut proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(true);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        200
    );
    proxy.stop_if_scope_ended(&scope("head"));
    assert!(!proxy.state.stopped.load(Ordering::Acquire));
    // Hold a connection the proxy accepts but never serves: the CONNECT
    // headers stay incomplete, so no dispatch (and no vault call) can
    // happen before the stop below, however the accept race resolves.
    let mut held = TcpStream::connect(proxy.address()).await.unwrap();
    let _ = held
        .write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\n")
        .await;
    proxy.stop_if_scope_ended(&scope("run"));
    assert!(proxy.state.stopped.load(Ordering::Acquire));
    assert_post_stop_connect_is_not_served(&proxy, server.address).await;
    // The held pre-stop connection is closed by the stop instead of being
    // served: the read ends (EOF or reset) rather than hanging, and the
    // vault saw nothing from it.
    let mut buf = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(30), held.read_to_end(&mut buf)).await;
    assert!(
        closed.is_ok(),
        "stop must close the accepted-but-unserved connection"
    );
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["error"],
        true
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
    assert!(proxy.state.patterns.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_rotating_material_keeps_both_matchers_for_overlapping_responses() {
    let server = Server::new("overlap").await;
    let vault = Vault::new();
    vault.rotate.store(true, Ordering::SeqCst);
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(true);
    let responses = client.command(json!({"op":"overlap"}));
    for field in ["a", "b"] {
        let body = responses[field]
            .as_str()
            .expect("both h2 streams completed");
        assert_eq!(body.matches(MARKER).count(), 11, "{body}");
        assert!(!body.contains(std::str::from_utf8(K1).unwrap()));
        assert!(!body.contains(std::str::from_utf8(K2).unwrap()));
    }
    assert_eq!(vault.calls.load(Ordering::SeqCst), 2);
    assert_eq!(proxy.state.patterns.lock().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_peer_identity_rejects_outside_process_other_session_and_setsid_descendant() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut command = Client::spawn(&proxy, &server);
    proxy.arm_command(command.process.id()).unwrap();
    // An outside process has the right second factor but not the command SID.
    let mut socket = TcpStream::connect(proxy.address()).await.unwrap();
    let credentials = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{LOGIN_PASSWORD}", proxy.state.token.as_str()));
    socket.write_all(format!("CONNECT localhost:{} HTTP/1.1\r\nHost: localhost:{}\r\nProxy-Authorization: Basic {credentials}\r\n\r\n",server.address.port(),server.address.port()).as_bytes()).await.unwrap_or(());
    assert!(
        tokio::time::timeout(Duration::from_secs(30), socket.read_u8())
            .await
            .unwrap()
            .is_err()
    );
    let mut other_session = Client::spawn(&proxy, &server);
    assert_eq!(
        other_session.command(json!({"op":"connect"}))["error"],
        true
    );
    assert_eq!(command.command(json!({"op":"escaped"}))["error"], true);
    command.connect(false);
    assert_eq!(
        command.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        200
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_process_tree_end_stops_listener_and_discards_matchers() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let mut proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        200
    );
    client.process.kill().unwrap();
    client.process.wait().unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !proxy.state.stopped.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    proxy.process_tree_ended();
    assert_post_stop_connect_is_not_served(&proxy, server.address).await;
    assert!(proxy.state.patterns.lock().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_query_and_json_escape_material_without_partial_header_writes() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    vault.special.store(true, Ordering::SeqCst);
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[
                ("query", Location::Query("key".into())),
                ("json", Location::Json("/key".into())),
            ],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let response = client.request(
        "/approved?key=%7B%7Bck-secret%3Aquery%7D%7D",
        json!({"content-type":"application/json"}),
        r#"{"key":"{{ck-secret:json}}"}"#,
    );
    assert_eq!(response["status"], 200, "{response}");
    let seen = server.seen.lock()[0].clone();
    assert_eq!(
        seen["target"],
        "https://localhost:".to_owned()
            + &server.address.port().to_string()
            + "/approved?key=alpha%26percent%25quote%22slash%5C%0D%0Akey"
    );
    let body: Value = serde_json::from_str(seen["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["key"], std::str::from_utf8(SPECIAL).unwrap());
    assert!(!response
        .to_string()
        .contains("alpha%26percent%25quote%22slash%5C%0D%0Akey"));
    drop(client);
    drop(proxy);
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        403
    );
    assert_eq!(server.seen.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_unavailable_release_refuses_and_tunnel_closes_on_stop() {
    let server = Server::new("echo-request").await;
    let vault = Vault::new();
    let cfg = config(
        vault.clone(),
        server.address.port(),
        &[("test", Location::Bearer)],
    );
    vault.denied.store(true, Ordering::SeqCst);
    let mut proxy = SecretProxy::start_with_tls(cfg, server.client_tls.clone()).unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        403
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
    assert!(server.seen.lock().is_empty());
    assert_eq!(
        client.command(json!({"op":"connect","authority":server.address.to_string()}))["ok"],
        true
    );
    assert_eq!(client.command(json!({"op":"request", "authority":server.address.to_string(), "path":"/approved", "headers":{}}))["status"], 200);
    proxy.process_tree_ended();
    assert_post_stop_connect_is_not_served(&proxy, server.address).await;
    assert_eq!(client.request("/approved", json!({}), "")["error"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_http1_upstream_receives_all_locations_and_rewritten_length() {
    let server = Server::new("echo-request-h1").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[
                ("test", Location::Bearer),
                ("query", Location::Query("q".into())),
                ("header", Location::Header("x-key".into())),
                ("json", Location::Json("/k".into())),
            ],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    proxy.arm_command(client.process.id()).unwrap();
    client.connect(false);
    let response = client.request("/approved?q=%7B%7Bck-secret%3Aquery%7D%7D", json!({"authorization":format!("Bearer {MARKER}"),"x-key":"{{ck-secret:header}}","content-type":"application/json"}), r#"{"k":"{{ck-secret:json}}"}"#);
    assert_eq!(response["status"], 200, "{response}");
    let seen = server.seen.lock()[0].clone();
    assert_eq!(seen["target"], "/approved?q=test-key-12345678");
    assert_eq!(seen["headers"]["authorization"], "Bearer test-key-12345678");
    assert_eq!(seen["headers"]["x-key"], "test-key-12345678");
    assert_eq!(seen["body"], r#"{"k":"test-key-12345678"}"#);
    assert_eq!(seen["headers"]["content-length"], "25");
}

fn ws_message(mut bytes: &[u8]) -> Vec<u8> {
    let mut message = Vec::new();
    let mut first = true;
    loop {
        assert!(bytes.len() >= 2);
        let flags = bytes[0];
        let size = bytes[1];
        bytes = &bytes[2..];
        assert_eq!(flags & 0x70, 0);
        assert_eq!(size & 0x80, 0);
        assert_eq!(flags & 0xf, if first { 1 } else { 0 });
        first = false;
        let length = match size {
            126 => {
                let length = u16::from_be_bytes(bytes[..2].try_into().unwrap()) as usize;
                bytes = &bytes[2..];
                length
            }
            127 => {
                let length = u64::from_be_bytes(bytes[..8].try_into().unwrap()) as usize;
                bytes = &bytes[8..];
                length
            }
            size => size as usize,
        };
        message.extend_from_slice(&bytes[..length]);
        bytes = &bytes[length..];
        if flags & 0x80 != 0 {
            assert!(bytes.is_empty());
            return message;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_requires_armed_session_token_and_canonical_connect_authority() {
    let server = Server::new("plain").await;
    let vault = Vault::new();
    let proxy = SecretProxy::start_with_tls(
        config(
            vault.clone(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let mut client = Client::spawn(&proxy, &server);
    assert_eq!(client.command(json!({"op":"connect"}))["error"], true);
    proxy.arm_command(client.process.id()).unwrap();
    let rejected = client.command(json!({"op":"connect","wrong_token":true}));
    assert_eq!(rejected["error"], true, "{rejected}");
    assert_eq!(rejected["stage"], "CONNECT status", "{rejected}");
    assert_eq!(rejected["detail"], "HTTP/1.1 403 Forbidden", "{rejected}");
    assert_eq!(
        client.command(json!({"op":"connect","connect_host":"other.invalid"}))["error"],
        true
    );
    client.connect(false);
    assert_eq!(
        client.request(
            "/approved",
            json!({"authorization":format!("Bearer {MARKER}")}),
            ""
        )["status"],
        200
    );
    assert_eq!(vault.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn proxy_only_accepts_a_nonempty_unique_valid_launch_scan() {
    let vault = Vault::new();
    let make = || config(vault.clone(), 443, &[("test", Location::Bearer)]);
    aft_base::platform_tls::install_default_provider();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    for labels in [
        vec![],
        vec!["test".into(), "test".into()],
        vec!["bad label".into()],
    ] {
        let mut cfg = make();
        cfg.scanned_labels = labels;
        assert_eq!(
            SecretProxy::start_with_tls(cfg, tls.clone()).err(),
            Some(ProxyError::InvalidRules)
        );
    }
}

/// A stopped proxy's listener is closed before `stop()` returns, so a fresh
/// connect is normally refused. It can still succeed when the kernel finished
/// the handshake before the close, or when another test has since bound the
/// recycled port. Such a socket must never be served by this proxy: no
/// success response for an authenticated CONNECT.
async fn assert_post_stop_connect_is_not_served(
    proxy: &SecretProxy,
    authority: std::net::SocketAddr,
) {
    if let Ok(mut stray) = TcpStream::connect(proxy.address()).await {
        let url = proxy.proxy_url();
        let login = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split_once('@'))
            .map(|(login, _)| login.to_owned());
        if let Some(login) = login {
            let credentials = base64::engine::general_purpose::STANDARD.encode(login);
            let _ = stray
                .write_all(
                    format!(
                        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\
                         Proxy-Authorization: Basic {credentials}\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await;
        }
        let mut reply = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stray.read_to_end(&mut reply)).await;
        assert!(
            !reply.starts_with(b"HTTP/1.1 200"),
            "post-stop connection was served: {}",
            String::from_utf8_lossy(&reply)
        );
    }
}

/// Node's fetch and Python's urllib leave the login out when one half is empty.
#[tokio::test]
async fn the_proxy_url_carries_both_halves_of_its_login() {
    let server = Server::new("plain").await;
    let proxy = SecretProxy::start_with_tls(
        config(
            Vault::new(),
            server.address.port(),
            &[("test", Location::Bearer)],
        ),
        server.client_tls.clone(),
    )
    .unwrap();
    let url = url::Url::parse(&proxy.proxy_url()).unwrap();
    let password = url.password().expect("a password");
    assert!(!url.username().is_empty() && !password.is_empty());
    let login = format!("{}:{password}", url.username());
    assert_eq!(
        proxy.state.expected_auth.as_slice(),
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(login)
        )
        .as_bytes()
    );
}
