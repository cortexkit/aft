//! A stand-in for the service in tests about settings approval. It has the
//! local socket or pipe that a client connects to, and hands every question to
//! the test.

use super::*;
use std::sync::atomic::AtomicUsize;
use subc_transport::connection_file::{ConnectionInfo, Endpoint, LocalEndpoint, SCHEMA_VERSION};

/// Where the service answers questions about settings approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::subc::settings) enum Core {
    /// Before 0.25.47: on a client connection only.
    Older,
    /// 0.25.47 and later: on AFT's own connection as well.
    Since25_47,
}

/// The refusal that an older service sends on AFT's own connection.
pub(in crate::subc::settings) fn owner_required() -> Value {
    json!(ErrorBody::new(
        "owner_required",
        "configuration control requires a kernel-observed owner-user connection"
    ))
}

enum Way {
    Own(readiness::PendingControlReplies),
    Client(mpsc::UnboundedSender<Frame>),
}

/// A request that the service got, with the way back to who sent it.
pub(in crate::subc::settings) struct Question {
    pub(in crate::subc::settings) body: Value,
    corr: u64,
    way: Way,
}

impl Question {
    fn new(frame: &Frame, way: Way) -> Self {
        Self {
            body: serde_json::from_slice(&frame.body).unwrap(),
            corr: frame.header.corr,
            way,
        }
    }

    /// One that came on AFT's own connection.
    pub(super) fn own(frame: &Frame, replies: readiness::PendingControlReplies) -> Self {
        Self::new(frame, Way::Own(replies))
    }

    /// Returns whether somebody still waits, as far as the service can tell.
    pub(in crate::subc::settings) fn answer(&self, kind: FrameType, body: Value) -> bool {
        let body = serde_json::to_vec(&body).unwrap();
        let frame = Frame::build(kind, control_flags(), 0, 0, self.corr, body).unwrap();
        match &self.way {
            Way::Own(replies) => replies.resolve(frame),
            Way::Client(answers) => answers.send(frame).is_ok(),
        }
    }
}

pub(in crate::subc::settings) struct ClientSide {
    pub(in crate::subc::settings) connection_file: PathBuf,
    /// Client connections so far, and those that are open now.
    opened: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    accept: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl ClientSide {
    /// Every request on a client connection goes to `asked`.
    pub(in crate::subc::settings) fn start(asked: mpsc::UnboundedSender<Question>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (endpoint, mut listener) = Listener::bind(dir.path());
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: 9,
            }],
            key: vec![0x42; subc_transport::KEY_LEN],
            daemon_id: [0x21; subc_transport::DAEMON_ID_LEN],
            pid: std::process::id(),
            daemon_ver: "0.75.5".into(),
        };
        let connection_file = dir.path().join("connection.json");
        subc_transport::write_atomic_with_local_endpoint(&connection_file, &info, Some(&endpoint))
            .unwrap();
        let (opened, open) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
        let (all, live) = (opened.clone(), open.clone());
        let accept = tokio::spawn(async move {
            let mut served = tokio::task::JoinSet::new();
            loop {
                let stream = listener.accept().await;
                all.fetch_add(1, Ordering::AcqRel);
                live.fetch_add(1, Ordering::AcqRel);
                let (info, asked, live) = (info.clone(), asked.clone(), live.clone());
                served.spawn(async move {
                    serve(stream, &info, asked).await;
                    live.fetch_sub(1, Ordering::AcqRel);
                });
            }
        });
        Self {
            connection_file,
            opened,
            open,
            accept,
            _dir: dir,
        }
    }

    pub(in crate::subc::settings) fn opened(&self) -> usize {
        self.opened.load(Ordering::Acquire)
    }

    pub(super) async fn all_closed(&self) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.open.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("AFT closes its client connection");
    }
}

impl Drop for ClientSide {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn serve(mut stream: Stream, info: &ConnectionInfo, asked: mpsc::UnboundedSender<Question>) {
    let limit = Duration::from_secs(10);
    subc_transport::authenticate_server(
        &mut stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        limit,
    )
    .await
    .unwrap();
    let (mut read, mut write) = tokio::io::split(stream);
    let (answers, mut waiting) = mpsc::unbounded_channel();
    let reading = async {
        while let Ok(Some(frame)) = subc_transport::read_frame(&mut read).await {
            if frame.header.ty == FrameType::Request {
                let _ = asked.send(Question::new(&frame, Way::Client(answers.clone())));
            }
        }
    };
    let writing = async {
        while let Some(frame) = waiting.recv().await {
            if subc_transport::write_frame(&mut write, &frame)
                .await
                .is_err()
            {
                break;
            }
        }
    };
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
}

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(unix)]
struct Listener(tokio::net::UnixListener);

#[cfg(unix)]
impl Listener {
    fn bind(dir: &Path) -> (LocalEndpoint, Self) {
        let path = dir.join("s");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        (LocalEndpoint::Unix { path }, Self(listener))
    }

    async fn accept(&mut self) -> Stream {
        self.0.accept().await.unwrap().0
    }
}

#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(windows)]
struct Listener {
    name: String,
    next: Stream,
}

#[cfg(windows)]
impl Listener {
    fn bind(_: &Path) -> (LocalEndpoint, Self) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            r"\\.\pipe\aft-settings-approval-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let next = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        (
            LocalEndpoint::Pipe { name: name.clone() },
            Self { name, next },
        )
    }

    async fn accept(&mut self) -> Stream {
        self.next.connect().await.unwrap();
        let next = tokio::net::windows::named_pipe::ServerOptions::new()
            .create(&self.name)
            .unwrap();
        std::mem::replace(&mut self.next, next)
    }
}
