use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use aft_lsp_install::http;
use reqwest::Client;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

pub const API: &str = "api.github.com";
pub const ASSET: &str = "release-assets.githubusercontent.com";
pub const UNLISTED: &str = "not-github.invalid";

pub struct Fixture {
    pub client: Client,
    requests: mpsc::UnboundedReceiver<Result<Request, String>>,
    server: JoinHandle<()>,
}

pub struct Request {
    pub target: String,
    pub headers: BTreeMap<String, String>,
    reply: oneshot::Sender<Reply>,
}

impl Request {
    pub fn respond(self, reply: Reply) {
        self.reply
            .send(reply)
            .ok()
            .expect("fixture request still awaiting a reply");
    }
}

pub enum Reply {
    Fixed {
        status: &'static str,
        extra: String,
        body: Vec<u8>,
    },
    Stream {
        bytes: usize,
    },
    Stall {
        started: oneshot::Sender<()>,
        closed: oneshot::Sender<()>,
    },
    /// Sends as many bytes of the body as each step says, and all that is left
    /// once the test drops the sender.
    #[allow(dead_code)] // Used by the download tests.
    Paced {
        body: Vec<u8>,
        steps: mpsc::UnboundedReceiver<usize>,
    },
    #[allow(dead_code)] // Used by the coordinator tests.
    Gated {
        body: Vec<u8>,
        release: oneshot::Receiver<()>,
        closed: oneshot::Sender<()>,
    },
}

impl Reply {
    pub fn redirect(location: &str) -> Self {
        Reply::Fixed {
            status: "302 Found",
            extra: format!("Location: {location}\r\n"),
            body: vec![],
        }
    }

    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Reply::Fixed {
            status: "200 OK",
            extra: String::new(),
            body: body.into(),
        }
    }

    pub fn missing() -> Self {
        Reply::Fixed {
            status: "404 Not Found",
            extra: String::new(),
            body: vec![],
        }
    }

    pub fn oversized_header() -> Self {
        Reply::Fixed {
            status: "200 OK",
            extra: "Content-Length: 268435457\r\n".to_owned(),
            body: vec![],
        }
    }
}

impl Fixture {
    pub async fn new() -> Self {
        aft_base::platform_tls::install_default_provider();
        let cert =
            rcgen::generate_simple_self_signed([API, ASSET, UNLISTED].map(str::to_owned).to_vec())
                .unwrap();
        let certificate = cert.cert.der().clone();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let client_tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der())),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = http::client_builder()
            .no_proxy()
            .resolve(API, address)
            .resolve(ASSET, address)
            .resolve(UNLISTED, address)
            .use_preconfigured_tls(client_tls)
            .build()
            .unwrap();
        let (sender, requests) = mpsc::unbounded_channel();
        let acceptor = TlsAcceptor::from(Arc::new(server_tls));
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, peer) = match accepted {
                            Ok(connection) => connection,
                            Err(error) => {
                                let _ = sender.send(Err(format!("fixture TCP accept failed: {error}")));
                                break;
                            }
                        };
                        let acceptor = acceptor.clone();
                        let sender = sender.clone();
                        connections.spawn(async move {
                            let result = match acceptor.accept(socket).await {
                                Ok(stream) => serve(stream, sender.clone())
                                    .await
                                    .map_err(|error| format!("fixture HTTP exchange with {peer} failed: {error}")),
                                Err(error) => Err(format!("fixture TLS handshake with {peer} failed: {error}")),
                            };
                            if let Err(error) = result {
                                let _ = sender.send(Err(error));
                            }
                        });
                    }
                    result = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(error)) = result {
                            let _ = sender.send(Err(format!("fixture connection task failed: {error}")));
                        }
                    }
                }
            }
        });
        Self {
            client,
            requests,
            server,
        }
    }

    pub async fn next(&mut self, target: &str) -> Request {
        let request = tokio::time::timeout(Duration::from_secs(30), self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for fixture request {target}"))
            .unwrap_or_else(|| panic!("fixture stopped before request {target}"))
            .unwrap_or_else(|error| panic!("waiting for fixture request {target}: {error}"));
        assert_eq!(request.target, target);
        assert_eq!(request.headers["user-agent"], http::USER_AGENT);
        request
    }

    pub fn assert_no_request(&mut self) {
        match self.requests.try_recv() {
            Ok(Ok(request)) => panic!("unexpected fixture request {}", request.target),
            Ok(Err(error)) => panic!("{error}"),
            Err(_) => {}
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn serve(
    mut stream: TlsStream<TcpStream>,
    requests: mpsc::UnboundedSender<Result<Request, String>>,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 1024];
    while !bytes.ends_with(b"\r\n\r\n") {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return if bytes.is_empty() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "client closed before sending the full HTTP request head",
                ))
            };
        }
        if bytes.len() + count > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP request head exceeds 16 KiB",
            ));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let message = std::str::from_utf8(&bytes).unwrap();
    let mut lines = message.split("\r\n");
    let target = lines
        .next()
        .unwrap()
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let headers: BTreeMap<_, _> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    if headers
        .get("user-agent")
        .is_none_or(|value| value.is_empty())
    {
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return finish_reply(stream).await;
    }
    let (reply, response) = oneshot::channel();
    if requests
        .send(Ok(Request {
            target,
            headers,
            reply,
        }))
        .is_err()
    {
        return Ok(());
    }
    let Ok(reply) = response.await else {
        return Ok(());
    };
    match reply {
        Reply::Fixed {
            status,
            mut extra,
            body,
        } => {
            if !extra.contains("Content-Length:") {
                extra.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            stream
                .write_all(
                    format!("HTTP/1.1 {status}\r\nConnection: close\r\n{extra}\r\n").as_bytes(),
                )
                .await?;
            stream.write_all(&body).await?;
        }
        Reply::Stream { mut bytes } => {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await?;
            let block = vec![0; 128 * 1024];
            while bytes != 0 {
                let count = bytes.min(block.len());
                stream
                    .write_all(format!("{count:x}\r\n").as_bytes())
                    .await?;
                stream.write_all(&block[..count]).await?;
                stream.write_all(b"\r\n").await?;
                bytes -= count;
            }
            stream.write_all(b"0\r\n\r\n").await?;
        }
        Reply::Stall { started, closed } => {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n[")
                .await?;
            let _ = started.send(());
            let _ = stream.read(&mut buffer).await;
            let _ = closed.send(());
        }
        Reply::Paced { body, mut steps } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await?;
            let mut rest = body.as_slice();
            while let Some(count) = steps.recv().await {
                let (now, later) = rest.split_at(count);
                stream.write_all(now).await?;
                stream.flush().await?;
                rest = later;
            }
            stream.write_all(rest).await?;
        }
        Reply::Gated {
            body,
            release,
            closed,
        } => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await?;
            stream.write_all(&body[..1]).await?;
            tokio::select! {
                ready = release => {
                    if ready.is_ok() {
                        stream.write_all(&body[1..]).await?;
                    }
                }
                _ = stream.read(&mut buffer) => { let _ = closed.send(()); }
            }
        }
    }
    finish_reply(stream).await
}

async fn finish_reply(mut stream: TlsStream<TcpStream>) -> io::Result<()> {
    stream.flush().await?;
    // Send TLS close_notify and half-close the TCP write side, then wait for the
    // peer to close. Dropping a Windows socket with unread data can reset it.
    let result = async {
        stream.shutdown().await?;
        tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
        Ok::<(), io::Error>(())
    }
    .await;
    match result {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
            ) =>
        {
            // The client may drop its socket without sending TLS close_notify.
            Ok(())
        }
        other => other,
    }
}
