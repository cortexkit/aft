//! A local HTTPS server that hands requests to `git http-backend`. Everything
//! under `/org/repo.git/` needs one synthetic Basic credential.

use base64::Engine as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const USER: &str = "alice";
pub const TOKEN: &str = "aft-proof-synthetic-token-7c1d";

pub fn basic_credential() -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{USER}:{TOKEN}"))
}

pub struct Server {
    pub address: SocketAddr,
    /// Trusts this server's certificate and nothing else.
    pub client_tls: rustls::ClientConfig,
    pub authorized: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        // Wake the accept loop so its thread ends with the test.
        let _ = TcpStream::connect(self.address);
    }
}

impl Server {
    pub fn start(git: PathBuf, repositories: PathBuf) -> Self {
        aft_base::platform_tls::install_default_provider();
        let mut ca = rcgen::CertificateParams::new(Vec::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = ca.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&key, &ca, &ca_key)
            .unwrap();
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
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tls = Arc::new(tls);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let authorized = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let (count, stop) = (authorized.clone(), stopped.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (tls, git, root, count) = (
                    tls.clone(),
                    git.clone(),
                    repositories.clone(),
                    count.clone(),
                );
                std::thread::spawn(move || {
                    if let Err(error) = serve(stream, tls, &git, &root, &count) {
                        eprintln!("proof Git server connection ended: {error}");
                    }
                });
            }
        });
        Self {
            address,
            client_tls,
            authorized,
            stopped,
        }
    }
}

/// Answer one request, then close. Git opens another connection as needed.
fn serve(
    stream: TcpStream,
    tls: Arc<rustls::ServerConfig>,
    git: &Path,
    root: &Path,
    authorized: &AtomicUsize,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let session = rustls::ServerConnection::new(tls).map_err(io::Error::other)?;
    let mut connection = BufReader::new(rustls::StreamOwned::new(session, stream));
    let mut line = String::new();
    connection.read_line(&mut line)?;
    let mut request = line.split_whitespace();
    let (Some(method), Some(target)) = (request.next(), request.next()) else {
        return Err(io::Error::other("invalid HTTP request line"));
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut headers = Vec::new();
    loop {
        line.clear();
        connection.read_line(&mut line)?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let chunked = header("transfer-encoding").is_some_and(|value| value == "chunked");
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            connection.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim(), 16).map_err(io::Error::other)?;
            let start = body.len();
            body.resize(start + size, 0);
            connection.read_exact(&mut body[start..])?;
            line.clear();
            connection.read_line(&mut line)?;
            if size == 0 {
                break;
            }
        }
    } else if let Some(length) = header("content-length") {
        body.resize(length.parse().map_err(io::Error::other)?, 0);
        connection.read_exact(&mut body)?;
    }

    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let protected = path.starts_with("/org/repo.git/");
    let response = if protected
        && header("authorization") != Some(&format!("Basic {}", basic_credential()))
    {
        b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"proof\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    } else {
        if protected {
            authorized.fetch_add(1, Ordering::SeqCst);
        }
        let mut command = Command::new(git);
        command
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", &method)
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("REMOTE_USER", USER);
        for (name, variable) in [
            ("content-type", "CONTENT_TYPE"),
            ("content-encoding", "HTTP_CONTENT_ENCODING"),
            ("git-protocol", "HTTP_GIT_PROTOCOL"),
        ] {
            if let Some(value) = header(name) {
                command.env(variable, value);
            }
        }
        backend_response(command, body)?
    };
    let stream = connection.get_mut();
    stream.write_all(&response)?;
    stream.conn.send_close_notify();
    stream.flush()
}

fn backend_response(mut command: Command, body: Vec<u8>) -> io::Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || input.write_all(&body));
    let output = child.wait_with_output()?.stdout;
    let _ = writer.join();
    let split = output
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(|| io::Error::other("git http-backend sent no headers"))?;
    let fields = String::from_utf8_lossy(&output[..split]).into_owned();
    let mut status = "200 OK".to_owned();
    let mut response = String::new();
    for field in fields.split("\r\n") {
        match field.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("status") => {
                status = value.trim().to_owned();
            }
            _ => response.push_str(&format!("{field}\r\n")),
        }
    }
    let payload = &output[split + 4..];
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\n{response}Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )
    .into_bytes();
    bytes.extend_from_slice(payload);
    Ok(bytes)
}
