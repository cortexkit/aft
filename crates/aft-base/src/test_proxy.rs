//! A company proxy for tests, on this computer, and a way to give a test an
//! environment of its own.
//!
//! A test of a connection through a proxy needs a server name that isn't this
//! computer's, because those always go direct. The proxy here leads every name to one
//! server of the test and writes down what it was asked.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const VARIABLES: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// What the proxy does with a request.
#[derive(Clone)]
pub enum Behavior {
    /// Leads every connection to this server.
    ConnectTo(SocketAddr),
    /// Answers with this head, such as one with the status 407.
    Answer(&'static str),
    /// Takes the connection and never says anything.
    Silent,
}

pub const WANTS_SIGN_IN: Behavior = Behavior::Answer(
    "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"company\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
);
pub const REFUSES: Behavior =
    Behavior::Answer("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");

pub struct TestProxy {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl TestProxy {
    pub fn start(behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test proxy");
        let address = listener.local_addr().expect("the test proxy's address");
        let seen: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let records = seen.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let index = {
                    let mut records = records.lock().unwrap();
                    records.push(Vec::new());
                    records.len() - 1
                };
                let record = Record(records.clone(), index);
                let behavior = behavior.clone();
                thread::spawn(move || serve(client, &behavior, &record));
            }
        });
        Self { address, seen }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn url_with_sign_in(&self, name: &str, password: &str) -> String {
        format!("http://{name}:{password}@{}", self.address)
    }

    /// How many connections it got.
    pub fn connections(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The first line of each request, in the order of the connections.
    pub fn requests(&self) -> Vec<String> {
        let first_line = |bytes: &Vec<u8>| {
            let text = String::from_utf8_lossy(bytes);
            text.lines().next().unwrap_or_default().to_owned()
        };
        self.seen.lock().unwrap().iter().map(first_line).collect()
    }

    /// Every byte that the clients sent it, tunnels included.
    pub fn everything_seen(&self) -> Vec<u8> {
        self.seen.lock().unwrap().concat()
    }
}

/// The bytes that one client sent.
struct Record(Arc<Mutex<Vec<Vec<u8>>>>, usize);

impl Record {
    fn add(&self, bytes: &[u8]) {
        self.0.lock().unwrap()[self.1].extend_from_slice(bytes);
    }
}

fn serve(mut client: TcpStream, behavior: &Behavior, record: &Record) {
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") {
        match client.read(&mut byte) {
            Ok(1) => {
                head.push(byte[0]);
                record.add(&byte);
            }
            _ => return,
        }
    }
    let target = match behavior {
        Behavior::ConnectTo(target) => target,
        Behavior::Answer(answer) => {
            let _ = client.write_all(answer.as_bytes());
            return;
        }
        Behavior::Silent => {
            thread::sleep(Duration::from_secs(120));
            return;
        }
    };
    let Ok(mut server) = TcpStream::connect(target) else {
        return;
    };
    let started = if head.starts_with(b"CONNECT ") {
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
    } else {
        server.write_all(&head)
    };
    if started.is_err() {
        return;
    }
    let (Ok(mut from_server), Ok(mut to_client)) = (server.try_clone(), client.try_clone()) else {
        return;
    };
    let answers = thread::spawn(move || {
        let _ = std::io::copy(&mut from_server, &mut to_client);
        let _ = to_client.shutdown(Shutdown::Write);
    });
    let mut buffer = [0; 8192];
    while let Ok(count @ 1..) = client.read(&mut buffer) {
        record.add(&buffer[..count]);
        if server.write_all(&buffer[..count]).is_err() {
            break;
        }
    }
    let _ = server.shutdown(Shutdown::Write);
    let _ = answers.join();
}

/// Runs a test in a process of its own, without any proxy in its environment. There it
/// may set variables without disturbing other tests.
///
/// `test` is the test's full name. Returns `true` in that process, which has to go on
/// with the test, and `false` in the caller after the test has passed there:
///
/// ```ignore
/// if !test_proxy::alone("module::tests::name") {
///     return;
/// }
/// let proxy = TestProxy::start(Behavior::ConnectTo(server));
/// std::env::set_var("HTTPS_PROXY", proxy.url());
/// ```
pub fn alone(test: &str) -> bool {
    const CHILD: &str = "AFT_TEST_PROXY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let mut child = Command::new(std::env::current_exe().expect("this test program"));
    child.args([test, "--exact", "--nocapture"]).env(CHILD, "1");
    for name in VARIABLES {
        child.env_remove(name);
    }
    let output = child.output().expect("start the test's own process");
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}\n{errors}"
    );
    false
}
