use super::super::helper::Connection;
use super::super::refusal::Refusal;
use super::Descriptors;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

const VERSION: u32 = 1;
// The frame limit includes the length prefix and the base64 data.
const MAX_FRAME: usize = 256 * 1024;
const HEADER: usize = size_of::<u32>();

pub type Environment = BTreeMap<OsString, OsString>;
/// A present name with no value is still set; an absent name is unset.
pub type EnvironmentNames = BTreeMap<OsString, Option<OsString>>;

#[derive(PartialEq, Eq)]
struct Bytes(OsString);

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(self.0.as_bytes()))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD
            .decode(encoded)
            .map(|bytes| Self(OsString::from_vec(bytes)))
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Value { name: Bytes, value: Bytes },
    Set { name: Bytes },
    Removed { name: Bytes },
}

impl Change {
    fn name(&self) -> &OsStr {
        match self {
            Self::Value { name, .. } | Self::Set { name } | Self::Removed { name } => &name.0,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    version: u32,
    program: String,
    arguments: Vec<Bytes>,
    working_directory: Bytes,
    environment: Vec<Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_sudo: Option<super::sudo_check::Password>,
}

impl Request {
    pub fn new(
        program: String,
        arguments: Vec<OsString>,
        working_directory: OsString,
        initial: &Environment,
        current: &Environment,
    ) -> Self {
        Self::from_comparison(
            program,
            arguments,
            working_directory,
            initial.keys(),
            current,
            |name, value| initial.get(name).is_some_and(|initial| initial == value),
        )
    }

    pub(super) fn from_comparison<'a>(
        program: String,
        arguments: Vec<OsString>,
        working_directory: OsString,
        initial_names: impl Iterator<Item = &'a OsString>,
        current: &Environment,
        same_value: impl Fn(&OsStr, &OsStr) -> bool,
    ) -> Self {
        let mut environment = Vec::new();
        for (name, value) in current {
            if same_value(name, value) {
                continue;
            }
            let packed_name = Bytes(name.clone());
            environment.push(if shows_value(&program, name) {
                Change::Value {
                    name: packed_name,
                    value: Bytes(value.clone()),
                }
            } else {
                Change::Set { name: packed_name }
            });
        }
        environment.extend(
            initial_names
                .filter(|name| !current.contains_key(*name))
                .map(|name| Change::Removed {
                    name: Bytes(name.clone()),
                }),
        );
        Self {
            version: VERSION,
            program,
            arguments: arguments.into_iter().map(Bytes).collect(),
            working_directory: Bytes(working_directory),
            environment,
            open_sudo: None,
        }
    }

    pub(super) fn set_open_sudo(&mut self, password: super::sudo_check::Password) {
        self.open_sudo = Some(password);
    }

    pub(super) fn open_sudo(&self) -> Option<super::sudo_check::Password> {
        self.open_sudo
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn arguments(&self) -> impl ExactSizeIterator<Item = &OsStr> {
        self.arguments.iter().map(|arg| arg.0.as_os_str())
    }

    pub fn working_directory(&self) -> &Path {
        Path::new(&self.working_directory.0)
    }

    /// Includes removed names. Use `Start::environment` for the final state.
    pub fn changed_names(&self) -> impl Iterator<Item = &OsStr> {
        self.environment.iter().map(Change::name)
    }

    fn valid(&self) -> bool {
        let mut names = BTreeSet::new();
        self.version == VERSION
            && (1..=64).contains(&self.program.len())
            && self.program.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            && self.working_directory().is_absolute()
            && self.environment.iter().all(|change| {
                let name = change.name();
                !name.is_empty() && !name.as_bytes().iter().any(|b| matches!(b, b'=' | 0))
                    && names.insert(name)
                    && !matches!(change, Change::Value { value, .. } if value.0.as_bytes().contains(&0))
            })
    }

    pub(super) fn refilter(&mut self, start: &Environment) -> EnvironmentNames {
        let mut final_state = start
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    shows_value(&self.program, name).then(|| value.clone()),
                )
            })
            .collect::<EnvironmentNames>();
        for change in &mut self.environment {
            if let Change::Value { name, .. } = change {
                if !shows_value(&self.program, &name.0) {
                    *change = Change::Set {
                        name: Bytes(std::mem::take(&mut name.0)),
                    };
                }
            }
            match change {
                Change::Value { name, value } => {
                    final_state.insert(name.0.clone(), Some(value.0.clone()));
                }
                Change::Set { name } => {
                    final_state.insert(name.0.clone(), None);
                }
                Change::Removed { name } => {
                    final_state.remove(&name.0);
                }
            }
        }
        final_state
    }
}

fn shows_value(program: &str, name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let entry = aft_db::asked_programs::lookup(program);
    if entry.is_some_and(|entry| entry.program.env.is_carrying(name)) {
        return false;
    }
    inert_name(name)
        || entry.is_some_and(|entry| {
            entry.program.env.is_choosing(name) || entry.program.pointing_kind(name).is_some()
        })
}

pub(super) fn inert_name(name: &str) -> bool {
    aft_base::bash_env::is_inert_shell_env_name(name, true)
        || matches!(
            name,
            "LANG"
                | "LC_ALL"
                | "LC_ADDRESS"
                | "LC_COLLATE"
                | "LC_CTYPE"
                | "LC_IDENTIFICATION"
                | "LC_MEASUREMENT"
                | "LC_MESSAGES"
                | "LC_MONETARY"
                | "LC_NAME"
                | "LC_NUMERIC"
                | "LC_PAPER"
                | "LC_TELEPHONE"
                | "LC_TIME"
        )
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Received,
    RunInside,
    RunOpenSudo,
    Declined {
        line: String,
    },
    Refused {
        reason: Stop,
    },
    Started {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shown_call: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<String>,
    },
    Ended {
        result: End,
    },
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Stop {
    /// The frame was invalid, or AFT failed while it prepared the start.
    Protocol,
    /// The client uses its own program name even when the frame wasn't read.
    TooLong,
    Line {
        line: String,
    },
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum End {
    Exit { code: i32 },
    Signal { signal: i32 },
    SudoInputNotPassed { line: String },
    SudoRefused { line: String },
}

pub(super) enum ReadError {
    Transport(Refusal<'static>),
    Malformed,
    TooLarge,
}

pub(super) async fn read_request(
    connection: &mut Connection,
) -> Result<(Request, Descriptors), ReadError> {
    let mut header = [0; HEADER];
    let first = connection
        .receive_with_descriptors(&mut header[..1])
        .await
        .map_err(ReadError::Transport)?;
    if first.truncated || first.bytes != 1 {
        return Err(ReadError::Malformed);
    }
    let [stdin, stdout, stderr, working_directory]: [OwnedFd; 4] = first
        .descriptors
        .try_into()
        .map_err(|_| ReadError::Malformed)?;
    read_without_descriptors(connection, &mut header[1..]).await?;
    let length = body_length(header).ok_or(ReadError::TooLarge)?;
    let mut body = vec![0; length];
    read_without_descriptors(connection, &mut body).await?;
    let request: Request = serde_json::from_slice(&body).map_err(|_| ReadError::Malformed)?;
    if !request.valid() {
        return Err(ReadError::Malformed);
    }
    Ok((
        request,
        Descriptors {
            stdin,
            stdout,
            stderr,
            working_directory,
        },
    ))
}

async fn read_without_descriptors(
    connection: &mut Connection,
    mut bytes: &mut [u8],
) -> Result<(), ReadError> {
    while !bytes.is_empty() {
        let received = connection
            .receive_with_descriptors(bytes)
            .await
            .map_err(ReadError::Transport)?;
        if received.bytes == 0 || received.truncated || !received.descriptors.is_empty() {
            return Err(ReadError::Malformed);
        }
        bytes = &mut bytes[received.bytes..];
    }
    Ok(())
}

fn body_length(header: [u8; HEADER]) -> Option<usize> {
    let length = u32::from_be_bytes(header) as usize;
    (length <= MAX_FRAME - HEADER).then_some(length)
}

/// A bounded writer prevents even the serializing side from growing a frame
/// beyond the wire limit. It does not write any bytes to the socket on failure.
fn frame(value: &impl Serialize) -> Result<Vec<u8>, Stop> {
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > MAX_FRAME - self.0.len() {
                return Err(io::Error::from(io::ErrorKind::FileTooLarge));
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bounded = Bounded(vec![0; HEADER]);
    serde_json::to_writer(&mut bounded, value).map_err(|error| match error.io_error_kind() {
        Some(io::ErrorKind::FileTooLarge) => Stop::TooLong,
        _ => Stop::Protocol,
    })?;
    let length = (bounded.0.len() - HEADER) as u32;
    bounded.0[..HEADER].copy_from_slice(&length.to_be_bytes());
    Ok(bounded.0)
}

pub(super) fn reply_frame(reply: &Reply) -> Result<Vec<u8>, Stop> {
    frame(reply)
}

pub fn read_reply(mut stream: &UnixStream) -> io::Result<Reply> {
    let mut header = [0; HEADER];
    stream.read_exact(&mut header)?;
    let length = body_length(header).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
}

/// Put the four descriptors on the first byte of the length. The remaining
/// bytes carry no descriptors and can be split across as many writes as needed.
pub fn write_request(
    mut stream: &UnixStream,
    request: &Request,
    descriptors: [BorrowedFd<'_>; 4],
) -> Result<(), WriteError> {
    if !request.valid() || request.environment.iter().any(|change| {
        matches!(change, Change::Value { name, .. } if !shows_value(request.program(), &name.0))
    }) {
        return Err(WriteError::Refused(Stop::Protocol));
    }
    let frame = frame(request).map_err(WriteError::Refused)?;
    send_first(stream, frame[0], &descriptors).map_err(WriteError::Transport)?;
    stream.write_all(&frame[1..]).map_err(WriteError::Transport)
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;

#[derive(Debug)]
pub enum WriteError {
    Refused(Stop),
    Transport(io::Error),
}

pub(super) fn send_first(
    stream: &UnixStream,
    first: u8,
    descriptors: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let numbers: Vec<RawFd> = descriptors.iter().map(AsRawFd::as_raw_fd).collect();
    let bytes = size_of_val(numbers.as_slice()) as u32;
    let mut first = first;
    let mut part = libc::iovec {
        iov_base: (&raw mut first).cast(),
        iov_len: 1,
    };
    // SAFETY: all pointers describe live buffers; an aligned u64 vector has
    // enough room for both the header and the descriptor numbers.
    unsafe {
        let space = libc::CMSG_SPACE(bytes);
        let mut control = vec![0_u64; (space as usize).div_ceil(size_of::<u64>())];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        if !descriptors.is_empty() {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = space as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_len = libc::CMSG_LEN(bytes) as _;
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            std::ptr::copy_nonoverlapping(
                numbers.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(header),
                bytes as usize,
            );
        }
        loop {
            match libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL) {
                1 => return Ok(()),
                0 => return Err(io::ErrorKind::WriteZero.into()),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }
}
